use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use async_trait::async_trait;
use axum::extract::FromRef;
use refact_buddy_core::snapshot::BuddySnapshot;
use refact_buddy_core::operator_events::{OperatorSignal, OperatorSignalProjection};
use refact_buddy_core::types::{BuddyRuntimeEvent, BuddySuggestion};
use refact_buddy_core::user_action::UserAction;
use refact_chat_api::ChatMessage;
use refact_runtime_api::{
    ActivitySink, BuddyEventSink, ToolConfirmationCheck, ToolExecutionResult, ToolPolicyInfo,
    ToolCatalogSnapshot, ToolRegistry, ToolRegistryIndex, TurnToolPool,
};

pub const TOOL_CATALOG_SNAPSHOTS_ENV: &str = "REFACT_TOOL_CATALOG_SNAPSHOTS";
use tokio::sync::{Mutex as AMutex, Notify, RwLock as ARwLock};

use crate::agents::registry::BackgroundAgentRegistry;
use crate::buddy::actor::BuddyService;
use crate::buddy::events::BuddyEvent;
use crate::buddy::user_activity::UserActivityRing;
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use crate::chat::trajectory_index::TrajectoryIndexCoordinator;
use crate::chat::types::EnqueueCommandOutcome;
use crate::chat::trajectories::{self, TrajectoryEvent};
use crate::chat::{self, process_command_queue, SessionsMap};
use crate::exec::ExecRegistry;
use crate::files_blocklist::IndexingEverywhere;
use crate::files_in_workspace::DocumentsState;
use crate::global_context::{AtCommandsPreviewCache, CommandLine, SharedGlobalContext};
use crate::http::routers::v1::sidebar::NotificationEvent;
use crate::integrations::browser_runtime::BrowserRuntime;
use crate::integrations::sessions::IntegrationSession;
use crate::knowledge_index::KnowledgeIndex;
use crate::providers::ProviderRegistry;
use crate::stats::event::LlmCallEvent;
use crate::tasks::events::TaskEventEnvelope;
use crate::voice::SharedVoiceService;
use crate::yaml_configs::customization_registry::RegistryCacheManager;
pub use refact_caps_core::caps_state::CapsState;
pub use refact_core::tokenizer_state::TokenizerState;
use refact_runtime_api::{
    ChatSessionFacade, ChatSessionSnapshot, ChatSessionUpdate, CreateSessionRequest,
};

#[derive(Clone)]
pub struct RuntimeServices {
    pub shutdown_flag: Arc<AtomicBool>,
    pub cmdline: Arc<CommandLine>,
    pub http_client: reqwest::Client,
    pub(crate) client_state: Arc<crate::http::routers::v1::client_state::ClientStateHub>,
    pub ask_shutdown_sender: Arc<StdMutex<std::sync::mpsc::Sender<String>>>,
    pub exec_registry: Arc<ExecRegistry>,
    pub tool_jobs: Arc<crate::tool_jobs::JobRuntime>,
    pub(crate) review_readiness: Arc<crate::review::readiness::ReadinessRegistry>,
}

#[derive(Clone)]
pub struct PathServices {
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub app_searchable_id: String,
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
    pub voice_service: SharedVoiceService,
}

#[derive(Clone)]
pub struct BuddyServices {
    pub buddy: Arc<AMutex<Option<BuddyService>>>,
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
            crate::buddy::supervision_authority::validate_chat_command(guard, chat_id, &command)?;
        }
        if priority && matches!(command, refact_chat_api::ChatCommand::Abort {}) {
            session.apply_priority_abort();
            let should_save = session.trajectory_dirty;
            drop(session);
            if should_save {
                chat::trajectories::maybe_save_trajectory_background(app, session_arc);
            }
            return Ok(());
        }
        let custom_request_id = client_request_id.is_some();
        let request = refact_chat_api::CommandRequest {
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
        crate::buddy::supervision_authority::validate_chat_command(&guard, chat_id, &command)?;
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
    #[cfg(any(test, feature = "bench"))]
    fixture_tool_factory: Option<FixtureToolFactory>,
}

type MutableTool = Box<dyn crate::tools::tools_description::Tool + Send>;

