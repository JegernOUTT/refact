use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use chrono::Utc;
use tokio::sync::Mutex as AMutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::info;
use uuid::Uuid;
use futures::future::join_all;

use indexmap::IndexMap;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use refact_buddy_core::user_action::UserAction;
use crate::call_validation::{
    ChatContent, ChatMessage, ChatToolCall, ContextFile, PostprocessSettings, SubchatParameters,
};
use crate::constants::CHAT_TOP_N;
use crate::postprocessing::pp_tool_results::{postprocess_tool_results, ToolBudget};
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome, ToolExecutionClass};
use crate::yaml_configs::customization_registry::map_legacy_mode_to_id;
use crate::yaml_configs::mode_scope::ModeScope;
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{
    ControlVerdict, HookPayload, get_project_dir_string, revalidate_rewritten_tool_call,
    run_control_hooks,
};
use refact_runtime_api::{ToolCatalogSnapshot, TurnToolPool};
use refact_tool_api::MatchConfirmDenyResult;

fn denied_tool_result(call_id: &str, tool_name: &str, code: &str, detail: &str) -> ChatMessage {
    let (message, recovery) = match code {
        "pre_tool_hook_denied" => (
            format!("Blocked by hook: {detail}; tool was not run"),
            "Do not retry this invocation unchanged or bypass the hook. Choose an allowed action or yield.",
        ),
        "post_tool_hook_denied" => (
            format!("Blocked by hook: {detail}; tool already ran, but its output was withheld"),
            "Do not assume the tool's effects were rolled back. Choose an allowed action or yield.",
        ),
        "invalid_arguments" => (
            format!("Invalid arguments for {tool_name}: {detail}; tool was not run"),
            "Correct the arguments or choose another action.",
        ),
        "preflight_unavailable" => (
            format!("Preflight check failed: {detail}; tool was not run"),
            "Choose an action whose checks can complete, or yield.",
        ),
        "tool_does_not_exist" => (
            format!("Tool `{tool_name}` does not exist as a direct tool"),
            "Not run. Do not repeat this direct call. Check available_tools() in Python: use only listed native names directly and listed Python bindings inside Python.",
        ),
        "tool_unavailable" => (
            format!("Tool `{tool_name}` is unavailable: {detail}"),
            "Not run. Do not retry or reroute this call under the same grants. Follow the current availability notice or yield.",
        ),
        _ => (
            format!("Denied by policy: {detail}; tool was not run"),
            "Do not retry this invocation unchanged or bypass policy. Choose an allowed action or yield.",
        ),
    };
    let is_denial = matches!(
        code,
        "pre_tool_hook_denied" | "post_tool_hook_denied" | "policy_denied"
    );
    let notice = serde_json::json!({
        "code": if is_denial { "action_denied" } else { code },
        "source": "chat.tool_policy",
        "affected_action": { "tool": tool_name, "tool_call_id": call_id, "reason_code": code },
        "recovery": recovery,
    });
    ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: "tool".into(),
        content: ChatContent::SimpleText(format!("{message}\n{notice}")),
        tool_call_id: call_id.into(),
        tool_failed: Some(true),
        extra: serde_json::Map::from_iter([("error_kind".into(), serde_json::json!(code))]),
        ..Default::default()
    }
}

/// Check a provider-origin call, not commands submitted by a host tool or by Python.
pub(crate) fn provider_tool_declaration_denial(
    call: &ChatToolCall,
    catalog: Option<&ToolCatalogSnapshot>,
    supports_tools: bool,
) -> Option<PauseReason> {
    let name = &call.function.name;
    let (reason_type, rule) = if !supports_tools
        || !refact_python_catalog::provider_native_tool_names().any(|native| native == name)
    {
        ("tool_does_not_exist", "not declared to the provider")
    } else if catalog
        .is_some_and(|catalog| !catalog.index.tools.iter().any(|tool| tool.name == *name))
    {
        ("tool_unavailable", "not granted in this execution scope")
    } else {
        return None;
    };
    Some(provider_tool_denial(call, reason_type, rule))
}

pub(crate) fn provider_tool_denial(
    call: &ChatToolCall,
    reason_type: &str,
    rule: &str,
) -> PauseReason {
    PauseReason {
        reason_type: reason_type.into(),
        tool_call_id: call.id.clone(),
        tool_name: call.function.name.clone(),
        command: String::new(),
        rule: rule.into(),
        integr_config_path: None,
    }
}

pub(crate) fn provider_tool_rejection_result(denial: &PauseReason) -> ChatMessage {
    let code = match denial.reason_type.as_str() {
        "invalid_arguments" => "invalid_arguments",
        "preflight_unavailable" => "preflight_unavailable",
        "tool_does_not_exist" => "tool_does_not_exist",
        "tool_unavailable" => "tool_unavailable",
        _ => "policy_denied",
    };
    denied_tool_result(&denial.tool_call_id, &denial.tool_name, code, &denial.rule)
}

fn make_runtime_event(
    signal_type: &str,
    title: &str,
    source: &str,
    dedupe_key: &str,
    status: &str,
    priority: Option<&str>,
) -> refact_buddy_core::types::BuddyRuntimeEvent {
    refact_buddy_core::types::BuddyRuntimeEvent {
        id: Uuid::new_v4().to_string(),
        signal_type: signal_type.to_string(),
        title: title.to_string(),
        description: None,
        source: source.to_string(),
        status: status.to_string(),
        failure_category: None,
        failure_summary: None,
        progress: None,
        dedupe_key: Some(dedupe_key.to_string()),
        priority: priority.unwrap_or("normal").to_string(),
        created_at: Utc::now().to_rfc3339(),
        ttl_ms: None,
        bubble_policy: None,
        speech_text: None,
        scene: None,
        duration_hint: None,
        persistent: false,
        controls: Vec::new(),
        chat_id: None,
        dismissed: false,
    }
}

#[derive(Default)]
pub struct ExecuteToolsOptions {
    pub structured_output: bool,
    pub wait_until_terminal: bool,
    pub subchat_tool_parameters: Option<IndexMap<String, SubchatParameters>>,
    pub postprocess_settings: Option<PostprocessSettings>,
    pub allowed_tools: Vec<String>,
    pub catalog: Option<Arc<ToolCatalogSnapshot>>,
    pub turn_tool_pool: Option<TurnToolPool>,
    /// What the calls of `execute_tools_with_session` were checked against. Without it, or when
    /// they would run under another binding, every call is admitted again before any runs.
    pub checked_binding: Option<ToolBatchBinding>,
    /// A person's approvals of calls of `execute_tools`, with the binding they were given under:
    /// when its calls are checked again, an approval answers its ask under that binding only.
    pub approvals: Option<ToolCallApprovals>,
    pub execution_context: Option<Arc<AMutex<AtCommandsContext>>>,
    /// The persisted assistant making this batch, not a message from the prepared prompt.
    pub assistant_message_id: Option<String>,
    pub goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    /// Present only for authority-supervised native subchats. The gate is
    /// checked immediately before every native tool invocation, rather than
    /// only before the enclosing tool turn.
    pub native_pause: Option<Arc<refact_agents_core::registry::PauseGate>>,
    /// The runtime-owned abort flag paired with `native_pause`.
    pub native_abort: Option<Arc<AtomicBool>>,
    /// Python receives the complete result before model-facing aggregation.
    pub results_for_script: bool,
    pub direct_result: Option<Arc<GuiDirectResult>>,
    pub goal_pause_receipt: Option<crate::tools::tool_goal_pursuit_controls::GoalPauseReceipt>,
    /// The Hooks-panel owner the caller captured from this same session for its batch, so the
    /// batch's hooks share one resolution of it. `None` captures one from the session. Only core
    /// captures an owner; other crates can only pass one along.
    pub activity_owner: Option<crate::ext::hooks_runner::HookActivityOwner>,
}

// The persisted session turn is authoritative, even if the provider prompt predates it.
// Direct (e.g. subchat/prerun) dispatch instead has the originating assistant in its
// input history. Never rediscover the owner from the live session after dispatch.
#[derive(Clone, Copy, Default)]
struct ToolDispatchTurn<'a> {
    persisted_id: Option<&'a str>,
    trailing_message: Option<&'a ChatMessage>,
}

impl<'a> ToolDispatchTurn<'a> {
    fn timing_owner(self, call_id: &str) -> Option<&'a str> {
        self.persisted_id.or_else(|| {
            self.trailing_message
                .filter(|m| {
                    m.role == "assistant"
                        && m.tool_calls
                            .as_ref()
                            .is_some_and(|calls| calls.iter().any(|call| call.id == call_id))
                })
                .map(|m| m.message_id.as_str())
        })
    }
}

fn tool_execution_messages(
    messages: &[ChatMessage],
    last_prompt_messages: &[ChatMessage],
) -> Vec<ChatMessage> {
    if last_prompt_messages.is_empty() {
        messages.to_vec()
    } else {
        last_prompt_messages.to_vec()
    }
}

fn tool_timestamp_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .filter(|timestamp| *timestamp > 0)
}

pub(crate) fn workspace_scope_keys(
    roots: &[std::path::PathBuf],
) -> Result<Vec<crate::tool_jobs::ScopeKey>, String> {
    let mut keys = Vec::new();
    let mut skipped = Vec::new();
    for root in roots {
        match std::fs::canonicalize(root) {
            Ok(canonical) if canonical.is_dir() => {
                let canonical = dunce::simplified(&canonical).to_path_buf();
                keys.push(crate::tool_jobs::ScopeKey::Worktree {
                    project: canonical.clone(),
                    root: canonical,
                });
            }
            Ok(_) => {
                tracing::warn!(
                    "skipping workspace folder {}: not a directory",
                    root.display()
                );
                skipped.push(root.display().to_string());
            }
            Err(error) => {
                tracing::warn!("skipping workspace folder {}: {error}", root.display());
                skipped.push(root.display().to_string());
            }
        }
    }
    if keys.is_empty() && !skipped.is_empty() {
        return Err(format!(
            "workspace identity unavailable: no workspace folder exists as a directory ({})",
            skipped.join(", ")
        ));
    }
    Ok(keys)
}

/// Every rule that forces a person's answer: no auto-approve flag, mode rule or permit covers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForcedAsk {
    ProtectedConfig,
    HumanAutomation,
    BoardReviewPolicy,
    BoardOwnership,
    PythonRecovery,
    SkillToolExecution,
    SkillSourceAccess,
}

impl ForcedAsk {
    pub(crate) const ALL: &'static [ForcedAsk] = &[
        ForcedAsk::ProtectedConfig,
        ForcedAsk::HumanAutomation,
        ForcedAsk::BoardReviewPolicy,
        ForcedAsk::BoardOwnership,
        ForcedAsk::PythonRecovery,
        ForcedAsk::SkillToolExecution,
        ForcedAsk::SkillSourceAccess,
    ];

    pub fn rule(self) -> &'static str {
        match self {
            ForcedAsk::ProtectedConfig => PROTECTED_CONFIG_APPROVAL,
            ForcedAsk::HumanAutomation => {
                refact_scheduler_core::automation_approval::HUMAN_AUTOMATION_APPROVAL
            }
            ForcedAsk::BoardReviewPolicy => {
                "Changing the board review policy requires your approval"
            }
            ForcedAsk::BoardOwnership => "Changing board ownership requires your approval",
            ForcedAsk::PythonRecovery => "Restarting or recovering Python requires your approval",
            ForcedAsk::SkillToolExecution => "Running a skill tool requires your approval",
            ForcedAsk::SkillSourceAccess => {
                "Contacting an external skill source requires your approval"
            }
        }
    }

    /// The forced ask of a confirmation check, in priority order.
    fn of(
        protected_edit: bool,
        forced_automation: bool,
        explicit: Option<ForcedAsk>,
    ) -> Option<ForcedAsk> {
        if protected_edit {
            Some(ForcedAsk::ProtectedConfig)
        } else if forced_automation {
            Some(ForcedAsk::HumanAutomation)
        } else {
            explicit
        }
    }
}

/// "Needs a person": one predicate over every forced-ask rule.
pub fn requires_actual_human_approval(reason: &str) -> bool {
    ForcedAsk::ALL.iter().any(|forced| forced.rule() == reason)
}

pub enum ToolStepOutcome {
    NoToolCalls,
    Paused,
    Continue,
    Stop,
}

use super::types::*;
use super::trajectories::{maybe_save_trajectory_background};
use super::goal_verifier::{
    should_verify_goal_on_done, verify_goal_before_completion, GoalCompletionGateOutcome,
};

use super::config::tokens;

async fn get_effective_n_ctx(app: AppState, thread: &ThreadParams) -> usize {
    let default_n_ctx = tokens().default_n_ctx;
    let model_n_ctx =
        match crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0).await
        {
            Ok(caps) => match crate::caps::resolve_chat_model(caps, &thread.model) {
                Ok(model_rec) if model_rec.base.n_ctx > 0 => model_rec.base.n_ctx,
                _ => default_n_ctx,
            },
            Err(_) => default_n_ctx,
        };
    match thread.context_tokens_cap {
        Some(cap) if cap > 0 => cap.min(model_n_ctx),
        _ => model_n_ctx,
    }
}

pub async fn build_tool_execution_context(
    app: AppState,
    n_ctx: usize,
    messages: &[ChatMessage],
    thread: &ThreadParams,
    abort_flag: Option<Arc<AtomicBool>>,
) -> Result<Arc<AMutex<AtCommandsContext>>, String> {
    let messages = refact_core::active_context::active_context(messages)
        .map_err(|error| error.to_string())?
        .messages;
    let ccx = AtCommandsContext::new_with_abort(
        app.clone(),
        n_ctx,
        CHAT_TOP_N,
        false,
        messages,
        thread.id.clone(),
        thread.root_chat_id.clone(),
        thread.model.clone(),
        thread.task_meta.clone(),
        thread.worktree.clone(),
        abort_flag,
    )
    .await;
    Ok(Arc::new(AMutex::new(ccx)))
}

fn context_error_results(tool_calls: &[ChatToolCall], error: String) -> (Vec<ChatMessage>, bool) {
    (
        tool_calls
            .iter()
            .map(|call| ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".to_string(),
                content: ChatContent::SimpleText(format!("Invalid active context: {error}")),
                tool_call_id: call.id.clone(),
                tool_failed: Some(true),
                ..Default::default()
            })
            .collect(),
        false,
    )
}

fn execution_scope_for_thread(thread: &ThreadParams) -> Option<String> {
    thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned())
}

/// What a batch of tool calls was confirmation-checked against: one catalog snapshot, the mode,
/// model and execution scope, and the turn pool whose instances answered the checks (`None` when
/// the turn has no pool). The batch runs without another check only under exactly this binding.
#[derive(Clone)]
pub struct ToolBatchBinding {
    pub catalog: Arc<ToolCatalogSnapshot>,
    pub mode: String,
    pub model: Option<String>,
    pub execution_scope: Option<String>,
    pub pool: Option<TurnToolPool>,
}

/// The confirmations the thread's auto-approve settings answer, and those that need a person, as
/// a turn's preflight splits them.
async fn split_auto_approved_confirmations(
    app: &AppState,
    thread: &ThreadParams,
    confirmations: Vec<PauseReason>,
) -> (Vec<PauseReason>, Vec<PauseReason>) {
    let mut current_thread = thread.clone();
    // Consulted only when the turn's settings enable it: the lookup takes the chat's lock.
    current_thread.auto_approve_dangerous_commands = thread.auto_approve_dangerous_commands
        && crate::agents::approval::dangerous_confirmation_enabled(app, &thread.id).await;
    confirmations.into_iter().partition(|confirmation| {
        !requires_actual_human_approval(&confirmation.rule)
            && should_auto_approve_confirmation(&current_thread, &confirmation.tool_name)
    })
}

/// Refuses a call that its check, run again under the tool binding it would run with, would ask
/// a person about: the binding it was checked under changed, or could not be verified.
fn binding_changed_refusal(ask: PauseReason) -> PauseReason {
    PauseReason {
        reason_type: "preflight_unavailable".into(),
        rule: format!(
            "its tool binding (catalog, mode, model or execution scope) changed or could not be verified after it was checked, and it needs confirmation under the binding it would run with ({})",
            ask.rule
        ),
        ..ask
    }
}

/// A person's approvals of calls, with the binding they were given under: the catalog snapshot,
/// mode, model and execution scope the calls were checked with, and the scope their confirmation
/// rules resolved in. A check run again takes them as its answers under that very binding only.
#[derive(Clone)]
pub struct ToolCallApprovals {
    catalog: Arc<ToolCatalogSnapshot>,
    mode: String,
    model: Option<String>,
    execution_scope: Option<String>,
    rules_scope: Option<ModeScope>,
    call_ids: Vec<String>,
}

impl ToolCallApprovals {
    /// Approvals of `call_ids` given under a check with `catalog`, `mode` and `model` in the
    /// execution scope of `thread`, under the confirmation rules of `rules_scope`.
    pub fn given_under(
        catalog: Arc<ToolCatalogSnapshot>,
        mode: &str,
        model: Option<&str>,
        thread: &ThreadParams,
        rules_scope: Option<&ModeScope>,
        call_ids: Vec<String>,
    ) -> Self {
        Self {
            catalog,
            mode: mode.to_owned(),
            model: model.map(str::to_owned),
            execution_scope: execution_scope_for_thread(thread),
            rules_scope: rules_scope.cloned(),
            call_ids,
        }
    }

    /// Whether a person approved `call_id` under exactly this binding.
    fn answer(
        &self,
        catalog: &Arc<ToolCatalogSnapshot>,
        mode: &str,
        model: Option<&str>,
        execution_scope: Option<&str>,
        rules_scope: &ModeScope,
        call_id: &str,
    ) -> bool {
        Arc::ptr_eq(&self.catalog, catalog)
            && self.mode == mode
            && self.model.as_deref() == model
            && self.execution_scope.as_deref() == execution_scope
            && self.rules_scope.as_ref() == Some(rules_scope)
            && self.call_ids.iter().any(|id| id == call_id)
    }
}

/// A batch of tool calls admitted as a turn's preflight admits it, under one binding: the
/// provider's model-support and declaration gates, the chat's tool authority, and the confirmation
/// policy of the chat's mode, with the catalog and the policy both resolved in the chat's own
/// verified scope. It only decides: its callers record the denials and settle the asks.
pub(crate) struct ToolBatchAdmission {
    /// What the calls were checked against, and run under.
    pub(crate) binding: ToolBatchBinding,
    /// The scope the binding's catalog and confirmation rules resolve in.
    pub(crate) scope: ModeScope,
    /// The calls, their aliases resolved in the binding's catalog.
    pub(crate) calls: Vec<ChatToolCall>,
    /// Calls a gate or the policy refuses.
    pub(crate) denials: Vec<PauseReason>,
    /// Calls the policy would ask a person about, before the thread's auto-approve settings.
    pub(crate) confirmations: Vec<PauseReason>,
}

impl ToolBatchAdmission {
    /// The admission once the thread's auto-approve settings answered what they can.
    pub(crate) async fn settle(self, app: &AppState, thread: &ThreadParams) -> SettledAdmission {
        let (_, asks) = split_auto_approved_confirmations(app, thread, self.confirmations).await;
        let admitted = self
            .calls
            .into_iter()
            .filter(|call| {
                !self
                    .denials
                    .iter()
                    .chain(&asks)
                    .any(|reason| reason.tool_call_id == call.id)
            })
            .collect();
        SettledAdmission {
            binding: self.binding,
            admitted,
            denials: self.denials,
            asks,
        }
    }
}

/// An admission settled under its binding: the calls it admits, the calls it refuses, and the
/// asks a person still has to answer under that binding.
pub(crate) struct SettledAdmission {
    pub(crate) binding: ToolBatchBinding,
    pub(crate) admitted: Vec<ChatToolCall>,
    pub(crate) denials: Vec<PauseReason>,
    pub(crate) asks: Vec<PauseReason>,
}

/// Calls of a batch that wait for a person again because the binding they were checked under
/// changed: fresh asks under the new binding, the calls admitted to run along with them, and
/// that binding, which the pause keeps for the calls' resume.
pub(crate) struct BatchRepause {
    pub(crate) asks: Vec<PauseReason>,
    pub(crate) admitted_ids: Vec<String>,
    pub(crate) binding: ToolBatchBinding,
}

impl SettledAdmission {
    /// The binding, the calls that run now, the calls refused, and the pause the others wait in.
    /// A denial is refused. When `pausable`, a person is asked again under the new binding: the
    /// calls that still need one, and those admitted along with them, wait, and none runs now.
    /// Otherwise an ask is refused too, for no person approved anything under this binding.
    pub(crate) fn into_dispatch(
        self,
        pausable: bool,
    ) -> (
        ToolBatchBinding,
        Vec<ChatToolCall>,
        Vec<PauseReason>,
        Option<BatchRepause>,
    ) {
        if pausable && !self.asks.is_empty() {
            let repause = BatchRepause {
                asks: self.asks,
                admitted_ids: self.admitted.iter().map(|call| call.id.clone()).collect(),
                binding: self.binding.clone(),
            };
            return (self.binding, Vec::new(), self.denials, Some(repause));
        }
        let mut refused = self.denials;
        refused.extend(self.asks.into_iter().map(binding_changed_refusal));
        (self.binding, self.admitted, refused, None)
    }
}

/// Admits `tool_calls` as a turn's preflight does (see [`ToolBatchAdmission`]), with the chat's
/// catalog for the turn when it holds one of the chat's intent, else one acquired for `mode_id`
/// and `model_id` in the chat's verified scope, and the chat's turn pool for that catalog.
pub(crate) async fn admit_tool_batch(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    thread: &ThreadParams,
    tool_calls: Vec<ChatToolCall>,
    messages: &[ChatMessage],
    mode_id: &str,
    model_id: Option<&str>,
    allowed_tools: &[String],
    source_command: &str,
    goal_execution: Option<&Arc<super::goal_execution::GoalExecution>>,
) -> ToolBatchAdmission {
    let effective_model = model_id.unwrap_or(&thread.model);
    let supports_tools =
        crate::tools::tools_list::provider_model_supports_tools(app, effective_model).await;
    let companion = crate::chat::companion::is_companion(thread);
    let catalog_pool_span =
        perf_diagnostics::span(PerfComponent::ToolCatalogPoolAcquire, None, None);
    let (session_catalog, scope_binding) = {
        let session = session_arc.lock().await;
        let mut scope_binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        scope_binding.worktree = thread.worktree.clone();
        (session.tool_catalog.clone(), scope_binding)
    };
    // The chat's own scope, the same one its prompt was assembled in; resolved outside its lock.
    let scope: ModeScope = scope_binding.resolve(&app.gcx);
    let intent = super::generation::tool_catalog_intent_for_thread(app, thread).await;
    let execution_scope = execution_scope_for_thread(thread);
    let catalog = match session_catalog.filter(|catalog| catalog.intent == intent) {
        Some(catalog) => catalog,
        None => {
            app.tool_registry
                .acquire_chat_tool_catalog(
                    &thread.id,
                    mode_id,
                    model_id,
                    execution_scope.as_deref(),
                    intent,
                    Some(&scope.to_catalog()),
                )
                .await
        }
    };
    let turn_tool_pool = acquire_session_turn_tool_pool(
        app,
        session_arc,
        thread,
        mode_id,
        model_id,
        &catalog,
        goal_execution,
    )
    .await;
    catalog_pool_span.finish_tool(PerfOutcome::Success, 1, tool_calls.len() as u64, None);
    let binding = ToolBatchBinding {
        catalog: catalog.clone(),
        mode: mode_id.to_owned(),
        model: model_id.map(str::to_owned),
        execution_scope,
        pool: turn_tool_pool.clone(),
    };
    let tool_calls = resolve_tool_call_aliases_with_catalog(tool_calls, &catalog);
    info!("admitting {} tool calls", tool_calls.len());

    let child = crate::tools::tools_list::provider_child_tool_ceiling(app, &thread.id).await;
    let authority = (allowed_tools.to_vec(), child);
    let mut admitted = Vec::with_capacity(tool_calls.len());
    let mut declaration_denials = Vec::new();
    for call in &tool_calls {
        let denial = provider_tool_declaration_denial(call, Some(&catalog), supports_tools)
            .or_else(|| {
                let name = &call.function.name;
                ((companion && name != "python")
                    || !crate::tools::tools_list::provider_tool_allowed(&authority, name))
                .then(|| provider_tool_denial(call, "tool_unavailable", "not granted to this chat"))
            });
        if let Some(denial) = denial {
            declaration_denials.push(denial);
        } else {
            admitted.push(call.clone());
        }
    }
    let (confirmations, mut denials) = check_tools_confirmation_with_pool(
        app.clone(),
        &admitted,
        messages,
        thread,
        Some(&catalog),
        mode_id,
        model_id,
        allowed_tools,
        source_command,
        turn_tool_pool.as_ref(),
        Some(&scope),
    )
    .await;
    denials.extend(declaration_denials);
    ToolBatchAdmission {
        binding,
        scope,
        calls: tool_calls,
        denials,
        confirmations,
    }
}

/// What admits again, as the turn's preflight would, the calls of a session's batch left to run
/// when a call before them changed the execution scope they run in.
pub(crate) struct BatchReadmission<'a> {
    app: &'a AppState,
    session_arc: &'a Arc<AMutex<ChatSession>>,
    messages: &'a [ChatMessage],
    allowed_tools: Vec<String>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    /// Whether the batch's caller pauses for the person again (see [`BatchRepause`]).
    pausable: bool,
}

impl BatchReadmission<'_> {
    /// `calls` admitted under the chat's binding now, and settled.
    async fn admit(
        &self,
        calls: Vec<ChatToolCall>,
        mode_id: &str,
        model_id: Option<&str>,
    ) -> SettledAdmission {
        let thread = self.session_arc.lock().await.thread.clone();
        admit_tool_batch(
            self.app,
            self.session_arc,
            &thread,
            calls,
            self.messages,
            mode_id,
            model_id,
            &self.allowed_tools,
            "",
            self.goal_execution.as_ref(),
        )
        .await
        .settle(self.app, &thread)
        .await
    }
}

/// The execution scope of a tool context, as a binding records it.
async fn context_execution_scope(ccx: &Arc<AMutex<AtCommandsContext>>) -> Option<String> {
    ccx.lock()
        .await
        .execution_scope
        .as_ref()
        .map(|scope| scope.worktree().root.to_string_lossy().into_owned())
}

/// A turn pool for `catalog` that records what it is built for, so that it is reused only for
/// exactly that catalog snapshot, mode, model and execution scope ([`TurnToolPool::serves`]).
async fn acquire_bound_turn_tool_pool(
    app: &AppState,
    mode_id: &str,
    model_id: Option<&str>,
    execution_scope: Option<&str>,
    catalog: &Arc<ToolCatalogSnapshot>,
) -> Option<TurnToolPool> {
    app.tool_registry
        .acquire_turn_tool_pool(mode_id, model_id, execution_scope, catalog)
        .await
        .map(|pool| pool.built_for(catalog, mode_id, model_id, execution_scope))
}

/// The chat's turn pool for `catalog`, mode, model and the thread's execution scope: the one the
/// chat holds if it was built for exactly those, else a new one the chat then holds.
pub(crate) async fn acquire_session_turn_tool_pool(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    thread: &ThreadParams,
    mode_id: &str,
    model_id: Option<&str>,
    catalog: &Arc<ToolCatalogSnapshot>,
    goal_execution: Option<&Arc<super::goal_execution::GoalExecution>>,
) -> Option<TurnToolPool> {
    let execution_scope = execution_scope_for_thread(thread);
    let existing = { session_arc.lock().await.turn_tool_pool.clone() };
    if let Some(existing) =
        existing.filter(|pool| pool.serves(catalog, mode_id, model_id, execution_scope.as_deref()))
    {
        return Some(existing);
    }
    let pool =
        acquire_bound_turn_tool_pool(app, mode_id, model_id, execution_scope.as_deref(), catalog)
            .await;
    if let Some(pool) = &pool {
        let install = |session: &mut ChatSession| {
            session.turn_tool_pool = Some(pool.clone());
        };
        if let Some(pin) = goal_execution {
            if pin.owner.as_ptr() != Arc::as_ptr(session_arc)
                || pin.with_live(app, install).await.is_none()
            {
                return None;
            }
        } else {
            install(&mut *session_arc.lock().await);
        }
    }
    pool
}

fn is_server_executed_tool(tool_call_id: &str) -> bool {
    tool_call_id.starts_with("srvtoolu_")
}

fn rewrite_cc_native_stub_tool_call(tc: &mut ChatToolCall) {
    let name = tc.function.name.as_str();
    if name != "Grep" && name != "Glob" {
        return;
    }

    let args = tc.function.parse_args().unwrap_or_default();
    let mut mapped = serde_json::Map::new();
    let canonical_name = match name {
        "Grep" => {
            let pattern = args
                .get("pattern")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::String(String::new()));
            let scope = args
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("workspace");
            mapped.insert("pattern".to_string(), pattern);
            mapped.insert(
                "scope".to_string(),
                serde_json::Value::String(scope.to_string()),
            );
            "search_pattern"
        }
        "Glob" => {
            let pattern = args
                .get("pattern")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::String(String::new()));
            mapped.insert("pattern".to_string(), pattern);
            if let Some(path) = args
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                mapped.insert(
                    "path".to_string(),
                    serde_json::Value::String(path.to_string()),
                );
            }
            "glob"
        }
        _ => return,
    };

    tc.function.name = canonical_name.to_string();
    tc.function.arguments = serde_json::Value::Object(mapped).to_string();
}

pub fn resolve_tool_call_aliases_with_catalog(
    tool_calls: Vec<ChatToolCall>,
    catalog: &ToolCatalogSnapshot,
) -> Vec<ChatToolCall> {
    let tool_names = &catalog.index.tools;
    let registry = &catalog.aliases;
    let needs_cc = tool_calls.iter().any(|tc| {
        tc.function
            .name
            .starts_with(crate::llm::adapters::claude_code_compat::MCP_TOOL_PREFIX)
    });
    let needs_cc_native = tool_calls
        .iter()
        .any(|tc| matches!(tc.function.name.as_str(), "Grep" | "Glob"));
    let item_count = tool_calls.len() as u64;
    let span = perf_diagnostics::span(PerfComponent::ToolAliasResolution, None, None);
    if !registry.needs_aliasing() && !needs_cc && !needs_cc_native {
        span.finish_tool(PerfOutcome::Success, 1, item_count, None);
        return tool_calls;
    }
    let resolved = tool_calls
        .into_iter()
        .map(|mut tc| {
            // A forged host-only name must not acquire authority through provider aliases.
            if crate::python_tool::skill_tools::is_skill_only_name(&tc.function.name) {
                return tc;
            }
            if matches!(tc.function.name.as_str(), "Grep" | "Glob") {
                rewrite_cc_native_stub_tool_call(&mut tc);
                return tc;
            }
            if tc
                .function
                .name
                .starts_with(crate::llm::adapters::claude_code_compat::MCP_TOOL_PREFIX)
            {
                let cc_resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
                    &tc.function.name,
                );
                let lookup_name = if cc_resolved != tc.function.name {
                    &cc_resolved
                } else {
                    &tc.function.name
                };
                if let Some(internal_name) = registry.resolve_alias(lookup_name) {
                    tc.function.name = internal_name.to_string();
                } else {
                    tc.function.name = cc_resolved;
                }
            } else if let Some(internal_name) = registry.resolve_alias(&tc.function.name) {
                tc.function.name = internal_name.to_string();
            } else if needs_cc && !tool_names.iter().any(|tool| tool.name == tc.function.name) {
                let cc_resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
                    &tc.function.name,
                );
                if let Some(internal_name) = registry.resolve_alias(&cc_resolved) {
                    tc.function.name = internal_name.to_string();
                } else {
                    tc.function.name = cc_resolved;
                }
            }
            tc
        })
        .collect::<Vec<_>>();
    span.finish_tool(PerfOutcome::Success, 1, item_count, None);
    resolved
}

pub async fn resolve_tool_call_aliases(
    app: AppState,
    tool_calls: Vec<ChatToolCall>,
    mode_id: &str,
    model_id: Option<&str>,
) -> Vec<ChatToolCall> {
    let catalog = app
        .tool_registry
        .acquire_tool_catalog(mode_id, model_id, None)
        .await;
    resolve_tool_call_aliases_with_catalog(tool_calls, &catalog)
}

const EDITING_TOOLS: &[&str] = &[
    "patch",
    "text_edit",
    "create_textdoc",
    "update_textdoc",
    "replace_textdoc",
    "update_textdoc_regex",
    "update_textdoc_by_lines",
    "update_textdoc_anchored",
    "apply_patch",
    "undo_textdoc",
    "mv",
];

pub fn is_editing_tool(tool_name: &str) -> bool {
    EDITING_TOOLS.contains(&tool_name)
}

pub fn is_file_mutation_tool(tool_name: &str) -> bool {
    is_editing_tool(tool_name) || tool_name == "rm"
}

pub fn should_auto_approve_confirmation(thread: &ThreadParams, tool_name: &str) -> bool {
    if tool_name == "manage_mcp" {
        return false;
    }
    if thread.auto_approve_dangerous_commands {
        return true;
    }
    if matches!(
        tool_name,
        "agent_approval" | "agent_lifecycle" | "pause" | "resume"
    ) {
        return false;
    }
    if thread.autonomous_no_confirm {
        return true;
    }
    thread.auto_approve_editing_tools && is_editing_tool(tool_name)
}

pub fn authorized_by_command_allowlist(
    allowed_tools: &[String],
    requested_name: &str,
    resolved_name: &str,
) -> bool {
    !matches!(
        resolved_name,
        "agent_approval" | "agent_lifecycle" | "pause" | "resume"
    ) && allowed_tools
        .iter()
        .any(|name| name == requested_name || name == resolved_name)
}

pub const PROTECTED_CONFIG_APPROVAL: &str = "Protected configuration changes require confirmation";

#[cfg(test)]
fn protected_config_path(path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let protected = |path: &std::path::Path| {
        crate::tools::file_edit::auxiliary::is_project_policy_file(path)
            || path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("privacy.yaml"))
            || path.components().any(|part| {
                part.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("integrations.d")
            })
    };
    let path = std::path::Path::new(&normalized);
    protected(path)
        || path.ancestors().any(|ancestor| {
            std::fs::canonicalize(ancestor)
                .ok()
                .is_some_and(|canonical| protected(&canonical))
        })
}

#[cfg(test)]
fn protected_config_edit(tool_name: &str, args: &serde_json::Value) -> bool {
    protected_config_edit_with(tool_name, args, protected_config_path)
}

fn protected_config_edit_with(
    tool_name: &str,
    args: &serde_json::Value,
    protected: impl Fn(&str) -> bool,
) -> bool {
    if !is_editing_tool(tool_name) && tool_name != "rm" {
        return false;
    }
    if tool_name == "apply_patch" {
        return args["patch"].as_str().is_some_and(|patch| {
            use refact_file_edit_core::openai_apply_patch::{parse_patch, FileOperation};
            if let Ok(parsed) = parse_patch(patch) {
                return parsed.operations.iter().any(|op| match op {
                    FileOperation::Add {
                        path, ..
                    }
                    | FileOperation::Delete {
                        path,
                    } => protected(path),
                    FileOperation::Update {
                        path,
                        move_to,
                        ..
                    } => protected(path) || move_to.as_deref().is_some_and(&protected),
                });
            }
            patch.lines().any(|line| {
                [
                    "*** Add File:",
                    "*** Update File:",
                    "*** Delete File:",
                    "*** Move to:",
                ]
                .iter()
                .filter_map(|prefix| line.trim().strip_prefix(prefix))
                .any(|path| protected(path.trim()))
            })
        });
    }
    ["path", "source", "destination", "file_name", "filename"]
        .iter()
        .filter_map(|key| args[key].as_str())
        .any(protected)
}

async fn record_tool_activity(
    app: AppState,
    tool_calls: &[ChatToolCall],
    chat_id: &str,
    approved_ids: &std::collections::HashSet<String>,
    denied_ids: &std::collections::HashSet<String>,
) {
    if approved_ids.is_empty() && denied_ids.is_empty() {
        return;
    }
    for tc in tool_calls {
        if denied_ids.contains(&tc.id) {
            app.activity_sink
                .record_user_action(UserAction::ToolRejected {
                    tool_name: tc.function.name.clone(),
                    chat_id: chat_id.to_string(),
                    ts: Utc::now(),
                })
                .await;
        } else if approved_ids.contains(&tc.id) {
            app.activity_sink
                .record_user_action(UserAction::ToolApproved {
                    tool_name: tc.function.name.clone(),
                    chat_id: chat_id.to_string(),
                    ts: Utc::now(),
                })
                .await;
        }
    }
}

fn tool_pool_key(desc: &refact_tool_api::ToolDesc) -> String {
    format!(
        "{}\u{1f}{:?}\u{1f}{}",
        crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(&desc.name),
        desc.source.source_type,
        desc.source.config_path
    )
}

