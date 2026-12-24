pub mod caller;
pub mod event_bus;
pub mod resource_access;
pub mod route_access;
pub mod whoami;

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use refact_buddy_core::snapshot::BuddySnapshot;
use refact_buddy_core::operator_events::OperatorSignal;
use refact_buddy_core::diagnostics::DiagnosticContext;
use refact_buddy_core::types::{BuddyMutation, BuddyRuntimeEvent, BuddySuggestion};
use refact_buddy_core::user_action::UserAction;
use refact_chat_api::{
    ChatCommand, ChatMessage, ContextFile, DeliveryOutcome, GoalSnapshot, PauseReason,
    PendingDelivery, PushMode, ThreadParams,
};
use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
use refact_tool_api::{build_registry_from_names, ToolAliasRegistry, ToolDesc};

pub use refact_chat_api::{DeliveryOutcome as RuntimeDeliveryOutcome, SessionState, TaskMeta};
pub use refact_chat_api::{PendingDelivery as RuntimePendingDelivery, PushMode as RuntimePushMode};
pub use refact_tool_api::ToolDesc as RuntimeToolDesc;
pub use refact_buddy_core::types::BuddyRuntimeEvent as RuntimeBuddyEvent;
pub use refact_buddy_core::operator_events::OperatorSignal as RuntimeOperatorSignal;
pub use refact_buddy_core::user_action::UserAction as RuntimeUserAction;
pub use refact_chat_history::trajectory_snapshot::TrajectorySnapshot as RuntimeTrajectorySnapshot;

/// Trajectory persistence is separate from transport acceptance and outbox durability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrajectoryPersistence {
    Committed,
    Pending,
    Unknown,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeliveryReceipt {
    pub outcome: DeliveryOutcome,
    pub delivery_id: String,
    pub trajectory_persistence: TrajectoryPersistence,
    pub outbox_durable: bool,
    pub note: Option<String>,
}

#[async_trait]
pub trait ActivitySink: Send + Sync {
    async fn record_user_action(&self, action: UserAction);
}

#[async_trait]
pub trait BuddyEventSink: Send + Sync {
    async fn enqueue_event(&self, event: BuddyRuntimeEvent);
    /// Enqueues `event` on the running Buddy service as it is, without the chat-attribution check
    /// of [`enqueue_event`](Self::enqueue_event).
    async fn enqueue_event_unattributed(&self, event: BuddyRuntimeEvent);
    async fn enqueue_operator_signal(&self, signal: OperatorSignal) -> Result<(), String> {
        let _ = signal;
        Err("operator signal correlation is not supported by this event sink".to_string())
    }
    async fn complete_event(&self, dedupe_key: &str, status: &str);
    async fn snapshot(&self) -> Option<BuddySnapshot>;
    /// Best-effort snapshot for prompt construction. Implementations must not wait for the
    /// mutable Buddy service; `None` means callers should use their committed snapshot.
    fn snapshot_nowait(&self) -> Option<BuddySnapshot> {
        None
    }
    async fn apply_chat_completion(&self, event: BuddyRuntimeEvent, xp: u64, mood: String);
    /// Applies `mutation` to the running Buddy service.
    async fn apply_mutation(&self, mutation: BuddyMutation);
    /// Records `diagnostic` on the running Buddy service.
    async fn add_diagnostic(&self, diagnostic: DiagnosticContext);
    async fn report_error(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
    );
    async fn report_error_with_model(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
        model_id: Option<&str>,
    ) {
        let _ = model_id;
        self.report_error(error_type, error_msg, source, chat_id)
            .await;
    }
    async fn mark_chat_error(&self, event: BuddyRuntimeEvent);
    async fn maybe_add_suggestion(&self, suggestion: BuddySuggestion);
    async fn build_pulse_message(&self) -> Option<ChatMessage>;
    async fn render_runtime_event_fast(
        &self,
        workflow_id: &str,
        workflow_summary: &str,
        status: &str,
    ) -> Option<(String, Option<String>)>;
}

#[derive(Clone)]
pub struct ToolRegistryIndex {
    pub tools: Vec<ToolDesc>,
    pub mcp_lazy_mode: bool,
    pub mcp_total_count: usize,
    pub mcp_tool_index: Vec<(String, String)>,
}

/// Catalog authority is selected by a trusted caller, never inferred from a mode name.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ToolCatalogIntent {
    #[default]
    Policy,
    UserFacing,
    OrdinarySubagent,
}