#[cfg(test)]
tokio::task_local! {
    static BEFORE_NATIVE_TOOL: (Arc<Notify>, Arc<Notify>);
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

    fn from_tools(tools: Vec<MutableTool>) -> Self {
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
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolCatalogKey {
    intent: refact_runtime_api::ToolCatalogIntent,
    workspace_scope: String,
    execution_scope: Option<String>,
    mode: String,
    model: Option<String>,
    customization_generation: u64,
    integration_generation: u64,
    mcp_generation: u64,
    privacy_generation: u64,
    privacy_catalog_revision: u64,
    capability_generation: u64,
    extension_generation: u64,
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

    #[cfg(test)]
    async fn snapshot_count(&self) -> usize {
        self.snapshots.read().await.len()
    }

    #[cfg(test)]
    async fn build_lock_count(&self) -> usize {
        self.build_locks.lock().await.len()
    }
}

#[cfg(any(test, feature = "bench"))]
pub type FixtureToolFactory =
    Arc<dyn Fn() -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> + Send + Sync>;

impl AppToolRegistry {
    pub fn new(gcx: SharedGlobalContext) -> Self {
        Self {
            gcx,
            #[cfg(any(test, feature = "bench"))]
            fixture_tool_factory: None,
        }
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn with_fixture_tool_factory(
        gcx: SharedGlobalContext,
        fixture_tool_factory: FixtureToolFactory,
    ) -> Self {
        Self {
            gcx,
            fixture_tool_factory: Some(fixture_tool_factory),
        }
    }

    async fn tools_for_mode(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
        #[cfg(any(test, feature = "bench"))]
        if let Some(fixture_tool_factory) = &self.fixture_tool_factory {
            // Exercise races around async production in pool tests; production construction has
            // many real await points before returning the vector.
            tokio::task::yield_now().await;
            return fixture_tool_factory();
        }
        let python_enabled =
            crate::tools::tools_list::python_enabled_for_project(gcx.clone()).await;
        let mut tools = crate::tools::tools_list::get_tools_for_mode_with_intent(
            gcx,
            mode,
            model_id,
            match intent {
                refact_runtime_api::ToolCatalogIntent::Policy => {
                    crate::tools::tools_list::ToolCatalogIntent::Policy
                }
                refact_runtime_api::ToolCatalogIntent::UserFacing => {
                    crate::tools::tools_list::ToolCatalogIntent::UserFacing
                }
            },
        )
        .await;
        if !python_enabled {
            tools.retain(|t| t.tool_description().name != "python");
        }
        tools
    }

    fn snapshot_cache_enabled() -> bool {
        tool_catalog_snapshot_rollout_enabled()
    }

    async fn catalog_key_with_scope(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<String>,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> ToolCatalogKey {
        let workspace_scope = crate::files_correction::get_active_project_path(gcx.clone())
            .await
            .unwrap_or_else(|| gcx.config_dir.clone())
            .to_string_lossy()
            .to_string();
        let generations = &gcx.tool_catalog_generations;
        ToolCatalogKey {
            intent,
            workspace_scope,
            execution_scope,
            mode: mode.to_string(),
            model: model_id.map(str::to_string),
            customization_generation: generations.customization.load(Ordering::Acquire),
            integration_generation: generations.integrations.load(Ordering::Acquire),
            mcp_generation: generations.mcp.load(Ordering::Acquire),
            privacy_generation: generations.privacy.load(Ordering::Acquire),
            privacy_catalog_revision: crate::privacy::filename_filter::catalog_revision(&gcx),
            capability_generation: generations.capabilities.load(Ordering::Acquire),
            extension_generation: gcx.ext_cache_generation.load(Ordering::Acquire),
        }
    }

    async fn build_snapshot(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> ToolCatalogSnapshot {
        let mut tools = crate::tools::tools_list::apply_mcp_lazy_filter(
            self.tools_for_mode(gcx.clone(), mode, model_id, intent)
                .await,
        );
        let options =
            crate::python_tool::catalog_binding::BindOptions::for_project(gcx.clone()).await;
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
        )
        .await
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
    ) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
        let span = perf_diagnostics::span(component, None, None);
        let options =
            crate::python_tool::catalog_binding::BindOptions::for_project(gcx.clone()).await;
        let mut filtered = crate::tools::tools_list::apply_mcp_lazy_filter(
            self.tools_for_mode(gcx, mode, model_id, catalog.intent)
                .await,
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
    ) -> TurnToolPool {
        let tools = self
            .fresh_mutable_tools(
                gcx,
                mode,
                model_id,
                catalog,
                PerfComponent::ToolMutableVectorBuild,
            )
            .await;
        let pool = TurnToolPool::new(AppTurnToolPool::from_tools(tools));
        pool.record_initial_vector_build();
        pool
    }

    fn app_turn_tool_pool<'a>(pool: &'a TurnToolPool) -> Result<&'a AppTurnToolPool, String> {
        pool.downcast_ref::<AppTurnToolPool>()
            .ok_or_else(|| "invalid TurnToolPool passed to AppToolRegistry".to_string())
    }

    async fn add_turn_tool_pool_fallback(
        &self,
        pool: &TurnToolPool,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
    ) -> Result<(), String> {
        let tools = self
            .fresh_mutable_tools(
                gcx,
                mode,
                model_id,
                catalog,
                PerfComponent::ToolPoolParallelExpansion,
            )
            .await;
        Self::app_turn_tool_pool(pool)?
            .add_missing_tools(tools)
            .await;
        pool.record_fallback_vector_build();
        Ok(())
    }

    async fn take_or_expand_turn_tool_pool(
        &self,
        pool: &TurnToolPool,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
        catalog_desc: &refact_tool_api::ToolDesc,
    ) -> Result<Option<MutableTool>, String> {
        let pool_impl = Self::app_turn_tool_pool(pool)?;
        if let Some(tool) = pool_impl.take(catalog_desc).await {
            return Ok(Some(tool));
        }
        self.add_turn_tool_pool_fallback(pool, gcx, mode, model_id, catalog)
            .await?;
        Ok(pool_impl.take(catalog_desc).await)
    }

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
                return result;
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

    async fn snapshot_for_mode_with_scope(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<String>,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> Arc<ToolCatalogSnapshot> {
        if !Self::snapshot_cache_enabled() {
            let span = perf_diagnostics::span(PerfComponent::ToolCatalogBuild, None, None);
            let snapshot = Arc::new(self.build_snapshot(gcx, mode, model_id, intent).await);
            span.finish_tool(
                PerfOutcome::Success,
                1,
                snapshot.index.tools.len() as u64,
                None,
            );
            return snapshot;
        }
        let key = self
            .catalog_key_with_scope(gcx.clone(), mode, model_id, execution_scope, intent)
            .await;
        if let Some(snapshot) = gcx.tool_catalog_cache.get(&key).await {
            return snapshot;
        }
        let build_lock = gcx.tool_catalog_cache.acquire_build_lock(&key).await;
        let _build_guard = build_lock.lock().await;
        if let Some(snapshot) = gcx.tool_catalog_cache.get(&key).await {
            return snapshot;
        }
        let span = perf_diagnostics::span(PerfComponent::ToolCatalogBuild, None, None);
        let snapshot = Arc::new(
            self.build_snapshot(gcx.clone(), mode, model_id, intent)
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

    #[cfg(any(test, feature = "bench"))]
    #[allow(dead_code)]
    async fn snapshot_for_mode_for_test(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode(self.gcx.clone(), mode, model_id)
            .await
    }

    #[cfg(any(test, feature = "bench"))]
    #[allow(dead_code)]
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
        )
        .await
    }
}

pub(crate) fn tool_catalog_snapshot_rollout_enabled() -> bool {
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
        _execution_scope: Option<&str>,
        _intent: refact_runtime_api::ToolCatalogIntent,
    ) -> bool {
        #[cfg(any(test, feature = "bench"))]
        if let Some(factory) = &self.fixture_tool_factory {
            return factory()
                .iter()
                .any(|tool| tool.tool_description().name == "python");
        }
        let python = crate::tools::tool_python::ToolPython::default();
        if !crate::tools::tools_description::Tool::config(&python)
            .unwrap_or_default()
            .enabled
        {
            return false;
        }
        let mode = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(mode);
        crate::yaml_configs::customization_registry::get_mode_config(
            self.gcx.clone(),
            mode,
            model_id,
        )
        .await
        .is_some_and(|mode| mode.tools.iter().any(|name| name == "python"))
            && crate::tools::tools_list::python_enabled_for_project(self.gcx.clone()).await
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
        )
        .await
    }

    async fn acquire_turn_tool_pool(
        &self,
        mode: &str,
        model_id: Option<&str>,
        _execution_scope: Option<&str>,
        catalog: &ToolCatalogSnapshot,
    ) -> Option<TurnToolPool> {
        if !Self::snapshot_cache_enabled() {
            return None;
        }
        Some(
            self.build_turn_tool_pool(self.gcx.clone(), mode, model_id, catalog)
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
        let execution_scope = match ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
        {
            Some(ccx) => Self::execution_scope_from_ccx(ccx).await,
            None => None,
        };
        let catalog = self
            .acquire_tool_catalog(mode, model_id, execution_scope.as_deref())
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
        let tools = self
            .fresh_mutable_tools(
                self.gcx.clone(),
                mode,
                model_id,
                catalog,
                PerfComponent::ToolMutableVectorBuild,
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
        None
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
        let Some(pool) = pool else {
            return self
                .check_tool_confirmation_with_catalog(ccx, catalog, mode, model_id, tool_name, args)
                .await;
        };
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
            return None;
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
        let execution_scope = match ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
        {
            Some(ccx) => Self::execution_scope_from_ccx(ccx).await,
            None => None,
        };
        let catalog = self
            .acquire_tool_catalog(mode, model_id, execution_scope.as_deref())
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
        let pool = self
            .acquire_turn_tool_pool(mode, model_id, None, catalog)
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
            return Ok(None);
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
        let Some(pool) = pool else {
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
        let ccx = ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
            .ok_or_else(|| "invalid AtCommandsContext passed to ToolRegistry".to_string())?
            .clone();
        if let Some(scope) = ccx.lock().await.execution_scope.clone() {
            scope.ensure_active_root()?;
        }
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
            return Ok(None);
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

pub struct AppBuddyEventSink {
    gcx: SharedGlobalContext,
    buddy: Arc<AMutex<Option<BuddyService>>>,
    operator_signal_projection: Arc<AMutex<OperatorSignalProjection>>,
}

impl AppBuddyEventSink {
    pub fn new(
        gcx: SharedGlobalContext,
        buddy: Arc<AMutex<Option<BuddyService>>>,
        operator_signal_projection: Arc<AMutex<OperatorSignalProjection>>,
    ) -> Self {
        Self {
            gcx,
            buddy,
            operator_signal_projection,
        }
    }

    async fn buddy_for_chat(
        &self,
        chat_id: Option<&str>,
    ) -> Option<tokio::sync::MutexGuard<'_, Option<BuddyService>>> {
        let root = self.buddy.lock().await.as_ref()?.project_root.clone();
        if !self
            .gcx
            .buddy_sink_attribution
            .admits(&self.gcx, &root, chat_id)
            .await
        {
            return None;
        }
        let lock = self.buddy.lock().await;
        lock.as_ref()
            .is_some_and(|svc| svc.project_root == root)
            .then_some(lock)
    }
}

#[async_trait]
impl BuddyEventSink for AppBuddyEventSink {
    async fn enqueue_event(&self, event: BuddyRuntimeEvent) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.enqueue_runtime_event(event);
        }
    }

    async fn enqueue_operator_signal(&self, signal: OperatorSignal) -> Result<(), String> {
        let attributed = self
            .buddy_for_chat(signal.runtime_event.chat_id.as_deref())
            .await
            .is_some();
        if !attributed && self.buddy.lock().await.is_some() {
            return Ok(());
        }
        let accepted = {
            let mut projection = self.operator_signal_projection.lock().await;
            projection.accept(signal.clone())?
        };
        if !accepted {
            return Ok(());
        }

        let mut lock = self.buddy.lock().await;
        let Some(svc) = lock.as_mut() else {
            return Err("buddy service is unavailable for operator signal correlation".to_string());
        };
        svc.enqueue_runtime_event(signal.runtime_event.clone());
        let _ = svc.events_tx.send(BuddyEvent::OperatorSignal {
            signal,
        });
        Ok(())
    }

    async fn complete_event(&self, dedupe_key: &str, status: &str) {
        let buddy_arc = self.buddy.clone();
        let mut lock = buddy_arc.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.complete_runtime_event(dedupe_key, status);
        }
    }

    async fn snapshot(&self) -> Option<BuddySnapshot> {
        let buddy_arc = self.buddy.clone();
        let lock = buddy_arc.lock().await;
        lock.as_ref().map(|svc| svc.snapshot())
    }

    async fn apply_chat_completion(&self, event: BuddyRuntimeEvent, xp: u64, mood: String) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        let Some(svc) = lock.as_mut() else { return };
        svc.enqueue_runtime_event(event);
        if xp > 0 {
            svc.grant_xp(xp);
        }
        svc.state.semantic.mood = mood;
        svc.dirty = true;
        let _ = svc.events_tx.send(BuddyEvent::StateUpdated {
            state: svc.state.clone(),
        });
    }

    async fn report_error(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
    ) {
        let Some(mut lock) = self.buddy_for_chat(chat_id).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.report_error(error_type, error_msg, source, chat_id);
        }
    }

    async fn report_error_with_model(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
        model_id: Option<&str>,
    ) {
        let Some(mut lock) = self.buddy_for_chat(chat_id).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.report_error_with_model(error_type, error_msg, source, chat_id, model_id);
        }
    }

    async fn mark_chat_error(&self, event: BuddyRuntimeEvent) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.enqueue_runtime_event(event);
            svc.state.semantic.mood = "worried".to_string();
            svc.dirty = true;
            let _ = svc.events_tx.send(BuddyEvent::StateUpdated {
                state: svc.state.clone(),
            });
        }
    }

    async fn maybe_add_suggestion(&self, suggestion: BuddySuggestion) {
        let buddy_arc = self.buddy.clone();
        let mut lock = buddy_arc.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.maybe_add_suggestion(suggestion);
        }
    }

    async fn render_runtime_event_fast(
        &self,
        workflow_id: &str,
        workflow_summary: &str,
        status: &str,
    ) -> Option<(String, Option<String>)> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        let snapshot = self.snapshot().await?;
        let pulse_one_liner = format!(
            "{} pending ops, {} recent stuck task alerts",
            snapshot.pulse.memory.pending_ops,
            snapshot.pulse.tasks.recent_stuck_alert_count_1h()
        );
        let voice_ctx = crate::buddy::voice_service::VoiceCtx {
            persona: &snapshot.state.personality,
            identity_name: snapshot.state.identity.name.as_str(),
            pulse_one_liner,
            workflow_id: Some(workflow_id),
            workflow_summary: Some(workflow_summary),
        };
        Some(
            crate::buddy::voice_service::voice_service()
                .await
                .render_runtime_event_fast(app, voice_ctx, status)
                .await,
        )
    }

    async fn build_pulse_message(&self) -> Option<ChatMessage> {
        crate::buddy::pulse_inject::build_buddy_pulse_message(
            AppState::from_gcx(self.gcx.clone()).await,
        )
        .await
    }
}