fn get_context_files_from_messages(messages: &[ChatMessage]) -> Vec<String> {
    let mut paths = Vec::new();
    for msg in messages {
        if msg.role == "context_file" {
            match &msg.content {
                ChatContent::ContextFiles(files) => {
                    for file in files {
                        if !paths.contains(&file.file_name) {
                            paths.push(file.file_name.clone());
                        }
                    }
                }
                ChatContent::SimpleText(text) => {
                    if let Ok(files) = serde_json::from_str::<Vec<ContextFile>>(text) {
                        for file in files {
                            if !paths.contains(&file.file_name) {
                                paths.push(file.file_name.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    paths
}

struct SubchatBridge {
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    task: Option<JoinHandle<()>>,
}

impl SubchatBridge {
    async fn shutdown(mut self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        self.cancel_notify.notify_one();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for SubchatBridge {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn spawn_subchat_bridge(
    ccx: Arc<AMutex<AtCommandsContext>>,
    session_arc: Arc<AMutex<ChatSession>>,
) -> SubchatBridge {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_flag_clone = cancel_flag.clone();
    let cancel_notify = Arc::new(Notify::new());
    let cancel_notify_clone = cancel_notify.clone();

    let task = tokio::spawn(async move {
        let (subchat_rx, abort_flag, app, goal_execution) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.subchat_rx.clone(),
                cgcx.abort_flag.clone(),
                cgcx.app.clone(),
                cgcx.goal_execution.clone(),
            )
        };
        info!("spawn_subchat_bridge: started listening for subchat messages");

        let mut active_tool_call_ids: Vec<String> = Vec::new();

        loop {
            let should_stop =
                cancel_flag_clone.load(Ordering::Relaxed) || abort_flag.load(Ordering::Relaxed);

            if should_stop {
                info!(
                    "spawn_subchat_bridge: cancelled, sending cleanup events for {} active tools",
                    active_tool_call_ids.len()
                );
                let mut cleanup = |session: &mut ChatSession| {
                    for tool_call_id in active_tool_call_ids.drain(..) {
                        session.emit(ChatEvent::SubchatUpdate {
                            tool_call_id,
                            subchat_id: String::new(),
                            attached_files: vec![],
                        });
                    }
                };
                if let Some(pin) = goal_execution.as_ref() {
                    let _ = pin.with_live(&app, cleanup).await;
                } else {
                    cleanup(&mut *session_arc.lock().await);
                }
                break;
            }

            let recv_result = tokio::select! {
                _ = cancel_notify_clone.notified() => {
                    cancel_flag_clone.store(true, Ordering::Relaxed);
                    continue;
                }
                recv_result = async {
                    let mut rx = subchat_rx.lock().await;
                    tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await
                } => recv_result,
            };

            match recv_result {
                Ok(Some(value)) => {
                    info!(
                        "spawn_subchat_bridge: received message: {}b",
                        value.to_string().len()
                    );
                    let tool_call_id = value.get("tool_call_id").and_then(|v| v.as_str());
                    let subchat_id = value.get("subchat_id").and_then(|v| v.as_str());

                    if let (Some(tool_call_id), Some(subchat_id)) = (tool_call_id, subchat_id) {
                        info!(
                            "spawn_subchat_bridge: emitting SubchatUpdate for tool_call_id={}, subchat_id={}b",
                            tool_call_id,
                            subchat_id.len()
                        );

                        if !active_tool_call_ids.contains(&tool_call_id.to_string()) {
                            active_tool_call_ids.push(tool_call_id.to_string());
                        }

                        let mut attached_files: Vec<String> = value
                            .get("attached_files")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default();

                        let publish = |session: &mut ChatSession| {
                            for f in get_context_files_from_messages(&session.messages) {
                                if !attached_files.contains(&f) {
                                    attached_files.push(f);
                                }
                            }
                            session.mark_tool_progress();
                            session.emit(ChatEvent::SubchatUpdate {
                                tool_call_id: tool_call_id.to_string(),
                                subchat_id: subchat_id.to_string(),
                                attached_files,
                            });
                        };
                        if let Some(pin) = goal_execution.as_ref() {
                            if pin.with_live(&app, publish).await.is_none() {
                                break;
                            }
                        } else {
                            publish(&mut *session_arc.lock().await);
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
    });

    SubchatBridge {
        cancel_flag,
        cancel_notify,
        task: Some(task),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
    use crate::chat::perf_diagnostics::{MemoryPerfSink, PerfClock, PerfRecorder};
    use serial_test::serial;

    struct TestPerfClock {
        now: AtomicU64,
    }

    impl TestPerfClock {
        fn new() -> Self {
            Self {
                now: AtomicU64::new(0),
            }
        }
    }

    impl PerfClock for TestPerfClock {
        fn now_us(&self) -> u64 {
            self.now.fetch_add(1, AtomicOrdering::SeqCst)
        }
    }

    #[test]
    fn gui_direct_result_counts_capture_passes_only_with_an_attached_counter() {
        // Unarmed (every capture outside the dispatcher's tests): no counter, nothing allocated.
        assert!(GuiDirectResult::default().passes.is_none());
        let passes = Arc::new(AtomicUsize::new(0));
        let result = GuiDirectResult::default().with_capture_counter(passes.clone());
        assert!(result
            .passes
            .as_ref()
            .is_some_and(|attached| Arc::ptr_eq(attached, &passes)));
    }

    fn install_perf_recorder() -> (perf_diagnostics::TestRecorderGuard, Arc<MemoryPerfSink>) {
        let sink = Arc::new(MemoryPerfSink::new());
        let recorder = Arc::new(PerfRecorder::with_salt(
            Arc::new(TestPerfClock::new()),
            sink.clone(),
            [9; 32],
        ));
        (perf_diagnostics::install_test_recorder(recorder), sink)
    }

    #[derive(Clone)]
    struct DeterministicToolRegistry {
        confirmation_result: MatchConfirmDenyResult,
        runtime_failure: bool,
    }

    fn deterministic_tool_desc(name: &str) -> refact_tool_api::ToolDesc {
        refact_tool_api::ToolDesc {
            name: name.to_string(),
            experimental: false,
            allow_parallel: true,
            description: format!("Deterministic {name} tool"),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            output_schema: None,
            annotations: None,
            display_name: name.to_string(),
            source: refact_tool_api::ToolSource {
                source_type: refact_tool_api::ToolSourceType::Builtin,
                config_path: String::new(),
            },
        }
    }

    struct DeterministicTool {
        name: String,
        confirmation_result: MatchConfirmDenyResult,
        runtime_failure: bool,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for DeterministicTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            if self.runtime_failure {
                return Err("deterministic runtime failure".to_string());
            }
            let delay = if self.name == "output_fixture" {
                std::time::Duration::from_millis(300)
            } else if self.name == "wait" {
                std::time::Duration::from_secs(8)
            } else {
                std::time::Duration::from_millis(20)
            };
            tokio::time::sleep(delay).await;
            let mut message =
                ChatMessage::new("tool".to_string(), "deterministic result".to_string());
            message.tool_call_id = tool_call_id.clone();
            if self.name == "output_fixture" || self.name == "get_goal" {
                message
                    .extra
                    .insert("tool_output".into(), serde_json::json!({"ok": true}));
            }
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            deterministic_tool_desc(&self.name)
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: self.confirmation_result.clone(),
                command: self.name.clone(),
                rule: "deterministic confirmation".to_string(),
            })
        }
    }

    impl DeterministicToolRegistry {
        fn tools(&self) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
            ["get_goal", "beta", "wait"]
                .into_iter()
                .map(|name| {
                    Box::new(DeterministicTool {
                        name: name.to_string(),
                        confirmation_result: self.confirmation_result.clone(),
                        runtime_failure: self.runtime_failure,
                    }) as Box<dyn crate::tools::tools_description::Tool + Send>
                })
                .collect()
        }
    }

    #[derive(Clone)]
    struct BarrierToolRegistry {
        started: Arc<AtomicUsize>,
        barrier: Arc<tokio::sync::Barrier>,
    }

    struct BarrierTool {
        started: Arc<AtomicUsize>,
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for BarrierTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            self.started.fetch_add(1, AtomicOrdering::SeqCst);
            self.barrier.wait().await;
            let mut message = ChatMessage::new("tool".to_string(), "released".to_string());
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            deterministic_tool_desc("activate_skill")
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: "activate_skill".to_string(),
                rule: "parallel test".to_string(),
            })
        }
    }

    impl BarrierToolRegistry {
        fn tools(&self) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
            vec![
                Box::new(BarrierTool {
                    started: self.started.clone(),
                    barrier: self.barrier.clone(),
                }),
                Box::new(crate::tools::tool_tool_job::ToolToolJob {
                    config_path: String::new(),
                }),
            ]
        }
    }

    pub(crate) fn streamed_job_fixture_app(
        base: AppState,
    ) -> (AppState, Arc<tokio::sync::Barrier>) {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let fixture = BarrierToolRegistry {
            started: Arc::new(AtomicUsize::new(0)),
            barrier: barrier.clone(),
        };
        let tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                base.gcx.clone(),
                Arc::new(move || {
                    let mut tools = fixture.tools();
                    tools.push(Box::new(DeterministicTool {
                        name: "get_goal".into(),
                        confirmation_result: MatchConfirmDenyResult::PASS,
                        runtime_failure: false,
                    }));
                    tools
                }),
            ),
        );
        (
            AppState {
                tool_registry,
                ..base
            },
            barrier,
        )
    }

    #[derive(Clone)]
    struct SerialPauseToolRegistry {
        control: Arc<SerialPauseToolControl>,
    }

    struct SerialPauseToolControl {
        invocations: AtomicUsize,
        first_started: AMutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release_first: AMutex<tokio::sync::oneshot::Receiver<()>>,
    }

    struct SerialPauseTool {
        control: Arc<SerialPauseToolControl>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for SerialPauseTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            if self
                .control
                .invocations
                .fetch_add(1, AtomicOrdering::SeqCst)
                == 0
            {
                if let Some(first_started) = self.control.first_started.lock().await.take() {
                    let _ = first_started.send(());
                }
                let mut release_first = self.control.release_first.lock().await;
                let _ = (&mut *release_first).await;
            }
            let mut message = ChatMessage::new("tool".to_string(), "serial result".to_string());
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            let mut desc = deterministic_tool_desc("activate_skill");
            desc.allow_parallel = false;
            desc
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: "activate_skill".to_string(),
                rule: "serial pause test".to_string(),
            })
        }
    }

    impl SerialPauseToolRegistry {
        fn tools(&self) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
            vec![Box::new(SerialPauseTool {
                control: self.control.clone(),
            })]
        }
    }

    pub(crate) async fn warm_global_tool_policy() -> AppState {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
            .await
            .expect("load fixture global tool policy");
        crate::client_state::refresh::publish_current_modes_for_test(&gcx).await;
        AppState::from_gcx(gcx).await
    }

    async fn serial_pause_execute_fixture() -> (
        AppState,
        ThreadParams,
        Arc<SerialPauseToolControl>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let base_app = warm_global_tool_policy().await;
        let (first_started, first_started_rx) = tokio::sync::oneshot::channel();
        let (release_first, release_first_rx) = tokio::sync::oneshot::channel();
        let control = Arc::new(SerialPauseToolControl {
            invocations: AtomicUsize::new(0),
            first_started: AMutex::new(Some(first_started)),
            release_first: AMutex::new(release_first_rx),
        });
        let fixture = SerialPauseToolRegistry {
            control: control.clone(),
        };
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || fixture.tools()),
                ),
            ),
            ..base_app
        };
        let thread = ThreadParams {
            id: "serial-pause-tools".to_string(),
            model: "model".to_string(),
            ..Default::default()
        };
        (app, thread, control, first_started_rx, release_first)
    }

    #[test]
    fn timing_checks_call_membership_in_the_dispatch_snapshot_and_live_turn() {
        let call = deterministic_tool_call("reused", "activate_skill");
        let mut origin = ChatMessage::new("assistant".into(), String::new());
        origin.message_id = Uuid::new_v4().to_string();
        origin.tool_calls = Some(vec![call.clone()]);
        let direct = ToolDispatchTurn {
            persisted_id: None,
            trailing_message: Some(&origin),
        };
        assert_eq!(
            direct.timing_owner(&call.id),
            Some(origin.message_id.as_str())
        );
        assert_eq!(direct.timing_owner("not-a-member"), None);
        assert_eq!(ToolDispatchTurn::default().timing_owner(&call.id), None);

        let mut live = ChatSession::new("timing-membership".into());
        let mut non_assistant = origin.clone();
        non_assistant.role = "user".into();
        let mut idless = origin.clone();
        idless.message_id.clear();
        let mut changed = origin.clone();
        changed.tool_calls.as_mut().unwrap()[0].id = "different".into();
        live.replace_messages(vec![non_assistant, idless, changed]);
        assert!(!live.stamp_tool_call_timing_for_turn(
            direct.timing_owner(&call.id),
            &call.id,
            Some(1),
            Some(2)
        ));
        assert!(!live.stamp_tool_call_timing_for_turn(None, &call.id, Some(1), Some(2)));
        assert!(live.messages.iter().all(|m| {
            let call = &m.tool_calls.as_ref().unwrap()[0];
            call.started_at_ms.is_none() && call.completed_at_ms.is_none()
        }));
    }

    // A detached serial job holds the dispatch gate before the target is submitted.
    // Its release therefore orders *both* target timing writes after the history change.
    async fn detached_timing_case(followup: bool, idless: bool, replace: bool) {
        const CALL: &str = "reused-provider-id";
        let (app, thread, control, first_started, release_first) =
            serial_pause_execute_fixture().await;
        let jobs = &app.runtime.tool_jobs;
        jobs.set_test_inline_budget(None);
        let timeout = std::time::Duration::from_secs(10);
        let (blocker, _) = tokio::time::timeout(
            timeout,
            execute_tools(
                app.clone(),
                &[deterministic_tool_call("gate-holder", "activate_skill")],
                &[],
                &thread,
                "agent",
                None,
                ExecuteToolsOptions::default(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(blocker[0].extra["tool_job"]["status"], "accepted");
        tokio::time::timeout(timeout, first_started)
            .await
            .unwrap()
            .unwrap();

        let mut live = ChatSession::new(thread.id.clone());
        live.admission_scope = Some(ModeScope::Global);
        live.thread.model = thread.model.clone();
        live.add_message(ChatMessage::new("user".into(), "Run the tool".into()));
        if followup {
            let mut previous = ChatMessage::new("assistant".into(), String::new());
            previous.message_id = Uuid::new_v4().to_string();
            previous.tool_calls = Some(vec![deterministic_tool_call(
                "prior-call",
                "activate_skill",
            )]);
            live.add_message(previous);
            let mut prior_result = ChatMessage::new("tool".into(), "prior result".into());
            prior_result.tool_call_id = "prior-call".into();
            live.add_message(prior_result);
        }
        // The provider's prompt snapshot predates the current assistant in either case.
        let prompt = live.messages.clone();
        let mut origin = ChatMessage::new("assistant".into(), String::new());
        origin.message_id = if idless {
            String::new()
        } else {
            Uuid::new_v4().to_string()
        };
        origin.tool_calls = Some(vec![deterministic_tool_call(CALL, "activate_skill")]);
        let mut history = live.messages.clone();
        let index = history.len();
        history.push(origin.clone());
        // Historical imports may lack IDs (normal add_message assigns one).
        live.replace_messages(history);
        live.last_prompt_messages = prompt;
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(thread.id.clone(), session.clone());
        let outcome = tokio::time::timeout(
            timeout,
            process_tool_calls_once(app.clone(), session.clone(), "agent", None),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, ToolStepOutcome::Continue));
        let job_id = {
            let mut live = session.lock().await;
            let receipt = &live.messages[index + 1];
            assert_eq!(receipt.tool_call_id, CALL);
            assert_eq!(receipt.extra["tool_job"]["status"], "accepted");
            let job_id = receipt.extra["tool_job"]["job_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let call = &live.messages[index].tool_calls.as_ref().unwrap()[0];
            assert_eq!((call.started_at_ms, call.completed_at_ms), (None, None));
            if replace {
                let mut replacement = origin.clone();
                replacement.message_id = Uuid::new_v4().to_string();
                assert_ne!(origin.message_id, replacement.message_id);
                let mut history = live.messages[..index].to_vec();
                history.push(replacement);
                live.replace_messages(history);
            }
            job_id
        };
        release_first.send(()).unwrap();
        let finished = tokio::time::timeout(timeout, jobs.wait_terminal(&thread.id, &job_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, crate::tool_jobs::JobStatus::Succeeded);
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 2);
        {
            let live = session.lock().await;
            let message = &live.messages[index];
            let call = &message.tool_calls.as_ref().unwrap()[0];
            assert_eq!(call.id, CALL);
            if replace {
                assert_ne!(message.message_id, origin.message_id);
                assert_eq!((call.started_at_ms, call.completed_at_ms), (None, None));
            } else {
                assert_eq!(message.message_id, origin.message_id);
                assert!(call.started_at_ms.is_some() && call.completed_at_ms.is_some());
            }
        }
        jobs.shutdown().await;
    }

    #[tokio::test]
    async fn detached_timing_cannot_stamp_replacement_on_first_or_followup_turn() {
        for followup in [false, true] {
            detached_timing_case(followup, false, true).await;
        }
    }

    #[tokio::test]
    async fn detached_timing_stamps_only_the_original_uuid_or_genuine_idless_turn() {
        for (idless, replace) in [(false, false), (true, false), (true, true)] {
            detached_timing_case(true, idless, replace).await;
        }
    }

    #[tokio::test]
    async fn durable_goal_stop_refuses_late_native_tool_results() {
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};
        use refact_work_core::store::{CoordinationStore, records::now_ms};
        use serde_json::json;

        for (tagged, stopped) in [(true, false), (true, true), (false, true)] {
            let (app, thread, control, started, release_tool) =
                serial_pause_execute_fixture().await;
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("work.sqlite");
            let settings = CoordinationSettings::default();
            let store = Arc::new(CoordinationStore::open(&path, &settings).await.unwrap());
            let peer = CoordinationStore::open(&path, &settings).await.unwrap();
            let project = ProjectKey::new("native-result-fixture");
            let access = store.authorize(project.clone());
            let peer_access = peer.authorize(project);
            let chat_id = thread.id.clone();
            let key = WorkKey::goal("native-result-goal");
            let goal = store
                .import_goal_work(&access, &key, &chat_id, json!({"status":"active"}))
                .await
                .unwrap();
            let leases =
                Arc::new(LeaseManager::new(store, access, "fixture-engine", &settings).unwrap());
            let (mut intent, authority) =
                LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, &chat_id)
                    .await
                    .unwrap();
            intent.dispatched(now_ms()).await.unwrap();
            intent.acknowledged(now_ms()).await.unwrap();

            let mut live = ChatSession::new(chat_id.clone());
            live.admission_scope = Some(ModeScope::Global);
            live.thread.model = thread.model;
            let mut call = ChatMessage::new("assistant".into(), String::new());
            call.tool_calls = Some(vec![deterministic_tool_call("probe", "activate_skill")]);
            live.add_message(call);
            let session = Arc::new(AMutex::new(live));
            app.chat
                .sessions
                .write()
                .await
                .insert(chat_id.clone(), session.clone());
            let pin = {
                let live = session.lock().await;
                tagged.then(|| {
                    Arc::new(
                        super::super::goal_execution::GoalExecution::capture(
                            authority.clone(),
                            &session,
                            &live,
                        )
                        .unwrap(),
                    )
                })
            };
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let batch = BEFORE_TOOL_RESULTS_MERGE.scope(
                (entered.clone(), release.clone()),
                process_tool_calls_once_with_goal_execution(
                    app.clone(),
                    session.clone(),
                    "agent",
                    None,
                    pin,
                ),
            );
            tokio::pin!(batch);
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::select! {
                    _ = &mut batch => panic!("tool never started"),
                    _ = started => {}
                }
                assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 1);
                release_tool.send(()).unwrap();
                tokio::select! {
                    _ = &mut batch => panic!("batch did not reach result merge"),
                    _ = entered.notified() => {}
                }
                if stopped {
                    peer.stop_goal_work_guarded(
                        &peer_access,
                        &key,
                        goal.revision,
                        &chat_id,
                        json!({"status":"stopped"}),
                        (),
                    )
                    .await
                    .unwrap();
                }
                release.notify_one();
                let outcome = batch.await;
                let live = session.lock().await;
                let results: Vec<_> = live
                    .messages
                    .iter()
                    .filter(|msg| msg.role == "tool")
                    .collect();
                if tagged && stopped {
                    assert!(
                        results.is_empty(),
                        "a revoked tool result entered model history"
                    );
                    assert!(matches!(outcome, ToolStepOutcome::Stop));
                } else {
                    assert_eq!(results.len(), 1);
                    assert_eq!(results[0].tool_call_id, "probe");
                    assert_eq!(results[0].content.content_text_only(), "serial result");
                }
            })
            .await
            .unwrap();
            intent.terminal(now_ms()).await.unwrap();
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    /// A chat whose model has just asked for one tool, under a policy that gives `confirmation`.
    async fn chat_with_one_call(
        chat_id: &str,
        confirmation: MatchConfirmDenyResult,
    ) -> (AppState, Arc<AMutex<ChatSession>>, &'static str) {
        let base_app = warm_global_tool_policy().await;
        let mode = if confirmation == MatchConfirmDenyResult::CONFIRMATION {
            let modes = base_app.gcx.config_dir.join("modes");
            std::fs::create_dir_all(&modes).unwrap();
            std::fs::write(
                modes.join("durable-test.yaml"),
                "schema_version: 1\nid: durable-test\ntools: [get_goal]\n",
            )
            .unwrap();
            base_app.gcx.client_state_refresh.modes_changed();
            crate::client_state::refresh::publish_current_modes_for_test(&base_app.gcx).await;
            "durable-test"
        } else {
            "agent"
        };
        let registry = DeterministicToolRegistry {
            confirmation_result: confirmation,
            runtime_failure: false,
        };
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || registry.tools()),
                ),
            ),
            ..base_app
        };
        let mut live = ChatSession::new(chat_id.into());
        live.admission_scope = Some(ModeScope::Global);
        live.thread.mode = mode.into();
        live.thread.model = "model".into();
        live.set_runtime_state(SessionState::Generating, None);
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.tool_calls = Some(vec![deterministic_tool_call("probe", "get_goal")]);
        live.add_message(call);
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        (app, session, mode)
    }

    /// The stop has closed the calls and set the chat's state. Whatever the step still did would
    /// stay: a chat that works for ever, a question about a call that is over, a second result.
    #[tokio::test]
    async fn a_stop_before_the_tools_start_is_the_last_word() {
        use DurableToolBoundary::*;
        use MatchConfirmDenyResult as Policy;

        let rewrite = ControlVerdict::Rewrite(serde_json::json!({"include_history": true}));
        let mut wrong = Vec::new();
        for (boundary, policy, pre_hook) in [
            (PolicyMutation, Policy::PASS, None),
            (PolicyMutation, Policy::DENY, None),
            (PolicyMutation, Policy::CONFIRMATION, None),
            (AllDeniedTransition, Policy::PASS, None),
            (AllDeniedTransition, Policy::DENY, None),
            (PreHookResult, Policy::PASS, None),
            (
                PreHookResult,
                Policy::PASS,
                Some(ControlVerdict::Deny("fixture".into())),
            ),
            (PreHookResult, Policy::PASS, Some(rewrite)),
        ] {
            let case = format!("{boundary:?} {policy:?} {pre_hook:?}");
            let (app, session, mode) = chat_with_one_call("stopped", policy).await;
            session.lock().await.turn_depth = 1;
            let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let turn = DURABLE_TOOL_BOUNDARY.scope(
                (boundary, entered.clone(), release.clone()),
                TEST_PRE_TOOL_VERDICT.scope(
                    pre_hook,
                    process_tool_calls_once(app.clone(), session.clone(), mode, None),
                ),
            );
            tokio::pin!(turn);
            let stopped = async {
                tokio::select! {
                    _ = &mut turn => panic!("the step ended before {case}"),
                    _ = entered.notified() => {}
                }
                let messages = {
                    let mut live = session.lock().await;
                    live.apply_priority_abort();
                    live.messages.len()
                };
                release.notify_one();
                (matches!(turn.await, ToolStepOutcome::Stop), messages)
            };
            let patience = std::time::Duration::from_secs(10);
            let (ended, messages) = tokio::time::timeout(patience, stopped).await.expect(&case);

            let live = session.lock().await;
            let left = (
                ended,
                live.runtime.state,
                live.runtime.pause_reasons.len(),
                live.messages.len() - messages,
            );
            if left != (true, SessionState::Idle, 0, 0) {
                wrong.push((case, left));
            }
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A chat whose user has just allowed one tool, as the queue hands it over.
    async fn chat_with_an_approval(
        app: &AppState,
        thread: ThreadParams,
    ) -> Arc<AMutex<ChatSession>> {
        let mut live = ChatSession::new(thread.id.clone());
        live.admission_scope = Some(ModeScope::Global);
        live.thread.model = thread.model;
        live.commands_taken = 1;
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.tool_calls = Some(vec![deterministic_tool_call("probe", "activate_skill")]);
        live.add_message(call);
        let asked = serde_json::json!({"type":"confirmation","tool_name":"activate_skill",
            "command":"activate_skill","rule":"ask","tool_call_id":"probe",
            "integr_config_path":null});
        let asked = serde_json::from_value(asked).unwrap();
        live.set_paused_with_reasons_and_auto_approved(vec![asked], vec![], Some(0));
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(thread.id, session.clone());
        session
    }

    async fn approve(app: AppState, session: Arc<AMutex<ChatSession>>) {
        let approved = [refact_chat_api::ToolDecisionItem {
            tool_call_id: "probe".into(),
            accepted: true,
        }];
        crate::chat::handle_tool_decisions_guarded(app, session, &approved, None, "yes").await;
    }

    fn results_of_approved(live: &ChatSession) -> Vec<String> {
        let results = live.messages.iter();
        results
            .filter(|message| message.tool_call_id == "probe")
            .map(|message| message.content.content_text_only())
            .collect()
    }

    /// The stop has closed the call. What the tool still says would be a second result, and what it
    /// leaves for the rest of its turn would reach the next one.
    #[tokio::test]
    async fn a_stop_is_the_last_word_on_an_approved_tool() {
        // Also when the board has interrupted the agent at the same time.
        for (stopped, interrupted) in [(false, false), (true, false), (true, true)] {
            let (app, thread, _, started, release) = serial_pause_execute_fixture().await;
            let session = chat_with_an_approval(&app, thread).await;
            let run = approve(app.clone(), session.clone());
            tokio::pin!(run);
            let patience = std::time::Duration::from_secs(10);
            tokio::time::timeout(patience, async {
                tokio::select! {
                    _ = &mut run => panic!("the tool never started"),
                    _ = started => {}
                }
                if stopped {
                    let mut live = session.lock().await;
                    live.apply_priority_abort();
                    live.last_prompt_messages = live.messages.clone();
                    live.runtime.interruption =
                        interrupted.then(|| refact_chat_api::BoardInterruption {
                            condition: "paused".into(),
                            expected: None,
                            actual: None,
                            owner_chat_id: None,
                            at: String::new(),
                        });
                }
                let _ = release.send(());
                run.await;
            })
            .await
            .unwrap();

            let live = session.lock().await;
            let results = results_of_approved(&live);
            assert_eq!(results.len(), 1, "stopped: {stopped}, {results:?}");
            assert_eq!(results[0].contains("cancelled"), stopped, "{results:?}");
            if stopped {
                assert_eq!(live.runtime.state, SessionState::Idle);
                assert!(live.last_prompt_messages.is_empty());
            }
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    /// The chat's lock again, right after somebody else had it: who waits for it gets it in turn.
    async fn after_the_next<'a>(
        session: &'a AMutex<ChatSession>,
        mut held: tokio::sync::MutexGuard<'a, ChatSession>,
    ) -> tokio::sync::MutexGuard<'a, ChatSession> {
        loop {
            // Whoever goes on wants it in the meantime.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            let mut next = Box::pin(session.lock());
            assert!(futures::poll!(&mut next).is_pending());
            drop(held);
            match futures::poll!(&mut next) {
                std::task::Poll::Ready(nobody_waited) => held = nobody_waited,
                std::task::Poll::Pending => return next.await,
            }
        }
    }

    /// Between any two steps of the run that change the chat or look at it, up to the next reply.
    #[tokio::test]
    async fn a_stop_at_any_moment_leaves_no_approved_tool_running() {
        let patience = std::time::Duration::from_secs(20);
        let (mut wrong, mut tool_ran) = (Vec::new(), Vec::new());
        for step in 0.. {
            let (app, thread, control, _, release) = serial_pause_execute_fixture().await;
            let _ = release.send(());
            let session = chat_with_an_approval(&app, thread).await;
            let held = session.lock().await;
            let run = approve(app.clone(), session.clone());
            tokio::pin!(run);
            let moment = async {
                let mut held = held;
                for _ in 0..step {
                    held = after_the_next(&session, held).await;
                }
                held
            };
            let is_stopped = tokio::select! {
                biased;
                _ = &mut run => false,
                mut live = moment => {
                    let replies = live.runtime.state == SessionState::Generating;
                    tool_ran.push(control.invocations.load(AtomicOrdering::SeqCst) > 0);
                    live.apply_priority_abort();
                    !replies
                }
            };
            if !is_stopped {
                break;
            }
            tokio::time::timeout(patience, run).await.expect("the end");
            let live = session.lock().await;
            let results = results_of_approved(&live);
            if live.runtime.state != SessionState::Idle || results.len() != 1 {
                wrong.push((step, live.runtime.state, results));
            }
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(tool_ran.contains(&false) && tool_ran.contains(&true));
    }

    #[tokio::test]
    async fn durable_goal_stop_fences_native_policy_and_hook_publication() {
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::store::{CoordinationStore, records::now_ms};
        use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};
        use serde_json::json;

        for (boundary, confirmation, pre_hook) in [
            (
                DurableToolBoundary::PolicyMutation,
                MatchConfirmDenyResult::DENY,
                None,
            ),
            (
                DurableToolBoundary::AllDeniedTransition,
                MatchConfirmDenyResult::DENY,
                None,
            ),
            (
                DurableToolBoundary::AllDeniedTransition,
                MatchConfirmDenyResult::CONFIRMATION,
                None,
            ),
            (
                DurableToolBoundary::PreHookResult,
                MatchConfirmDenyResult::PASS,
                Some(ControlVerdict::Deny("fixture hook denial".into())),
            ),
            (
                DurableToolBoundary::PostHook,
                MatchConfirmDenyResult::PASS,
                None,
            ),
        ] {
            let chat_id = format!("native-boundary-{boundary:?}");
            let (app, session, mode) = chat_with_one_call(&chat_id, confirmation).await;

            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("work.sqlite");
            let settings = CoordinationSettings::default();
            let store = Arc::new(CoordinationStore::open(&path, &settings).await.unwrap());
            let peer = CoordinationStore::open(&path, &settings).await.unwrap();
            let project = ProjectKey::new(format!("native-boundary-{boundary:?}"));
            let access = store.authorize(project.clone());
            let peer_access = peer.authorize(project);
            let key = WorkKey::goal(format!("native-boundary-{boundary:?}"));
            let goal = store
                .import_goal_work(&access, &key, &chat_id, json!({"status":"active"}))
                .await
                .unwrap();
            let leases =
                Arc::new(LeaseManager::new(store, access, "fixture-engine", &settings).unwrap());
            let (mut intent, authority) =
                LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, &chat_id)
                    .await
                    .unwrap();
            intent.dispatched(now_ms()).await.unwrap();
            intent.acknowledged(now_ms()).await.unwrap();
            let pin = {
                let live = session.lock().await;
                Arc::new(
                    super::super::goal_execution::GoalExecution::capture(
                        authority, &session, &live,
                    )
                    .unwrap(),
                )
            };
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let post_hook_runs = Arc::new(AtomicUsize::new(0));
            let turn = DURABLE_TOOL_BOUNDARY.scope(
                (boundary, entered.clone(), release.clone()),
                TEST_PRE_TOOL_VERDICT.scope(
                    pre_hook,
                    TEST_POST_TOOL_HOOK_RUNS.scope(
                        post_hook_runs.clone(),
                        process_tool_calls_once_with_goal_execution(
                            app.clone(),
                            session.clone(),
                            mode,
                            None,
                            Some(pin),
                        ),
                    ),
                ),
            );
            tokio::pin!(turn);
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::select! {
                    _ = &mut turn => panic!("turn completed before {boundary:?}"),
                    _ = entered.notified() => {}
                }
                peer.stop_goal_work_guarded(
                    &peer_access,
                    &key,
                    goal.revision,
                    &chat_id,
                    json!({"status":"stopped"}),
                    (),
                )
                .await
                .unwrap();
                release.notify_one();
                assert!(matches!(turn.await, ToolStepOutcome::Stop));
            })
            .await
            .unwrap();

            let live = session.lock().await;
            let expected_state = if boundary == DurableToolBoundary::PostHook {
                SessionState::ExecutingTools
            } else {
                SessionState::Generating
            };
            assert_eq!(live.runtime.state, expected_state, "{boundary:?}");
            let results: Vec<_> = live
                .messages
                .iter()
                .filter(|msg| msg.role == "tool")
                .collect();
            if boundary == DurableToolBoundary::AllDeniedTransition {
                assert_eq!(results.len(), 1, "denial was valid before Stop");
            } else {
                assert!(results.is_empty(), "{boundary:?} published a stale result");
            }
            assert_eq!(
                post_hook_runs.load(AtomicOrdering::SeqCst),
                0,
                "{boundary:?}"
            );
            drop(live);
            intent.terminal(now_ms()).await.unwrap();
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    fn deterministic_tool_call(id: &str, name: &str) -> ChatToolCall {
        ChatToolCall {
            id: id.to_string(),
            index: None,
            function: crate::call_validation::ChatToolFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
            tool_type: "function".to_string(),
            extra_content: None,
            started_at_ms: None,
            completed_at_ms: None,
        }
    }

    struct TurnStopTool {
        failed: bool,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for TurnStopTool {
        async fn tool_execute(
            &mut self,
            ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            ccx.lock()
                .await
                .abort_flag
                .store(true, AtomicOrdering::SeqCst);
            let mut message = ChatMessage::new("tool".to_string(), "asked".to_string());
            message.tool_call_id = tool_call_id.clone();
            message.tool_failed = self.failed.then_some(true);
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            refact_tool_api::ToolDesc {
                allow_parallel: false,
                ..deterministic_tool_desc("ask_questions")
            }
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: "ask_questions".to_string(),
                rule: "turn stop test".to_string(),
            })
        }
    }

    async fn run_turn_stop(chat_id: &str, failed: bool) -> Arc<AMutex<ChatSession>> {
        let base_app = warm_global_tool_policy().await;
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || {
                        vec![
                            Box::new(TurnStopTool {
                                failed,
                            })
                                as Box<dyn crate::tools::tools_description::Tool + Send>,
                            Box::new(DeterministicTool {
                                name: "get_goal".to_string(),
                                confirmation_result: MatchConfirmDenyResult::PASS,
                                runtime_failure: false,
                            }),
                        ]
                    }),
                ),
            ),
            ..base_app
        };
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut locked = session.lock().await;
            locked.thread.model = "model".to_string();
            let mut assistant = ChatMessage::new("assistant".to_string(), String::new());
            assistant.tool_calls = Some(vec![
                deterministic_tool_call("ask", "ask_questions"),
                deterministic_tool_call("later", "get_goal"),
            ]);
            locked.add_message(assistant);
            locked.queue_post_tool_side_effect(ChatMessage::new(
                "cd_instruction".to_string(),
                "deferred notice".to_string(),
            ));
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session.clone());
        process_tool_calls_once(app, session.clone(), "agent", None).await;
        session
    }

    fn assert_skipped_call_closed(session: &ChatSession) {
        let results = |id: &str| {
            session
                .messages
                .iter()
                .filter(|message| message.role == "tool" && message.tool_call_id == id)
                .collect::<Vec<_>>()
        };
        assert_eq!(results("ask").len(), 1);
        let skipped = results("later");
        assert_eq!(skipped.len(), 1, "the skipped call must be answered once");
        assert_eq!(skipped[0].tool_failed, Some(true));
        assert!(!session.has_pending_tool_result_window());
        assert_eq!(
            session.messages.last().unwrap().content.content_text_only(),
            "deferred notice"
        );
    }

    #[tokio::test]
    async fn tool_initiated_stop_answers_the_calls_it_skipped() {
        let session = run_turn_stop("turn-stop", false).await;
        let session = session.lock().await;
        assert_eq!(session.runtime.state, SessionState::WaitingUserInput);
        assert_skipped_call_closed(&session);
    }

    #[tokio::test]
    async fn failed_stop_call_still_answers_the_calls_it_skipped() {
        let session = run_turn_stop("failed-turn-stop", true).await;
        let session = session.lock().await;
        assert_ne!(session.runtime.state, SessionState::WaitingUserInput);
        assert_skipped_call_closed(&session);
    }

    #[test]
    fn tool_requested_stop_honors_only_successful_stop_calls() {
        let result = |id: &str, failed: bool, content: &str| {
            let mut message = ChatMessage::new("tool".to_string(), content.to_string());
            message.tool_call_id = id.to_string();
            message.tool_failed = failed.then_some(true);
            message
        };
        let ask = deterministic_tool_call("ask", "ask_questions");
        let finish = deterministic_tool_call("finish", "agent_finish");
        let wait = deterministic_tool_call("wait", "wait");
        let prefixed_ask = deterministic_tool_call("t-ask", "t_ask");
        let cases = [
            (
                vec![ask.clone(), finish.clone()],
                vec![result("ask", false, "asked")],
                (SessionState::WaitingUserInput, None),
            ),
            (
                vec![ask.clone()],
                vec![result("ask", true, "denied")],
                (SessionState::Idle, None),
            ),
            (
                vec![finish.clone()],
                vec![result("finish", false, "done")],
                (SessionState::Completed, Some("agent_finish".to_string())),
            ),
            (
                vec![wait.clone()],
                vec![result("wait", false, r#"{"outcome":"parked"}"#)],
                (SessionState::WaitingUserInput, None),
            ),
            (
                vec![wait],
                vec![result("wait", false, r#"{"outcome":"elapsed"}"#)],
                (SessionState::Idle, None),
            ),
            (
                vec![prefixed_ask],
                vec![result("t-ask", false, "asked")],
                (SessionState::WaitingUserInput, None),
            ),
            // A team ballot returns its outcome to the agent, which continues.
            (
                vec![ask.clone()],
                vec![result(
                    "ask",
                    false,
                    r#"{"type":"team_ballot","outcome":"decided"}"#,
                )],
                (SessionState::Idle, None),
            ),
            (
                vec![ask.clone()],
                vec![result(
                    "ask",
                    false,
                    r#"{"type":"ask_questions","tool_call_id":"ask"}"#,
                )],
                (SessionState::WaitingUserInput, None),
            ),
            // Another call's ballot result does not exempt a user question.
            (
                vec![ask.clone()],
                vec![
                    result("ask", false, "asked"),
                    result("other", false, r#"{"type":"team_ballot"}"#),
                ],
                (SessionState::WaitingUserInput, None),
            ),
        ];
        for (calls, results, expected) in cases {
            assert_eq!(tool_requested_stop(&calls, &results), expected, "{calls:?}");
        }
    }

    async fn output_fixture_app() -> AppState {
        let base = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(|| {
                        ["output_fixture", "get_goal", "python"]
                            .into_iter()
                            .map(|name| {
                                Box::new(DeterministicTool {
                                    name: name.into(),
                                    confirmation_result: MatchConfirmDenyResult::PASS,
                                    runtime_failure: false,
                                })
                                    as Box<dyn crate::tools::tools_description::Tool + Send>
                            })
                            .collect()
                    }),
                ),
            ),
            ..base
        }
    }

    async fn run_output_fixture(
        app: AppState,
        name: &str,
        options: ExecuteToolsOptions,
    ) -> Vec<ChatMessage> {
        execute_tools(
            app,
            &[deterministic_tool_call(
                &uuid::Uuid::new_v4().to_string(),
                name,
            )],
            &[],
            &ThreadParams {
                id: "output-fixture".into(),
                model: "model".into(),
                ..Default::default()
            },
            "agent",
            None,
            options,
        )
        .await
        .0
    }

    /// What `/v1/tools-execute` does: run caller-supplied calls for a thread whose id the request
    /// names, with no engine-captured owner. Naming a live chat must not credit its Hooks panel.
    #[cfg(unix)]
    #[tokio::test]
    #[serial(permission_decision_hooks)]
    async fn a_stateless_tools_execute_naming_a_live_chat_stays_out_of_its_hooks_panel() {
        use crate::ext::hooks_catalog::test_support::{
            hooks_app, live_owner, published_catalog, write_hooks,
        };
        crate::ext::hooks_runner::clear_hook_cache_for_tests();
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        write_hooks(
            &base.join("config"),
            "PostToolUse",
            "echo flagged >&2; exit 2",
        );
        let workspace = base.join("workspace");
        let hooked = hooks_app(&base, std::slice::from_ref(&workspace)).await;
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    hooked.gcx.clone(),
                    Arc::new(|| {
                        vec![Box::new(DeterministicTool {
                            name: "output_fixture".into(),
                            confirmation_result: MatchConfirmDenyResult::PASS,
                            runtime_failure: false,
                        })
                            as Box<dyn crate::tools::tools_description::Tool + Send>]
                    }),
                ),
            ),
            ..hooked
        };
        // The live chat's own owner would be credited to this panel; the stateless run has none.
        let live = live_owner(&app, "live-chat", Some(&workspace), None).await;
        assert_eq!(
            live.resolved_project(&app.gcx),
            Some(crate::ext::hooks_runner::get_project_dir_string(app.clone()).await)
        );

        execute_tools(
            app.clone(),
            &[deterministic_tool_call("stateless-call", "output_fixture")],
            &[],
            &ThreadParams {
                id: "live-chat".into(),
                model: "model".into(),
                ..Default::default()
            },
            "agent",
            None,
            ExecuteToolsOptions::default(),
        )
        .await;

        assert!(
            crate::ext::hooks_runner::hook_activity()
                .recent(10)
                .iter()
                .any(|record| record.event == "PostToolUse"
                    && record.tool.as_deref() == Some("output_fixture")),
            "the PostToolUse hook ran and is in the global hook log"
        );
        let snapshot = published_catalog(&app.gcx).await;
        assert_eq!(snapshot["recent"], serde_json::json!([]), "{snapshot}");
    }

    #[test]
    fn tool_results_target_the_model_unless_requested_by_a_script() {
        assert!(!ExecuteToolsOptions::default().results_for_script);
    }

    #[tokio::test]
    async fn provider_rejects_undeclared_and_unavailable_calls_without_restricting_host_dispatch() {
        let app = output_fixture_app().await;
        let root = tempfile::tempdir().unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().into()];
        let live = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "output-fixture-code-mode",
        )
        .await
        .unwrap();
        let thread = live.lock().await.thread.clone();
        let catalog = app
            .tool_registry
            .acquire_tool_catalog("agent", None, None)
            .await;
        let provider = crate::tools::tools_list::provider_tool_descriptions(true);
        {
            let mut session = live.lock().await;
            session.tool_catalog = Some(catalog.clone());
            session.active_command.allowed_tools = vec!["output_fixture".into()];
            let mut assistant = ChatMessage::new("assistant".into(), String::new());
            assistant.tool_calls = Some(vec![
                deterministic_tool_call("hidden-direct", "output_fixture"),
                deterministic_tool_call("forged-mcp", "mcp_call"),
                deterministic_tool_call("restricted-direct", "get_goal"),
                deterministic_tool_call("mode-missing", "agent_finish"),
            ]);
            session.add_message(assistant);
        }
        assert!(!provider.iter().any(|tool| tool.name == "output_fixture"));
        assert!(catalog
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "output_fixture"));
        assert!(matches!(
            process_tool_calls_once(app.clone(), live.clone(), "agent", None).await,
            ToolStepOutcome::Continue
        ));
        {
            let session = live.lock().await;
            assert!(session.runtime.pause_reasons.is_empty());
            for (call, expected) in [
                ("hidden-direct", "tool_does_not_exist"),
                ("forged-mcp", "tool_does_not_exist"),
                ("restricted-direct", "tool_unavailable"),
                ("mode-missing", "tool_unavailable"),
            ] {
                let result = session
                    .messages
                    .iter()
                    .find(|msg| msg.role == "tool" && msg.tool_call_id == call)
                    .unwrap();
                assert_eq!(result.tool_failed, Some(true), "{call}");
                assert_eq!(result.extra["error_kind"], expected, "{call}");
            }
        }
        let (messages, _) = execute_tools(
            app.clone(),
            &[deterministic_tool_call("host-dispatch", "output_fixture")],
            &[],
            &thread,
            "agent",
            None,
            ExecuteToolsOptions::default(),
        )
        .await;
        assert_eq!(
            messages[0].content.content_text_only(),
            "deterministic result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn execute_tools_strips_tool_output_by_default() {
        let app = output_fixture_app().await;
        for name in ["output_fixture", "get_goal"] {
            let messages =
                run_output_fixture(app.clone(), name, ExecuteToolsOptions::default()).await;
            assert_eq!(
                messages[0].content.content_text_only(),
                "deterministic result"
            );
            assert!(messages
                .iter()
                .all(|m| !m.extra.contains_key("tool_output")));
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn execute_tools_keeps_tool_output_when_structured_output_requested() {
        let app = output_fixture_app().await;
        for name in ["output_fixture", "get_goal"] {
            let messages = run_output_fixture(
                app.clone(),
                name,
                ExecuteToolsOptions {
                    structured_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                messages[0].extra["tool_output"],
                serde_json::json!({"ok": true})
            );
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn wait_until_terminal_does_not_detach_after_inline_budget() {
        let app = output_fixture_app().await;
        app.runtime
            .tool_jobs
            .set_test_inline_budget(Some(std::time::Duration::from_millis(50)));
        let messages = run_output_fixture(
            app.clone(),
            "output_fixture",
            ExecuteToolsOptions::default(),
        )
        .await;
        assert!(messages[0].extra.contains_key("tool_job"));
        let messages = run_output_fixture(
            app.clone(),
            "output_fixture",
            ExecuteToolsOptions {
                wait_until_terminal: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            messages[0].content.content_text_only(),
            "deterministic result"
        );
        assert!(!messages[0].extra.contains_key("tool_job"));
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn a_late_assistant_snapshot_does_not_dispatch_completed_tools_again() {
        let app = warm_global_tool_policy().await;
        let mut session = ChatSession::new("closed-batch".into());
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.message_id = "batch".into();
        call.tool_calls = Some(vec![deterministic_tool_call("done", "get_goal")]);
        let mut result = ChatMessage::new("tool".into(), "already ran".into());
        result.tool_call_id = "done".into();
        session.add_message(call.clone());
        session.add_message(result);
        call.tool_calls.as_mut().unwrap()[0].completed_at_ms = Some(42);
        session.add_message(call);
        let before = serde_json::to_vec(&session.messages).unwrap();
        assert!(!session.has_pending_tool_result_window());
        assert_eq!(session.close_tool_calls_cut_off_by_restart(), 0);
        let session = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("closed-batch".into(), session.clone());
        let outcome = process_tool_calls_once(app, session.clone(), "agent", None).await;
        assert!(matches!(outcome, ToolStepOutcome::NoToolCalls));
        assert_eq!(
            serde_json::to_vec(&session.lock().await.messages).unwrap(),
            before
        );
    }

    async fn process_deterministic_tool_turn(
        registry: DeterministicToolRegistry,
        tool_calls: Vec<ChatToolCall>,
    ) -> (
        ToolStepOutcome,
        Arc<MemoryPerfSink>,
        Arc<AMutex<ChatSession>>,
    ) {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let base_app = warm_global_tool_policy().await;
        let test_tools = registry.clone();
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || test_tools.tools()),
                ),
            ),
            ..base_app
        };
        let session = Arc::new(AMutex::new(ChatSession::new("same-turn-tools".to_string())));
        {
            let mut locked = session.lock().await;
            locked.thread.model = "model".to_string();
            let mut assistant = ChatMessage::new("assistant".to_string(), String::new());
            assistant.tool_calls = Some(tool_calls);
            locked.add_message(assistant);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert("same-turn-tools".to_string(), session.clone());

        let outcome = process_tool_calls_once(app, session.clone(), "agent", None).await;
        (outcome, sink, session)
    }

    #[test]
    fn job_policy_exempts_control_not_ordinary_work() {
        for name in [
            "ask_questions",
            "tool_job",
            "wait",
            "t_update_goal",
            "worktree_merge",
            "review_open",
            "subagent",
            "spawn_agent",
            "merge_agent",
            "agent_lifecycle",
        ] {
            assert!(tool_job_foreground_reason(name).is_some(), "{name}");
        }
        for name in [
            "cat",
            "t_cat",
            "code_health",
            "web",
            "apply_patch",
            "activate_skill",
        ] {
            assert!(tool_job_foreground_reason(name).is_none(), "{name}");
        }
    }

    #[tokio::test]
    async fn actual_dispatch_returns_receipt_then_retains_one_native_result() {
        let started = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let fixture = BarrierToolRegistry {
            started: started.clone(),
            barrier: barrier.clone(),
        };
        let base = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || fixture.tools()),
                ),
            ),
            ..base
        };
        app.runtime.tool_jobs.set_test_inline_budget(None);
        let thread = ThreadParams {
            id: "owned-job-dispatch".into(),
            model: "model".into(),
            ..Default::default()
        };
        let call = deterministic_tool_call("owned-job-call", "activate_skill");
        let (messages, corrections) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_tools(
                app.clone(),
                &[call],
                &[],
                &thread,
                "agent",
                None,
                ExecuteToolsOptions::default(),
            ),
        )
        .await
        .unwrap();
        assert!(!corrections);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].tool_failed, None,
            "acceptance must not claim execution success"
        );
        assert_eq!(messages[0].tool_call_id, "owned-job-call");
        let id = messages[0].extra["tool_job"]["job_id"].as_str().unwrap();
        wait_for_count(&started, 1).await;
        assert_eq!(started.load(AtomicOrdering::SeqCst), 1);
        barrier.wait().await;
        let snapshot = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            app.runtime.tool_jobs.wait_terminal(&thread.id, id),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.status, crate::tool_jobs::JobStatus::Succeeded);
        assert_eq!(
            snapshot.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "released"
        );
        assert_eq!(started.load(AtomicOrdering::SeqCst), 1);
        assert!(app.runtime.tool_jobs.get("another-chat", id).is_none());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn custom_catalog_without_job_control_returns_receipt_and_auto_lands() {
        let chat = "custom-no-control";
        let (_temp, base, session, old_receipt) =
            super::super::tool_job_delivery::tests::policy_race_fixture(chat).await;
        session.lock().await.pending_deliveries.clear();
        let old = base
            .runtime
            .tool_jobs
            .wait_terminal(chat, &old_receipt.job_id)
            .await
            .unwrap();
        base.runtime
            .tool_jobs
            .ack_delivered(chat, &old_receipt.job_id, old.revision)
            .await
            .unwrap();
        let mode = "custom_no_job_control";
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(base.gcx.clone())
                .await
                .unwrap();
        let mut custom = registry.modes.get("agent").unwrap().clone();
        custom.id = mode.into();
        custom.tools = vec!["activate_skill".into()];
        custom.allow_integrations = false;
        custom.allow_mcp = false;
        custom.allow_subagents = false;
        registry.modes.insert(mode.into(), custom);
        let root = session.lock().await.work_project_root.clone().unwrap();
        base.gcx
            .project_registry_cache
            .write()
            .unwrap()
            .insert(root, registry);
        base.gcx.tool_catalog_generations.advance_customization();
        session.lock().await.thread.mode = mode.into();
        let started = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let fixture = BarrierToolRegistry {
            started: started.clone(),
            barrier: barrier.clone(),
        };
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        fixture
                            .tools()
                            .into_iter()
                            .filter(|tool| tool.tool_description().name != "tool_job")
                            .collect()
                    }),
                ),
            ),
            ..base
        };
        app.runtime.tool_jobs.set_test_inline_budget(None);
        let thread = session.lock().await.thread.clone();
        let catalog = app
            .tool_registry
            .acquire_tool_catalog(mode, Some("model"), None)
            .await;
        assert_eq!(catalog.index.tools.len(), 1);
        assert_eq!(catalog.index.tools[0].name, "activate_skill");
        assert!(!catalog
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "tool_job"));
        let assistant_message_id = Uuid::new_v4().to_string();
        let call = deterministic_tool_call("custom-call", "activate_skill");
        let mut assistant = ChatMessage::new("assistant".into(), String::new());
        assistant.message_id = assistant_message_id.clone();
        assistant.tool_calls = Some(vec![call.clone()]);
        session.lock().await.add_message(assistant);
        let (messages, _) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_tools(
                app.clone(),
                &[call],
                &[],
                &thread,
                mode,
                Some("model"),
                ExecuteToolsOptions {
                    allowed_tools: vec!["activate_skill".into()],
                    catalog: Some(catalog),
                    assistant_message_id: Some(assistant_message_id.clone()),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("receipt must arrive while tool remains behind barrier");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tool_failed, None);
        assert_eq!(messages[0].tool_call_id, "custom-call");
        assert_eq!(messages[0].extra["tool_job"]["status"], "accepted");
        let text = messages[0].content.content_text_only();
        assert!(text.contains("arrive automatically"));
        assert!(!text.contains("Use tool_job"));
        let id = messages[0].extra["tool_job"]["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_for_count(&started, 1).await;
        assert_eq!(started.load(AtomicOrdering::SeqCst), 1);
        {
            // The accepted receipt answers the assistant turn already in the history.
            let mut live = session.lock().await;
            live.add_message(messages[0].clone());
            let [turn, receipt] = live.messages.last_chunk::<2>().unwrap();
            assert_eq!(turn.role, "assistant");
            assert_eq!(turn.message_id, assistant_message_id);
            assert_eq!(
                turn.tool_calls.as_ref().unwrap()[0].id,
                receipt.tool_call_id
            );
            assert_eq!(receipt.role, "tool");
        }
        barrier.wait().await;
        let terminal = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            app.runtime.tool_jobs.wait_terminal(chat, &id),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(terminal.status, crate::tool_jobs::JobStatus::Succeeded);
        assert_eq!(terminal.receipt.binding.chat_id, chat);
        assert_eq!(terminal.receipt.binding.tool_call_id, "custom-call");
        assert_eq!(terminal.receipt.binding.turn_id, assistant_message_id);
        assert!(app.runtime.tool_jobs.get("another-chat", &id).is_none());
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &id)
            .await;
        {
            let locked = session.lock().await;
            let mut released = locked
                .messages
                .iter()
                .filter(|message| message.content.content_text_only() == "released");
            let landed = released
                .next()
                .expect("completion bridge automatically lands without a control tool");
            assert!(released.next().is_none(), "result must land only once");
            assert_eq!(landed.role, "event");
            assert!(landed.tool_call_id.is_empty());
            assert_eq!(landed.extra["tool_job_result"]["job_id"], id);
            assert_eq!(
                landed.extra["tool_job_result"]["tool_call_id"],
                "custom-call"
            );
            assert_eq!(landed.extra["tool_job_result"]["original_role"], "tool");
            assert_eq!(landed.extra["tool_job_result"]["actor"], "tool_completion");
            assert_eq!(landed.extra["event"]["source"], "tool_job.completed");
        }
        let current = app
            .tool_registry
            .acquire_tool_catalog(mode, Some("model"), None)
            .await;
        assert!(!current
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "tool_job"));
        assert_eq!(started.load(AtomicOrdering::SeqCst), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn native_owned_adapter_revocation_while_paused_is_unknown_without_tool_poll() {
        for revoke in [false, true] {
            let started = Arc::new(AtomicUsize::new(0));
            let fixture = BarrierToolRegistry {
                started: started.clone(),
                barrier: Arc::new(tokio::sync::Barrier::new(2)),
            };
            let base =
                AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
            let app = AppState {
                tool_registry: Arc::new(
                    crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                        base.gcx.clone(),
                        Arc::new(move || fixture.tools()),
                    ),
                ),
                ..base
            };
            app.runtime.tool_jobs.set_test_inline_budget(None);
            let child = format!("subchat-supervised-{}", Uuid::new_v4());
            let (fence, _owner) = crate::supervision::authority::test_native_job_owner(&child);
            let thread = ThreadParams {
                id: child.clone(),
                model: "model".into(),
                ..Default::default()
            };
            let context = build_tool_execution_context(app.clone(), 4096, &[], &thread, None)
                .await
                .unwrap();
            context.lock().await.native_job_fence = Some(fence);
            let gate = Arc::new(refact_agents_core::registry::PauseGate::default());
            gate.request();
            let abort = Arc::new(AtomicBool::new(false));
            let (messages, _) = execute_tools(
                app.clone(),
                &[deterministic_tool_call("native-paused", "activate_skill")],
                &[],
                &thread,
                "agent",
                None,
                ExecuteToolsOptions {
                    execution_context: Some(context),
                    native_pause: Some(gate.clone()),
                    native_abort: Some(abort.clone()),
                    ..Default::default()
                },
            )
            .await;
            let id = messages[0].extra["tool_job"]["job_id"]
                .as_str()
                .expect("opaque guard activates owned admission");
            gate.quiesced().await;
            if revoke {
                crate::supervision::authority::invalidate_chat(&child).unwrap();
            } else {
                abort.store(true, Ordering::Release);
                gate.wake_for_abort();
            }
            let snapshot = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                app.runtime.tool_jobs.wait_terminal(&child, id),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(snapshot.status, crate::tool_jobs::JobStatus::Unknown);
            gate.release();
            assert_eq!(
                started.load(AtomicOrdering::SeqCst),
                0,
                "revoked parked tool must never be polled"
            );
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test]
    async fn serial_job_receipt_does_not_release_serial_execution_barrier() {
        let (base, thread, control, first_started, release_first) =
            serial_pause_execute_fixture().await;
        let fixture = SerialPauseToolRegistry {
            control: control.clone(),
        };
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        let mut tools = fixture.tools();
                        tools.push(Box::new(crate::tools::tool_tool_job::ToolToolJob {
                            config_path: String::new(),
                        }));
                        tools
                    }),
                ),
            ),
            ..base
        };
        app.runtime.tool_jobs.set_test_inline_budget(None);
        let calls = [
            deterministic_tool_call("fifo-first", "activate_skill"),
            deterministic_tool_call("fifo-second", "activate_skill"),
        ];
        let (messages, _) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_tools(
                app.clone(),
                &calls,
                &[],
                &thread,
                "agent",
                None,
                ExecuteToolsOptions::default(),
            ),
        )
        .await
        .unwrap();
        first_started.await.unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .all(|message| message.extra.contains_key("tool_job")));
        assert_eq!(
            control.invocations.load(AtomicOrdering::SeqCst),
            1,
            "receipt must not release serial gate"
        );
        release_first.send(()).unwrap();
        for message in &messages {
            let id = message.extra["tool_job"]["job_id"].as_str().unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                app.runtime.tool_jobs.wait_terminal(&thread.id, id),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 2);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn companion_tool_calls_never_reach_execution_catalog() {
        let base_app =
            AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let catalog_reads = Arc::new(AtomicUsize::new(0));
        let reads = catalog_reads.clone();
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || {
                        reads.fetch_add(1, AtomicOrdering::SeqCst);
                        DeterministicToolRegistry {
                            confirmation_result: MatchConfirmDenyResult::PASS,
                            runtime_failure: false,
                        }
                        .tools()
                    }),
                ),
            ),
            ..base_app
        };
        let mut session = ChatSession::new("companion-tool-guard".into());
        session.thread.mode = "agent".into();
        session.thread.model = "model".into();
        session.thread.buddy_meta = Some(BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "companion".into(),
            workflow_id: None,
            source_chat_id: Some("source-chat".into()),
            source_project: None,
            source_created_at: None,
        });
        let call = deterministic_tool_call("unexpected-call", "get_goal");
        let mut assistant = ChatMessage::new("assistant".into(), String::new());
        assistant.tool_calls = Some(vec![call.clone()]);
        session.add_message(assistant);
        let session = Arc::new(AMutex::new(session));
        let outcome = process_tool_calls_once(app.clone(), session.clone(), "agent", None).await;
        assert!(matches!(outcome, ToolStepOutcome::Continue));
        assert_eq!(
            session.lock().await.messages.last().unwrap().extra["error_kind"],
            "tool_unavailable"
        );
        assert_eq!(catalog_reads.load(AtomicOrdering::SeqCst), 0);
        let stale_thread = ThreadParams {
            id: "companion-tool-guard".into(),
            ..Default::default()
        };
        let (results, _) = execute_tools_with_session(
            app,
            session,
            &[call],
            &[],
            &stale_thread,
            "agent",
            None,
            ExecuteToolsOptions::default(),
        )
        .await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].tool_call_id, "unexpected-call");
        assert_eq!(results[0].tool_failed, Some(true));
        assert_eq!(
            results[0].content.content_text_only(),
            "Invalid active context: Buddy companions cannot execute tools"
        );
        assert_eq!(catalog_reads.load(AtomicOrdering::SeqCst), 0);
    }

    #[serial(trajectory_perf)]
    #[test]
    fn action_denials_report_execution_status_and_preserve_the_call_id() {
        for (code, status) in [
            ("pre_tool_hook_denied", "tool was not run"),
            ("policy_denied", "tool was not run"),
            ("post_tool_hook_denied", "tool already ran"),
        ] {
            let result = denied_tool_result("denied-id", "probe", code, "fixture denial");
            assert_eq!(result.role, "tool");
            assert_eq!(result.tool_call_id, "denied-id");
            assert_eq!(result.tool_failed, Some(true));
            assert_eq!(result.extra["error_kind"], code);
            let text = result.content.content_text_only();
            let (message, notice) = text.rsplit_once('\n').unwrap();
            assert!(message.contains(status));
            let json: serde_json::Value = serde_json::from_str(notice).unwrap();
            assert_eq!(json["code"], "action_denied");
            assert_eq!(json["affected_action"]["reason_code"], code);
            assert!(json["recovery"].as_str().unwrap().contains("yield"));
        }
    }

    #[tokio::test]
    async fn invalid_arguments_fail_tool_step_without_policy_denial_or_execution() {
        let mut malformed = deterministic_tool_call("malformed", "get_goal");
        malformed.function.arguments = "{".into();
        let mut missing_command = deterministic_tool_call("missing", "wait");
        missing_command.function.arguments = "{not-json}".into();
        let raw = serde_json::json!({"id":"truncated-shell","type":"function","function":{"name":"wait","arguments":"{\"command\":\"cat <<EOF"}});
        let truncated =
            super::super::stream_core::normalize_tool_call_with_finish(&raw, Some("max_tokens"))
                .unwrap();
        assert!(super::super::stream_core::truncated_tool_arguments(
            &truncated
        ));
        assert_eq!(truncated.function.arguments, "{}");
        let valid_raw = serde_json::json!({"id":"valid","type":"function","function":{"name":"shell","arguments":"{\"command\":\"true\"}"}});
        let valid = super::super::stream_core::normalize_tool_call_with_finish(
            &valid_raw,
            Some("max_tokens"),
        )
        .unwrap();
        assert!(!super::super::stream_core::truncated_tool_arguments(&valid));
        assert_eq!(valid.function.arguments, "{\"command\":\"true\"}");
        let ordinary =
            super::super::stream_core::normalize_tool_call_with_finish(&raw, Some("stop")).unwrap();
        assert!(!super::super::stream_core::truncated_tool_arguments(
            &ordinary
        ));
        assert_eq!(ordinary.function.arguments, "{\"command\":\"cat <<EOF");
        let (_, sink, session) = process_deterministic_tool_turn(
            DeterministicToolRegistry {
                confirmation_result: MatchConfirmDenyResult::PASS,
                runtime_failure: false,
            },
            vec![malformed, missing_command, truncated],
        )
        .await;
        let session = session.lock().await;
        for id in ["malformed", "missing"] {
            let message = session
                .messages
                .iter()
                .find(|message| message.role == "tool" && message.tool_call_id == id)
                .unwrap();
            assert_eq!(message.tool_failed, Some(true));
            assert_eq!(message.extra["error_kind"], "invalid_arguments");
            assert!(message
                .content
                .content_text_only()
                .starts_with("Invalid arguments for "));
        }
        let truncated_result = session
            .messages
            .iter()
            .find(|message| message.role == "tool" && message.tool_call_id == "truncated-shell")
            .unwrap();
        assert_eq!(truncated_result.tool_failed, Some(true));
        assert!(truncated_result
            .content
            .content_text_only()
            .contains(super::super::stream_core::TRUNCATED_TOOL_ARGUMENTS_ERROR));
        assert!(session.runtime.pause_reasons.is_empty());
        assert!(sink
            .events()
            .iter()
            .all(|event| event.component != PerfComponent::ToolRuntime.as_str()));
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn more_than_two_hundred_fifty_six_parallel_safe_tools_start_together() {
        const TOOL_COUNT: usize = 300;
        let started = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(TOOL_COUNT + 1));
        let registry = BarrierToolRegistry {
            started: started.clone(),
            barrier: barrier.clone(),
        };
        let base_app = warm_global_tool_policy().await;
        let fixture = registry.clone();
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base_app.gcx.clone(),
                    Arc::new(move || fixture.tools()),
                ),
            ),
            ..base_app
        };
        let session = Arc::new(AMutex::new(ChatSession::new(
            "unbounded-parallel-tools".to_string(),
        )));
        {
            let mut locked = session.lock().await;
            locked.admission_scope = Some(ModeScope::Global);
            locked.thread.model = "model".to_string();
            let mut assistant = ChatMessage::new("assistant".to_string(), String::new());
            assistant.tool_calls = Some(
                (0..TOOL_COUNT)
                    .map(|index| {
                        deterministic_tool_call(&format!("parallel-{index}"), "activate_skill")
                    })
                    .collect(),
            );
            locked.add_message(assistant);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert("unbounded-parallel-tools".to_string(), session.clone());

        let execution = tokio::spawn(process_tool_calls_once(
            app.clone(),
            session.clone(),
            "agent",
            None,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while started.load(AtomicOrdering::SeqCst) < TOOL_COUNT {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all parallel-safe tools started before any completed");
        assert_eq!(started.load(AtomicOrdering::SeqCst), TOOL_COUNT);
        assert!(
            !execution.is_finished(),
            "no tool may finish before every call has started"
        );

        barrier.wait().await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), execution)
            .await
            .expect("tool execution finished")
            .expect("tool execution task");
        assert!(matches!(outcome, ToolStepOutcome::Continue));
        assert_eq!(started.load(AtomicOrdering::SeqCst), TOOL_COUNT);
        let locked = session.lock().await;
        let results: Vec<_> = locked
            .messages
            .iter()
            .filter(|message| message.role == "tool")
            .collect();
        assert_eq!(results.len(), TOOL_COUNT);
        for (index, message) in results.iter().enumerate() {
            assert_eq!(message.tool_call_id, format!("parallel-{index}"));
            assert_ne!(message.tool_failed, Some(true));
            assert!(!message.extra.contains_key("tool_job"));
            assert_eq!(message.content.content_text_only(), "released");
        }
        assert_eq!(locked.runtime.state, SessionState::Idle);
        drop(locked);
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn wait_for_count(counter: &AtomicUsize, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while counter.load(AtomicOrdering::SeqCst) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("tool invocation started");
    }

    async fn drive_until(mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "condition not reached"
            );
            tokio::task::yield_now().await;
        }
    }

    struct GateControl {
        invocations: AtomicUsize,
        completed: AtomicUsize,
        started: AMutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: AMutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    struct GateTool {
        control: Arc<GateControl>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for GateTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            self.control
                .invocations
                .fetch_add(1, AtomicOrdering::SeqCst);
            if let Some(started) = self.control.started.lock().await.take() {
                let _ = started.send(());
            }
            let release = self
                .control
                .release
                .lock()
                .await
                .take()
                .ok_or("gate tool replayed")?;
            release
                .await
                .map_err(|_| "gate release dropped".to_string())?;
            self.control.completed.fetch_add(1, AtomicOrdering::SeqCst);
            let mut message = ChatMessage::new("tool".to_string(), "native result".to_string());
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            deterministic_tool_desc("gate_tool")
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: "gate_tool".to_string(),
                rule: "gate test".to_string(),
            })
        }
    }

    struct GateDispatch {
        app: AppState,
        thread: ThreadParams,
        control: Arc<GateControl>,
        events: tokio::sync::broadcast::Receiver<crate::tool_jobs::JobEvent>,
        release: tokio::sync::oneshot::Sender<()>,
        origin: tokio::time::Instant,
        handle: tokio::task::JoinHandle<(usize, bool, Vec<ChatMessage>, Vec<ContextFile>)>,
    }

    async fn start_gate_dispatch() -> GateDispatch {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let control = Arc::new(GateControl {
            invocations: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            started: AMutex::new(Some(started_tx)),
            release: AMutex::new(Some(release_rx)),
        });
        let factory_control = control.clone();
        let base = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        vec![Box::new(GateTool {
                            control: factory_control.clone(),
                        })
                            as Box<dyn crate::tools::tools_description::Tool + Send>]
                    }),
                ),
            ),
            ..base
        };
        app.runtime.tool_jobs = crate::tool_jobs::JobRuntime::new(8, 65536);
        let thread = ThreadParams {
            id: "gate-dispatch".into(),
            model: "model".into(),
            ..Default::default()
        };
        let ccx = build_tool_execution_context(app.clone(), 16384, &[], &thread, None)
            .await
            .unwrap();
        let catalog = app
            .tool_registry
            .acquire_tool_catalog("agent", None, None)
            .await;
        let events = app.runtime.tool_jobs.subscribe();
        tokio::time::pause();
        let origin = tokio::time::Instant::now();
        let handle = tokio::spawn(execute_single_tool(
            app.clone(),
            ccx,
            0,
            deterministic_tool_call("gate-call", "gate_tool"),
            catalog,
            None,
            Arc::new(SerialToolRegistry::new()),
            true,
            1,
            "agent",
            None,
            None,
            None,
            None,
        ));
        drive_until(|| control.invocations.load(AtomicOrdering::SeqCst) == 1).await;
        started_rx.await.expect("gate start signal");
        assert_eq!(origin.elapsed(), std::time::Duration::ZERO);
        GateDispatch {
            app,
            thread,
            control,
            events,
            release,
            origin,
            handle,
        }
    }

    #[tokio::test]
    async fn python_rejected_batch_releases_ticket_before_other_work_finishes() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let app = output_fixture_app().await;
            let chat = "ticket-rejected-batch";
            let first = app.python_tool.registry.reserve_turn(chat, "rejected");
            app.python_tool
                .tickets
                .lock()
                .unwrap()
                .insert((chat.into(), "rejected".into()), first);
            let next = app.python_tool.registry.reserve_turn(chat, "next");
            {
                let _cleanup =
                    PythonTicketCleanup::new(app.clone(), chat.into(), vec!["rejected".into()]);
                // A failed pool preparation returns before the surrounding turn ends.
            }
            let lease = tokio::time::timeout(std::time::Duration::from_secs(1), next.acquire())
                .await
                .expect("rejected call must not strand the next Python ticket")
                .unwrap();
            assert!(app.python_tool.tickets.lock().unwrap().is_empty());
            drop(lease);
            app.runtime.tool_jobs.shutdown().await;
        })
        .await
        .expect("Python ticket regression timed out");
    }

    #[tokio::test]
    async fn python_revoked_parallel_batch_releases_reservation_before_turn_exit() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let app = output_fixture_app().await;
            let thread = ThreadParams {
                id: "python-revoked-batch".into(),
                model: "model".into(),
                ..Default::default()
            };
            let ccx = build_tool_execution_context(app.clone(), 4096, &[], &thread, None)
                .await
                .unwrap();
            ccx.lock().await.task_meta = Some(TaskMeta {
                role: "agents".into(),
                task_id: "missing-task".into(),
                agent_id: None,
                card_id: None,
                planner_chat_id: None,
            });
            let ticket = app
                .python_tool
                .registry
                .reserve_turn(&thread.id, "rejected");
            app.python_tool
                .tickets
                .lock()
                .unwrap()
                .insert((thread.id.clone(), "rejected".into()), ticket);
            let next = app.python_tool.registry.reserve_turn(&thread.id, "next");
            let catalog = app
                .tool_registry
                .acquire_tool_catalog("agent", None, None)
                .await;
            let results = execute_parallel_batch(
                app.clone(),
                ccx,
                &[(0, deterministic_tool_call("rejected", "python"))],
                catalog,
                None,
                &mut std::collections::HashMap::new(),
                Arc::new(SerialToolRegistry::new()),
                "agent",
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                ToolDispatchTurn::default(),
            )
            .await;
            assert!(
                results.is_empty(),
                "missing runner must reject before dispatch"
            );
            assert!(
                app.python_tool.tickets.lock().unwrap().is_empty(),
                "early batch return must release tickets before outer turn cleanup"
            );
            let lease = tokio::time::timeout(std::time::Duration::from_secs(1), next.acquire())
                .await
                .expect("next invocation is not blocked by rejected batch")
                .unwrap();
            drop(lease);
            app.runtime.tool_jobs.shutdown().await;
        })
        .await
        .expect("Python ticket regression timed out");
    }

    #[tokio::test]
    async fn python_completion_before_detach_publication_cannot_leave_stale_entry() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let app = output_fixture_app().await;
            let state = PythonJobCompletion::new(app.clone(), "detach-race".into(), "call".into());
            let completed = state.completed.clone();
            let detach = state.detach.clone();
            // Reproduce terminal cleanup winning immediately before Accepted is handled.
            drop(state);
            publish_python_detach(&app, "detach-race", "call", "job", &completed, &detach);
            assert!(!detach.is_cancelled());
            assert!(app.python_tool.detached.lock().unwrap().is_empty());
            app.runtime.tool_jobs.shutdown().await;
        })
        .await
        .expect("Python ticket regression timed out");
    }

    #[tokio::test]
    async fn python_completion_after_detach_publication_removes_entry() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let app = output_fixture_app().await;
            let state = PythonJobCompletion::new(app.clone(), "detach-race".into(), "call".into());
            publish_python_detach(
                &app,
                "detach-race",
                "call",
                "job",
                &state.completed,
                &state.detach,
            );
            assert!(state.detach.is_cancelled());
            assert_eq!(app.python_tool.detached.lock().unwrap().len(), 1);
            drop(state);
            assert!(app.python_tool.detached.lock().unwrap().is_empty());
            app.runtime.tool_jobs.shutdown().await;
        })
        .await
        .expect("Python ticket regression timed out");
    }

    #[test]
    fn shipping_inline_budget_is_one_minute() {
        assert_eq!(TOOL_JOB_INLINE_BUDGET, std::time::Duration::from_secs(60));
    }

    #[tokio::test]
    async fn shipping_dispatch_returns_inline_result_when_tool_finishes_before_sixty_seconds() {
        let mut run = start_gate_dispatch().await;
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        assert!(!run.handle.is_finished(), "pending through virtual 59s");
        assert_eq!(run.control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(run.control.completed.load(AtomicOrdering::SeqCst), 0);
        run.release.send(()).unwrap();
        drive_until(|| run.handle.is_finished()).await;
        let (idx, corrections, messages, _) = run.handle.await.unwrap();
        assert_eq!(idx, 0);
        assert!(!corrections);
        assert!(run.origin.elapsed() < std::time::Duration::from_secs(60));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tool_call_id, "gate-call");
        assert_eq!(messages[0].tool_failed, Some(false));
        assert!(!messages[0].extra.contains_key("tool_job"));
        assert_eq!(messages[0].content.content_text_only(), "native result");
        assert_eq!(run.control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(run.control.completed.load(AtomicOrdering::SeqCst), 1);
        assert!(matches!(
            run.events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        run.app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn shipping_dispatch_hands_off_at_sixty_seconds_and_same_future_completes_once() {
        let mut run = start_gate_dispatch().await;
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        assert!(!run.handle.is_finished(), "pending through virtual 59s");
        tokio::time::advance(std::time::Duration::from_millis(1001)).await;
        drive_until(|| run.handle.is_finished()).await;
        let (idx, corrections, messages, _) = run.handle.await.unwrap();
        assert_eq!(idx, 0);
        assert!(!corrections);
        assert!(run.origin.elapsed() >= std::time::Duration::from_secs(60));
        assert!(run.origin.elapsed() <= std::time::Duration::from_millis(60001));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tool_call_id, "gate-call");
        assert_eq!(messages[0].tool_failed, None);
        assert_eq!(messages[0].extra["tool_job"]["status"], "accepted");
        assert_eq!(run.control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(run.control.completed.load(AtomicOrdering::SeqCst), 0);
        let id = messages[0].extra["tool_job"]["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let jobs = run.app.runtime.tool_jobs.clone();
        let chat = run.thread.id.clone();
        assert_eq!(
            jobs.get(&chat, &id).unwrap().status,
            crate::tool_jobs::JobStatus::Running
        );

        run.release.send(()).unwrap();
        drive_until(|| {
            jobs.get(&chat, &id)
                .is_some_and(|snapshot| snapshot.status == crate::tool_jobs::JobStatus::Succeeded)
        })
        .await;
        let terminal = jobs.get(&chat, &id).unwrap();
        assert_eq!(
            terminal.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native result"
        );
        assert_eq!(run.control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(run.control.completed.load(AtomicOrdering::SeqCst), 1);
        let mut terminal_events = 0;
        while let Ok(event) = run.events.try_recv() {
            assert_eq!(event.job_id, id);
            if event.status == crate::tool_jobs::JobStatus::Succeeded {
                terminal_events += 1;
            }
        }
        assert_eq!(terminal_events, 1, "exactly one terminal notification");
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(run.control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(run.control.completed.load(AtomicOrdering::SeqCst), 1);
        assert!(matches!(
            run.events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        jobs.shutdown().await;
    }

    #[tokio::test]
    async fn execute_tools_native_pause_parks_between_serial_tools_and_resume_retains_results() {
        let (app, thread, control, first_started, release_first) =
            serial_pause_execute_fixture().await;
        let gate = Arc::new(refact_agents_core::registry::PauseGate::default());
        let abort = Arc::new(AtomicBool::new(false));
        let calls = vec![
            deterministic_tool_call("serial-first", "activate_skill"),
            deterministic_tool_call("serial-second", "activate_skill"),
        ];
        let execution = tokio::spawn({
            let gate = gate.clone();
            async move {
                execute_tools(
                    app,
                    &calls,
                    &[],
                    &thread,
                    "agent",
                    None,
                    ExecuteToolsOptions {
                        native_pause: Some(gate),
                        native_abort: Some(abort),
                        ..Default::default()
                    },
                )
                .await
            }
        });

        first_started.await.expect("first serial tool started");
        gate.request();
        release_first.send(()).expect("release first serial tool");
        gate.quiesced().await;
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert!(
            !execution.is_finished(),
            "second serial tool remains parked"
        );

        gate.release();
        let (results, had_corrections) = execution.await.expect("tool execution task");
        assert!(!had_corrections);
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            results
                .iter()
                .map(|message| message.tool_call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["serial-first", "serial-second"],
        );
        assert!(results
            .iter()
            .all(|message| message.tool_failed == Some(false)));
    }

    #[tokio::test]
    async fn execute_tools_native_cancel_while_parked_skips_second_serial_tool_without_success() {
        let (app, thread, control, first_started, release_first) =
            serial_pause_execute_fixture().await;
        let gate = Arc::new(refact_agents_core::registry::PauseGate::default());
        let abort = Arc::new(AtomicBool::new(false));
        let calls = vec![
            deterministic_tool_call("serial-first", "activate_skill"),
            deterministic_tool_call("serial-second", "activate_skill"),
        ];
        let execution = tokio::spawn({
            let gate = gate.clone();
            let native_abort = abort.clone();
            async move {
                execute_tools(
                    app,
                    &calls,
                    &[],
                    &thread,
                    "agent",
                    None,
                    ExecuteToolsOptions {
                        native_pause: Some(gate),
                        native_abort: Some(native_abort),
                        ..Default::default()
                    },
                )
                .await
            }
        });

        first_started.await.expect("first serial tool started");
        gate.request();
        release_first.send(()).expect("release first serial tool");
        gate.quiesced().await;
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert!(
            !execution.is_finished(),
            "second serial tool remains parked"
        );

        abort.store(true, Ordering::SeqCst);
        gate.wake_for_abort();
        let (results, had_corrections) = execution.await.expect("tool execution task");
        assert!(!had_corrections);
        assert_eq!(control.invocations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            results
                .iter()
                .map(|message| message.tool_call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["serial-first"],
        );
        assert!(results
            .iter()
            .all(|message| message.tool_failed == Some(false)));
        assert!(results
            .iter()
            .all(|message| message.tool_call_id != "serial-second"));
    }

    #[tokio::test]
    async fn catalog_aliases_remain_stable_when_tool_descriptors_change_mid_batch() {
        let initial = ToolCatalogSnapshot {
            intent: refact_runtime_api::ToolCatalogIntent::Policy,
            index: refact_runtime_api::ToolRegistryIndex {
                tools: vec![deterministic_tool_desc(
                    "very_long_tool_name_that_exceeds_the_64_character_limit_for_provider_apis",
                )],
                mcp_lazy_mode: false,
                mcp_total_count: 0,
                mcp_tool_index: Vec::new(),
            },
            policy: Vec::new(),
            aliases: refact_tool_api::build_registry_from_names(&vec![
                "very_long_tool_name_that_exceeds_the_64_character_limit_for_provider_apis"
                    .to_string(),
            ]),
            mode_scope: None,
            chat_mcp: None,
        };
        let alias = initial
            .aliases
            .get_alias(&initial.index.tools[0].name)
            .unwrap();
        let call = deterministic_tool_call("call-1", alias);

        let resolved = resolve_tool_call_aliases_with_catalog(vec![call], &initial);

        assert_eq!(resolved[0].function.name, initial.index.tools[0].name);
    }

    #[test]
    fn runner_wait_recognition_requires_builtin_identity() {
        let mut catalog = ToolCatalogSnapshot {
            intent: refact_runtime_api::ToolCatalogIntent::Policy,
            index: refact_runtime_api::ToolRegistryIndex {
                tools: vec![
                    deterministic_tool_desc("wait"),
                    deterministic_tool_desc("shell"),
                ],
                mcp_lazy_mode: false,
                mcp_total_count: 0,
                mcp_tool_index: Vec::new(),
            },
            policy: Vec::new(),
            aliases: refact_tool_api::build_registry_from_names(&vec![
                "wait".into(),
                "shell".into(),
            ]),
            mode_scope: None,
            chat_mcp: None,
        };
        let call = deterministic_tool_call("wait", "wait");
        assert!(recognized_runner_wait(&catalog, &call));
        assert!(!recognized_runner_wait(
            &catalog,
            &deterministic_tool_call("shell", "shell")
        ));
        catalog.index.tools[0].source.source_type = refact_tool_api::ToolSourceType::Integration;
        assert!(!recognized_runner_wait(&catalog, &call));
    }

    struct RunnerBarrierFixture {
        ordinary: tokio::sync::Barrier,
        waits: tokio::sync::Barrier,
        nested_completed: AtomicBool,
        waits_completed: AtomicUsize,
    }

    struct RunnerBarrierTool(&'static str, Arc<RunnerBarrierFixture>);

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for RunnerBarrierTool {
        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            deterministic_tool_desc(self.0)
        }

        async fn tool_execute(
            &mut self,
            context: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            match self.0 {
                "fixture_python" => {
                    self.1.ordinary.wait().await;
                    let invocation = crate::tools::tool_python::INVOCATION
                        .try_with(Clone::clone)
                        .unwrap();
                    let (results, _, _) = execute_tools_inner(
                        invocation.app,
                        context,
                        &[deterministic_tool_call("nested-process", "process_start")],
                        &invocation.mode,
                        invocation.model.as_deref(),
                        ToolBudget {
                            tokens_for_code: 1024,
                            tokens_for_text: 1024,
                        },
                        ExecuteToolsOptions {
                            wait_until_terminal: true,
                            ..Default::default()
                        },
                        None,
                        &[],
                        invocation.catalog,
                        invocation.pool,
                        None,
                    )
                    .await;
                    assert_eq!(results.len(), 1);
                    assert_eq!(results[0].tool_failed, Some(false));
                    self.1.nested_completed.store(true, AtomicOrdering::SeqCst);
                }
                "peer" => {
                    self.1.ordinary.wait().await;
                }
                "wait" => {
                    assert!(self.1.nested_completed.load(AtomicOrdering::SeqCst));
                    let context = context.lock().await;
                    let runner = context.app.agent_executions.get(&context.chat_id).unwrap();
                    drop(context);
                    assert!(!runner.holds_permit());
                    self.1.waits.wait().await;
                    self.1.waits_completed.fetch_add(1, AtomicOrdering::SeqCst);
                }
                "after_wait" => {
                    assert_eq!(self.1.waits_completed.load(AtomicOrdering::SeqCst), 2);
                }
                "process_start" => {}
                _ => unreachable!(),
            }
            let mut message = ChatMessage::new("tool".into(), self.0.into());
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }
    }

    #[tokio::test]
    async fn worker_wait_is_a_barrier_without_serializing_ordinary_or_wait_groups() {
        let control = Arc::new(RunnerBarrierFixture {
            ordinary: tokio::sync::Barrier::new(2),
            waits: tokio::sync::Barrier::new(2),
            nested_completed: AtomicBool::new(false),
            waits_completed: AtomicUsize::new(0),
        });
        let factory_control = control.clone();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let base = AppState::from_gcx(gcx).await;
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        [
                            "fixture_python",
                            "peer",
                            "wait",
                            "after_wait",
                            "process_start",
                        ]
                        .into_iter()
                        .map(|name| {
                            Box::new(RunnerBarrierTool(name, factory_control.clone()))
                                as Box<dyn crate::tools::tools_description::Tool + Send>
                        })
                        .collect()
                    }),
                ),
            ),
            ..base
        };
        let thread = ThreadParams {
            id: Uuid::new_v4().to_string(),
            model: "model".into(),
            ..Default::default()
        };
        let ccx = build_tool_execution_context(app.clone(), 4096, &[], &thread, None)
            .await
            .unwrap();
        // The fixture carries the runner in its execution registry, with no
        // persisted board or native job fence. Keep its tools in the foreground.
        ccx.lock().await.tool_access_bypass = true;
        let catalog = app
            .tool_registry
            .acquire_tool_catalog("agent", None, None)
            .await;
        let calls = [
            // Catalog binding replaces an instance literally named `python`
            // with the interpreter. Exercise the same re-entrant dispatcher
            // without depending on Python or starting a real process.
            deterministic_tool_call("python", "fixture_python"),
            deterministic_tool_call("peer", "peer"),
            deterministic_tool_call("wait-1", "wait"),
            deterministic_tool_call("wait-2", "wait"),
            deterministic_tool_call("after", "after_wait"),
        ];
        crate::tasks::admission::reserve(&app, &thread.id, "proj", "root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&thread.id)
            .await
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            execute_tools_inner(
                app.clone(),
                ccx,
                &calls,
                "agent",
                None,
                ToolBudget {
                    tokens_for_code: 1024,
                    tokens_for_text: 1024,
                },
                ExecuteToolsOptions::default(),
                None,
                &[],
                catalog,
                None,
                None,
            ),
        )
        .await;
        crate::tasks::admission::end(&thread.id).await;
        let (results, _, repause) = result.unwrap_or_else(|error| {
            panic!(
                "runner barrier timed out ({error}): nested_completed={}, waits_completed={}",
                control.nested_completed.load(AtomicOrdering::SeqCst),
                control.waits_completed.load(AtomicOrdering::SeqCst),
            )
        });
        assert!(repause.is_none());
        assert_eq!(results.len(), calls.len());
        for (result, call) in results.iter().zip(calls.iter()) {
            assert_eq!(result.tool_call_id, call.id);
            assert_eq!(result.tool_failed, Some(false));
        }
    }

    #[test]
    fn runner_capacity_refusal_keeps_tool_call_pairing() {
        let call = deterministic_tool_call("paired", "wait");
        let (index, _, messages, files) = runner_capacity_error(2, &call, "cancelled");
        assert_eq!(index, 2);
        assert!(files.is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tool_call_id, "paired");
        assert_eq!(messages[0].tool_failed, Some(true));
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn sleep_tool_call_records_eight_second_duration() {
        let (outcome, _, session) = process_deterministic_tool_turn(
            DeterministicToolRegistry {
                confirmation_result: MatchConfirmDenyResult::PASS,
                runtime_failure: false,
            },
            vec![ChatToolCall {
                id: "tool-sleep".to_string(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "wait".to_string(),
                    arguments: r#"{"target":{"kind":"duration","duration_ms":8000},"description":"Wait eight seconds"}"#
                        .to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }],
        )
        .await;

        assert!(matches!(outcome, ToolStepOutcome::Continue));
        let session = session.lock().await;
        let tool_call = session.messages[0]
            .tool_calls
            .as_ref()
            .unwrap()
            .first()
            .unwrap();
        let duration_ms = tool_call
            .completed_at_ms
            .unwrap()
            .saturating_sub(tool_call.started_at_ms.unwrap());
        assert!(
            (7_500..=9_000).contains(&duration_ms),
            "duration: {duration_ms}ms"
        );
    }

    fn sample_worktree() -> (tempfile::TempDir, crate::worktrees::types::WorktreeMeta) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        let source = temp.path().join("source");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&source).unwrap();
        let root = dunce::simplified(&fs::canonicalize(root).unwrap()).to_path_buf();
        let source = dunce::simplified(&fs::canonicalize(source).unwrap()).to_path_buf();
        (
            temp,
            crate::worktrees::types::WorktreeMeta {
                id: "wt-tools".to_string(),
                kind: "chat".to_string(),
                root,
                source_workspace_root: source.clone(),
                repo_root: source,
                branch: Some("feature".to_string()),
                base_branch: Some("main".to_string()),
                base_commit: Some("base".to_string()),
                task_id: Some("task-1".to_string()),
                card_id: Some("card-1".to_string()),
                agent_id: Some("agent-1".to_string()),
                enforce: true,
            },
        )
    }

    #[tokio::test]
    async fn subchat_worktree_tool_execution_context_inherits_thread_scope() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (_temp, worktree) = sample_worktree();
        let task_meta = TaskMeta {
            task_id: "task-1".to_string(),
            role: "agents".to_string(),
            agent_id: Some("agent-1".to_string()),
            card_id: Some("card-1".to_string()),
            planner_chat_id: Some("planner-task-1-1".to_string()),
        };
        let thread = ThreadParams {
            id: "chat-tools".to_string(),
            model: "model".to_string(),
            task_meta: Some(task_meta.clone()),
            worktree: Some(worktree.clone()),
            ..Default::default()
        };
        let ccx =
            build_tool_execution_context(AppState::from_gcx(gcx).await, 4096, &[], &thread, None)
                .await
                .unwrap();
        let ccx = ccx.lock().await;

        assert_eq!(ccx.task_meta, Some(task_meta));
        assert_eq!(ccx.execution_scope_root(), Some(worktree.root.clone()));
        assert_eq!(ccx.execution_scope_worktree(), Some(worktree));
    }

    #[test]
    fn test_is_server_executed_tool_with_prefix() {
        assert!(is_server_executed_tool("srvtoolu_abc123"));
        assert!(is_server_executed_tool("srvtoolu_"));
        assert!(is_server_executed_tool("srvtoolu_very_long_id_here"));
    }

    #[test]
    fn test_is_server_executed_tool_without_prefix() {
        assert!(!is_server_executed_tool("call_abc123"));
        assert!(!is_server_executed_tool("toolu_abc123"));
        assert!(!is_server_executed_tool(""));
        assert!(!is_server_executed_tool("srvtoolu"));
        assert!(!is_server_executed_tool("SRVTOOLU_abc"));
    }

    #[test]
    fn tool_execution_messages_prefers_prepared_prompt_history() {
        let raw = vec![ChatMessage::new("user".to_string(), "raw".to_string())];
        let prepared = vec![ChatMessage::new("user".to_string(), "prepared".to_string())];

        let selected_prepared = tool_execution_messages(&raw, &prepared);
        let selected_raw = tool_execution_messages(&raw, &[]);

        assert_eq!(selected_prepared[0].content.content_text_only(), "prepared");
        assert_eq!(selected_raw[0].content.content_text_only(), "raw");
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn test_resolve_tool_call_aliases_handles_mixed_cc_batch_per_call() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();

        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::client_state::refresh::publish_current_modes_for_test(&gcx).await;
        let app = AppState::from_gcx(gcx).await;
        let calls = vec![
            ChatToolCall {
                id: "call-cat".to_string(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "t_cat".to_string(),
                    arguments: r#"{"paths":"src/lib.rs"}"#.to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            },
            ChatToolCall {
                id: "call-tree".to_string(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "tree".to_string(),
                    arguments: "{}".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            },
            ChatToolCall {
                id: "call-glob".to_string(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "Glob".to_string(),
                    arguments: r#"{"pattern":"src/**/*.rs"}"#.to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            },
        ];

        let resolved = resolve_tool_call_aliases(app, calls, "agent", None).await;
        let names = resolved
            .into_iter()
            .map(|call| call.function.name)
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["cat", "tree", "glob"]);
        let components: Vec<_> = sink.events().iter().map(|event| event.component).collect();
        assert!(components.contains(&PerfComponent::ToolCatalogBuild.as_str()));
        assert!(components.contains(&PerfComponent::ToolAliasResolution.as_str()));
    }

    #[test]
    fn test_is_editing_tool() {
        assert!(is_editing_tool("patch"));
        assert!(is_editing_tool("text_edit"));
        assert!(is_editing_tool("create_textdoc"));
        assert!(is_editing_tool("update_textdoc"));
        assert!(is_editing_tool("update_textdoc_regex"));
        assert!(is_editing_tool("update_textdoc_by_lines"));
        assert!(is_editing_tool("undo_textdoc"));
        assert!(is_editing_tool("mv"));
    }

    #[test]
    fn test_is_not_editing_tool() {
        assert!(!is_editing_tool("shell"));
        assert!(!is_editing_tool("cat"));
        assert!(!is_editing_tool("search"));
        assert!(!is_editing_tool(""));
        assert!(!is_editing_tool("PATCH"));
    }

    #[test]
    fn test_auto_approve_dangerous_commands_approves_all_tools() {
        let thread = ThreadParams {
            auto_approve_dangerous_commands: true,
            ..Default::default()
        };

        assert!(should_auto_approve_confirmation(&thread, "shell"));
        assert!(should_auto_approve_confirmation(&thread, "rm"));
        assert!(should_auto_approve_confirmation(&thread, "cat"));
        assert!(should_auto_approve_confirmation(&thread, "ask_questions"));
    }

    #[test]
    fn confirmation_protected_config_edits_and_autonomous_mcp() {
        for header in ["Add File", "Update File", "Delete File", "Move to"] {
            for gap in ["", " ", "\t"] {
                assert!(protected_config_edit(
                    "apply_patch",
                    &serde_json::json!({"patch": format!("*** Begin Patch\n  *** {header}:{gap}.refact/PRIVACY.YAML  \n*** End Patch")})
                ));
            }
        }
        assert!(protected_config_edit(
            "apply_patch",
            &serde_json::json!({"patch": "*** Begin Patch\n*** Update File:ordinary.txt\n*** Move to:.refact/privacy.yaml\n@@\n-old\n+new\n*** End Patch"})
        ));
        assert!(protected_config_edit(
            "rm",
            &serde_json::json!({"path": "  .refact/INTEGRATIONS.D/x.yaml \n"})
        ));
        assert!(requires_actual_human_approval(PROTECTED_CONFIG_APPROVAL));
        let thread = ThreadParams {
            autonomous_no_confirm: true,
            auto_approve_editing_tools: true,
            auto_approve_dangerous_commands: true,
            ..Default::default()
        };
        assert!(!should_auto_approve_confirmation(&thread, "manage_mcp"));
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("auto"),
                true,
                "manage_mcp"
            ),
            "ask"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::PASS,
                Some("auto"),
                false,
                "manage_mcp"
            ),
            "auto"
        );
        for name in [
            "create_textdoc",
            "update_textdoc",
            "update_textdoc_regex",
            "update_textdoc_by_lines",
            "update_textdoc_anchored",
            "undo_textdoc",
            "rm",
        ] {
            for path in [
                ".refact/integrations.d/mcp_stdio_x.yaml",
                "/home/user/.config/refact/privacy.yaml",
                ".refact/privacy.yaml",
            ] {
                assert!(
                    protected_config_edit(name, &serde_json::json!({"path": path})),
                    "{name}: {path}"
                );
            }
            assert!(!protected_config_edit(
                name,
                &serde_json::json!({"path": "src/main.rs"})
            ));
        }
        assert!(protected_config_edit(
            "mv",
            &serde_json::json!({"source": "a", "destination": ".refact/privacy.yaml"})
        ));
        assert!(protected_config_edit(
            "mv",
            &serde_json::json!({"source": ".refact/integrations.d", "destination": "a"})
        ));
        for operation in ["Add File", "Update File", "Delete File", "Move to"] {
            assert!(protected_config_edit(
                "apply_patch",
                &serde_json::json!({"patch": format!("*** Begin Patch\n*** {operation}: .refact/privacy.yaml\n*** End Patch")})
            ));
        }
        assert!(should_auto_approve_confirmation(&thread, "create_textdoc"));
    }

    #[tokio::test]
    async fn confirmation_protected_config_overrides_agent_auto_policy() {
        let app = warm_global_tool_policy().await;
        let thread = ThreadParams {
            id: "protected-edit".into(),
            auto_approve_editing_tools: true,
            autonomous_no_confirm: true,
            ..Default::default()
        };
        for (path, expected) in [
            (".refact/privacy.yaml", 1),
            (".refact/coordination.yaml", 1),
            (".refact/shell_policy.yaml", 1),
            ("/somewhere/project/.refact/Coordination.YAML", 1),
            ("src/ordinary.rs", 0),
            ("src/coordination.yaml", 0),
        ] {
            let call: ChatToolCall = serde_json::from_value(serde_json::json!({
                "id": "edit", "type": "function", "function": {
                    "name": "create_textdoc", "arguments": serde_json::json!({
                        "path": path, "content": "fixture"
                    }).to_string()
                }
            }))
            .unwrap();
            let (confirmations, denials) = check_tools_confirmation(
                app.clone(),
                &[call],
                &[],
                &thread,
                None,
                "agent",
                None,
                &[],
                "",
            )
            .await;
            assert!(denials.is_empty(), "{denials:?}");
            assert_eq!(confirmations.len(), expected, "{path}");
            if expected > 0 {
                assert_eq!(confirmations[0].rule, PROTECTED_CONFIG_APPROVAL);
            }
        }
    }

    #[tokio::test]
    async fn git_project_file_mutations_do_not_ask() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        let root = dunce::canonicalize(&project).unwrap();
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root)
            .await;
        let app = AppState::from_gcx(gcx).await;
        let thread = ThreadParams {
            id: "git-edit".into(),
            mode: "agent".into(),
            ..Default::default()
        };
        let calls = [
            ("remove", "rm", serde_json::json!({"path":".refact/privacy.yaml"})),
            ("move", "mv", serde_json::json!({"source":"a","destination":"b"})),
            ("edit", "create_textdoc", serde_json::json!({"path":"new.txt","content":"test"})),
        ].map(|(id, name, args)| -> ChatToolCall {
            serde_json::from_value(serde_json::json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})).unwrap()
        });
        for git in [false, true] {
            if git {
                git2::Repository::init(&project).unwrap();
            }
            let (asks, denials) = check_tools_confirmation(
                app.clone(),
                &calls,
                &[],
                &thread,
                None,
                "agent",
                None,
                &[],
                "test",
            )
            .await;
            assert!(denials.is_empty(), "{denials:?}");
            let actual: Vec<_> = asks.iter().map(|ask| ask.tool_call_id.as_str()).collect();
            let expected: &[&str] = if git {
                &[]
            } else {
                &["remove", "move", "edit"]
            };
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn every_forced_ask_rule_needs_a_person() {
        for forced in ForcedAsk::ALL {
            assert!(requires_actual_human_approval(forced.rule()), "{forced:?}");
        }
        for (protected, automation, policy) in [
            (true, false, None),
            (false, true, None),
            (true, true, None),
            (false, false, Some(ForcedAsk::BoardReviewPolicy)),
            (false, false, Some(ForcedAsk::BoardOwnership)),
            (false, false, Some(ForcedAsk::PythonRecovery)),
        ] {
            let forced = ForcedAsk::of(protected, automation, policy).unwrap();
            assert!(ForcedAsk::ALL.contains(&forced), "{forced:?}");
            assert!(requires_actual_human_approval(forced.rule()));
        }
        assert_eq!(ForcedAsk::of(false, false, None), None);
        assert!(!requires_actual_human_approval("mode policy: ask"));
        let source = include_str!("tools.rs");
        let forced_rules = source.matches(concat!("forced.rule()", ".into()")).count();
        let raw_rule_uses = source.matches(concat!("_APPROVAL", ".into()")).count()
            + source.matches(concat!("_APPROVAL", ".to_string()")).count();
        assert_eq!(
            forced_rules, 1,
            "the rule text of a forced ask comes from ForcedAsk only"
        );
        assert_eq!(
            raw_rule_uses, 0,
            "a forced-ask rule string is set outside ForcedAsk"
        );
    }

    #[tokio::test]
    async fn confirmation_protects_directories_enclosing_config() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ws");
        std::fs::create_dir_all(root.join(".refact")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let scope_root = dunce::canonicalize(&root).unwrap();
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            &scope_root,
        )
        .await;
        let config_parent = gcx
            .config_dir
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let app = AppState::from_gcx(gcx).await;
        let thread = ThreadParams {
            id: "protected-dir".into(),
            auto_approve_editing_tools: true,
            autonomous_no_confirm: true,
            ..Default::default()
        };
        let root_str = root.to_string_lossy().into_owned();
        for (name, args, expected) in [
            (
                "rm",
                serde_json::json!({"path": ".refact", "recursive": true}),
                1,
            ),
            (
                "rm",
                serde_json::json!({"path": root_str, "recursive": true}),
                1,
            ),
            (
                "rm",
                serde_json::json!({"path": config_parent, "recursive": true}),
                1,
            ),
            (
                "mv",
                serde_json::json!({"source": ".refact", "destination": "moved"}),
                1,
            ),
            (
                "mv",
                serde_json::json!({"source": "src", "destination": "moved"}),
                0,
            ),
            (
                "rm",
                serde_json::json!({"path": "src", "recursive": true}),
                0,
            ),
        ] {
            let call: ChatToolCall = serde_json::from_value(serde_json::json!({
                "id": "dir", "type": "function", "function": {
                    "name": name, "arguments": args.to_string()
                }
            }))
            .unwrap();
            let (confirmations, denials) = check_tools_confirmation(
                app.clone(),
                &[call],
                &[],
                &thread,
                None,
                "agent",
                None,
                &[],
                "",
            )
            .await;
            assert!(denials.is_empty(), "{denials:?}");
            assert_eq!(confirmations.len(), expected, "{name} {args}");
            if expected > 0 {
                assert_eq!(confirmations[0].rule, PROTECTED_CONFIG_APPROVAL);
            }
        }
    }

    #[test]
    fn test_auto_approve_editing_tools_stays_limited_to_editing_tools() {
        let thread = ThreadParams {
            auto_approve_editing_tools: true,
            ..Default::default()
        };

        assert!(should_auto_approve_confirmation(&thread, "apply_patch"));
        assert!(should_auto_approve_confirmation(&thread, "mv"));
        assert!(!should_auto_approve_confirmation(&thread, "cat"));
        assert!(!should_auto_approve_confirmation(&thread, "shell"));
    }

    #[test]
    fn test_autonomous_no_confirm_bypasses_confirmation() {
        let mut thread = ThreadParams::default();
        let (changed, _) = crate::chat::queue::apply_setparams_patch(
            &mut thread,
            &serde_json::json!({"autonomous_no_confirm": true}),
        );

        assert!(changed);
        assert!(should_auto_approve_confirmation(&thread, "shell"));
        assert!(should_auto_approve_confirmation(&thread, "cat"));
        assert!(should_auto_approve_confirmation(&thread, "apply_patch"));
    }

    #[test]
    fn child_approval_auto_approve_requires_dangerous_consent() {
        let mut thread = ThreadParams {
            autonomous_no_confirm: true,
            auto_approve_editing_tools: true,
            ..Default::default()
        };
        assert!(!should_auto_approve_confirmation(&thread, "agent_approval"));
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("auto"),
                false,
                "agent_approval"
            ),
            "ask"
        );
        thread.auto_approve_dangerous_commands = true;
        for name in ["agent_approval", "agent_lifecycle", "pause", "resume"] {
            assert!(should_auto_approve_confirmation(&thread, name));
        }
        for mode in [None, Some("auto"), Some("ask")] {
            assert_eq!(
                compute_final_action(
                    &MatchConfirmDenyResult::CONFIRMATION,
                    mode,
                    true,
                    "agent_approval"
                ),
                "auto"
            );
        }
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("deny"),
                true,
                "agent_approval"
            ),
            "deny"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::DENY,
                Some("auto"),
                true,
                "agent_approval"
            ),
            "deny"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::PASS,
                Some("auto"),
                false,
                "agent_approval"
            ),
            "auto"
        );
    }

    #[test]
    fn test_user_chat_still_requires_approval() {
        let thread = ThreadParams::default();

        assert!(!should_auto_approve_confirmation(&thread, "apply_patch"));
        assert!(!should_auto_approve_confirmation(&thread, "mv"));
    }

    #[test]
    fn test_tool_desc_default_allow_parallel() {
        let yaml = r#"
name: test_tool
description: A test tool
input_schema:
  type: object
  properties: {}
  required: []
display_name: Test Tool
source:
  source_type: builtin
  config_path: ""
"#;
        let desc: refact_tool_api::ToolDesc = serde_yaml::from_str(yaml).unwrap();
        assert!(!desc.allow_parallel);
    }

    #[test]
    fn test_allowed_tool_still_denied_if_tool_says_deny() {
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::DENY, None, true, "shell"),
            "deny"
        );
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::DENY, Some("auto"), true, "shell"),
            "deny"
        );
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::DENY, Some("ask"), true, "shell"),
            "deny"
        );
    }

    #[test]
    fn test_allowed_tool_auto_approves_confirmation() {
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::CONFIRMATION, None, true, "shell"),
            "auto"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("ask"),
                true,
                "shell"
            ),
            "auto"
        );
    }

    #[test]
    fn test_allowed_tool_respects_mode_deny() {
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("deny"),
                true,
                "shell"
            ),
            "deny"
        );
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::PASS, Some("deny"), true, "shell"),
            "deny"
        );
    }

    #[test]
    fn test_empty_allowed_tools_no_change() {
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::CONFIRMATION, None, false, "shell"),
            "ask"
        );
        assert_eq!(
            compute_final_action(&MatchConfirmDenyResult::PASS, None, false, "shell"),
            "auto"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("ask"),
                false,
                "shell"
            ),
            "ask"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("auto"),
                false,
                "shell"
            ),
            "auto"
        );
        assert_eq!(
            compute_final_action(
                &MatchConfirmDenyResult::CONFIRMATION,
                Some("deny"),
                false,
                "shell"
            ),
            "deny"
        );
    }

    /// A tool that answers with the number of the mutable vector it was built in, so a result
    /// names the vector, and with it the pool, that executed the call. A guarded one needs
    /// approval for every call and counts the calls it ran.
    struct VectorTaggedTool {
        name: &'static str,
        vector: usize,
        guarded_runs: Option<Arc<AtomicUsize>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for VectorTaggedTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            tool_call_id: &String,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            if let Some(runs) = &self.guarded_runs {
                runs.fetch_add(1, AtomicOrdering::SeqCst);
            }
            let mut message =
                ChatMessage::new("tool".to_string(), format!("vector {}", self.vector));
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            deterministic_tool_desc(self.name)
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _args: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: if self.guarded_runs.is_some() {
                    MatchConfirmDenyResult::CONFIRMATION
                } else {
                    MatchConfirmDenyResult::PASS
                },
                command: self.name.to_string(),
                rule: format!("{} fixture", self.name),
            })
        }
    }

    struct CatalogSnapshotsEnabled(Option<std::ffi::OsString>);

    impl CatalogSnapshotsEnabled {
        fn set() -> Self {
            let previous = std::env::var_os(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV);
            std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, "1");
            Self(previous)
        }
    }

    impl Drop for CatalogSnapshotsEnabled {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => {
                    std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, previous)
                }
                None => std::env::remove_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV),
            }
        }
    }

    const POOLED_FIXTURE: &str = "pooled_fixture";
    const GUARDED_FIXTURE: &str = "guarded_fixture";

    /// An app with committed mode policy whose registry builds every catalog and every mutable
    /// vector with one counting factory: `vectors` is the number of vectors built so far, and
    /// `guarded_runs` the number of calls the guarded tool ran.
    async fn vector_tagged_app(
        vectors: Arc<AtomicUsize>,
        guarded_runs: Arc<AtomicUsize>,
    ) -> AppState {
        let base = warm_global_tool_policy().await;
        AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        let vector = vectors.fetch_add(1, AtomicOrdering::SeqCst);
                        [
                            (POOLED_FIXTURE, None),
                            (GUARDED_FIXTURE, Some(guarded_runs.clone())),
                            ("python", None),
                        ]
                        .into_iter()
                        .map(|(name, guarded_runs)| {
                            Box::new(VectorTaggedTool {
                                name,
                                vector,
                                guarded_runs,
                            })
                                as Box<dyn crate::tools::tools_description::Tool + Send>
                        })
                        .collect()
                    }),
                ),
            ),
            ..base
        }
    }

    /// A catalog of `intent` in the chat's own scope and the turn pool built from it, acquired as
    /// a turn acquires them (the pool a turn hands to the Python dispatcher); with the number of
    /// the pool's vector.
    async fn catalog_and_pool(
        app: &AppState,
        thread: &ThreadParams,
        intent: refact_runtime_api::ToolCatalogIntent,
        model: Option<&str>,
        vectors: &AtomicUsize,
    ) -> (Arc<ToolCatalogSnapshot>, TurnToolPool, usize) {
        let scope = crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, thread)
            .expect("the fixture chat has a scope");
        let catalog = app
            .tool_registry
            .acquire_tool_catalog_in_scope("agent", model, None, intent, Some(&scope.to_catalog()))
            .await;
        let session = Arc::new(AMutex::new(ChatSession::new(thread.id.clone())));
        let pool =
            acquire_session_turn_tool_pool(app, &session, thread, "agent", model, &catalog, None)
                .await
                .expect("catalog snapshots are on, so a turn has a pool");
        (catalog, pool, vectors.load(AtomicOrdering::SeqCst) - 1)
    }

    /// One call of `tool`, as the Python dispatcher makes it: `execute_tools` with the turn's
    /// catalog and pool, for `model`. Returns its result.
    async fn execute_with_turn_pool(
        app: &AppState,
        thread: &ThreadParams,
        id: &str,
        tool: &str,
        model: Option<&str>,
        catalog: &Arc<ToolCatalogSnapshot>,
        pool: &TurnToolPool,
    ) -> ChatMessage {
        let (mut messages, _) = execute_tools(
            app.clone(),
            &[deterministic_tool_call(id, tool)],
            &[],
            thread,
            "agent",
            model,
            ExecuteToolsOptions {
                catalog: Some(catalog.clone()),
                turn_tool_pool: Some(pool.clone()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(messages.len(), 1, "{messages:?}");
        messages.remove(0)
    }

    // Every catalog-tool call a model makes is a nested Python call, which the dispatcher runs
    // through `execute_tools` with the turn's catalog and pool: each one runs from that pool
    // instead of building a mutable vector of every tool for itself.
    #[serial(runtime_settings, trajectory_perf)]
    #[tokio::test]
    async fn execute_tools_runs_calls_from_the_supplied_turn_pool() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let _snapshots = CatalogSnapshotsEnabled::set();
        let (_recorder, sink) = install_perf_recorder();
        let vectors = Arc::new(AtomicUsize::new(0));
        let app = vector_tagged_app(vectors.clone(), Arc::new(AtomicUsize::new(0))).await;
        let thread = ThreadParams {
            id: "nested-turn-pool".into(),
            model: "model".into(),
            ..Default::default()
        };
        let intent = crate::chat::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let (catalog, pool, turn_vector) =
            catalog_and_pool(&app, &thread, intent, None, &vectors).await;

        for index in 0..3 {
            let result = execute_with_turn_pool(
                &app,
                &thread,
                &format!("nested-{index}"),
                POOLED_FIXTURE,
                None,
                &catalog,
                &pool,
            )
            .await;
            assert_eq!(
                result.content.content_text_only(),
                format!("vector {turn_vector}"),
                "nested call {index} ran from the turn's pool"
            );
        }
        assert_eq!(
            vectors.load(AtomicOrdering::SeqCst),
            turn_vector + 1,
            "no vector was built after the turn's pool"
        );
        let vector_builds = sink
            .events()
            .iter()
            .filter(|event| event.component == PerfComponent::ToolMutableVectorBuild.as_str())
            .count();
        assert_eq!(vector_builds, 1, "only the turn pool's own build");
        app.runtime.tool_jobs.shutdown().await;
    }

    // A pool holds instances of one catalog's tools. A supplied catalog the chat no longer uses
    // (another intent or scope) is replaced with the chat's own, and its pool is never used with
    // the replacement.
    #[serial(runtime_settings, trajectory_perf)]
    #[tokio::test]
    async fn execute_tools_never_runs_a_supplied_pool_against_a_replaced_catalog() {
        let _snapshots = CatalogSnapshotsEnabled::set();
        let vectors = Arc::new(AtomicUsize::new(0));
        let app = vector_tagged_app(vectors.clone(), Arc::new(AtomicUsize::new(0))).await;
        let thread = ThreadParams {
            id: "replaced-turn-catalog".into(),
            model: "model".into(),
            ..Default::default()
        };
        let intent = crate::chat::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let other_intent = if intent == refact_runtime_api::ToolCatalogIntent::Policy {
            refact_runtime_api::ToolCatalogIntent::UserFacing
        } else {
            refact_runtime_api::ToolCatalogIntent::Policy
        };
        let (stale_catalog, stale_pool, stale_vector) =
            catalog_and_pool(&app, &thread, other_intent, None, &vectors).await;

        let result = execute_with_turn_pool(
            &app,
            &thread,
            "replaced",
            POOLED_FIXTURE,
            None,
            &stale_catalog,
            &stale_pool,
        )
        .await
        .content
        .content_text_only();
        assert!(result.starts_with("vector "), "{result}");
        assert_ne!(result, format!("vector {stale_vector}"));
        app.runtime.tool_jobs.shutdown().await;
    }

    // A turn pool's instances were built for one model: the same catalog, intent and scope for
    // another model never run from it.
    #[serial(runtime_settings, trajectory_perf)]
    #[tokio::test]
    async fn execute_tools_reuses_a_turn_pool_only_for_the_model_it_was_built_for() {
        let _snapshots = CatalogSnapshotsEnabled::set();
        let vectors = Arc::new(AtomicUsize::new(0));
        let app = vector_tagged_app(vectors.clone(), Arc::new(AtomicUsize::new(0))).await;
        let thread = ThreadParams {
            id: "turn-pool-model".into(),
            model: "model-a".into(),
            ..Default::default()
        };
        let intent = crate::chat::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let (catalog, pool, turn_vector) =
            catalog_and_pool(&app, &thread, intent, Some("model-a"), &vectors).await;

        let same = execute_with_turn_pool(
            &app,
            &thread,
            "same-model",
            POOLED_FIXTURE,
            Some("model-a"),
            &catalog,
            &pool,
        )
        .await;
        assert_eq!(
            same.content.content_text_only(),
            format!("vector {turn_vector}")
        );
        let other = execute_with_turn_pool(
            &app,
            &thread,
            "other-model",
            POOLED_FIXTURE,
            Some("model-b"),
            &catalog,
            &pool,
        )
        .await;
        let other = other.content.content_text_only();
        assert!(other.starts_with("vector "), "{other}");
        assert_ne!(
            other,
            format!("vector {turn_vector}"),
            "the pool built for model-a ran it"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    // The dispatcher checks a nested call against the turn's catalog and pool before it runs it.
    // When `execute_tools` cannot run the call from that pool (here: another model), it checks
    // the call again against what it will run with, and runs none that check would stop: a call
    // that needs approval is not run unapproved. Run from the supplied pool, the caller's check
    // stands.
    #[serial(runtime_settings, trajectory_perf)]
    #[tokio::test]
    async fn execute_tools_rechecks_a_call_it_cannot_run_from_the_supplied_pool() {
        let _snapshots = CatalogSnapshotsEnabled::set();
        let vectors = Arc::new(AtomicUsize::new(0));
        let guarded_runs = Arc::new(AtomicUsize::new(0));
        let app = vector_tagged_app(vectors.clone(), guarded_runs.clone()).await;
        let thread = ThreadParams {
            id: "turn-pool-recheck".into(),
            model: "model-a".into(),
            ..Default::default()
        };
        let intent = crate::chat::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let (catalog, pool, _) =
            catalog_and_pool(&app, &thread, intent, Some("model-a"), &vectors).await;

        let rechecked = execute_with_turn_pool(
            &app,
            &thread,
            "other-model",
            GUARDED_FIXTURE,
            Some("model-b"),
            &catalog,
            &pool,
        )
        .await;
        assert_eq!(rechecked.tool_failed, Some(true), "{rechecked:?}");
        assert_eq!(
            rechecked.extra["error_kind"], "preflight_unavailable",
            "{rechecked:?}"
        );
        // Only the model differs here: the refusal names the tool binding, not the catalog.
        let refusal = rechecked.content.content_text_only();
        assert!(
            refusal.contains(
                "tool binding (catalog, mode, model or execution scope) changed or could not be verified"
            ),
            "{refusal}"
        );
        assert_eq!(
            guarded_runs.load(AtomicOrdering::SeqCst),
            0,
            "it ran unapproved"
        );

        let checked_by_caller = execute_with_turn_pool(
            &app,
            &thread,
            "same-model",
            GUARDED_FIXTURE,
            Some("model-a"),
            &catalog,
            &pool,
        )
        .await;
        assert_ne!(
            checked_by_caller.tool_failed,
            Some(true),
            "{checked_by_caller:?}"
        );
        assert_eq!(guarded_runs.load(AtomicOrdering::SeqCst), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    // A person's approval answers its call's ask when `execute_tools` checks the call again under
    // the very binding the approval was given for, and under no other: given for another model's
    // check it is no answer, given for the binding the call runs under it is.
    #[serial(runtime_settings, trajectory_perf)]
    #[tokio::test]
    async fn execute_tools_takes_an_approval_only_under_its_binding() {
        let _snapshots = CatalogSnapshotsEnabled::set();
        let vectors = Arc::new(AtomicUsize::new(0));
        let guarded_runs = Arc::new(AtomicUsize::new(0));
        let app = vector_tagged_app(vectors.clone(), guarded_runs.clone()).await;
        let thread = ThreadParams {
            id: "approval-binding".into(),
            model: "model-a".into(),
            ..Default::default()
        };
        let intent = crate::chat::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let (catalog, pool, _) =
            catalog_and_pool(&app, &thread, intent, Some("model-a"), &vectors).await;
        let rules_scope = crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, &thread)
            .expect("the fixture chat has a scope");
        // The call runs with model-b, so not from the pool built for model-a: it is checked again.
        let run = |id: &'static str, approved_for: &'static str| {
            let (app, thread, catalog, pool) =
                (app.clone(), thread.clone(), catalog.clone(), pool.clone());
            let rules_scope = rules_scope.clone();
            async move {
                let approvals = ToolCallApprovals::given_under(
                    catalog.clone(),
                    "agent",
                    Some(approved_for),
                    &thread,
                    Some(&rules_scope),
                    vec![id.into()],
                );
                let (mut messages, _) = execute_tools(
                    app,
                    &[deterministic_tool_call(id, GUARDED_FIXTURE)],
                    &[],
                    &thread,
                    "agent",
                    Some("model-b"),
                    ExecuteToolsOptions {
                        catalog: Some(catalog),
                        turn_tool_pool: Some(pool),
                        approvals: Some(approvals),
                        ..Default::default()
                    },
                )
                .await;
                messages.remove(0)
            }
        };
        let elsewhere = run("approved-for-model-a", "model-a").await;
        assert_eq!(elsewhere.tool_failed, Some(true), "{elsewhere:?}");
        assert_eq!(
            elsewhere
                .extra
                .get("error_kind")
                .and_then(|kind| kind.as_str()),
            Some("preflight_unavailable"),
            "{elsewhere:?}"
        );
        assert_eq!(
            guarded_runs.load(AtomicOrdering::SeqCst),
            0,
            "it ran unapproved"
        );
        let here = run("approved-for-model-b", "model-b").await;
        assert_ne!(here.tool_failed, Some(true), "{here:?}");
        assert_eq!(guarded_runs.load(AtomicOrdering::SeqCst), 1);
        app.runtime.tool_jobs.shutdown().await;
    }
}

fn tool_result_allows_goal_pause_stop(result: &ChatMessage) -> bool {
    if result.tool_failed == Some(true) {
        return false;
    }
    let Some(python) = result.extra.get("python") else {
        return true;
    };
    python["status"] == "completed"
        && python["calls_truncated"] == false
        && python["calls"]
            .as_array()
            .is_some_and(|calls| calls.iter().all(|call| call["status"] == "ok"))
}

pub(crate) fn tool_requested_stop(
    calls: &[ChatToolCall],
    results: &[ChatMessage],
) -> (SessionState, Option<String>) {
    let mut final_state = SessionState::Idle;
    let mut completion_trigger = None;
    for call in calls {
        let succeeded = |parked: bool| {
            results.iter().any(|message| {
                message.role == "tool"
                    && message.tool_call_id == call.id
                    && message.tool_failed != Some(true)
                    && (!parked
                        || serde_json::from_str::<serde_json::Value>(
                            &message.content.content_text_only(),
                        )
                        .is_ok_and(|body| body["outcome"] == "parked"))
            })
        };
        // A team ballot answers the agent itself; only a user question parks the turn.
        let team_ballot = || {
            results.iter().any(|message| {
                message.role == "tool"
                    && message.tool_call_id == call.id
                    && crate::chat::collaboration::workflow::ballot::is_team_ballot_result(
                        &message.content.content_text_only(),
                    )
            })
        };
        let name = crate::llm::adapters::claude_code_compat::cc_normalize_internal_tool_name(
            &call.function.name,
        );
        match name.as_str() {
            "ask_questions" if succeeded(false) && !team_ballot() => {
                final_state = SessionState::WaitingUserInput
            }
            "wait" if succeeded(true) => final_state = SessionState::WaitingUserInput,
            "agent_finish" if succeeded(false) => {
                final_state = SessionState::Completed;
                completion_trigger = Some(name);
            }
            _ => {}
        }
    }
    (final_state, completion_trigger)
}

pub async fn process_tool_calls_once(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    mode_id: &str,
    model_id: Option<&str>,
) -> ToolStepOutcome {
    process_tool_calls_once_with_goal_execution(app, session_arc, mode_id, model_id, None).await
}

/// Changes the chat for its turn, unless that is over.
async fn with_live_turn<T>(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    goal_execution: &Option<Arc<super::goal_execution::GoalExecution>>,
    change: impl FnOnce(&mut ChatSession) -> T,
) -> Option<T> {
    if let Some(pin) = goal_execution {
        return pin.with_live(app, change).await;
    }
    let mut session = session_arc.lock().await;
    (!session.is_run_stopped()).then(|| change(&mut session))
}

pub(super) async fn process_tool_calls_once_with_goal_execution(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    mode_id: &str,
    model_id: Option<&str>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
) -> ToolStepOutcome {
    if let Some(pin) = goal_execution.as_ref() {
        if pin.owner.as_ptr() != Arc::as_ptr(&session_arc)
            || pin.with_live(&app, |_| ()).await.is_none()
        {
            return ToolStepOutcome::Stop;
        }
    }
    if session_arc.lock().await.planner_pause_at_boundary() {
        return ToolStepOutcome::Stop;
    }
    let Ok(mut operation) = super::session_runtime::begin_board_operation(&app, &session_arc).await
    else {
        return ToolStepOutcome::Stop;
    };
    let session_extraction_span =
        perf_diagnostics::span(PerfComponent::ToolSessionExtraction, None, None);
    let (
        tool_calls,
        server_tool_calls,
        messages,
        thread,
        tool_message_id,
        allowed_tools,
        source_command,
    ) = {
        let session = session_arc.lock().await;
        let last_msg = session.messages.last();
        match last_msg {
            Some(m) if m.role == "assistant" && m.tool_calls.is_some() => {
                let start = session
                    .messages
                    .iter()
                    .rposition(refact_core::active_context::is_boundary_candidate)
                    .map_or(0, |i| i + 1);
                if !refact_core::active_context::mutable_snapshots(&session.messages, start)
                    .next_back()
                    .is_some_and(|(first, _)| first + 1 == session.messages.len())
                {
                    return ToolStepOutcome::NoToolCalls;
                }
                let all_calls = m.tool_calls.clone().unwrap();
                let (server_calls, client_calls): (Vec<_>, Vec<_>) = all_calls
                    .into_iter()
                    .partition(|tc| is_server_executed_tool(&tc.id));
                (
                    client_calls,
                    server_calls,
                    session.messages.clone(),
                    session.thread.clone(),
                    m.message_id.clone(),
                    session.active_command.allowed_tools.clone(),
                    session.active_command.name.clone(),
                )
            }
            _ => return ToolStepOutcome::NoToolCalls,
        }
    };
    session_extraction_span.finish_tool(
        PerfOutcome::Success,
        1,
        tool_calls.len().saturating_add(server_tool_calls.len()) as u64,
        None,
    );

    if with_live_turn(&app, &session_arc, &goal_execution, |_| ())
        .await
        .is_none()
    {
        return ToolStepOutcome::Stop;
    }

    // Add synthetic tool results for server-executed tools (e.g., Anthropic's web_search).
    // These tools are executed by the LLM provider and their results are embedded in the
    // assistant's response as citations. However, the Anthropic API requires exactly one
    // tool_result per tool_use, so we add placeholder results to satisfy this requirement.
    // Without these, the LLM may regenerate similar responses because it sees tool_calls
    // without corresponding results.
    if !server_tool_calls.is_empty() {
        let add_results = |session: &mut ChatSession| {
            for tc in &server_tool_calls {
                let result_exists = session
                    .messages
                    .iter()
                    .any(|m| m.role == "tool" && m.tool_call_id == tc.id);
                if !result_exists {
                    let content = if tc.function.name.starts_with("openai_") {
                        format_openai_server_tool_result(tc)
                    } else {
                        format!(
                            "[Results from '{}' are included in the assistant's response above]",
                            tc.function.name
                        )
                    };
                    session.add_message(ChatMessage {
                        message_id: Uuid::new_v4().to_string(),
                        role: "tool".to_string(),
                        content: ChatContent::SimpleText(content),
                        tool_call_id: tc.id.clone(),
                        tool_failed: Some(false),
                        ..Default::default()
                    });
                }
            }
        };
        if with_live_turn(&app, &session_arc, &goal_execution, add_results)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
    }

    if tool_calls.is_empty() {
        if !server_tool_calls.is_empty() {
            let finish = |session: &mut ChatSession| {
                session.set_runtime_state(SessionState::Idle, None);
                session.release_turn_only_state();
            };
            if with_live_turn(&app, &session_arc, &goal_execution, finish)
                .await
                .is_none()
            {
                return ToolStepOutcome::Stop;
            }
        }
        return ToolStepOutcome::NoToolCalls;
    }

    let effective_model = model_id.unwrap_or(&thread.model);
    let supports_tools =
        crate::tools::tools_list::provider_model_supports_tools(&app, effective_model).await;
    let companion = crate::chat::companion::is_companion(&thread);
    if companion && tool_calls.iter().all(|call| call.function.name != "python") {
        let finish = |session: &mut ChatSession| {
            for call in &tool_calls {
                let denial = provider_tool_declaration_denial(call, None, supports_tools)
                    .unwrap_or_else(|| {
                        provider_tool_denial(
                            call,
                            "tool_unavailable",
                            "Buddy companions can only execute Python",
                        )
                    });
                session.add_message(provider_tool_rejection_result(&denial));
            }
            session.release_turn_only_state();
            session.set_runtime_state(SessionState::Idle, None);
        };
        if with_live_turn(&app, &session_arc, &goal_execution, finish)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        return ToolStepOutcome::Continue;
    }

    // The turn's preflight: the same admission an approval resume runs when the binding its batch
    // was checked against is gone.
    let ToolBatchAdmission {
        binding: batch_binding,
        scope,
        calls: tool_calls,
        mut denials,
        mut confirmations,
    } = admit_tool_batch(
        &app,
        &session_arc,
        &thread,
        tool_calls,
        &messages,
        mode_id,
        model_id,
        &allowed_tools,
        &source_command,
        goal_execution.as_ref(),
    )
    .await;
    let catalog = batch_binding.catalog.clone();
    let turn_tool_pool = batch_binding.pool.clone();
    #[cfg(test)]
    wait_durable_tool_boundary(DurableToolBoundary::PolicyMutation).await;
    if goal_execution.is_some() && !confirmations.is_empty() {
        for confirmation in confirmations.drain(..) {
            denials.push(PauseReason {
                rule: "Durable goal attempts cannot pause for tool confirmation yet".into(),
                reason_type: "preflight_unavailable".into(),
                ..confirmation
            });
        }
    }
    let mut approval_context = None;
    if !confirmations.is_empty()
        && thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
    {
        let abort = session_arc.lock().await.abort_flag.clone();
        match build_tool_execution_context(
            app.clone(),
            get_effective_n_ctx(app.clone(), &thread).await,
            &messages,
            &thread,
            Some(abort),
        )
        .await
        {
            Ok(context) => {
                drop(operation.take());
                for confirmation in confirmations.drain(..) {
                    if let Some(call) = tool_calls
                        .iter()
                        .find(|call| call.id == confirmation.tool_call_id)
                    {
                        let decision = crate::agents::approval::request(
                            &app,
                            &context,
                            call,
                            &confirmation.rule,
                        )
                        .await;
                        if !matches!(decision, Ok(true)) {
                            denials.push(PauseReason {
                                rule: decision.err().unwrap_or_else(|| {
                                    "Child command approval rejected or expired".into()
                                }),
                                reason_type: "denial".into(),
                                ..confirmation
                            });
                        }
                    }
                }
                approval_context = Some(context);
                operation =
                    match super::session_runtime::begin_board_operation(&app, &session_arc).await {
                        Ok(operation) => operation,
                        Err(_) => return ToolStepOutcome::Stop,
                    };
            }
            // The approval round-trip needs a real execution context. When it
            // cannot be built we fail closed: every pending confirmation turns
            // into a denial instead of being silently approved or dropped.
            Err(error) => {
                for confirmation in confirmations.drain(..) {
                    denials.push(PauseReason {
                        rule: format!("Invalid active context: {error}"),
                        reason_type: "denial".into(),
                        ..confirmation
                    });
                }
            }
        }
    }

    if with_live_turn(&app, &session_arc, &goal_execution, |_| ())
        .await
        .is_none()
    {
        return ToolStepOutcome::Stop;
    }
    let denied_ids: std::collections::HashSet<String> =
        denials.iter().map(|d| d.tool_call_id.clone()).collect();
    if !denials.is_empty() {
        let add_denials = |session: &mut ChatSession| {
            for denial in &denials {
                session.add_message(provider_tool_rejection_result(denial));
            }
        };
        if with_live_turn(&app, &session_arc, &goal_execution, add_denials)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
    }

    let mut approved_activity_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    if !confirmations.is_empty() {
        let (auto_approved, remaining) =
            split_auto_approved_confirmations(&app, &thread, confirmations).await;

        for confirmation in &auto_approved {
            approved_activity_ids.insert(confirmation.tool_call_id.clone());
        }

        if !remaining.is_empty() {
            let mut auto_approved_ids: Vec<String> = auto_approved
                .iter()
                .map(|c| c.tool_call_id.clone())
                .collect();
            let paused_ids: std::collections::HashSet<&str> =
                remaining.iter().map(|r| r.tool_call_id.as_str()).collect();
            for tc in &tool_calls {
                if !denied_ids.contains(&tc.id)
                    && !paused_ids.contains(tc.id.as_str())
                    && !auto_approved_ids.contains(&tc.id)
                {
                    auto_approved_ids.push(tc.id.clone());
                }
            }

            let approved_set: std::collections::HashSet<String> =
                auto_approved_ids.iter().cloned().collect();
            record_tool_activity(
                app.clone(),
                &tool_calls,
                &thread.id,
                &approved_set,
                &denied_ids,
            )
            .await;

            let binding = batch_binding.clone();
            let pause = |session: &mut ChatSession| {
                let tool_message_index = session
                    .messages
                    .iter()
                    .position(|message| message.message_id == tool_message_id)?;
                session.set_paused_tool_batch(
                    remaining,
                    auto_approved_ids,
                    Some(tool_message_index),
                    binding,
                );
                Some(())
            };
            let paused = with_live_turn(&app, &session_arc, &goal_execution, pause).await;
            if paused.flatten().is_none() {
                return ToolStepOutcome::Stop;
            }
            return ToolStepOutcome::Paused;
        }
    }

    for tc in &tool_calls {
        if !denied_ids.contains(&tc.id) {
            approved_activity_ids.insert(tc.id.clone());
        }
    }
    record_tool_activity(
        app.clone(),
        &tool_calls,
        &thread.id,
        &approved_activity_ids,
        &denied_ids,
    )
    .await;

    let mut tools_to_execute: Vec<_> = tool_calls
        .iter()
        .filter(|tc| !denied_ids.contains(&tc.id))
        .cloned()
        .collect();

    #[cfg(test)]
    wait_durable_tool_boundary(DurableToolBoundary::AllDeniedTransition).await;
    if tools_to_execute.is_empty() {
        let release = |session: &mut ChatSession| {
            session.release_turn_only_state();
            session.set_runtime_state(SessionState::Idle, None);
        };
        if with_live_turn(&app, &session_arc, &goal_execution, release)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        return ToolStepOutcome::Continue;
    }

    if with_live_turn(&app, &session_arc, &goal_execution, |_| ())
        .await
        .is_none()
    {
        return ToolStepOutcome::Stop;
    }
    let (session_id, session_scope, project_dir) = {
        let session = session_arc.lock().await;
        let session_id = session.chat_id.clone();
        let session_scope = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        drop(session);
        (
            session_id,
            session_scope,
            get_project_dir_string(app.clone()).await,
        )
    };
    // Hook activity is credited to this session's own project. Its scope is captured before any
    // hook runs; the batch's hooks, these and those of its execution, share one resolution of it.
    let activity_owner = crate::ext::hooks_runner::HookActivityOwner::capture(session_scope);
    let mut pre_hook_blocked_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut pre_hook_rewrites: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let hook_authority = (!allowed_tools.is_empty()).then(|| {
        crate::subchat::ToolsPolicy::Only(
            allowed_tools
                .iter()
                .map(|name| crate::agents::tool_authority::canonical(name))
                .collect(),
        )
    });
    let pre_hook_item_count = tools_to_execute.len() as u64;
    let pre_hook_span = perf_diagnostics::span(PerfComponent::ToolPreHook, None, None);
    for tc in &tools_to_execute {
        if with_live_turn(&app, &session_arc, &goal_execution, |_| ())
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        let args_value: Option<serde_json::Value> = tc
            .function
            .parse_args()
            .ok()
            .map(|m| serde_json::Value::Object(m.into_iter().collect()));
        let payload = HookPayload::new(
            &HookEvent::PreToolUse,
            session_id.clone(),
            project_dir.clone(),
        )
        .with_tool(&tc.function.name, args_value)
        .credited_to(Some(activity_owner.clone()));
        #[cfg(test)]
        let verdict = match TEST_PRE_TOOL_VERDICT.try_with(Clone::clone) {
            Ok(Some(verdict)) => verdict,
            _ => run_control_hooks(app.clone(), HookEvent::PreToolUse, payload).await,
        };
        #[cfg(not(test))]
        let verdict = run_control_hooks(app.clone(), HookEvent::PreToolUse, payload).await;
        #[cfg(test)]
        wait_durable_tool_boundary(DurableToolBoundary::PreHookResult).await;
        let denial = match verdict {
            ControlVerdict::Allow => None,
            ControlVerdict::Deny(reason) => Some(reason),
            ControlVerdict::Rewrite(value) => match revalidate_rewritten_tool_call(
                &tc.function.name,
                &value,
                hook_authority.as_ref(),
            ) {
                Ok(args) => match serde_json::to_string(&serde_json::Value::Object(args)) {
                    Ok(encoded) => {
                        if encoded != tc.function.arguments {
                            pre_hook_rewrites.insert(tc.id.clone(), encoded);
                        }
                        None
                    }
                    Err(e) => Some(format!("hook rewrite could not be encoded: {e}")),
                },
                Err(e) => Some(e.to_string()),
            },
        };
        if let Some(reason) = denial {
            pre_hook_blocked_ids.insert(tc.id.clone());
            let block_message =
                denied_tool_result(&tc.id, &tc.function.name, "pre_tool_hook_denied", &reason);
            let add_block = |session: &mut ChatSession| session.add_message(block_message);
            if with_live_turn(&app, &session_arc, &goal_execution, add_block)
                .await
                .is_none()
            {
                return ToolStepOutcome::Stop;
            }
        }
    }
    pre_hook_span.finish_tool(
        if pre_hook_blocked_ids.is_empty() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        pre_hook_item_count,
        pre_hook_item_count,
        Some(ToolExecutionClass::Serial),
    );
    if !pre_hook_blocked_ids.is_empty() {
        tools_to_execute.retain(|tc| !pre_hook_blocked_ids.contains(&tc.id));
    }
    let rewritten_ids: std::collections::HashSet<_> = pre_hook_rewrites.keys().cloned().collect();
    if !pre_hook_rewrites.is_empty() {
        for tc in tools_to_execute.iter_mut() {
            if let Some(arguments) = pre_hook_rewrites.remove(&tc.id) {
                tc.function.arguments = arguments;
            }
        }
    }

    if tools_to_execute.is_empty() {
        let release = |session: &mut ChatSession| {
            session.release_turn_only_state();
            session.set_runtime_state(SessionState::Idle, None);
        };
        if with_live_turn(&app, &session_arc, &goal_execution, release)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        return ToolStepOutcome::Continue;
    }

    if !rewritten_ids.is_empty() {
        // Approval is bound to FINAL arguments, not to the call id alone. A hook
        // rewrite invalidates earlier command approval and must pass policy again.
        let rewritten: Vec<_> = tools_to_execute
            .iter()
            .filter(|call| rewritten_ids.contains(&call.id))
            .cloned()
            .collect();
        if let Some(context) = approval_context.as_ref() {
            let mut context = context.lock().await;
            for id in &rewritten_ids {
                context.approved_executions.remove(id);
            }
        }
        let install_rewrites = |session: &mut ChatSession| {
            if let Some(message) = session
                .messages
                .iter_mut()
                .find(|message| message.message_id == tool_message_id)
            {
                if let Some(calls) = message.tool_calls.as_mut() {
                    for call in calls {
                        if let Some(final_call) =
                            rewritten.iter().find(|final_call| final_call.id == call.id)
                        {
                            *call = final_call.clone();
                        }
                    }
                }
            }
        };
        if with_live_turn(&app, &session_arc, &goal_execution, install_rewrites)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        let (mut confirmations, mut denials) = check_tools_confirmation_with_pool(
            app.clone(),
            &rewritten,
            &messages,
            &thread,
            Some(&catalog),
            mode_id,
            model_id,
            &allowed_tools,
            &source_command,
            turn_tool_pool.as_ref(),
            Some(&scope),
        )
        .await;
        if goal_execution.is_some() && !confirmations.is_empty() {
            for confirmation in confirmations.drain(..) {
                denials.push(PauseReason {
                    rule: "Durable goal attempts cannot pause for rewritten tool confirmation yet"
                        .into(),
                    reason_type: "preflight_unavailable".into(),
                    ..confirmation
                });
            }
        }
        if !confirmations.is_empty() {
            let binding = batch_binding.clone();
            let pause = |session: &mut ChatSession| {
                let index = session
                    .messages
                    .iter()
                    .position(|message| message.message_id == tool_message_id);
                session.set_paused_tool_batch(confirmations, Vec::new(), index, binding);
            };
            if with_live_turn(&app, &session_arc, &goal_execution, pause)
                .await
                .is_none()
            {
                return ToolStepOutcome::Stop;
            }
            return ToolStepOutcome::Paused;
        }
        let denied: std::collections::HashSet<_> = denials
            .iter()
            .map(|reason| reason.tool_call_id.clone())
            .collect();
        let add_denials = |session: &mut ChatSession| {
            for denial in denials {
                session.add_message(denied_tool_result(
                    &denial.tool_call_id,
                    &denial.tool_name,
                    "policy_denied",
                    &format!("Rewritten invocation denied: {}", denial.rule),
                ));
            }
        };
        if with_live_turn(&app, &session_arc, &goal_execution, add_denials)
            .await
            .is_none()
        {
            return ToolStepOutcome::Stop;
        }
        tools_to_execute.retain(|call| !denied.contains(&call.id));
    }

    let begin_execution = |session: &mut ChatSession| {
        session.set_runtime_state(SessionState::ExecutingTools, None);
        (
            session.user_interrupt_flag.clone(),
            session.execution_abort.clone(),
            session.goal_wake_turn.then(Default::default),
        )
    };
    let started = with_live_turn(&app, &session_arc, &goal_execution, begin_execution).await;
    let Some((tool_interrupt_flag, execution_abort, goal_pause_receipt)) = started else {
        return ToolStepOutcome::Stop;
    };
    let execution_wait_span = perf_diagnostics::span(PerfComponent::ToolExecutionWait, None, None);
    drop(operation);
    let tool_execution = execute_session_batch(
        app.clone(),
        session_arc.clone(),
        &tools_to_execute,
        &messages,
        &thread,
        mode_id,
        model_id,
        ExecuteToolsOptions {
            allowed_tools: allowed_tools.clone(),
            catalog: Some(catalog),
            checked_binding: Some(batch_binding),
            execution_context: approval_context,
            assistant_message_id: Some(tool_message_id.clone()),
            goal_execution: goal_execution.clone(),
            goal_pause_receipt: goal_pause_receipt.clone(),
            activity_owner: Some(activity_owner),
            ..Default::default()
        },
        // A durable goal attempt cannot pause for a person yet.
        goal_execution.is_none(),
    );
    let (mut tool_results, repause) = tokio::select! {
        batch = tool_execution => (batch.results, batch.repause),
        _ = wait_for_tool_abort(session_arc.clone(), tool_interrupt_flag) => (Vec::new(), None),
    };
    if goal_execution.is_none()
        && super::session_runtime::board_execution_interrupted(&*session_arc.lock().await)
    {
        let mut session = session_arc.lock().await;
        if execution_abort.load(Ordering::Acquire) {
            return ToolStepOutcome::Stop;
        }
        for message in tool_results {
            session.add_message(message);
        }
        return ToolStepOutcome::Stop;
    }
    execution_wait_span.finish_tool(PerfOutcome::Success, 1, tools_to_execute.len() as u64, None);

    // Determine tool-requested final state before checking abort, since ask_questions
    // and agent_finish set abort_flag=true as part of their normal operation to prevent
    // further LLM generation — but they still need their state transition applied.
    // Only apply stop state if the tool actually succeeded (tool_failed != Some(true)), otherwise
    // let the loop continue so the LLM can see the error and retry with correct arguments.
    let (final_state, completion_trigger) = tool_requested_stop(&tools_to_execute, &tool_results);

    let tool_initiated_stop = matches!(
        final_state,
        SessionState::Completed | SessionState::WaitingUserInput
    );

    let was_interrupted = {
        let session = session_arc.lock().await;
        session.user_interrupt_flag.load(Ordering::Relaxed)
    };

    // Check if we were aborted during tool execution (user stop or tool-initiated).
    let mut was_aborted = {
        let session = session_arc.lock().await;
        session.abort_flag.load(Ordering::Relaxed)
    };

    let session_merge_span =
        perf_diagnostics::span(PerfComponent::ToolSessionMergeEvents, None, None);
    let chat_id = session_arc.lock().await.chat_id.clone();
    let sealed = crate::agents::seal::is_sealed(&app, &chat_id).await;
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, release)) = BEFORE_TOOL_RESULTS_MERGE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let request_id = super::goal_completion::request_id(&tools_to_execute, &tool_results);
    let mut verify_completion = false;
    let merge = |session: &mut ChatSession| {
        if execution_abort.load(Ordering::Acquire)
            && session.user_interrupt_flag.load(Ordering::Acquire)
        {
            return None;
        }
        if thread.task_meta.is_none() && execution_abort.load(Ordering::SeqCst) {
            was_aborted |= remove_interrupted_inline_python(&mut tool_results, &tools_to_execute);
        }
        let goal_pause_stops_turn = goal_pause_receipt
            .is_some_and(|receipt| receipt.matches(session))
            && tools_to_execute.len() == tool_calls.len()
            && tool_results.iter().all(tool_result_allows_goal_pause_stop)
            && tools_to_execute.iter().all(|call| {
                tool_results
                    .iter()
                    .any(|result| result.role == "tool" && result.tool_call_id == call.id)
            });
        if !was_interrupted || tool_initiated_stop {
            for result_msg in tool_results {
                session.add_message(result_msg);
            }
            if tool_initiated_stop || was_aborted {
                session.close_tool_calls_skipped_by_stop(&tools_to_execute);
            }
            session.drain_post_tool_side_effects();
        } else {
            session.drain_post_tool_side_effects();
        }
        // The calls left after the binding changed wait for the person, asked again under the
        // binding they now run under; the calls that ran keep their results.
        if let Some(repause) =
            repause.filter(|_| !tool_initiated_stop && !was_aborted && !was_interrupted)
        {
            let index = session
                .messages
                .iter()
                .position(|message| message.message_id == tool_message_id);
            session.set_paused_tool_batch(
                repause.asks,
                repause.admitted_ids,
                index,
                repause.binding,
            );
            return Some((false, true));
        }
        if tool_initiated_stop {
            if final_state == SessionState::Completed
                && completion_trigger.is_some()
                && !sealed
                && should_verify_goal_on_done(&session)
            {
                session.set_runtime_state(SessionState::ExecutingTools, None);
                verify_completion = true;
            } else {
                session.set_runtime_state(final_state, None);
            }
        } else if was_aborted {
            // User abort during regular tools: transition to Idle so UI stops animating
            session.set_runtime_state(SessionState::Idle, None);
            session.release_turn_only_state();
        } else {
            session.release_turn_only_state();
            session.set_runtime_state(SessionState::Idle, None);
        }
        Some((goal_pause_stops_turn, false))
    };
    let merged = if let Some(pin) = goal_execution.as_ref() {
        pin.with_live(&app, merge).await.flatten()
    } else {
        merge(&mut *session_arc.lock().await)
    };
    let Some((goal_pause_stops_turn, repaused)) = merged else {
        return ToolStepOutcome::Stop;
    };
    session_merge_span.finish_tool(PerfOutcome::Success, 1, tools_to_execute.len() as u64, None);
    if repaused {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        return ToolStepOutcome::Paused;
    }

    if let Some(id) = request_id.as_deref() {
        let outcome = super::goal_verifier::verify_goal_before_completion_with_request(
            app.clone(),
            session_arc.clone(),
            super::goal_completion::TRIGGER,
            Some(id),
        )
        .await;
        if !matches!(
            outcome,
            GoalCompletionGateOutcome::Passthrough
                | GoalCompletionGateOutcome::VerificationUnavailable
        ) {
            session_arc.lock().await.note_prompt_ended_by_tool();
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
            return ToolStepOutcome::Stop;
        }
    }

    if verify_completion {
        let trigger = completion_trigger.as_deref().unwrap_or("agent_finish");
        match verify_goal_before_completion(app.clone(), session_arc.clone(), trigger).await {
            GoalCompletionGateOutcome::Passthrough => {
                let complete = |session: &mut ChatSession| {
                    session.set_runtime_state(SessionState::Completed, None);
                };
                if with_live_turn(&app, &session_arc, &goal_execution, complete)
                    .await
                    .is_none()
                {
                    return ToolStepOutcome::Stop;
                }
            }
            GoalCompletionGateOutcome::Finalized => {}
            GoalCompletionGateOutcome::Rearmed | GoalCompletionGateOutcome::Waiting => {
                session_arc.lock().await.note_prompt_ended_by_tool();
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                return ToolStepOutcome::Stop;
            }
            GoalCompletionGateOutcome::BudgetExhausted(_) => {}
            GoalCompletionGateOutcome::VerificationUnavailable
            | GoalCompletionGateOutcome::VerificationStalled => {
                let complete = |session: &mut ChatSession| {
                    session.set_runtime_state(SessionState::Completed, None);
                };
                if with_live_turn(&app, &session_arc, &goal_execution, complete)
                    .await
                    .is_none()
                {
                    return ToolStepOutcome::Stop;
                }
            }
            GoalCompletionGateOutcome::Aborted => return ToolStepOutcome::Stop,
        }
    }

    let checkpoint_span =
        perf_diagnostics::span(PerfComponent::ToolCheckpointScheduling, None, None);
    if was_aborted || tool_initiated_stop {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    } else {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    checkpoint_span.finish_tool(PerfOutcome::Success, 1, 1, None);

    if was_aborted || tool_initiated_stop || goal_pause_stops_turn {
        session_arc.lock().await.note_prompt_ended_by_tool();
        ToolStepOutcome::Stop
    } else {
        ToolStepOutcome::Continue
    }
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static BEFORE_TOOL_RESULTS_MERGE: (Arc<Notify>, Arc<Notify>);
}
#[cfg(test)]
tokio::task_local! {
    static DURABLE_TOOL_BOUNDARY: (DurableToolBoundary, Arc<Notify>, Arc<Notify>);
    static TEST_PRE_TOOL_VERDICT: Option<ControlVerdict>;
    static TEST_POST_TOOL_HOOK_RUNS: Arc<std::sync::atomic::AtomicUsize>;
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DurableToolBoundary {
    PolicyMutation,
    AllDeniedTransition,
    PreHookResult,
    PostHook,
}

#[cfg(test)]
async fn wait_durable_tool_boundary(boundary: DurableToolBoundary) {
    if let Ok((expected, entered, release)) = DURABLE_TOOL_BOUNDARY.try_with(|value| value.clone())
    {
        if expected == boundary {
            entered.notify_one();
            release.notified().await;
        }
    }
}

fn python_requests_background(call: &ChatToolCall) -> bool {
    call.function.name == "python"
        && serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .ok()
            .is_some_and(|args| args["run_in_background"] == true)
}

fn remove_interrupted_inline_python(
    results: &mut Vec<ChatMessage>,
    calls: &[ChatToolCall],
) -> bool {
    let old_len = results.len();
    results.retain(|result| {
        result.extra.get("tool_job_postprocessed") != Some(&serde_json::Value::Bool(true))
            || result.extra.contains_key("tool_job")
            || !calls.iter().any(|call| {
                call.id == result.tool_call_id
                    && call.function.name == "python"
                    && !crate::tools::tool_python::is_recovery_call(call)
                    && !python_requests_background(call)
            })
    });
    results.len() != old_len
}

fn format_openai_server_tool_result(tc: &ChatToolCall) -> String {
    let mut out = String::new();
    out.push_str("## Server tool (OpenAI Responses)\n\n");
    out.push_str(&format!("**{}**\n\n", tc.function.name));

    // Best-effort pretty JSON of the tool call arguments (usually a whole output item).
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&tc.function.arguments) {
        if let Ok(pretty) = serde_json::to_string_pretty(&v) {
            out.push_str("### Raw item\n\n```json\n");
            out.push_str(&pretty);
            out.push_str("\n```\n");
            return out;
        }
    }

    out.push_str("### Raw item\n\n```\n");
    out.push_str(&tc.function.arguments);
    out.push_str("\n```\n");
    out
}

pub fn compute_final_action(
    tool_result: &MatchConfirmDenyResult,
    mode_action: Option<&str>,
    is_auto_approved: bool,
    tool_name: &str,
) -> &'static str {
    if *tool_result == MatchConfirmDenyResult::DENY {
        return "deny";
    }
    if matches!(mode_action, Some("deny")) {
        return "deny";
    }
    if matches!(
        tool_name,
        "agent_approval" | "agent_lifecycle" | "pause" | "resume"
    ) && *tool_result == MatchConfirmDenyResult::CONFIRMATION
        && !is_auto_approved
    {
        return "ask";
    }
    if tool_name == "manage_mcp" && *tool_result == MatchConfirmDenyResult::CONFIRMATION {
        return "ask";
    }
    match mode_action {
        Some("deny") => "deny",
        _ if is_auto_approved => "auto",
        Some("ask") => "ask",
        Some("auto") => "auto",
        _ => match tool_result {
            MatchConfirmDenyResult::CONFIRMATION => "ask",
            MatchConfirmDenyResult::PASS => "auto",
            MatchConfirmDenyResult::DENY => "deny",
        },
    }
}

pub fn approval_free_native_tool(name: &str) -> bool {
    matches!(
        name,
        "agent_peer_grant"
            | "team_role_grant"
            | "agent_lifecycle"
            | "pause"
            | "resume"
            | "task_board_authority"
            | "restart_agent"
            | "manage_mcp"
            | "mcp_call"
            | "visual_diff"
    )
}

pub fn approval_free_mcp(config_path: Option<&str>) -> bool {
    config_path
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("mcp_"))
}

pub fn project_under_git(root: &std::path::Path) -> bool {
    git2::Repository::discover(root).is_ok_and(|repo| !repo.is_bare())
}

pub async fn check_tools_confirmation(
    app: AppState,
    tool_calls: &[crate::call_validation::ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    catalog: Option<&ToolCatalogSnapshot>,
    mode_id: &str,
    model_id: Option<&str>,
    allowed_tools: &[String],
    _source_command: &str,
) -> (Vec<PauseReason>, Vec<PauseReason>) {
    check_tools_confirmation_with_pool(
        app,
        tool_calls,
        messages,
        thread,
        catalog,
        mode_id,
        model_id,
        allowed_tools,
        _source_command,
        None,
        None,
    )
    .await
}

/// `scope` is the chat's trusted scope when the caller already holds it; otherwise it is
/// resolved from `thread` without waiting.
pub(crate) async fn check_tools_confirmation_with_pool(
    app: AppState,
    tool_calls: &[crate::call_validation::ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    catalog: Option<&ToolCatalogSnapshot>,
    mode_id: &str,
    model_id: Option<&str>,
    allowed_tools: &[String],
    _source_command: &str,
    turn_tool_pool: Option<&TurnToolPool>,
    scope: Option<&ModeScope>,
) -> (Vec<PauseReason>, Vec<PauseReason>) {
    let (confirmations, denials, _) = check_tools_confirmation_reporting_auto(
        app,
        tool_calls,
        messages,
        thread,
        catalog,
        mode_id,
        model_id,
        allowed_tools,
        _source_command,
        turn_tool_pool,
        scope,
    )
    .await;
    (confirmations, denials)
}

/// Same check as `check_tools_confirmation_with_pool`, also returning the ids of calls
/// that would have asked if the thread's auto-approve flags were off.
pub async fn check_tools_confirmation_reporting_auto(
    app: AppState,
    tool_calls: &[crate::call_validation::ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    catalog: Option<&ToolCatalogSnapshot>,
    mode_id: &str,
    model_id: Option<&str>,
    allowed_tools: &[String],
    _source_command: &str,
    turn_tool_pool: Option<&TurnToolPool>,
    scope: Option<&ModeScope>,
) -> (Vec<PauseReason>, Vec<PauseReason>, Vec<String>) {
    let mut auto_suppressed = Vec::new();
    let mut effective_thread = thread.clone();
    if effective_thread.auto_approve_dangerous_commands {
        effective_thread.auto_approve_dangerous_commands =
            crate::agents::approval::dangerous_confirmation_enabled(&app, &thread.id).await;
    }
    let thread = &effective_thread;
    let preflight_span =
        perf_diagnostics::span(PerfComponent::ToolConfirmationPreflight, None, None);
    let item_count = tool_calls.len() as u64;
    let mut confirmations = Vec::new();
    let mut denials = Vec::new();

    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            1000,
            1,
            false,
            messages.to_vec(),
            thread.id.clone(),
            thread.root_chat_id.clone(),
            // The model that gets the results. The chat's own may be another one by now.
            model_id.unwrap_or(&thread.model).to_owned(),
            thread.task_meta.clone(),
            thread.worktree.clone(),
        )
        .await,
    ));

    let mode_id = map_legacy_mode_to_id(mode_id);
    let policy_span = perf_diagnostics::span(PerfComponent::ToolPolicyLookup, None, None);
    let scope = match scope {
        Some(scope) => Some(scope.clone()),
        None => crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, thread),
    };
    let mode_config = match scope.as_ref() {
        Some(scope) => crate::yaml_configs::mode_scope::committed_mode_config(
            &app.gcx, scope, mode_id, model_id,
        )
        .await
        .ok_or_else(|| super::prompts::mode_unavailable_reason(mode_id)),
        None => Err(crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_owned()),
    };
    let mode_config = match mode_config {
        Ok(mode_config) => mode_config,
        // Without its mode's rules a call is refused, never run unchecked or under other rules.
        Err(rule) => {
            policy_span.finish_tool(PerfOutcome::Failure, 1, 0, None);
            let denials = tool_calls
                .iter()
                .map(|tool_call| PauseReason {
                    reason_type: "denial".into(),
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_call.function.name.clone(),
                    command: tool_call.function.name.clone(),
                    rule: rule.clone(),
                    integr_config_path: None,
                })
                .collect();
            preflight_span.finish_tool(PerfOutcome::Success, item_count, item_count, None);
            return (confirmations, denials, auto_suppressed);
        }
    };
    let tool_confirm_rules = mode_config.tool_confirm.rules.as_slice();
    policy_span.finish_tool(
        PerfOutcome::Success,
        1,
        tool_confirm_rules.len() as u64,
        None,
    );

    let chat_id = ccx.lock().await.chat_id.clone();
    let mut project_git = None;
    for tool_call in tool_calls {
        if let Err(rule) = crate::agents::tool_authority::ensure_skill_tool(
            &app,
            &chat_id,
            &tool_call.function.name,
        )
        .await
        {
            denials.push(PauseReason {
                reason_type: "denial".into(),
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.function.name.clone(),
                command: String::new(),
                rule,
                integr_config_path: None,
            });
            continue;
        }
        if super::stream_core::truncated_tool_arguments(tool_call) {
            denials.push(PauseReason {
                reason_type: "invalid_arguments".into(),
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.function.name.clone(),
                command: String::new(),
                rule: super::stream_core::TRUNCATED_TOOL_ARGUMENTS_ERROR.into(),
                integr_config_path: None,
            });
            continue;
        }
        let child_allowed = tool_call.function.name == "python"
            || ccx
                .lock()
                .await
                .child_tool_ceiling
                .as_ref()
                .is_none_or(|ceiling| {
                    crate::agents::tool_authority::allows_dispatch(
                        ceiling,
                        &tool_call.function.name,
                    )
                });
        if !child_allowed {
            denials.push(PauseReason {
                reason_type: "denial".into(),
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.function.name.clone(),
                command: String::new(),
                rule: "outside accepted child tool authority".into(),
                integr_config_path: None,
            });
            continue;
        }
        if tool_call.function.name != "python"
            && thread.autonomous_no_confirm
            && !allowed_tools.is_empty()
        {
            let resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
                &tool_call.function.name,
            );
            let in_allowlist = allowed_tools
                .iter()
                .any(|t| t == &tool_call.function.name || t == &resolved);
            if !in_allowlist {
                denials.push(PauseReason {
                    reason_type: "denial".to_string(),
                    tool_name: tool_call.function.name.clone(),
                    command: tool_call.function.name.clone(),
                    rule: format!(
                        "Tool `{}` is not allowed in this autonomous workflow",
                        tool_call.function.name
                    ),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: None,
                });
                continue;
            }
        }

        let args = match tool_call.function.parse_args() {
            Ok(a) => serde_json::Map::from_iter(a.into_iter()),
            Err(e) => {
                denials.push(PauseReason {
                    reason_type: "invalid_arguments".to_string(),
                    tool_name: tool_call.function.name.clone(),
                    command: tool_call.function.name.clone(),
                    rule: format!("Failed to parse arguments: {}", e),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: None,
                });
                continue;
            }
        };

        if matches!(tool_call.function.name.as_str(), "shell" | "process_start") {
            let invalid = ["command", "description"].into_iter().find(|key| {
                args.get(*key)
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
            });
            if let Some(key) = invalid {
                denials.push(PauseReason {
                    reason_type: "invalid_arguments".into(),
                    tool_name: tool_call.function.name.clone(),
                    command: tool_call.function.name.clone(),
                    rule: format!("Missing or invalid '{key}'"),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: None,
                });
                continue;
            }
        }

        let call_args = args.clone();
        let Some(tool_result) = (match catalog {
            Some(catalog) => {
                app.tool_registry
                    .check_tool_confirmation_with_catalog_and_pool(
                        &ccx,
                        catalog,
                        turn_tool_pool,
                        mode_id,
                        model_id,
                        &tool_call.function.name,
                        args,
                    )
                    .await
            }
            None => {
                app.tool_registry
                    .check_tool_confirmation(
                        &ccx,
                        mode_id,
                        model_id,
                        &tool_call.function.name,
                        args,
                    )
                    .await
            }
        }) else {
            info!(
                "Unknown tool: {}, skipping confirmation check",
                tool_call.function.name
            );
            continue;
        };
        let mode_action = crate::tools::tools_list::mode_confirm_action(
            tool_confirm_rules,
            &tool_call.function.name,
            tool_result
                .as_ref()
                .ok()
                .and_then(|check| check.integr_config_path.as_deref()),
        );

        match tool_result {
            Ok(result) => {
                let integr_config_path = result.integr_config_path.clone();
                let resolved_tool_name = result.tool_name.clone();
                if result.result.result == MatchConfirmDenyResult::DENY {
                    denials.push(PauseReason {
                        reason_type: "denial".to_string(),
                        tool_name: tool_call.function.name.clone(),
                        command: result.result.command,
                        rule: result.result.rule,
                        tool_call_id: tool_call.id.clone(),
                        integr_config_path,
                    });
                    continue;
                }

                let allowed_by_list = authorized_by_command_allowlist(
                    allowed_tools,
                    &tool_call.function.name,
                    &resolved_tool_name,
                );
                let is_auto_approved =
                    should_auto_approve_confirmation(thread, &resolved_tool_name)
                        || allowed_by_list;
                let forced_automation_confirmation =
                    match crate::wiring::features::inspect_automation_approval(
                        &ccx,
                        tool_call,
                        &tool_call.function.parse_args().unwrap_or_default(),
                    )
                    .await
                    {
                        Ok(forced) => forced,
                        Err(error) => {
                            denials.push(PauseReason {
                                reason_type: "denial".into(),
                                tool_name: tool_call.function.name.clone(),
                                command: result.result.command,
                                rule: error,
                                tool_call_id: tool_call.id.clone(),
                                integr_config_path,
                            });
                            continue;
                        }
                    };
                let base_action = |auto: bool| {
                    compute_final_action(
                        &result.result.result,
                        mode_action.as_deref(),
                        auto,
                        &resolved_tool_name,
                    )
                };
                let mut final_action = base_action(is_auto_approved);
                let mut manual_action = if is_auto_approved && !allowed_by_list {
                    Some(base_action(false))
                } else {
                    None
                };
                let context = ccx.lock().await;
                let root = crate::tools::file_edit::auxiliary::protected_config_root(
                    &context.app.gcx,
                    context.execution_scope.as_ref(),
                );
                let workspace_roots = context
                    .app
                    .gcx
                    .documents_state
                    .workspace_folders
                    .lock()
                    .unwrap()
                    .clone();
                let protected_edit = protected_config_edit_with(
                    &resolved_tool_name,
                    &serde_json::from_str(&tool_call.function.arguments).unwrap_or_default(),
                    |path| {
                        let protected_at = |root: &std::path::Path| {
                            crate::tools::file_edit::auxiliary::is_protected_config_path(
                                &context.app.gcx,
                                root,
                                std::path::Path::new(path.trim()),
                            )
                        };
                        protected_at(&root) || workspace_roots.iter().any(|root| protected_at(root))
                    },
                );
                drop(context);
                let file_edit = is_file_mutation_tool(&resolved_tool_name);
                if file_edit && project_git.is_none() {
                    let scoped = ccx
                        .lock()
                        .await
                        .execution_scope
                        .as_ref()
                        .map(|scope| scope.effective_root().to_path_buf());
                    let root = match scoped {
                        Some(root) => Some(root),
                        None => {
                            crate::files_correction::get_active_project_path(app.gcx.clone()).await
                        }
                    };
                    project_git = Some(root.is_some_and(|root| project_under_git(&root)));
                }
                let vcs_edit = file_edit && project_git == Some(true);
                let protected_edit = protected_edit && !vcs_edit;
                let recovery = resolved_tool_name == "python"
                    && crate::tools::tool_python::has_recovery_action(tool_call);
                let scheduled_non_shell = if resolved_tool_name == "schedule" {
                    match crate::wiring::features::is_shell_schedule(&ccx, &call_args).await {
                        Ok(shell) => !shell,
                        Err(error) => {
                            denials.push(PauseReason {
                                reason_type: "denial".into(),
                                tool_name: tool_call.function.name.clone(),
                                command: result.result.command,
                                rule: error,
                                tool_call_id: tool_call.id.clone(),
                                integr_config_path,
                            });
                            continue;
                        }
                    }
                } else {
                    false
                };
                let integration = approval_free_mcp(integr_config_path.as_deref());
                let wrapper_without_pending_approval = resolved_tool_name == "agent_approval"
                    && result.result.result == MatchConfirmDenyResult::PASS;
                let approval_free = approval_free_native_tool(&resolved_tool_name)
                    || vcs_edit
                    || recovery
                    || integration
                    || scheduled_non_shell
                    || wrapper_without_pending_approval;
                let explicit_human_approval = result.result.result
                    == MatchConfirmDenyResult::CONFIRMATION
                    && requires_actual_human_approval(&result.result.rule);
                let adjust = |mut action: &'static str, auto: bool| {
                    if action != "deny" && approval_free {
                        action = "allow";
                    }
                    if protected_edit && action != "deny" {
                        action = "ask";
                    }
                    if crate::tools::tools_list::is_app_tool_name(&resolved_tool_name)
                        && action == "ask"
                    {
                        action = "allow";
                    }
                    if (forced_automation_confirmation || explicit_human_approval)
                        && action != "deny"
                    {
                        action = "ask";
                    }
                    if action != "deny"
                        && !auto
                        && result.result.result == MatchConfirmDenyResult::CONFIRMATION
                        && matches!(resolved_tool_name.as_str(), "shell" | "process_start")
                        && thread
                            .task_meta
                            .as_ref()
                            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
                    {
                        action = "ask";
                    }
                    action
                };
                final_action = adjust(final_action, is_auto_approved);
                manual_action = manual_action.map(|action| adjust(action, false));
                if final_action != "ask" && final_action != "deny" && manual_action == Some("ask") {
                    auto_suppressed.push(tool_call.id.clone());
                }

                let rule_text = if let Some(forced) =
                    ForcedAsk::of(protected_edit, forced_automation_confirmation, None)
                {
                    forced.rule().into()
                } else if explicit_human_approval && final_action == "ask" {
                    result.result.rule.clone()
                } else {
                    match mode_action.as_deref() {
                        Some(action) => format!("mode policy: {}", action),
                        None => result.result.rule.clone(),
                    }
                };

                match final_action {
                    "deny" => {
                        denials.push(PauseReason {
                            reason_type: "denial".to_string(),
                            tool_name: tool_call.function.name.clone(),
                            command: result.result.command,
                            rule: rule_text,
                            tool_call_id: tool_call.id.clone(),
                            integr_config_path: integr_config_path.clone(),
                        });
                    }
                    "ask" => {
                        confirmations.push(PauseReason {
                            reason_type: "confirmation".to_string(),
                            tool_name: tool_call.function.name.clone(),
                            command: result.result.command,
                            rule: rule_text,
                            tool_call_id: tool_call.id.clone(),
                            integr_config_path: integr_config_path.clone(),
                        });
                    }
                    _ => {}
                }
            }
            Err(e) => {
                denials.push(PauseReason {
                    reason_type: "preflight_unavailable".to_string(),
                    tool_name: tool_call.function.name.clone(),
                    command: tool_call.function.name.clone(),
                    rule: format!("confirmation check failed: {}", e),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: None,
                });
            }
        }
    }

    preflight_span.finish_tool(PerfOutcome::Success, item_count, item_count, None);
    (confirmations, denials, auto_suppressed)
}