#[derive(Clone)]
pub struct ToolCatalogSnapshot {
    pub intent: ToolCatalogIntent,
    pub index: ToolRegistryIndex,
    pub policy: Vec<ToolPolicyInfo>,
    pub aliases: ToolAliasRegistry,
    /// The scope the catalog's mode resolved in; tool pools built from it use the same scope.
    pub mode_scope: Option<CatalogModeScope>,
    /// The MCP servers an editor lent to the chat this catalog is for; tool pools built from it
    /// contain the same servers' tools.
    pub chat_mcp: Option<ChatMcpRef>,
}

/// The MCP servers lent to one chat at one moment. `revision` changes whenever they do and is
/// never reused.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChatMcpRef {
    pub chat_id: String,
    pub revision: u64,
    /// Whether folders with skills come with them.
    pub has_skills: bool,
}

/// Where a chat's mode definitions resolve: global modes only, or one project's.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "root", rename_all = "snake_case")]
pub enum CatalogModeScope {
    Global,
    Project(std::path::PathBuf),
}

#[derive(Clone)]
pub struct TurnToolPool {
    inner: Arc<dyn Any + Send + Sync>,
    initial_vector_builds: Arc<AtomicU64>,
    fallback_vector_builds: Arc<AtomicU64>,
    origin: Option<Arc<TurnToolPoolOrigin>>,
}

/// What a turn pool's instances were built for: one catalog snapshot, held weakly and compared
/// by identity, and the mode, model and execution scope its tools were constructed with.
struct TurnToolPoolOrigin {
    catalog: std::sync::Weak<ToolCatalogSnapshot>,
    mode: String,
    model: Option<String>,
    execution_scope: Option<String>,
}

impl TurnToolPool {
    pub fn new<T>(inner: T) -> Self
    where
        T: Any + Send + Sync,
    {
        Self {
            inner: Arc::new(inner),
            initial_vector_builds: Arc::new(AtomicU64::new(0)),
            fallback_vector_builds: Arc::new(AtomicU64::new(0)),
            origin: None,
        }
    }

    /// Records what this pool was built for: [`Self::serves`] holds for exactly that.
    pub fn built_for(
        mut self,
        catalog: &Arc<ToolCatalogSnapshot>,
        mode: &str,
        model: Option<&str>,
        execution_scope: Option<&str>,
    ) -> Self {
        self.origin = Some(Arc::new(TurnToolPoolOrigin {
            catalog: Arc::downgrade(catalog),
            mode: mode.to_owned(),
            model: model.map(str::to_owned),
            execution_scope: execution_scope.map(str::to_owned),
        }));
        self
    }

    /// Whether the pool was built for this very catalog snapshot, mode, model and execution
    /// scope, so its instances may run calls made with them. A pool whose origin was not recorded
    /// serves none.
    pub fn serves(
        &self,
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model: Option<&str>,
        execution_scope: Option<&str>,
    ) -> bool {
        self.origin.as_ref().is_some_and(|origin| {
            origin
                .catalog
                .upgrade()
                .is_some_and(|built| std::ptr::eq(Arc::as_ptr(&built), catalog))
                && origin.mode == mode
                && origin.model.as_deref() == model
                && origin.execution_scope.as_deref() == execution_scope
        })
    }

    pub fn downcast_ref<T>(&self) -> Option<&T>
    where
        T: Any,
    {
        self.inner.downcast_ref()
    }