impl AppState {
    pub async fn from_gcx(gcx: SharedGlobalContext) -> Self {
        gcx.app_state(gcx.clone())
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
        let temp = tempfile::tempdir().unwrap();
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
            gcx.clone(), temp.path(), &task.id,
        )
        .await
        .unwrap();
        let first = temp.path().join("other-workspace");
        let other_task = first.join(".refact/tasks").join(&task.id);
        tokio::fs::create_dir_all(&other_task).await.unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first, temp.path().into()];
        binding.scope(facade.create_session(request.clone())).await.unwrap();
        let owner = gcx.chat_sessions.committed_session(&id).unwrap();
        let version = owner.lock().await.trajectory_version;
        trajectories::publish_transition_source(&app, &owner, version).await.unwrap();
        let saved = trajectories::load_trajectory_for_chat(gcx.clone(), &id).await.unwrap();
        assert!(saved.source_path.starts_with(temp.path().join(".refact/tasks").join(&task.id)));
        assert!(!other_task.join("trajectories").exists());
        assert_eq!(saved.thread.task_meta, request.thread.task_meta);
        assert_eq!(saved.messages.len(), 1);
        assert!(facade.create_session(request).await.is_err());
        assert!(Arc::ptr_eq(&owner, &gcx.chat_sessions.committed_session(&id).unwrap()));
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
                    .filter(|t| (t.name == "app" || t.name.starts_with("app_")))
                    .count(),
                10
            );
            assert!(!policy
                .index
                .tools
                .iter()
                .any(|t| (t.name == "app" || t.name.starts_with("app_"))));
            let mutable = registry
                .fresh_mutable_tools(
                    gcx.clone(),
                    mode,
                    None,
                    &user,
                    PerfComponent::ToolMutableVectorBuild,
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
                        .build_turn_tool_pool(app.gcx.clone(), "agent", Some(model), &catalog)
                        .await,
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
            )
            .await;
        let mutable_b = registry
            .tools_for_mode(
                gcx.clone(),
                "agent",
                Some("provider/model-a"),
                ToolCatalogIntent::Policy,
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
    async fn turn_tool_pool_returns_the_confirmation_instance_to_execution() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds);
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        let pool = registry
            .build_turn_tool_pool(gcx, "agent", Some("provider/model"), &catalog)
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
            .build_turn_tool_pool(gcx, "agent", Some("provider/model"), &catalog)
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
            .build_turn_tool_pool(gcx.clone(), "agent", Some("provider/model"), &catalog)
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
            .unwrap()
            .unwrap();
        drop(guard);
        assert_eq!(leased.tool_description().description, identity);
        assert_eq!(builds.load(Ordering::SeqCst), before);
        assert!(pool_impl.take(desc).await.is_none());
    }
}