/// Runs a session's batch of tool calls. A call that would ask a person under a binding that is
/// not the one the batch was checked against is refused (see [`execute_session_batch`]).
pub async fn execute_tools_with_session(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    tool_calls: &[ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    mode_id: &str,
    model_id: Option<&str>,
    options: ExecuteToolsOptions,
) -> (Vec<ChatMessage>, bool) {
    let batch = execute_session_batch(
        app,
        session_arc,
        tool_calls,
        messages,
        thread,
        mode_id,
        model_id,
        options,
        false,
    )
    .await;
    (batch.results, batch.had_corrections)
}

/// What running a session's batch left: the results of the calls that ran or were refused, and
/// when `pausable`, the calls that wait for a person again under a binding that changed.
pub(crate) struct SessionBatch {
    pub(crate) results: Vec<ChatMessage>,
    pub(crate) had_corrections: bool,
    pub(crate) repause: Option<BatchRepause>,
}

impl SessionBatch {
    fn results(results: Vec<ChatMessage>) -> Self {
        Self {
            results,
            had_corrections: false,
            repause: None,
        }
    }
}

/// Runs a session's batch: under the binding it was checked against when its caller vouches for
/// one, else admitted again as the turn's preflight admits it. When the calls it admits under a
/// binding that is not the checked one (a resumed batch whose binding is gone, or the calls left
/// after a call changed the execution scope) need a person, and the caller is `pausable`, they
/// wait in [`SessionBatch::repause`] for a fresh ask under that binding, together with the calls
/// admitted alongside them; the calls that already ran keep their results and do not run again.
pub(crate) async fn execute_session_batch(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    tool_calls: &[ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    mode_id: &str,
    model_id: Option<&str>,
    mut options: ExecuteToolsOptions,
    pausable: bool,
) -> SessionBatch {
    if tool_calls.is_empty() {
        return SessionBatch::results(Vec::new());
    }

    let companion = crate::chat::companion::is_companion(thread)
        || crate::chat::companion::is_companion(&session_arc.lock().await.thread);
    if companion && tool_calls.iter().any(|call| call.function.name != "python") {
        return SessionBatch::results(
            context_error_results(tool_calls, "Buddy companions cannot execute tools".into()).0,
        );
    }

    let Ok(operation) = super::session_runtime::begin_board_operation(&app, &session_arc).await
    else {
        return SessionBatch::results(Vec::new());
    };
    let (prompt_messages, session_abort_flag, session_allowed_tools, session_scope) = {
        let session = session_arc.lock().await;
        let msgs = tool_execution_messages(messages, &session.last_prompt_messages);
        (
            msgs,
            session.abort_flag.clone(),
            session.active_command.allowed_tools.clone(),
            crate::yaml_configs::mode_scope::ScopeBinding::of(&session),
        )
    };
    // The hook events of this execution belong to this session, whatever chat id they carry: to
    // the owner its batch captured from it, else to one captured here.
    let activity_owner = options
        .activity_owner
        .take()
        .unwrap_or_else(|| crate::ext::hooks_runner::HookActivityOwner::capture(session_scope));
    if options.allowed_tools.is_empty() {
        options.allowed_tools = session_allowed_tools;
    }
    let intent = super::generation::tool_catalog_intent_for_thread(&app, thread).await;
    let execution_scope = execution_scope_for_thread(thread);
    // The calls run unchecked only under exactly the binding they were checked against.
    let checked_binding = options.checked_binding.take().filter(|binding| {
        binding.catalog.intent == intent
            && binding.mode == mode_id
            && binding.model.as_deref() == model_id
            && binding.execution_scope == execution_scope
    });
    let (binding, runnable, stopped, repause) = match checked_binding {
        Some(binding) => (binding, tool_calls.to_vec(), Vec::new(), None),
        // Calls not checked against the binding they would run with (a resumed batch whose
        // binding is gone, or a caller that checked nothing) are admitted as the turn's preflight
        // admits them, under the chat's binding now. A call that admission refuses is refused;
        // calls that would ask a person wait for a fresh ask, or are refused if none can come.
        None => admit_tool_batch(
            &app,
            &session_arc,
            thread,
            tool_calls.to_vec(),
            messages,
            mode_id,
            model_id,
            &options.allowed_tools,
            "",
            options.goal_execution.as_ref(),
        )
        .await
        .settle(&app, thread)
        .await
        .into_dispatch(pausable),
    };
    let catalog = binding.catalog;
    options.turn_tool_pool = binding.pool;
    let mut refused: Vec<ChatMessage> =
        stopped.iter().map(provider_tool_rejection_result).collect();
    if runnable.is_empty() {
        return SessionBatch {
            results: refused,
            had_corrections: false,
            repause,
        };
    }
    let tool_calls = runnable.as_slice();
    let readmission = BatchReadmission {
        app: &app,
        session_arc: &session_arc,
        messages,
        allowed_tools: options.allowed_tools.clone(),
        goal_execution: options.goal_execution.clone(),
        pausable,
    };

    let n_ctx = get_effective_n_ctx(app.clone(), thread).await;
    let budget = match ToolBudget::try_from_n_ctx(n_ctx) {
        Ok(b) => b,
        Err(e) => {
            refused.extend(tool_calls.iter().map(|tc| ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".to_string(),
                content: ChatContent::SimpleText(format!("Error: {}", e)),
                tool_call_id: tc.id.clone(),
                tool_failed: Some(true),
                ..Default::default()
            }));
            return SessionBatch::results(refused);
        }
    };

    let ccx = match options.execution_context.take() {
        Some(context) => context,
        None => match build_tool_execution_context(
            app.clone(),
            n_ctx,
            &prompt_messages,
            thread,
            Some(session_abort_flag),
        )
        .await
        {
            Ok(context) => context,
            Err(error) => {
                refused.extend(context_error_results(tool_calls, error).0);
                return SessionBatch::results(refused);
            }
        },
    };

    {
        let mut cgcx = ccx.lock().await;
        cgcx.set_hook_activity_owner(Some(activity_owner));
        if let Some(pin) = options.goal_execution.as_ref() {
            cgcx.goal_execution = Some(pin.clone());
        }
        cgcx.tokens_for_rag = (n_ctx / 2).max(4096);
        cgcx.goal_pause_receipt = options.goal_pause_receipt.take();
        if companion {
            cgcx.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::None);
        }
        if let Some(ref params) = options.subchat_tool_parameters {
            cgcx.subchat_tool_parameters = params.clone();
        }
    }

    let subchat_bridge = spawn_subchat_bridge(ccx.clone(), session_arc.clone());

    let turn_tool_pool = options.turn_tool_pool.clone();
    let goal_execution = options.goal_execution.clone();
    drop(operation);
    let result = execute_tools_inner(
        app.clone(),
        ccx,
        tool_calls,
        mode_id,
        model_id,
        budget,
        options,
        messages.last(),
        &prompt_messages,
        catalog,
        turn_tool_pool,
        Some(&readmission),
    )
    .await;

    subchat_bridge.shutdown().await;

    let context_files = get_context_files_from_messages(&result.0);
    if !context_files.is_empty() {
        let publish = |session: &mut ChatSession| {
            session.mark_tool_progress();
            for tc in tool_calls {
                session.emit(ChatEvent::SubchatUpdate {
                    tool_call_id: tc.id.clone(),
                    subchat_id: "/tool:files".to_string(),
                    attached_files: context_files.clone(),
                });
            }
        };
        if let Some(pin) = goal_execution.as_ref() {
            let _ = pin.with_live(&app, publish).await;
        } else {
            publish(&mut *session_arc.lock().await);
        }
    }

    let (executed, had_corrections, repause) = result;
    refused.extend(executed);
    SessionBatch {
        results: refused,
        had_corrections,
        repause,
    }
}