    pub fn record_initial_vector_build(&self) {
        self.initial_vector_builds.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_fallback_vector_build(&self) {
        self.fallback_vector_builds.fetch_add(1, Ordering::Relaxed);
    }

    pub fn initial_vector_builds(&self) -> u64 {
        self.initial_vector_builds.load(Ordering::Relaxed)
    }

    pub fn fallback_vector_builds(&self) -> u64 {
        self.fallback_vector_builds.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct ToolConfirmationCheck {
    pub tool_name: String,
    pub result: refact_tool_api::MatchConfirmDeny,
    pub integr_config_path: Option<String>,
}

#[derive(Clone)]
pub struct ToolPolicyInfo {
    pub name: String,
    pub effective_allow_parallel: bool,
}

#[derive(Clone)]
pub struct ToolExecutionResult {
    pub had_corrections: bool,
    pub messages: Vec<ChatMessage>,
    pub context_files: Vec<ContextFile>,
}

#[async_trait]
pub trait ToolRegistry: Send + Sync {
    async fn get_tools_for_mode(&self, mode: &str, model_id: Option<&str>) -> Vec<ToolDesc>;
    async fn mode_has_python(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: ToolCatalogIntent,
    ) -> bool {
        self.acquire_tool_catalog_with_intent(mode, model_id, execution_scope, intent)
            .await
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "python")
    }
    async fn get_tools_index_for_mode(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> ToolRegistryIndex;
    async fn get_tools_index_for_mode_and_scope(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
    ) -> ToolRegistryIndex {
        let _ = execution_scope;
        self.get_tools_index_for_mode(mode, model_id).await
    }
    async fn acquire_tool_catalog(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
    ) -> std::sync::Arc<ToolCatalogSnapshot> {
        let index = self
            .get_tools_index_for_mode_and_scope(mode, model_id, execution_scope)
            .await;
        let names = index
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        let policy = self.get_tool_policy_info(mode, model_id).await;
        std::sync::Arc::new(ToolCatalogSnapshot {
            intent: ToolCatalogIntent::Policy,
            index,
            policy,
            aliases: build_registry_from_names(&names),
            mode_scope: None,
            chat_mcp: None,
        })
    }
    /// Registries that do not support user-facing catalogs retain their policy ceiling.
    async fn acquire_tool_catalog_with_intent(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        _intent: ToolCatalogIntent,
    ) -> Arc<ToolCatalogSnapshot> {
        self.acquire_tool_catalog(mode, model_id, execution_scope)
            .await
    }
    /// A chat's catalog: its mode's tools resolve in the chat's verified `mode_scope`, not in the
    /// execution scope's. Registries without scopes serve the execution scope's catalog.
    async fn acquire_tool_catalog_in_scope(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: ToolCatalogIntent,
        mode_scope: Option<&CatalogModeScope>,
    ) -> Arc<ToolCatalogSnapshot> {
        let _ = mode_scope;
        self.acquire_tool_catalog_with_intent(mode, model_id, execution_scope, intent)
            .await
    }
    /// `acquire_tool_catalog_in_scope` for a turn of `chat_id`, with the tools of the MCP servers
    /// an editor lent to that chat. Only the chat's own turns may ask for it.
    async fn acquire_chat_tool_catalog(
        &self,
        chat_id: &str,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: ToolCatalogIntent,
        mode_scope: Option<&CatalogModeScope>,
    ) -> Arc<ToolCatalogSnapshot> {
        let _ = chat_id;
        self.acquire_tool_catalog_in_scope(mode, model_id, execution_scope, intent, mode_scope)
            .await
    }
    /// Deferred result audit: do not serve a prior-publication snapshot.
    async fn current_tool_descriptor_in_scope(
        &self,
        chat_id: &str,
        mode: &str,
        model_id: Option<&str>,
        intent: ToolCatalogIntent,
        scope: &CatalogModeScope,
        publication: u64,
        name: &str,
    ) -> Option<ToolDesc>;

    async fn acquire_tool_catalog_for_mode_scope(
        &self,
        mode: &str,
        model_id: Option<&str>,
        mode_scope: &CatalogModeScope,
    ) -> std::sync::Arc<ToolCatalogSnapshot> {
        self.acquire_tool_catalog_in_scope(
            mode,
            model_id,
            None,
            ToolCatalogIntent::Policy,
            Some(mode_scope),
        )
        .await
    }
    async fn acquire_turn_tool_pool(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        catalog: &ToolCatalogSnapshot,
    ) -> Option<TurnToolPool> {
        let _ = (mode, model_id, execution_scope, catalog);
        None
    }
    async fn prepare_turn_tool_pool(
        &self,
        pool: &TurnToolPool,
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        tool_slots: &[(ToolDesc, usize)],
    ) -> Result<(), String> {
        let _ = (pool, catalog, mode, model_id, tool_slots);
        Ok(())
    }
    async fn check_tool_confirmation(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        mode: &str,
        model_id: Option<&str>,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<ToolConfirmationCheck, String>>;
    async fn check_tool_confirmation_with_catalog(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<ToolConfirmationCheck, String>> {
        let _ = catalog;
        self.check_tool_confirmation(ccx, mode, model_id, tool_name, args)
            .await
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
        let _ = pool;
        self.check_tool_confirmation_with_catalog(ccx, catalog, mode, model_id, tool_name, args)
            .await
    }
    async fn get_tool_policy_info(&self, mode: &str, model_id: Option<&str>)
        -> Vec<ToolPolicyInfo>;
    async fn execute_tool(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        mode: &str,
        model_id: Option<&str>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<ToolExecutionResult>, String>;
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
        let _ = catalog;
        self.execute_tool(ccx, mode, model_id, tool_call_id, tool_name, args)
            .await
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
        let _ = pool;
        self.execute_tool_with_catalog(ccx, catalog, mode, model_id, tool_call_id, tool_name, args)
            .await
    }
}

#[derive(Clone)]
pub struct ChatSessionSnapshot {
    pub messages: Vec<ChatMessage>,
    pub thread: ThreadParams,
    pub session_state: SessionState,
    pub pause_reasons: Vec<PauseReason>,
    pub goal: Option<GoalSnapshot>,
}

#[derive(Clone)]
pub struct ChatSessionUpdate {
    pub messages: Vec<ChatMessage>,
    pub previous_response_id: Option<String>,
}

#[derive(Clone)]
pub struct CreateSessionRequest {
    pub chat_id: String,
    pub thread: ThreadParams,
    pub messages: Vec<ChatMessage>,
}

#[async_trait]
pub trait ChatSessionFacade: Send + Sync {
    async fn session_snapshot(&self, chat_id: &str) -> Result<ChatSessionSnapshot, String>;
    /// Capture state and interruption together; never open, restore or create a chat.
    async fn existing_session_snapshot(
        &self,
        _chat_id: &str,
    ) -> Result<
        Option<(
            ChatSessionSnapshot,
            Option<refact_chat_api::BoardInterruption>,
        )>,
        String,
    > {
        Err("Live session observation is unavailable".into())
    }
    async fn update_session(&self, chat_id: &str, update: ChatSessionUpdate) -> Result<(), String>;
    async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String>;
    async fn push_command(&self, chat_id: &str, command: ChatCommand) -> Result<(), String>;
    async fn push_supervised_command(
        &self,
        _chat_id: &str,
        _command: ChatCommand,
        _guard: refact_chat_api::SupervisionCommandGuard,
    ) -> Result<(), String> {
        Err("supervised commands are not supported by this runtime".into())
    }
    async fn push_priority_command(
        &self,
        chat_id: &str,
        command: ChatCommand,
    ) -> Result<(), String> {
        self.push_command(chat_id, command).await
    }
    /// Unified delivery entry point for producers. The default implementation
    /// only enqueues the command (so existing mocks keep compiling); the engine
    /// implementation reports the real outcome.
    async fn deliver_messages(
        &self,
        chat_id: &str,
        delivery: PendingDelivery,
    ) -> Result<DeliveryOutcome, String> {
        self.push_command(
            chat_id,
            ChatCommand::DeliverMessages {
                delivery,
            },
        )
        .await?;
        Ok(DeliveryOutcome::Queued)
    }
    /// Detailed delivery result. Unsupported runtimes must not fabricate receipts.
    async fn deliver_messages_with_receipt(
        &self,
        _chat_id: &str,
        _delivery: PendingDelivery,
    ) -> Result<DeliveryReceipt, String> {
        Err("deliver_messages_with_receipt is unsupported by this runtime; use deliver_messages without receipt guarantees".into())
    }
    /// Reprioritize or cancel a pending delivery. Default implementation routes
    /// through the command queue.
    async fn update_pending_delivery(
        &self,
        chat_id: &str,
        delivery_id: &str,
        push: Option<PushMode>,
        cancel: bool,
    ) -> Result<(), String> {
        self.push_command(
            chat_id,
            ChatCommand::UpdatePendingDelivery {
                delivery_id: delivery_id.to_string(),
                push,
                cancel,
            },
        )
        .await
    }
    async fn session_state(&self, chat_id: &str) -> Result<Option<SessionState>, String>;
    async fn wait_for_session_not_running(&self, chat_id: &str) -> Result<(), String> {
        if matches!(
            self.session_state(chat_id).await?,
            Some(SessionState::Generating | SessionState::ExecutingTools)
        ) {
            return Err("Live session state subscription is unavailable".into());
        }
        Ok(())
    }
    /// Probe interruption separately so paused sessions retain their restart requirement.
    async fn session_interruption(
        &self,
        _chat_id: &str,
    ) -> Result<Option<refact_chat_api::BoardInterruption>, String> {
        Ok(None)
    }
    async fn maybe_save_session(&self, chat_id: &str) -> Result<(), String>;
    async fn save_trajectory_snapshot(&self, snapshot: TrajectorySnapshot) -> Result<(), String>;
}