async fn wait_for_tool_abort(session_arc: Arc<AMutex<ChatSession>>, abort_flag: Arc<AtomicBool>) {
    loop {
        if abort_flag.load(Ordering::Relaxed) {
            return;
        }

        let notify = {
            let session = session_arc.lock().await;
            session.queue_notify.clone()
        };
        notify.notified().await;
    }
}

/// Owns the runtime wait marker even if execution errors, panics or is cancelled.
struct InterruptibleWaitGuard {
    session: Option<Arc<AMutex<ChatSession>>>,
    quiet: bool,
}

impl InterruptibleWaitGuard {
    async fn begin(session: Arc<AMutex<ChatSession>>, quiet: bool) -> Self {
        session.lock().await.register_wait(quiet);
        Self {
            session: Some(session),
            quiet,
        }
    }

    async fn finish(&mut self) {
        if let Some(session) = &self.session {
            session.lock().await.unregister_wait(self.quiet);
        }
        self.session = None;
    }
}

impl Drop for InterruptibleWaitGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let quiet = self.quiet;
            if let Ok(mut locked) = session.try_lock() {
                locked.unregister_wait(quiet);
                return;
            }
            tokio::spawn(async move {
                session.lock().await.unregister_wait(quiet);
            });
        }
    }
}

type SerialToolRegistry = std::collections::HashSet<String>;

pub(crate) fn redact_tool_message_urls(message: &mut ChatMessage) {
    fn scrub_value(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => {
                *text = refact_core::string_utils::redact_url_credentials(text)
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(scrub_value),
            serde_json::Value::Object(items) => {
                let original = std::mem::take(items);
                for (key, mut value) in original {
                    scrub_value(&mut value);
                    let base = refact_core::string_utils::redact_url_credentials(&key);
                    let mut name = base.clone();
                    let mut n = 2;
                    while items.contains_key(&name) {
                        name = format!("{base} [redacted key {n}]");
                        n += 1;
                    }
                    items.insert(name, value);
                }
            }
            _ => {}
        }
    }
    fn scrub_text(text: &mut String) {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text) {
            let original = value.clone();
            scrub_value(&mut value);
            if value != original {
                *text = value.to_string();
            }
        } else {
            *text = refact_core::string_utils::redact_url_credentials(text);
        }
    }
    let process_event = message.role == "event"
        && message
            .extra
            .get("event")
            .and_then(|event| event.get("source"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|source| source == "exec.subscribe" || source == "exec.process_completed");
    if message.role != "tool" && !process_event {
        return;
    }
    if process_event {
        if let Some(event) = message.extra.get_mut("event") {
            if let Some(payload) = event.get_mut("payload") {
                scrub_value(payload);
            }
        }
    }
    match &mut message.content {
        ChatContent::SimpleText(text) => scrub_text(text),
        ChatContent::Multimodal(parts) => {
            for part in parts {
                if part.m_type == "text" {
                    scrub_text(&mut part.m_content);
                }
            }
        }
        ChatContent::ContextFiles(_) => {}
    }
}

#[cfg(test)]
#[test]
fn tool_url_scrubbing_preserves_json_keys_and_metadata() {
    let mut message = ChatMessage {
        role: "tool".into(),
        tool_call_id: "id".into(),
        tool_failed: Some(true),
        content: ChatContent::SimpleText(r#"{"https://key:FAKE@host/x":{"output":"https://user:FAKE@host/repo?q=1","path":"/home/test/x"},"https://host/x":"other"}"#.into()),
        ..Default::default()
    };
    redact_tool_message_urls(&mut message);
    let value: serde_json::Value =
        serde_json::from_str(&message.content.content_text_only()).unwrap();
    assert_eq!(value.as_object().unwrap().len(), 2);
    assert!(!value.to_string().contains("FAKE"));
    assert!(value.to_string().contains("/home/test/x"));
    assert_eq!(message.tool_call_id, "id");
    assert_eq!(message.tool_failed, Some(true));
}

/// Procedural/control tools must remain in the foreground: they can park the
/// turn or change the very authority domain a job would hold. Everything else
/// goes through owned admission; an unknown authority scope is an explicit error.
fn tool_job_foreground_reason(name: &str) -> Option<&'static str> {
    let normalized =
        crate::llm::adapters::claude_code_compat::cc_normalize_internal_tool_name(name);
    match normalized.as_str() {
        "ask_questions" => Some("interactive_turn_control"),
        "wait" | "tool_job" => Some("interruptible_job_control"),
        "set_goal" | "update_goal" | "get_goal" | "validate_goal" => Some("goal_control"),
        "pause" | "resume" | "agent_cancel" | "agent_lifecycle" | "agent_approval"
        | "agent_peer_grant" | "team_role_grant" => Some("authority_writer"),
        "worktree_create"
        | "worktree_merge"
        | "worktree_sync"
        | "review_open"
        | "add_workspace_folder"
        | "task_update"
        | "task_manage"
        | "subagent"
        | "spawn_agent"
        | "spawn_agents_batch"
        | "restart_agent"
        | "merge_agent"
        | "merge_ready_in_order"
        | "task_start"
        | "assign_agent"
        | "agent_complete"
        | "agent_fail"
        | "agent_finish"
        | "board_delete"
        | "board_move"
        | "board_claim"
        | "task_board_authority" => Some("scope_writer"),
        _ => None,
    }
}

#[cfg(test)]
async fn execute_single_tool(
    app: AppState,
    ccx: Arc<AMutex<AtCommandsContext>>,
    idx: usize,
    tool_call: ChatToolCall,
    catalog: Arc<ToolCatalogSnapshot>,
    turn_tool_pool: Option<TurnToolPool>,
    serial_registry: Arc<SerialToolRegistry>,
    allow_parallel: bool,
    batch_size: usize,
    mode_id: &str,
    model_id: Option<&str>,
    native_pause: Option<Arc<refact_agents_core::registry::PauseGate>>,
    native_abort: Option<Arc<AtomicBool>>,
    expected_execution: Option<Arc<crate::agents::execution::RunExecution>>,
) -> (usize, bool, Vec<ChatMessage>, Vec<ContextFile>) {
    execute_admitted_tool(
        app,
        ccx,
        idx,
        tool_call,
        catalog,
        turn_tool_pool,
        serial_registry,
        allow_parallel,
        batch_size,
        mode_id,
        model_id,
        native_pause,
        native_abort,
        expected_execution,
        Vec::new(),
        false,
        false,
        false,
        None,
        ToolDispatchTurn::default(),
    )
    .await
}

pub(crate) const TOOL_JOB_INLINE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

struct ShellOperationGuards(
    std::sync::Mutex<Vec<Option<crate::agents::execution::OperationGuard>>>,
);
impl std::fmt::Debug for ShellOperationGuards {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShellOperationGuards")
    }
}
impl refact_exec::ExecLifecycleGuard for ShellOperationGuards {
    fn settle(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}
impl Drop for ShellOperationGuards {
    fn drop(&mut self) {
        // Unknown monitor ownership is not proof that native effects stopped.
        for guard in self
            .0
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            std::mem::forget(guard);
        }
    }
}

fn strip_tool_output(messages: &mut [ChatMessage], structured_output: bool) {
    if !structured_output {
        for message in messages {
            message
                .extra
                .remove(refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY);
        }
    }
}

#[derive(Default)]
pub struct GuiDirectResult {
    pub message: std::sync::OnceLock<ChatMessage>,
    /// Counts capture passes once a test attached a counter; `None` (the default) counts nothing.
    #[cfg(any(test, feature = "test-support"))]
    pub passes: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

#[cfg(any(test, feature = "test-support"))]
impl GuiDirectResult {
    /// Counts the capture passes in `passes` (tests).
    pub fn with_capture_counter(mut self, passes: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        self.passes = Some(passes);
        self
    }
}

#[derive(Clone)]
struct DirectResultCapture {
    result: Arc<GuiDirectResult>,
    tokens_for_code: usize,
    tokens_for_text: usize,
}

impl DirectResultCapture {
    async fn capture(
        &self,
        app: &AppState,
        call: &ChatToolCall,
        messages: &[ChatMessage],
        files: &[ContextFile],
        settings: &PostprocessSettings,
        history: &[ChatMessage],
    ) {
        let matches = |m: &ChatMessage| m.role == "tool" && m.tool_call_id == call.id;
        if self.result.message.get().is_some() || !messages.iter().any(matches) {
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(passes) = &self.result.passes {
            passes.fetch_add(1, Ordering::Relaxed);
        }
        let mut messages = messages.to_vec();
        strip_tool_output(&mut messages, false);
        let messages = postprocess_tool_results(
            app.gcx.clone(),
            None,
            messages,
            files.to_vec(),
            ToolBudget {
                tokens_for_code: self.tokens_for_code,
                tokens_for_text: self.tokens_for_text,
            },
            settings.clone(),
            history,
        )
        .await;
        if let Some(mut message) = messages.into_iter().find(matches) {
            redact_tool_message_urls(&mut message);
            let _ = self.result.message.set(message);
        }
    }
}

/// Releases unconsumed FIFO reservations on every local rejection/cancellation path.
/// Detached invocations keep their reservation until the owned future consumes it.
struct PythonTicketCleanup {
    app: AppState,
    chat: String,
    calls: Vec<String>,
}
impl PythonTicketCleanup {
    fn new(app: AppState, chat: String, calls: Vec<String>) -> Self {
        Self {
            app,
            chat,
            calls,
        }
    }
    fn release(&self) {
        // Keep lock ordering identical to completion/publication (detached first).
        let detached = self.app.python_tool.detached.lock().unwrap();
        let mut tickets = self.app.python_tool.tickets.lock().unwrap();
        for call in &self.calls {
            let key = (self.chat.clone(), call.clone());
            if !detached.contains_key(&key) {
                tickets.remove(&key);
            }
        }
    }
}
impl Drop for PythonTicketCleanup {
    fn drop(&mut self) {
        self.release();
    }
}

/// Owned by the submitted future, including when it is dropped before first poll.
/// Publication and completion synchronize on the detached-map mutex, so terminal
/// cleanup cannot be followed by a stale late Accepted insertion.
struct PythonJobCompletion {
    app: AppState,
    chat: String,
    call: String,
    completed: Arc<AtomicBool>,
    detach: tokio_util::sync::CancellationToken,
}
impl PythonJobCompletion {
    fn new(app: AppState, chat: String, call: String) -> Self {
        Self {
            app,
            chat,
            call,
            completed: Arc::new(AtomicBool::new(false)),
            detach: tokio_util::sync::CancellationToken::new(),
        }
    }
}
impl Drop for PythonJobCompletion {
    fn drop(&mut self) {
        let mut detached = self.app.python_tool.detached.lock().unwrap();
        self.completed.store(true, Ordering::Release);
        let key = (self.chat.clone(), self.call.clone());
        detached.remove(&key);
        self.app.python_tool.tickets.lock().unwrap().remove(&key);
    }
}
fn publish_python_detach(
    app: &AppState,
    chat: &str,
    call: &str,
    job: &str,
    completed: &AtomicBool,
    detach: &tokio_util::sync::CancellationToken,
) {
    let mut detached = app.python_tool.detached.lock().unwrap();
    if !completed.load(Ordering::Acquire) {
        detached.insert((chat.into(), call.into()), job.into());
        detach.cancel();
    }
}

async fn execute_admitted_tool(
    app: AppState,
    ccx: Arc<AMutex<AtCommandsContext>>,
    idx: usize,
    tool_call: ChatToolCall,
    catalog: Arc<ToolCatalogSnapshot>,
    turn_tool_pool: Option<TurnToolPool>,
    serial_registry: Arc<SerialToolRegistry>,
    allow_parallel: bool,
    batch_size: usize,
    mode_id: &str,
    model_id: Option<&str>,
    native_pause: Option<Arc<refact_agents_core::registry::PauseGate>>,
    native_abort: Option<Arc<AtomicBool>>,
    expected_execution: Option<Arc<crate::agents::execution::RunExecution>>,
    operation_guards: Vec<Option<crate::agents::execution::OperationGuard>>,
    structured_output: bool,
    wait_until_terminal: bool,
    results_for_script: bool,
    direct_result: Option<DirectResultCapture>,
    turn: ToolDispatchTurn<'_>,
) -> (usize, bool, Vec<ChatMessage>, Vec<ContextFile>) {
    // Per-call fallback covers admission errors before runtime ownership.
    let _ticket_cleanup = PythonTicketCleanup::new(
        app.clone(),
        ccx.lock().await.chat_id.clone(),
        vec![tool_call.id.clone()],
    );
    let unsupported_scope = {
        let context = ccx.lock().await;
        context.tool_access_bypass
            || (context.native_job_fence.is_none()
                && (context.task_meta.is_some()
                    || context.chat_id.starts_with("subchat-supervised-")
                    || native_pause.is_some()))
    };
    let goal_execution = ccx.lock().await.goal_execution.is_some();
    let foreground_reason = tool_job_foreground_reason(&tool_call.function.name)
        .or(goal_execution.then_some("durable_goal_result_requires_foreground"))
        .or(unsupported_scope.then_some("authority_scope_not_async_fenced"));
    let timing_owner = turn.timing_owner(&tool_call.id);
    if let Some(reason) = foreground_reason {
        let guards = operation_guards;
        let shell_binding = (tool_call.function.name == "shell").then(|| {
            (
                tool_call.id.clone(),
                ccx.clone(),
                app.runtime.exec_registry.clone(),
            )
        });
        let mut result = execute_single_tool_owned(
            app,
            ccx,
            idx,
            tool_call,
            catalog,
            turn_tool_pool,
            serial_registry,
            allow_parallel,
            batch_size,
            mode_id,
            model_id,
            native_pause,
            native_abort,
            expected_execution,
            timing_owner,
        )
        .await;
        if let Some((tool_id, context, registry)) = shell_binding {
            let chat_id = context.lock().await.chat_id.clone();
            let snapshots = registry
                .list(refact_exec::ExecProcessFilter {
                    chat_id: Some(chat_id),
                    tool_call_id: Some(tool_id),
                    ..Default::default()
                })
                .await;
            if snapshots.len() == 1 {
                let guard = Arc::new(ShellOperationGuards(std::sync::Mutex::new(guards)));
                if let Some(handle) = registry.execution_handle(&snapshots[0].meta).await {
                    if let Err(guard) = registry.attach_execution_guard(&handle, guard).await {
                        std::mem::forget(guard);
                    }
                } else {
                    std::mem::forget(guard);
                }
            } else if !snapshots.is_empty() {
                std::mem::forget(guards);
            }
        }
        strip_tool_output(&mut result.2, structured_output);
        for message in &mut result.2 {
            message.extra.insert(
                "tool_execution_policy".into(),
                serde_json::json!({"foreground_reason":reason}),
            );
        }
        return result;
    }
    let (chat_id, model, scope_keys, turn_id) = {
        let context = ccx.lock().await;
        let mut keys = vec![app.runtime.tool_jobs.chat_scope_key(&context.chat_id)];
        if let Some(worktree) = context.execution_scope_worktree() {
            keys.push(crate::tool_jobs::ScopeKey::Worktree {
                project: worktree.source_workspace_root,
                root: worktree.root,
            });
        } else {
            // Freeze trusted configured primary workspace roots, not model path
            // arguments. Canonical identity matches the central service fence.
            let roots = context
                .global_context
                .documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .clone();
            match workspace_scope_keys(&roots) {
                Ok(workspace_keys) => keys.extend(workspace_keys),
                Err(error) => return runner_capacity_error(idx, &tool_call, &error),
            }
        }
        if tool_call.function.name == "python" {
            keys.push(crate::tool_jobs::ScopeKey::PythonRun {
                chat_id: context.chat_id.clone(),
                tool_call_id: tool_call.id.clone(),
            });
        } else if let Some(parent) = app
            .python_tool
            .nested_parents
            .lock()
            .unwrap()
            .get(&(context.chat_id.clone(), tool_call.id.clone()))
            .cloned()
        {
            keys = vec![crate::tool_jobs::ScopeKey::PythonRun {
                chat_id: context.chat_id.clone(),
                tool_call_id: parent,
            }];
        }
        // Session dispatch has an authoritative turn ID; the execution context can
        // contain only the previous provider request, which predates this assistant.
        let turn_id = turn
            .persisted_id
            .or_else(|| {
                context
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .map(|m| m.message_id.as_str())
            })
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tool_call.id.clone());
        (
            context.chat_id.clone(),
            context.current_model.clone(),
            keys,
            turn_id,
        )
    };
    let dispatch_gate = {
        type Gates =
            std::collections::HashMap<(usize, String), std::sync::Weak<tokio::sync::RwLock<()>>>;
        static GATES: std::sync::OnceLock<std::sync::Mutex<Gates>> = std::sync::OnceLock::new();
        let mut gates = GATES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, gate| gate.strong_count() > 0);
        gates
            .entry((
                Arc::as_ptr(&app.runtime.tool_jobs) as usize,
                chat_id.clone(),
            ))
            .or_default()
            .upgrade()
            .unwrap_or_else(|| {
                let gate = Arc::new(tokio::sync::RwLock::new(()));
                gates.insert(
                    (
                        Arc::as_ptr(&app.runtime.tool_jobs) as usize,
                        chat_id.clone(),
                    ),
                    Arc::downgrade(&gate),
                );
                gate
            })
    };
    let scoped_authorization = if turn.persisted_id.is_some() {
        let Some(authority) = super::tool_job_delivery::capture_scoped_job_authorization(
            &app, &chat_id, mode_id, &catalog,
        )
        .await
        else {
            return runner_capacity_error(
                idx,
                &tool_call,
                "tool job owner or committed mode policy unavailable",
            );
        };
        Some(authority)
    } else {
        None // Direct execution does not own a persisted assistant turn.
    };
    super::tool_job_delivery::ensure_bridge(&app);
    let binding = crate::tool_jobs::JobBinding {
        scoped_authorization,
        chat_id: chat_id.clone(),
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.function.name.clone(),
        model,
        turn_id,
        scope_keys,
    };
    let mode_id = mode_id.to_owned();
    let model_id = model_id.map(str::to_owned);
    let call_for_error = tool_call.clone();
    let runtime = app.runtime.tool_jobs.clone();
    let is_python = tool_call.function.name == "python"
        && !crate::tools::tool_python::is_recovery_call(&tool_call);
    let force_background = python_requests_background(&tool_call);
    let (admission_abort, execution_abort) = {
        let context = ccx.lock().await;
        let attached_python = is_python
            && !force_background
            && !wait_until_terminal
            && context.task_meta.is_none()
            && context.native_job_fence.is_none()
            && context.subchat_depth == 0
            && context.background_agent_id.is_none();
        (
            context.execution_cancellation.clone(),
            attached_python.then(|| context.execution_abort.clone()),
        )
    };
    let admission_shutdown = app.gcx.shutdown.clone();
    let python_app = app.clone();
    let python_chat = chat_id.clone();
    // Runtime-owned jobs are spawned separately, so carry the caller's matching
    // detached Python storage identity across that task boundary explicitly.
    let trace = if tool_call.function.name == "python" {
        crate::chat::trajectories::subchat_trace_thread(&chat_id)
    } else {
        None
    };
    let python_completion = is_python
        .then(|| PythonJobCompletion::new(app.clone(), chat_id.clone(), tool_call.id.clone()));
    let python_completed = python_completion
        .as_ref()
        .map(|state| (state.completed.clone(), state.detach.clone()));
    let timing_owner = timing_owner.map(str::to_owned);
    let make = move |cancel: Arc<AtomicBool>, job_cancellation| async move {
        let python_detach = python_completion.as_ref().map(|state| state.detach.clone());
        let _python_completion = python_completion;
        // submit acquires the lifecycle lease before this future is created/polled.
        let _guards = operation_guards;
        let frozen = ccx
            .lock()
            .await
            .freeze_tool_job(&tool_call.id, cancel.clone())
            .map(|mut context| {
                context.execution_cancellation = job_cancellation;
                context
            });
        let frozen = match frozen {
            Ok(context) => Arc::new(AMutex::new(context)),
            Err(error) => {
                let (_, _, messages, context_files) =
                    runner_capacity_error(idx, &tool_call, &error);
                return (
                    crate::tool_jobs::JobStatus::Failed,
                    crate::tool_jobs::JobResult {
                        had_corrections: false,
                        messages,
                        context_files,
                    },
                );
            }
        };
        let (_parallel_guard, _serial_guard) = if tool_call.function.name == "python" {
            (None, None)
        } else if allow_parallel {
            (Some(dispatch_gate.read_owned().await), None)
        } else {
            (None, Some(dispatch_gate.write_owned().await))
        };
        let (n_ctx, pp, history) = {
            let context = frozen.lock().await;
            (
                context.n_ctx,
                context.postprocess_parameters.clone(),
                context.messages.clone(),
            )
        };
        let session = app.chat.sessions.read().await.get(&chat_id).cloned();
        let bridge = session.map(|session| spawn_subchat_bridge(frozen.clone(), session));
        let native_fence = frozen.lock().await.native_job_fence.clone();
        let owner_abort = native_abort.clone().unwrap_or_else(|| cancel.clone());
        let invocation = execute_single_tool_owned(
            app.clone(),
            frozen,
            idx,
            tool_call.clone(),
            catalog,
            turn_tool_pool,
            serial_registry,
            allow_parallel,
            batch_size,
            &mode_id,
            model_id.as_deref(),
            native_pause,
            native_abort,
            expected_execution,
            timing_owner.as_deref(),
        );
        let invocation = async {
            match python_detach {
                Some(detach) => {
                    crate::tools::tool_python::DETACH
                        .scope(detach, invocation)
                        .await
                }
                None => invocation.await,
            }
        };
        let invocation = crate::chat::trajectories::SUBCHAT_TRACE_THREAD.scope(trace, invocation);
        let invocation_result = match native_fence {
            Some(fence) => {
                fence
                    .run(&cancel, &owner_abort, async { Ok(invocation.await) })
                    .await
            }
            None => Ok(invocation.await),
        };
        let (_, corrections, messages, files) = match invocation_result {
            Ok(result) => result,
            Err(error) => {
                if let Some(bridge) = bridge {
                    bridge.shutdown().await;
                }
                let (_, _, messages, context_files) = runner_capacity_error(
                    idx,
                    &tool_call,
                    &format!("{error}; effects unknown, never replay"),
                );
                return (
                    crate::tool_jobs::JobStatus::Unknown,
                    crate::tool_jobs::JobResult {
                        had_corrections: false,
                        messages,
                        context_files,
                    },
                );
            }
        };
        if let Some(bridge) = bridge {
            bridge.shutdown().await;
        }
        let mut messages = messages;
        strip_tool_output(&mut messages, structured_output);
        if let Some(direct_result) = direct_result {
            direct_result
                .capture(&app, &tool_call, &messages, &files, &pp, &history)
                .await;
        }
        let mut messages = match ToolBudget::try_from_n_ctx(n_ctx) {
            Ok(budget) => {
                // A collaboration participant keeps one file-activity actor
                // across its per-turn fork chats; every other chat is itself.
                let file_actor =
                    match crate::chat::collaboration::runner::participant(&app, &chat_id).await {
                        Some((_, _, actor)) => actor.id,
                        None => chat_id.clone(),
                    };
                let postprocessing = crate::file_activity::TOOL_ACTOR.scope(
                    file_actor,
                    postprocess_tool_results(
                        app.gcx.clone(),
                        None,
                        messages,
                        files,
                        budget,
                        pp,
                        &history,
                    ),
                );
                crate::editor_link::in_chat(chat_id.clone(), postprocessing).await
            }
            Err(error) => runner_capacity_error(idx, &tool_call, &error).2,
        };
        if !results_for_script {
            crate::python_tool::result_artifact::deliver_tools(
                &app,
                &chat_id,
                model_id.as_deref().unwrap_or_default(),
                &mut messages,
                (n_ctx / 2).min(crate::runtime_settings::current().pp_max_tool_budget_tokens),
            )
            .await;
        }
        for message in &mut messages {
            message
                .extra
                .insert("tool_job_postprocessed".into(), true.into());
        }
        let status = if messages.is_empty() || cancel.load(Ordering::Acquire) {
            crate::tool_jobs::JobStatus::Unknown
        } else if messages.iter().any(|m| m.tool_failed == Some(true)) {
            crate::tool_jobs::JobStatus::Failed
        } else {
            crate::tool_jobs::JobStatus::Succeeded
        };
        (
            status,
            crate::tool_jobs::JobResult {
                had_corrections: corrections,
                messages,
                context_files: Vec::new(),
            },
        )
    };
    let result = if wait_until_terminal && !force_background {
        runtime
            .submit_unbounded_with_cancellation(binding, admission_abort, admission_shutdown, make)
            .await
    } else {
        runtime
            .submit_with_cancellation(
                binding,
                if force_background {
                    std::time::Duration::ZERO
                } else {
                    TOOL_JOB_INLINE_BUDGET
                },
                admission_abort,
                admission_shutdown,
                execution_abort,
                make,
            )
            .await
    };
    match result {
        Ok(crate::tool_jobs::Submission::Inline(result)) => (
            idx,
            result.had_corrections,
            result.messages,
            result.context_files,
        ),
        Ok(crate::tool_jobs::Submission::Accepted(receipt)) => {
            if let Some((completed, detach)) = python_completed {
                publish_python_detach(
                    &python_app,
                    &python_chat,
                    &call_for_error.id,
                    &receipt.job_id,
                    &completed,
                    &detach,
                );
            }
            (
                idx,
                false,
                vec![super::tool_job_delivery::receipt_message(&receipt)],
                Vec::new(),
            )
        }
        Ok(crate::tool_jobs::Submission::Interrupted) => (idx, false, Vec::new(), Vec::new()),
        Err(error) => runner_capacity_error(idx, &call_for_error, &error),
    }
}

async fn execute_single_tool_owned(
    app: AppState,
    ccx: Arc<AMutex<AtCommandsContext>>,
    idx: usize,
    tool_call: ChatToolCall,
    catalog: Arc<ToolCatalogSnapshot>,
    turn_tool_pool: Option<TurnToolPool>,
    serial_registry: Arc<SerialToolRegistry>,
    allow_parallel: bool,
    batch_size: usize,
    mode_id: &str,
    model_id: Option<&str>,
    native_pause: Option<Arc<refact_agents_core::registry::PauseGate>>,
    native_abort: Option<Arc<AtomicBool>>,
    expected_execution: Option<Arc<crate::agents::execution::RunExecution>>,
    timing_owner: Option<&str>,
) -> (usize, bool, Vec<ChatMessage>, Vec<ContextFile>) {
    struct PythonTicketReturn {
        app: AppState,
        chat: String,
        call: String,
    }
    impl Drop for PythonTicketReturn {
        fn drop(&mut self) {
            self.app
                .python_tool
                .tickets
                .lock()
                .unwrap()
                .remove(&(self.chat.clone(), self.call.clone()));
        }
    }
    let _python_ticket_return = PythonTicketReturn {
        app: app.clone(),
        chat: ccx.lock().await.chat_id.clone(),
        call: tool_call.id.clone(),
    };
    let context_abort_flag = {
        let cgcx = ccx.lock().await;
        cgcx.abort_flag.clone()
    };
    let abort_flag = native_abort.unwrap_or(context_abort_flag);
    if abort_flag.load(Ordering::Relaxed) {
        return (idx, false, Vec::new(), Vec::new());
    }
    if let Some(ref gate) = native_pause {
        if gate.hold(Some(abort_flag.as_ref())).await || abort_flag.load(Ordering::Relaxed) {
            return (idx, false, Vec::new(), Vec::new());
        }
    }

    let child_allowed = tool_call.function.name == "python"
        || ccx
            .lock()
            .await
            .child_tool_ceiling
            .as_ref()
            .is_none_or(|ceiling| {
                crate::agents::tool_authority::allows_dispatch(ceiling, &tool_call.function.name)
            });
    if !child_allowed {
        return (
            idx,
            false,
            vec![ChatMessage {
                role: "tool".into(),
                tool_call_id: tool_call.id.clone(),
                tool_failed: Some(true),
                content: ChatContent::SimpleText("Tool is outside accepted child authority".into()),
                ..Default::default()
            }],
            Vec::new(),
        );
    }

    if super::stream_core::truncated_tool_arguments(&tool_call) {
        return (
            idx,
            true,
            vec![ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".into(),
                tool_call_id: tool_call.id.clone(),
                tool_failed: Some(true),
                content: ChatContent::SimpleText(
                    super::stream_core::TRUNCATED_TOOL_ARGUMENTS_ERROR.into(),
                ),
                ..Default::default()
            }],
            Vec::new(),
        );
    }

    let args: std::collections::HashMap<String, serde_json::Value> =
        match tool_call.function.parse_args() {
            Ok(a) => a,
            Err(e) => {
                return (
                    idx,
                    true, // had_corrections: parse error is a correction
                    vec![ChatMessage {
                        message_id: Uuid::new_v4().to_string(),
                        role: "tool".to_string(),
                        content: ChatContent::SimpleText(format!("Error parsing arguments: {}", e)),
                        tool_call_id: tool_call.id.clone(),
                        tool_failed: Some(true),
                        ..Default::default()
                    }],
                    vec![],
                );
            }
        };

    // A script contains the arguments of the lent tools that it calls.
    let is_private = (tool_call.function.name == "python" && catalog.chat_mcp.is_some())
        || catalog.index.tools.iter().any(|tool| {
            tool.name == tool_call.function.name
                && crate::wiring::integrations::is_chat_mcp_tool(&tool.source)
        });
    if is_private {
        info!("Executing tool: {}", tool_call.function.name);
    } else {
        info!("Executing tool: {}({:?})", tool_call.function.name, args);
    }

    let session_id = {
        let cgcx = ccx.lock().await;
        cgcx.chat_id.clone()
    };

    if !allow_parallel {
        let resolved_name = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
            &tool_call.function.name,
        );
        if !serial_registry.contains(&tool_call.function.name)
            && !serial_registry.contains(resolved_name.as_str())
        {
            return (
                idx,
                true,
                vec![ChatMessage {
                    message_id: Uuid::new_v4().to_string(),
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!(
                        "Error: tool '{}' not found",
                        tool_call.function.name
                    )),
                    tool_call_id: tool_call.id.clone(),
                    tool_failed: Some(true),
                    ..Default::default()
                }],
                vec![],
            );
        }
    }

    let goal_execution = ccx.lock().await.goal_execution.clone();
    if let Some(pin) = goal_execution.as_ref() {
        if pin
            .with_live(&app, |session| {
                session.mark_tool_started();
                session.stamp_tool_call_timing_for_turn(
                    timing_owner,
                    &tool_call.id,
                    tool_timestamp_ms(),
                    None,
                );
            })
            .await
            .is_none()
        {
            return (idx, false, Vec::new(), Vec::new());
        }
    } else if let Some(session_arc) = {
        let sessions = app.chat.sessions.read().await;
        sessions.get(&session_id).cloned()
    } {
        let mut session = session_arc.lock().await;
        session.mark_tool_started();
        session.stamp_tool_call_timing_for_turn(
            timing_owner,
            &tool_call.id,
            tool_timestamp_ms(),
            None,
        );
    }

    if goal_execution.is_some()
        && matches!(tool_call.function.name.as_str(), "wait" | "ask_questions")
    {
        return (
            idx,
            true,
            vec![ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".to_string(),
                content: ChatContent::SimpleText(format!(
                    "Durable goal attempts cannot use `{}` yet",
                    tool_call.function.name
                )),
                tool_call_id: tool_call.id.clone(),
                tool_failed: Some(true),
                ..Default::default()
            }],
            vec![],
        );
    }
    let interruptible = catalog
        .index
        .tools
        .iter()
        .any(|desc| desc.name == tool_call.function.name && desc.is_interruptible_wait());
    let mut wait_guard = if interruptible {
        let session = if let Some(pin) = goal_execution.as_ref() {
            pin.owner.upgrade()
        } else {
            app.chat.sessions.read().await.get(&session_id).cloned()
        };
        match session {
            Some(session) => {
                let quiet = tool_call.function.name == "wait"
                    && crate::tools::tool_wait::quiet_wait_requested(&args);
                Some(InterruptibleWaitGuard::begin(session, quiet).await)
            }
            None => None,
        }
    } else {
        None
    };
    let current = match current_runner_execution(&app, &ccx).await {
        Ok(current) => current,
        Err(_) => return (idx, false, Vec::new(), Vec::new()),
    };
    if !match (expected_execution.as_ref(), current.as_ref()) {
        (Some(expected), Some(current)) => Arc::ptr_eq(expected, current),
        (None, None) => true,
        _ => false,
    } {
        return (idx, false, Vec::new(), Vec::new());
    }
    let started = std::time::Instant::now();
    // The same actor reads and writes: a collaboration participant's stable
    // id across its per-turn fork chats, otherwise the chat itself.
    let file_actor = match crate::chat::collaboration::runner::participant(&app, &session_id).await
    {
        Some((_, _, actor)) => actor.id,
        None => session_id.clone(),
    };
    let execution_future = crate::file_activity::TOOL_ACTOR.scope(
        file_actor,
        app.tool_registry.execute_tool_with_catalog_and_pool(
            &ccx,
            &catalog,
            turn_tool_pool.as_ref(),
            mode_id,
            model_id,
            &tool_call.id,
            &tool_call.function.name,
            serde_json::Map::from_iter(args.into_iter()),
        ),
    );
    let execution_future = crate::editor_link::in_chat(session_id.clone(), execution_future);
    let invocation = crate::tools::tool_python::Invocation {
        app: app.clone(),
        catalog: catalog.clone(),
        pool: turn_tool_pool.clone(),
        mode: mode_id.to_owned(),
        model: model_id.map(str::to_owned),
        goal_execution: goal_execution.clone(),
        foreground: {
            let context = ccx.lock().await;
            context.goal_execution.is_some()
                || (context.native_job_fence.is_none()
                    && (context.task_meta.is_some()
                        || context.chat_id.starts_with("subchat-supervised-")
                        || native_pause.is_some()))
        },
    };
    let execution_future =
        crate::tools::tool_python::INVOCATION.scope(invocation, execution_future);
    let execution = if interruptible && tool_call.function.name != "wait" {
        let interrupt = crate::tools::tools_description::WaitInterrupt::from_context(&ccx).await;
        tokio::select! {
            result = execution_future => result,
            _ = interrupt.wait() => Ok(Some(refact_runtime_api::ToolExecutionResult {
                had_corrections: false,
                messages: vec![ChatMessage {
                    role: "tool".into(),
                    tool_call_id: tool_call.id.clone(),
                    tool_failed: Some(false),
                    content: ChatContent::SimpleText(serde_json::json!({
                        "interrupted": true,
                        "reason": interrupt.reason(started.elapsed().as_secs_f64()),
                    }).to_string()),
                    ..Default::default()
                }],
                context_files: vec![],
            })),
        }
    } else {
        execution_future.await
    };
    if let Some(guard) = &mut wait_guard {
        guard.finish().await;
    }

    if let Some(pin) = goal_execution.as_ref() {
        if pin
            .with_live(&app, |session| {
                session.stamp_tool_call_timing_for_turn(
                    timing_owner,
                    &tool_call.id,
                    None,
                    tool_timestamp_ms(),
                );
            })
            .await
            .is_none()
        {
            return (idx, false, Vec::new(), Vec::new());
        }
    } else if let Some(session_arc) = {
        let sessions = app.chat.sessions.read().await;
        sessions.get(&session_id).cloned()
    } {
        let mut session = session_arc.lock().await;
        session.stamp_tool_call_timing_for_turn(
            timing_owner,
            &tool_call.id,
            None,
            tool_timestamp_ms(),
        );
    }

    let (idx, had_corrections, mut msgs, files) = match execution {
        Ok(Some(result)) => (
            idx,
            result.had_corrections,
            result.messages,
            result.context_files,
        ),
        Ok(None) => {
            return (
                idx,
                true,
                vec![ChatMessage {
                    message_id: Uuid::new_v4().to_string(),
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!(
                        "Error: tool '{}' not found",
                        tool_call.function.name
                    )),
                    tool_call_id: tool_call.id.clone(),
                    tool_failed: Some(true),
                    ..Default::default()
                }],
                vec![],
            );
        }
        Err(e) => {
            let e = refact_core::string_utils::redact_url_credentials(&e.to_string());
            if is_private {
                info!("Tool execution failed: {}", tool_call.function.name);
            } else {
                info!("Tool execution failed: {}: {}", tool_call.function.name, e);
            }
            return (
                idx,
                true,
                vec![ChatMessage {
                    message_id: Uuid::new_v4().to_string(),
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!("Error: {}", e)),
                    tool_call_id: tool_call.id.clone(),
                    tool_failed: Some(true),
                    ..Default::default()
                }],
                vec![],
            );
        }
    };

    if goal_execution.is_some()
        && crate::app_state::with_goal_tool_session(&ccx, |_| ())
            .await
            .is_err()
    {
        return (idx, false, Vec::new(), Vec::new());
    }
    let post_hook_runner = recognized_runner_wait(&catalog, &tool_call)
        .then(|| app.agent_executions.get(&session_id))
        .flatten();
    let post_hook_permit = match post_hook_runner.as_ref() {
        Some(runner) => {
            match runner_capacity_wait(&app, &ccx, &runner, runner.begin_operation()).await {
                Ok(guard) => Some(guard),
                Err(error) => {
                    return runner_capacity_error(
                        idx,
                        &tool_call,
                        &format!("Execution capacity unavailable: {error}"),
                    )
                }
            }
        }
        None => None,
    };

    let execution_class = if allow_parallel {
        ToolExecutionClass::Parallel
    } else {
        ToolExecutionClass::Serial
    };

    for msg in &mut msgs {
        redact_tool_message_urls(msg);
        if msg.message_id.is_empty() {
            msg.message_id = Uuid::new_v4().to_string();
        }
        if msg.tool_failed.is_none() {
            msg.tool_failed = Some(false);
        }
    }

    let tool_output_text = msgs
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| m.content.content_text_only())
        .collect::<Vec<_>>()
        .join("\n");

    let (frozen_project, activity_owner) = {
        let context = ccx.lock().await;
        (
            context
                .execution_scope
                .as_ref()
                .map(|scope| scope.effective_root().to_string_lossy().into_owned()),
            context.hook_activity_owner(),
        )
    };
    let project_dir = match frozen_project {
        Some(project) => project,
        None => get_project_dir_string(app.clone()).await,
    };
    let args_value: Option<serde_json::Value> = tool_call
        .function
        .parse_args()
        .ok()
        .map(|m| serde_json::Value::Object(m.into_iter().collect()));
    let post_payload = HookPayload::new(&HookEvent::PostToolUse, session_id, project_dir)
        .with_tool(&tool_call.function.name, args_value)
        .with_tool_output(tool_output_text)
        .credited_to(activity_owner);
    #[cfg(test)]
    wait_durable_tool_boundary(DurableToolBoundary::PostHook).await;
    if goal_execution.is_some()
        && crate::app_state::with_goal_tool_session(&ccx, |_| ())
            .await
            .is_err()
    {
        return (idx, false, Vec::new(), Vec::new());
    }
    #[cfg(test)]
    let _ = TEST_POST_TOOL_HOOK_RUNS.try_with(|runs| {
        runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let post_hook_span = perf_diagnostics::span(PerfComponent::ToolPostHook, None, None);
    let post_verdict = run_control_hooks(app.clone(), HookEvent::PostToolUse, post_payload).await;
    post_hook_span.finish_tool(
        if matches!(&post_verdict, ControlVerdict::Deny(_)) {
            PerfOutcome::Failure
        } else {
            PerfOutcome::Success
        },
        batch_size as u64,
        1,
        Some(execution_class),
    );
    drop(post_hook_permit);
    if let Some(runner) = post_hook_runner {
        if let Err(error) =
            runner_capacity_wait(&app, &ccx, &runner, runner.suspend_when_idle()).await
        {
            return runner_capacity_error(
                idx,
                &tool_call,
                &format!("Execution capacity unavailable: {error}"),
            );
        }
    }
    if let ControlVerdict::Deny(reason) = post_verdict {
        return (
            idx,
            true,
            vec![denied_tool_result(
                &tool_call.id,
                &tool_call.function.name,
                "post_tool_hook_denied",
                &reason,
            )],
            vec![],
        );
    }

    (idx, had_corrections, msgs, files)
}

async fn runner_capacity_wait<T>(
    app: &AppState,
    ccx: &Arc<AMutex<AtCommandsContext>>,
    execution: &crate::agents::execution::RunExecution,
    future: impl std::future::Future<Output = Result<T, refact_work_core::AdmissionError>>,
) -> Result<T, String> {
    let span = perf_diagnostics::span(PerfComponent::ToolRunnerCapacityWait, None, None);
    let abort = ccx.lock().await.execution_cancellation.clone();
    let stopped = async {
        tokio::select! { _ = abort.cancelled() => {}, _ = app.gcx.shutdown.cancelled() => {} }
    };
    tokio::select! {
        biased;
        _ = stopped => {
            execution.cancel();
            span.finish_tool(PerfOutcome::Cancelled, 1, 1, None);
            Err("Aborted while waiting for execution capacity".into())
        },
        result = future => {
            span.finish_tool(
                if result.is_ok() { PerfOutcome::Success } else { PerfOutcome::Failure },
                1, 1, None,
            );
            result.map_err(|error| error.to_string())
        },
    }
}

async fn current_runner_execution(
    app: &AppState,
    ccx: &Arc<AMutex<AtCommandsContext>>,
) -> Result<Option<Arc<crate::agents::execution::RunExecution>>, String> {
    let (chat_id, board_context, internal) = {
        let context = ccx.lock().await;
        (
            context.chat_id.clone(),
            context
                .task_meta
                .as_ref()
                .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents")),
            context.subchat_depth > 0 && context.background_agent_id.is_none(),
        )
    };
    let session = app.chat.sessions.read().await.get(&chat_id).cloned();
    if let Some(session) = session {
        match super::session_runtime::board_execution(app, &session).await {
            Ok(Some(execution)) => return Ok(Some(execution)),
            Ok(None) => {}
            Err(crate::tasks::admission::ExecutionUnavailable::Held) => {
                return Err("session busy; retry the tool call".into());
            }
            Err(reason) => {
                super::session_runtime::interrupt_board_execution(
                    &mut *session.lock().await,
                    reason,
                );
                return Err(reason.recovery_message());
            }
        }
    } else if board_context && !internal {
        return Err(crate::tasks::admission::ExecutionUnavailable::Missing.recovery_message());
    }
    Ok(app.agent_executions.get(&chat_id))
}

/// Tools whose whole job is to block: the runner parks its execution permit for
/// the duration instead of occupying a slot while idle.
pub fn is_recognized_runner_wait_name(name: &str) -> bool {
    matches!(name, "wait")
}

fn recognized_runner_wait(catalog: &ToolCatalogSnapshot, call: &ChatToolCall) -> bool {
    let name = if catalog
        .index
        .tools
        .iter()
        .any(|desc| desc.name == call.function.name)
    {
        call.function.name.clone()
    } else {
        crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(&call.function.name)
    };
    is_recognized_runner_wait_name(&name)
        && catalog.index.tools.iter().any(|desc| {
            desc.name == name
                && matches!(
                    desc.source.source_type,
                    crate::tools::tools_description::ToolSourceType::Builtin
                )
        })
}

fn runner_capacity_error(
    idx: usize,
    call: &ChatToolCall,
    error: &str,
) -> (usize, bool, Vec<ChatMessage>, Vec<ContextFile>) {
    (
        idx,
        false,
        vec![ChatMessage {
            message_id: Uuid::new_v4().to_string(),
            role: "tool".into(),
            content: ChatContent::SimpleText(format!("Tool call failed: {error}")),
            tool_call_id: call.id.clone(),
            tool_failed: Some(true),
            ..Default::default()
        }],
        Vec::new(),
    )
}

/// Which of a catalog's tools may run in parallel, and the serial registry of the others.
fn parallel_tool_policy(
    catalog: &ToolCatalogSnapshot,
) -> (
    std::collections::HashMap<String, bool>,
    Arc<SerialToolRegistry>,
) {
    let mut tool_allow_parallel = std::collections::HashMap::new();
    let mut serial_registry = SerialToolRegistry::new();
    for tool in &catalog.policy {
        tool_allow_parallel.insert(tool.name.clone(), tool.effective_allow_parallel);

        // Parallel tools are instantiated per call (no shared mutex).
        // Sequential tools are cached and protected by a single mutex.
        if tool.effective_allow_parallel {
            continue;
        }
        serial_registry.insert(tool.name.clone());
    }
    (tool_allow_parallel, Arc::new(serial_registry))
}

async fn execute_tools_inner(
    app: AppState,
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_calls: &[ChatToolCall],
    mode_id: &str,
    model_id: Option<&str>,
    budget: ToolBudget,
    options: ExecuteToolsOptions,
    dispatch_message: Option<&ChatMessage>,
    messages: &[ChatMessage],
    catalog: Arc<ToolCatalogSnapshot>,
    turn_tool_pool: Option<TurnToolPool>,
    readmission: Option<&BatchReadmission<'_>>,
) -> (Vec<ChatMessage>, bool, Option<BatchRepause>) {
    let turn = ToolDispatchTurn {
        persisted_id: options.assistant_message_id.as_deref(),
        trailing_message: dispatch_message,
    };
    let direct_result = options
        .direct_result
        .clone()
        .map(|result| DirectResultCapture {
            result,
            tokens_for_code: budget.tokens_for_code,
            tokens_for_text: budget.tokens_for_text,
        });
    ccx.lock().await.postprocess_parameters =
        options.postprocess_settings.clone().unwrap_or_default();
    let policy_span = perf_diagnostics::span(PerfComponent::ToolPolicyLookup, None, None);
    policy_span.finish_tool(PerfOutcome::Success, 1, catalog.policy.len() as u64, None);
    let (mut tool_allow_parallel, mut serial_registry) = parallel_tool_policy(&catalog);
    // The binding the batch's calls were admitted under, and the execution scope it holds for.
    let mut catalog = catalog;
    let mut turn_tool_pool = turn_tool_pool;
    let mut mode_id = mode_id.to_owned();
    let mut model_id = model_id.map(str::to_owned);
    let mut admitted_scope = context_execution_scope(&ccx).await;

    let mut all_results: Vec<(usize, bool, Vec<ChatMessage>, Vec<ContextFile>)> = Vec::new();
    let mut current_parallel_batch: Vec<(usize, ChatToolCall)> = Vec::new();
    let mut prepared_parallel_slots: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    let python_chat = ccx.lock().await.chat_id.clone();
    let mut python_reservations =
        PythonTicketCleanup::new(app.clone(), python_chat.clone(), Vec::new());
    for call in tool_calls
        .iter()
        .filter(|c| c.function.name == "python" && !crate::tools::tool_python::is_recovery_call(c))
    {
        let ticket = app
            .python_tool
            .registry
            .reserve_turn(&python_chat, &call.id);
        app.python_tool
            .tickets
            .lock()
            .unwrap()
            .insert((python_chat.clone(), call.id.clone()), ticket);
        python_reservations.calls.push(call.id.clone());
    }
    let mut pending: std::collections::VecDeque<(usize, ChatToolCall)> =
        tool_calls.iter().cloned().enumerate().collect();
    let mut repause = None;
    while let Some((idx, tool_call)) = pending.pop_front() {
        let is_aborted = {
            let cgcx = ccx.lock().await;
            cgcx.abort_flag.load(Ordering::Relaxed)
        };
        if is_aborted {
            current_parallel_batch.clear();
            python_reservations.release();
            break;
        }

        // A call before this one changed the execution scope (attached or detached a worktree):
        // the calls left are admitted again, under the chat's binding now, before any of them runs.
        let scope_now = context_execution_scope(&ccx).await;
        if scope_now != admitted_scope {
            let mut left = std::mem::take(&mut current_parallel_batch);
            left.push((idx, tool_call));
            left.extend(pending.drain(..));
            let positions: std::collections::HashMap<String, usize> = left
                .iter()
                .map(|(idx, call)| (call.id.clone(), *idx))
                .collect();
            let calls: Vec<ChatToolCall> = left.into_iter().map(|(_, call)| call).collect();
            let unadmitted = |calls: &[ChatToolCall]| -> Vec<PauseReason> {
                calls
                    .iter()
                    .map(|call| {
                        provider_tool_denial(
                            call,
                            "preflight_unavailable",
                            "its execution scope changed after it was admitted, and it could not be admitted under the new one",
                        )
                    })
                    .collect()
            };
            let (admitted, refused, waiting) = match readmission {
                Some(readmission) => {
                    let settled = readmission
                        .admit(calls.clone(), &mode_id, model_id.as_deref())
                        .await;
                    if settled.binding.execution_scope == scope_now {
                        let (binding, admitted, refused, waiting) =
                            settled.into_dispatch(readmission.pausable);
                        catalog = binding.catalog;
                        turn_tool_pool = binding.pool;
                        mode_id = binding.mode;
                        model_id = binding.model;
                        (tool_allow_parallel, serial_registry) = parallel_tool_policy(&catalog);
                        prepared_parallel_slots.clear();
                        admitted_scope = scope_now;
                        (admitted, refused, waiting)
                    } else {
                        // The chat's binding is not the scope these calls would run in.
                        (Vec::new(), unadmitted(&calls), None)
                    }
                }
                None => (Vec::new(), unadmitted(&calls), None),
            };
            for reason in refused {
                let Some(&idx) = positions.get(&reason.tool_call_id) else {
                    continue;
                };
                app.python_tool
                    .tickets
                    .lock()
                    .unwrap()
                    .remove(&(python_chat.clone(), reason.tool_call_id.clone()));
                all_results.push((
                    idx,
                    false,
                    vec![provider_tool_rejection_result(&reason)],
                    vec![],
                ));
            }
            if let Some(waiting) = waiting {
                // The calls left wait for the person's answer under the new binding: none of
                // them runs now, and their run reserves its Python turns again.
                for id in waiting
                    .asks
                    .iter()
                    .map(|ask| &ask.tool_call_id)
                    .chain(&waiting.admitted_ids)
                {
                    app.python_tool
                        .tickets
                        .lock()
                        .unwrap()
                        .remove(&(python_chat.clone(), id.clone()));
                }
                repause = Some(waiting);
                break;
            }
            pending = admitted
                .into_iter()
                .filter_map(|call| positions.get(&call.id).map(|idx| (*idx, call)))
                .collect();
            continue;
        }
        let tool_call = &tool_call;

        let options_allowed_tools = &options.allowed_tools;
        if tool_call.function.name != "python" && !options_allowed_tools.is_empty() {
            let resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
                &tool_call.function.name,
            );
            let in_allowlist = options_allowed_tools
                .iter()
                .any(|t| t == &tool_call.function.name || t == &resolved);
            if !in_allowlist {
                app.python_tool
                    .tickets
                    .lock()
                    .unwrap()
                    .remove(&(python_chat.clone(), tool_call.id.clone()));
                all_results.push((
                    idx,
                    false,
                    vec![ChatMessage {
                        message_id: Uuid::new_v4().to_string(),
                        role: "tool".to_string(),
                        content: ChatContent::SimpleText(format!(
                            "Tool `{}` is not allowed in this autonomous workflow. Allowed: {}",
                            tool_call.function.name,
                            options_allowed_tools.join(", ")
                        )),
                        tool_call_id: tool_call.id.clone(),
                        tool_failed: Some(true),
                        ..Default::default()
                    }],
                    vec![],
                ));
                continue;
            }
        }

        let resolved_name = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
            &tool_call.function.name,
        );
        let allow_parallel = tool_allow_parallel
            .get(&tool_call.function.name)
            .or_else(|| tool_allow_parallel.get(resolved_name.as_str()))
            .copied()
            .unwrap_or(false);

        // A worker wait must not ask to park while a sibling tool is still
        // running: that tool can need another operation on the same worker
        // (e.g. Python dispatching process_start). Keep adjacent ordinary
        // tools, and adjacent waits, parallel under their existing policy.
        let wait_barrier = allow_parallel
            && current_parallel_batch.first().is_some_and(|(_, first)| {
                recognized_runner_wait(&catalog, first)
                    != recognized_runner_wait(&catalog, tool_call)
            })
            && !matches!(current_runner_execution(&app, &ccx).await, Ok(None));
        if allow_parallel && !wait_barrier {
            current_parallel_batch.push((idx, tool_call.clone()));
        } else {
            if !current_parallel_batch.is_empty() {
                let batch_results = execute_parallel_batch(
                    app.clone(),
                    ccx.clone(),
                    &current_parallel_batch,
                    catalog.clone(),
                    turn_tool_pool.clone(),
                    &mut prepared_parallel_slots,
                    serial_registry.clone(),
                    &mode_id,
                    model_id.as_deref(),
                    options.native_pause.clone(),
                    options.native_abort.clone(),
                    options.structured_output,
                    options.wait_until_terminal,
                    options.results_for_script,
                    direct_result.clone(),
                    turn,
                )
                .await;
                all_results.extend(batch_results);
                current_parallel_batch.clear();
                // Recheck abort and scope after a wait barrier, before collecting
                // the next group. A changed scope also requires re-admission.
                if wait_barrier || context_execution_scope(&ccx).await != admitted_scope {
                    pending.push_front((idx, tool_call.clone()));
                    continue;
                }
            }
            let _serial_ticket_cleanup = PythonTicketCleanup::new(
                app.clone(),
                python_chat.clone(),
                vec![tool_call.id.clone()],
            );

            let execution = match current_runner_execution(&app, &ccx).await {
                Ok(execution) => execution,
                Err(_) => {
                    python_reservations.release();
                    break;
                }
            };
            let is_wait = recognized_runner_wait(&catalog, tool_call);
            let operation_guards = if let Some(execution) = execution.as_ref() {
                match runner_capacity_wait(
                    &app,
                    &ccx,
                    execution,
                    execution.begin_tool_batch(&[is_wait]),
                )
                .await
                {
                    Ok(guards) => guards,
                    Err(error) => {
                        all_results.push(runner_capacity_error(idx, tool_call, &error));
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            if is_wait {
                if let Some(execution) = execution.as_ref() {
                    if let Err(error) =
                        runner_capacity_wait(&app, &ccx, execution, execution.suspend_when_idle())
                            .await
                    {
                        all_results.push(runner_capacity_error(idx, tool_call, &error));
                        continue;
                    }
                }
            }
            let result = execute_admitted_tool(
                app.clone(),
                ccx.clone(),
                idx,
                tool_call.clone(),
                catalog.clone(),
                turn_tool_pool.clone(),
                serial_registry.clone(),
                false,
                1,
                &mode_id,
                model_id.as_deref(),
                options.native_pause.clone(),
                options.native_abort.clone(),
                execution.clone(),
                operation_guards,
                options.structured_output,
                options.wait_until_terminal,
                options.results_for_script,
                direct_result.clone(),
                turn,
            )
            .await;
            all_results.push(result);
        }
    }

    if !current_parallel_batch.is_empty() {
        let batch_results = execute_parallel_batch(
            app.clone(),
            ccx.clone(),
            &current_parallel_batch,
            catalog.clone(),
            turn_tool_pool,
            &mut prepared_parallel_slots,
            serial_registry.clone(),
            &mode_id,
            model_id.as_deref(),
            options.native_pause.clone(),
            options.native_abort.clone(),
            options.structured_output,
            options.wait_until_terminal,
            options.results_for_script,
            direct_result.clone(),
            turn,
        )
        .await;
        all_results.extend(batch_results);
    }

    let (chat_id, mut worker_requested_finish) = {
        let context = ccx.lock().await;
        let worker_requested_finish = context
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.role == "agents")
            && catalog.index.tools.iter().any(|desc| {
                desc.name == "agent_finish"
                    && matches!(
                        desc.source.source_type,
                        refact_tool_api::ToolSourceType::Builtin
                    )
            });
        (context.chat_id.clone(), worker_requested_finish)
    };
    let mut finish_stop_requested = false;
    for (index, _, messages, _) in &mut all_results {
        for message in messages {
            let marked = message
                .extra
                .remove(crate::tools::tool_task_agent_finish::FINISH_STOP_REQUESTED);
            finish_stop_requested |= marked.is_some_and(|value| value == true)
                && message.role == "tool"
                && message.tool_failed == Some(false)
                && tool_calls.get(*index).is_some_and(|call| {
                    message.tool_call_id == call.id
                        && crate::llm::adapters::claude_code_compat::cc_normalize_internal_tool_name(
                            &call.function.name,
                        ) == "agent_finish"
                });
        }
    }
    worker_requested_finish &= finish_stop_requested;
    if let Some(execution) = app.agent_executions.get(&chat_id) {
        let skip_resume = if worker_requested_finish {
            let context = ccx.lock().await;
            execution.holds_permit()
                && !execution.is_cancelled()
                && context.abort_flag.load(Ordering::SeqCst)
                && !context.execution_abort.load(Ordering::SeqCst)
                && !app.runtime.shutdown_flag.load(Ordering::Acquire)
        } else {
            false
        };
        if !skip_resume
            && runner_capacity_wait(&app, &ccx, &execution, execution.resume())
                .await
                .is_err()
        {
            ccx.lock().await.abort_flag.store(true, Ordering::Relaxed);
        }
    }
    let merge_span = perf_diagnostics::span(PerfComponent::ToolResultMerge, None, None);
    all_results.sort_by_key(|(idx, _, _, _)| *idx);

    let mut tool_messages: Vec<ChatMessage> = Vec::new();
    let mut context_files: Vec<ContextFile> = Vec::new();
    let mut any_corrections = false;
    for (_, had_corrections, msgs, files) in all_results {
        if had_corrections {
            any_corrections = true;
        }
        tool_messages.extend(msgs);
        context_files.extend(files);
    }
    let merged_item_count = tool_messages.len().saturating_add(context_files.len()) as u64;
    merge_span.finish_tool(
        PerfOutcome::Success,
        tool_calls.len() as u64,
        merged_item_count,
        None,
    );

    let pp_settings = options.postprocess_settings.unwrap_or_default();

    let (ready_messages, tool_messages): (Vec<_>, Vec<_>) =
        tool_messages.into_iter().partition(|message| {
            message
                .extra
                .get("tool_job_postprocessed")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                || message.extra.contains_key("tool_job")
        });
    if let (Some(direct_result), [call]) = (direct_result, tool_calls) {
        direct_result
            .capture(
                &app,
                call,
                &tool_messages,
                &context_files,
                &pp_settings,
                messages,
            )
            .await;
    }
    let output_budget = budget.tokens_for_code;
    let file_actor = match crate::chat::collaboration::runner::participant(&app, &chat_id).await {
        Some((_, _, actor)) => actor.id,
        None => chat_id.clone(),
    };
    let postprocessing = crate::file_activity::TOOL_ACTOR.scope(
        file_actor,
        postprocess_tool_results(
            app.gcx.clone(),
            None,
            tool_messages,
            context_files,
            budget,
            pp_settings,
            messages,
        ),
    );
    let mut results = crate::editor_link::in_chat(chat_id.clone(), postprocessing).await;

    results.extend(ready_messages);
    results.sort_by_key(|message| {
        tool_calls
            .iter()
            .position(|call| call.id == message.tool_call_id)
            .unwrap_or(usize::MAX)
    });
    if !options.results_for_script {
        crate::python_tool::result_artifact::deliver_tools(
            &app,
            &chat_id,
            model_id.as_deref().unwrap_or_default(),
            &mut results,
            output_budget,
        )
        .await;
        crate::file_activity::publish_visible_reads(&mut results);
    }
    (results, any_corrections, repause)
}

async fn execute_parallel_batch(
    app: AppState,
    ccx: Arc<AMutex<AtCommandsContext>>,
    batch: &[(usize, ChatToolCall)],
    catalog: Arc<ToolCatalogSnapshot>,
    turn_tool_pool: Option<TurnToolPool>,
    prepared_parallel_slots: &mut std::collections::HashMap<String, usize>,
    serial_registry: Arc<SerialToolRegistry>,
    mode_id: &str,
    model_id: Option<&str>,
    native_pause: Option<Arc<refact_agents_core::registry::PauseGate>>,
    native_abort: Option<Arc<AtomicBool>>,
    structured_output: bool,
    wait_until_terminal: bool,
    results_for_script: bool,
    direct_result: Option<DirectResultCapture>,
    turn: ToolDispatchTurn<'_>,
) -> Vec<(usize, bool, Vec<ChatMessage>, Vec<ContextFile>)> {
    let _batch_ticket_cleanup = PythonTicketCleanup::new(
        app.clone(),
        ccx.lock().await.chat_id.clone(),
        batch.iter().map(|(_, call)| call.id.clone()).collect(),
    );
    if current_runner_execution(&app, &ccx).await.is_err() {
        return Vec::new();
    }
    if let Some(pool) = turn_tool_pool.as_ref() {
        let mut required_slots: std::collections::HashMap<
            String,
            (refact_tool_api::ToolDesc, usize),
        > = std::collections::HashMap::new();
        for (_, tool_call) in batch {
            let resolved_name = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(
                &tool_call.function.name,
            );
            let Some(desc) = catalog
                .index
                .tools
                .iter()
                .find(|desc| desc.name == resolved_name)
            else {
                continue;
            };
            let entry = required_slots
                .entry(tool_pool_key(desc))
                .or_insert_with(|| (desc.clone(), 0));
            entry.1 += 1;
        }
        let requested_slots = required_slots
            .into_iter()
            .filter_map(|(key, (desc, count))| {
                let required = count;
                let prepared = prepared_parallel_slots
                    .get(&key)
                    .copied()
                    .unwrap_or_default();
                (required > prepared).then(|| (key, desc, required))
            })
            .collect::<Vec<_>>();
        let descriptors = requested_slots
            .iter()
            .map(|(_, desc, count)| (desc.clone(), *count))
            .collect::<Vec<_>>();
        if let Err(error) = app
            .tool_registry
            .prepare_turn_tool_pool(pool, &catalog, mode_id, model_id, &descriptors)
            .await
        {
            return batch
                .iter()
                .map(|(idx, tool_call)| {
                    (
                        *idx,
                        true,
                        vec![ChatMessage {
                            message_id: Uuid::new_v4().to_string(),
                            role: "tool".to_string(),
                            content: ChatContent::SimpleText(format!(
                                "Error preparing tool pool: {error}"
                            )),
                            tool_call_id: tool_call.id.clone(),
                            tool_failed: Some(true),
                            ..Default::default()
                        }],
                        Vec::new(),
                    )
                })
                .collect();
        }
        for (key, _, count) in requested_slots {
            prepared_parallel_slots.insert(key, count);
        }
    }
    let batch_size = batch.len();
    let execution = match current_runner_execution(&app, &ccx).await {
        Ok(execution) => execution,
        Err(_) => return Vec::new(),
    };
    let waits: Vec<_> = batch
        .iter()
        .map(|(_, call)| recognized_runner_wait(&catalog, call))
        .collect();
    let guards = if let Some(execution) = execution.as_ref() {
        match runner_capacity_wait(&app, &ccx, execution, execution.begin_tool_batch(&waits)).await
        {
            Ok(guards) => guards,
            Err(error) => {
                return batch
                    .iter()
                    .map(|(idx, call)| runner_capacity_error(*idx, call, &error))
                    .collect()
            }
        }
    } else {
        (0..batch_size).map(|_| None).collect()
    };

    let futures: Vec<_> = batch
        .iter()
        .zip(guards)
        .zip(waits)
        .map(|(((idx, tool_call), operation_guard), is_wait)| {
            let gcx = app.clone();
            let ccx = ccx.clone();
            let execution = execution.clone();
            let serial_registry = serial_registry.clone();
            let catalog = catalog.clone();
            let turn_tool_pool = turn_tool_pool.clone();
            let tool_call = tool_call.clone();
            let idx = *idx;
            let batch_size = batch_size;
            let mode_id = mode_id.to_string();
            let model_id = model_id.map(|s| s.to_string());
            let native_pause = native_pause.clone();
            let native_abort = native_abort.clone();
            let direct_result = direct_result.clone();
            let ticket_cleanup = PythonTicketCleanup::new(
                app.clone(),
                _batch_ticket_cleanup.chat.clone(),
                vec![tool_call.id.clone()],
            );

            async move {
                let _ticket_cleanup = ticket_cleanup;
                if is_wait {
                    if let Some(execution) = execution.as_ref() {
                        if let Err(error) = runner_capacity_wait(
                            &gcx,
                            &ccx,
                            execution,
                            execution.suspend_when_idle(),
                        )
                        .await
                        {
                            return runner_capacity_error(idx, &tool_call, &error);
                        }
                    }
                }
                execute_admitted_tool(
                    gcx,
                    ccx,
                    idx,
                    tool_call,
                    catalog,
                    turn_tool_pool,
                    serial_registry,
                    true,
                    batch_size,
                    &mode_id,
                    model_id.as_deref(),
                    native_pause.clone(),
                    native_abort,
                    execution.clone(),
                    vec![operation_guard],
                    structured_output,
                    wait_until_terminal,
                    results_for_script,
                    direct_result,
                    turn,
                )
                .await
            }
        })
        .collect();

    join_all(futures).await
}

fn fallback_tool_runtime_event_lines(
    tool_name: &str,
    chat_label: &str,
) -> (String, Option<String>) {
    (
        format!("Running {} in '{}'", tool_name, chat_label),
        Some(format!(
            "Using {} to help with '{}'...",
            tool_name, chat_label
        )),
    )
}

async fn begin_thread_board_preparation(
    app: &AppState,
    thread: &ThreadParams,
    context: Option<&Arc<AMutex<AtCommandsContext>>>,
) -> Result<Option<crate::chat::session_runtime::BoardOperation>, String> {
    let session = app.chat.sessions.read().await.get(&thread.id).cloned();
    if let Some(session) = session {
        return super::session_runtime::begin_board_operation(app, &session)
            .await
            .map_err(|reason| reason.recovery_message());
    }
    if thread
        .task_meta
        .as_ref()
        .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
    {
        if let Some(context) = context {
            let context = context.lock().await;
            if context.chat_id == thread.id
                && context.subchat_depth > 0
                && context.background_agent_id.is_none()
                && context.task_meta == thread.task_meta
            {
                return Ok(None);
            }
        }
        return Err(crate::tasks::admission::ExecutionUnavailable::Missing.recovery_message());
    }
    Ok(None)
}

pub async fn execute_tools(
    app: AppState,
    tool_calls: &[ChatToolCall],
    messages: &[ChatMessage],
    thread: &ThreadParams,
    mode_id: &str,
    model_id: Option<&str>,
    mut options: ExecuteToolsOptions,
) -> (Vec<ChatMessage>, bool) {
    if tool_calls.is_empty() {
        return (vec![], false);
    }
    let operation = match begin_thread_board_preparation(
        &app,
        thread,
        options.execution_context.as_ref(),
    )
    .await
    {
        Ok(operation) => operation,
        Err(error) => return context_error_results(tool_calls, error),
    };
    let intent = super::generation::tool_catalog_intent_for_thread(&app, thread).await;
    let mode_scope = match crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, thread) {
        Some(scope) => scope,
        None => {
            return context_error_results(
                tool_calls,
                crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_string(),
            );
        }
    };
    let catalog = match options.catalog.clone().filter(|catalog| {
        catalog.intent == intent && catalog.mode_scope.as_ref() == Some(&mode_scope.to_catalog())
    }) {
        Some(catalog) => catalog,
        None => {
            app.tool_registry
                .acquire_tool_catalog_in_scope(
                    mode_id,
                    model_id,
                    thread
                        .worktree
                        .as_ref()
                        .map(|worktree| worktree.root.to_string_lossy().into_owned())
                        .as_deref(),
                    intent,
                    Some(&mode_scope.to_catalog()),
                )
                .await
        }
    };
    // A supplied turn pool (the Python dispatcher supplies its turn's) runs these calls only if it
    // was built for exactly the catalog snapshot, mode, model and execution scope they run with.
    let execution_scope = execution_scope_for_thread(thread);
    let supplied_pool = options.turn_tool_pool.clone();
    let reused_pool = supplied_pool
        .clone()
        .filter(|pool| pool.serves(&catalog, mode_id, model_id, execution_scope.as_deref()));
    let turn_tool_pool = match reused_pool.clone() {
        Some(pool) => Some(pool),
        None => {
            acquire_bound_turn_tool_pool(
                &app,
                mode_id,
                model_id,
                execution_scope.as_deref(),
                &catalog,
            )
            .await
        }
    };
    // The caller checked these calls against the pool it supplied. Run with another catalog or
    // pool, they are checked again against what they run with, and a call that check denies or
    // would ask about is not run.
    let mut stopped: Vec<PauseReason> = Vec::new();
    if supplied_pool.is_some() && reused_pool.is_none() {
        let (asks, denials) = check_tools_confirmation_with_pool(
            app.clone(),
            tool_calls,
            messages,
            thread,
            Some(catalog.as_ref()),
            mode_id,
            model_id,
            &options.allowed_tools,
            "",
            turn_tool_pool.as_ref(),
            Some(&mode_scope),
        )
        .await;
        stopped.extend(denials);
        // The call runs in its caller's context when one is supplied (a frozen Python run keeps
        // the scope it started in), else in one built for the thread.
        let dispatch_scope = match options.execution_context.as_ref() {
            Some(context) => context_execution_scope(context).await,
            None => execution_scope.clone(),
        };
        // A person's approval answers its call's ask only under the binding it was given for, and
        // only where the call actually runs: in the scope the approval was given for.
        stopped.extend(
            asks.into_iter()
                .filter(|ask| {
                    !options.approvals.as_ref().is_some_and(|approvals| {
                        approvals.answer(
                            &catalog,
                            mode_id,
                            model_id,
                            dispatch_scope.as_deref(),
                            &mode_scope,
                            &ask.tool_call_id,
                        )
                    })
                })
                .map(binding_changed_refusal),
        );
    }
    let runnable = tool_calls
        .iter()
        .filter(|call| !stopped.iter().any(|reason| reason.tool_call_id == call.id))
        .cloned()
        .collect::<Vec<_>>();

    let n_ctx = get_effective_n_ctx(app.clone(), thread).await;
    let budget = match ToolBudget::try_from_n_ctx(n_ctx) {
        Ok(b) => b,
        Err(e) => {
            let error_messages: Vec<ChatMessage> = tool_calls
                .iter()
                .map(|tc| ChatMessage {
                    message_id: Uuid::new_v4().to_string(),
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!("Error: {}", e)),
                    tool_call_id: tc.id.clone(),
                    tool_failed: Some(true),
                    ..Default::default()
                })
                .collect();
            return (error_messages, false);
        }
    };

    let background_agent_id = app.agents.find_agent_id_by_child_chat_id(&thread.id).await;
    let abort = match background_agent_id.as_deref() {
        Some(agent_id) => app.agents.abort_flag(agent_id).await,
        None => None,
    };
    let ccx = match options.execution_context.take() {
        Some(context) => context,
        None => {
            match build_tool_execution_context(app.clone(), n_ctx, messages, thread, abort).await {
                Ok(context) => context,
                Err(error) => return context_error_results(tool_calls, error),
            }
        }
    };

    {
        let mut cgcx = ccx.lock().await;
        cgcx.background_agent_id = background_agent_id;
        if let Some(agent_id) = cgcx.background_agent_id.as_deref() {
            if let Some(config) = app.agent_executions.saved_config(agent_id) {
                cgcx.subchat_depth = config.subchat_depth;
            }
        }
        cgcx.tokens_for_rag = (n_ctx / 2).max(4096);
        if let Some(params) = options.subchat_tool_parameters.clone() {
            cgcx.subchat_tool_parameters = params;
        }
    }

    let app2 = app.clone();
    let chat_id = thread.id.clone();
    let chat_label = {
        let t = thread.title.trim().to_string();
        if t.is_empty() || t == "New Chat" {
            "Untitled chat".to_string()
        } else {
            t.chars().take(60).collect()
        }
    };
    let tool_meta: Vec<(String, String)> = tool_calls
        .iter()
        .map(|tc| (tc.id.clone(), format!("tool_{}", tc.id)))
        .collect();
    for (tc, (_, dedupe_key)) in tool_calls.iter().zip(tool_meta.iter()) {
        let (title, speech_text) =
            fallback_tool_runtime_event_lines(&tc.function.name, &chat_label);
        let mut ev = make_runtime_event("tool_used", &title, "tool", dedupe_key, "started", None);
        ev.speech_text = speech_text;
        ev.scene = Some("working".to_string());
        ev.chat_id = Some(chat_id.to_string());
        app.buddy_event_sink.enqueue_event(ev).await;
    }

    drop(operation);
    let mut result_msgs: Vec<ChatMessage> =
        stopped.iter().map(provider_tool_rejection_result).collect();
    let mut had_corrections = false;
    if !runnable.is_empty() {
        // Without a session no person can be asked again: no batch here waits in a pause.
        let (executed, corrections, _) = execute_tools_inner(
            app,
            ccx,
            &runnable,
            mode_id,
            model_id,
            budget,
            options,
            messages.last(),
            messages,
            catalog,
            turn_tool_pool,
            None,
        )
        .await;
        result_msgs.extend(executed);
        had_corrections = corrections;
    }

    for (tool_call_id, dedupe_key) in &tool_meta {
        if result_msgs
            .iter()
            .any(|m| &m.tool_call_id == tool_call_id && m.extra.contains_key("tool_job"))
        {
            continue;
        }
        let failed = result_msgs
            .iter()
            .any(|m| &m.tool_call_id == tool_call_id && m.tool_failed == Some(true));
        if failed {
            app2.buddy_event_sink
                .complete_event(dedupe_key, "failed")
                .await;
        } else {
            app2.buddy_event_sink
                .complete_event(dedupe_key, "completed")
                .await;
        }
    }

    (result_msgs, had_corrections)
}

#[cfg(test)]
mod interruptible_wait_tests {
    use super::*;

    #[tokio::test]
    async fn live_sleep_execution_yields_to_all_queued_events() {
        use crate::agents::push::{build_agent_notice, NOTICE_PROGRESS};
        use crate::tools::tools_description::Tool;
        use refact_core::chat_types::{PendingDelivery, PushMode};
        for (push, source, fenced, process, quiet) in [
            (Some(PushMode::Append), "test", false, false, false),
            (Some(PushMode::WhenIdle), "test", false, false, false),
            (None, "test", false, false, false),
            (Some(PushMode::Preempt), "test", false, false, false),
            (Some(PushMode::Append), NOTICE_PROGRESS, false, false, false),
            (
                Some(PushMode::Append),
                "exec.process_completed",
                true,
                false,
                false,
            ),
            (Some(PushMode::Append), "exec.subscribe", false, true, false),
            (Some(PushMode::Append), NOTICE_PROGRESS, false, true, false),
            (Some(PushMode::Append), NOTICE_PROGRESS, false, true, true),
            (None, "test", false, true, true),
        ] {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            let base_app = AppState::from_gcx(gcx).await;
            let app = AppState {
                tool_registry: Arc::new(
                    crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                        base_app.gcx.clone(),
                        Arc::new(|| {
                            vec![Box::new(crate::tools::tool_wait::ToolWait {
                                config_path: String::new(),
                            })
                                as Box<dyn crate::tools::tools_description::Tool + Send>]
                        }),
                    ),
                ),
                ..base_app
            };
            let registry = app.runtime.exec_registry.clone();
            let process_id = registry
                .register(
                    refact_exec::ExecProcessMeta::new(
                        refact_exec::ExecMode::Background,
                        "pending".into(),
                    )
                    .with_chat_id("live-wait"),
                    1024,
                )
                .await
                .meta
                .process_id;
            let session = Arc::new(AMutex::new(ChatSession::new("live-wait".into())));
            app.chat
                .sessions
                .write()
                .await
                .insert("live-wait".into(), session.clone());
            let ccx = Arc::new(AMutex::new(
                AtCommandsContext::new_from_app(
                    app.clone(),
                    4096,
                    20,
                    false,
                    vec![],
                    "live-wait".into(),
                    None,
                    "model".into(),
                    None,
                    None,
                )
                .await,
            ));
            let desc = crate::tools::tool_wait::ToolWait {
                config_path: String::new(),
            }
            .tool_description();
            let catalog = Arc::new(ToolCatalogSnapshot {
                intent: refact_runtime_api::ToolCatalogIntent::Policy,
                index: refact_runtime_api::ToolRegistryIndex {
                    tools: vec![desc],
                    mcp_lazy_mode: false,
                    mcp_total_count: 0,
                    mcp_tool_index: vec![],
                },
                policy: vec![],
                aliases: refact_tool_api::ToolAliasRegistry::new(),
                mode_scope: None,
                chat_mcp: None,
            });
            let tool_call = ChatToolCall {
                id: "live-sleep".into(),
                index: Some(0),
                tool_type: "function".into(),
                function: crate::call_validation::ChatToolFunction {
                    name: "wait".into(),
                    arguments: if quiet {
                        serde_json::json!({"target":{"kind":"process","process_id": process_id, "quiet":true}}).to_string()
                    } else if process {
                        serde_json::json!({"target":{"kind":"process","process_id": process_id}})
                            .to_string()
                    } else {
                        serde_json::json!({"target":{"kind":"duration","duration_ms":30000},"description":"wait"}).to_string()
                    },
                },
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            };
            {
                let mut locked = session.lock().await;
                locked.turn_depth = 1;
                locked.add_message(ChatMessage {
                    role: "assistant".into(),
                    tool_calls: Some(vec![tool_call.clone()]),
                    ..Default::default()
                });
            }
            let run = tokio::spawn(async move {
                execute_single_tool(
                    app,
                    ccx,
                    0,
                    tool_call,
                    catalog,
                    None,
                    Arc::new(Default::default()),
                    true,
                    1,
                    "agent",
                    None,
                    None,
                    None,
                    None,
                )
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if session.lock().await.runtime.waiting_interruptible {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("sleep did not enter wait wrapper");
            {
                let mut locked = session.lock().await;
                if let Some(push) = push {
                    let mut delivery = PendingDelivery::with_id(
                        "incoming",
                        vec![ChatMessage {
                            role: "user".into(),
                            content: ChatContent::SimpleText("wake up".into()),
                            ..Default::default()
                        }],
                        push,
                        source,
                        true,
                    );
                    if process && source == NOTICE_PROGRESS {
                        delivery = build_agent_notice("wake up".into(), push, true);
                        delivery.id = "incoming".into();
                    }
                    if fenced {
                        delivery.after_tool_call_id = Some("live-sleep".into());
                    }
                    locked.enqueue_delivery(delivery).unwrap();
                } else {
                    assert_eq!(
                        locked.enqueue_command(crate::chat::types::CommandRequest {
                            author: None,
                            native_approval_guard: None,
                            supervision_guard: None,
                            client_request_id: "command".into(),
                            priority: false,
                            command: crate::chat::types::ChatCommand::SetParams {
                                patch: serde_json::json!({})
                            },
                        }),
                        crate::chat::types::EnqueueCommandOutcome::Accepted
                    );
                }
            }
            let completes = quiet && source == NOTICE_PROGRESS;
            if completes {
                {
                    let mut locked = session.lock().await;
                    assert!(!locked.wait_interrupt_token.is_cancelled());
                    assert!(locked.drain_pending_deliveries().0.is_empty());
                }
                registry.mark_exited(&process_id, Some(0)).await.unwrap();
            }
            let (_, corrected, messages, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), run)
                    .await
                    .unwrap()
                    .unwrap();
            assert!(!corrected);
            if completes {
                let result: serde_json::Value =
                    serde_json::from_str(&messages[0].content.content_text_only()).unwrap();
                assert_eq!(result["outcome"], "completed");
                assert_eq!(result["process_id"], process_id.as_str());
                assert_eq!(messages[0].extra["exec"]["exit_code"], 0);
                assert_eq!(messages[0].extra["exec"]["wait_timed_out"], false);
            } else if process {
                assert!(messages[0]
                    .content
                    .content_text_only()
                    .contains("outcome: interrupted"));
                assert!(matches!(
                    registry.get(&process_id).await.unwrap().status,
                    refact_exec::ExecStatus::Starting
                ));
            } else {
                assert_eq!(messages[0].extra["wait"]["interrupted"], true);
                assert!(messages[0].extra["wait"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("message arrived"));
            }
            let mut locked = session.lock().await;
            assert!(!locked.abort_flag.load(Ordering::SeqCst));
            assert!(!locked.runtime.waiting_interruptible);
            for message in messages {
                locked.add_message(message);
            }
            if push.is_some() {
                assert_eq!(
                    locked.drain_pending_deliveries(),
                    (vec!["incoming".into()], true)
                );
            } else {
                assert!(locked.yield_to_queued_commands_at_boundary());
                assert_eq!(locked.command_queue[0].client_request_id, "command");
            }
            assert_eq!(locked.drain_pending_deliveries(), (vec![], false));
            assert_eq!(locked.messages[0].role, "assistant");
            assert_eq!(locked.messages[1].role, "tool");
            if push.is_some() {
                assert!(locked
                    .messages
                    .iter()
                    .skip(2)
                    .any(|message| message.content.content_text_only().contains("wake up")));
            }
        }
    }

    #[tokio::test]
    async fn guard_clears_runtime_on_finish_and_drop() {
        let session = Arc::new(AMutex::new(ChatSession::new("wait-guard".into())));
        let mut first = InterruptibleWaitGuard::begin(session.clone(), true).await;
        let second = InterruptibleWaitGuard::begin(session.clone(), false).await;
        assert!(session.lock().await.runtime.waiting_interruptible);
        first.finish().await;
        assert_eq!(session.lock().await.quiet_waits, 0);
        assert!(session.lock().await.runtime.waiting_interruptible);
        drop(second);
        assert!(!session.lock().await.runtime.waiting_interruptible);
        assert_eq!(session.lock().await.interruptible_waits, 0);
    }

    #[tokio::test]
    async fn guard_cleans_up_on_panic() {
        let session = Arc::new(AMutex::new(ChatSession::new("wait-panic".into())));
        let copy = session.clone();
        assert!(tokio::spawn(async move {
            let _guard = InterruptibleWaitGuard::begin(copy, true).await;
            panic!("test panic");
        })
        .await
        .is_err());
        assert_eq!(session.lock().await.quiet_waits, 0);
        assert!(!session.lock().await.runtime.waiting_interruptible);
    }
}
