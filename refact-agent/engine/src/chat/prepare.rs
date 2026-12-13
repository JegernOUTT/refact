pub fn is_preamble_conversation_start(message: &ChatMessage) -> bool {
    message.role == "user"
        || message.role == "assistant"
        || message.role == crate::chat::internal_roles::EVENT_ROLE
}

use std::sync::Arc;
use std::collections::HashSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::at_commands::execute_at::run_at_commands_locally;
use crate::call_validation::{ChatContent, ChatMessage, ChatMeta, ReasoningEffort, SamplingParameters};
use crate::caps::{resolve_chat_model, ChatModelRecord};
use crate::global_context::GlobalContext;
use crate::llm::{LlmRequest, CanonicalToolChoice, CommonParams, ReasoningIntent, WireFormat};
use crate::llm::params::CacheControl;
use crate::scratchpad_abstract::HasTokenizerAndEot;
use crate::scratchpads::scratchpad_utils::HasRagResults;
use refact_chat_api::FrozenRequestPrefix;
use refact_chat_history::history_patch::tool_prerun_calls;
use refact_chat_history::trajectory_ops::COMPRESSION_REPORT_ROLE;
use refact_tool_api::{build_registry_from_names, ToolAliasRegistry, ToolDesc};
use super::tools::execute_tools;
use super::types::ThreadParams;

use refact_chat_api::diagnostics::is_never_model_visible;
use super::history_limit::{fix_and_limit_messages_history, validate_chat_history};
use super::linearize::apply_summarization_linearize;
use super::prompts::{prepend_with_workspace_discovery, PinnedPrompt};
use super::config::tokens;

pub(crate) fn model_type_defaults_for_thread<'a>(
    user_defaults: &'a refact_core::provider_types::ProviderDefaults,
    defaults: &crate::caps::DefaultModels,
    thread: &ThreadParams,
    model_id: &str,
) -> &'a refact_core::provider_types::ModelTypeDefaults {
    if thread
        .task_meta
        .as_ref()
        .is_some_and(|meta| meta.role == "agents")
    {
        user_defaults.defaults_for_task_planner_agent_model(
            model_id,
            &defaults.task_planner_agent_model,
            &defaults.chat_default_model,
            &defaults.chat_model_2,
            &defaults.chat_light_model,
            &defaults.chat_thinking_model,
            &defaults.chat_buddy_model,
        )
    } else {
        user_defaults.defaults_for_model(
            model_id,
            &defaults.chat_default_model,
            &defaults.chat_model_2,
            &defaults.chat_light_model,
            &defaults.chat_thinking_model,
            &defaults.chat_buddy_model,
        )
    }
}

pub(crate) fn sampling_parameters_for_thread(
    user_defaults: &refact_core::provider_types::ProviderDefaults,
    defaults: &crate::caps::DefaultModels,
    thread: &ThreadParams,
    model_id: &str,
) -> SamplingParameters {
    if let Some(baseline) = thread.generation_baseline.as_ref().filter(|baseline| {
        baseline.model == model_id && super::draft_settings::ordinary_thread(thread)
    }) {
        let defaults_reasoning = thread.boost_reasoning != Some(false);
        return SamplingParameters {
            temperature: thread.temperature.or(baseline.temperature),
            frequency_penalty: thread.frequency_penalty.or(baseline.frequency_penalty),
            top_p: baseline.top_p,
            max_new_tokens: thread.max_tokens.filter(|&n| n > 0).unwrap_or(baseline.max_tokens),
            boost_reasoning: thread.boost_reasoning.unwrap_or(baseline.boost_reasoning),
            reasoning_effort: thread.reasoning_effort.as_deref().or_else(|| defaults_reasoning.then_some(baseline.reasoning_effort.as_deref()).flatten())
                .and_then(ReasoningEffort::from_str_opt),
            thinking_budget: thread.thinking_budget.or_else(|| defaults_reasoning.then_some(baseline.thinking_budget).flatten()),
            ..Default::default()
        };
    }
    let model_defaults = model_type_defaults_for_thread(user_defaults, defaults, thread, model_id);
    SamplingParameters {
        temperature: thread.temperature.or(model_defaults.temperature),
        frequency_penalty: thread.frequency_penalty,
        max_new_tokens: thread
            .max_tokens
            .or(model_defaults.max_new_tokens)
            .unwrap_or(0),
        boost_reasoning: thread
            .boost_reasoning
            .unwrap_or_else(|| model_defaults.boost_reasoning.unwrap_or(false)),
        reasoning_effort: thread
            .reasoning_effort
            .as_deref()
            .and_then(ReasoningEffort::from_str_opt)
            .or_else(|| {
                model_defaults
                    .reasoning_effort
                    .as_deref()
                    .and_then(ReasoningEffort::from_str_opt)
            }),
        thinking_budget: thread.thinking_budget.or(model_defaults.thinking_budget),
        ..Default::default()
    }
}

pub fn effective_context_window(model_n_ctx: usize, cap: Option<usize>) -> usize {
    let model_n_ctx = if model_n_ctx > 0 {
        model_n_ctx
    } else {
        tokens().default_n_ctx
    };
    cap.filter(|cap| *cap > 0)
        .map_or(model_n_ctx, |cap| cap.min(model_n_ctx))
}

/// Output budget for chats without a per-chat, model-slot or model default.
pub(super) const DEFAULT_OUTPUT_TOKENS: usize = 32_768;

pub(super) fn requested_output_tokens(
    requested: usize,
    model: &ChatModelRecord,
    context_window: usize,
) -> usize {
    let model_limit = model.max_output_tokens.filter(|limit| *limit > 0);
    let requested = if requested > 0 {
        requested
    } else {
        model
            .default_max_tokens
            .filter(|limit| *limit > 0)
            // The implicit default never claims more than half of the request window.
            .unwrap_or_else(|| DEFAULT_OUTPUT_TOKENS.min((context_window / 2).max(1)))
    };
    requested.min(model_limit.unwrap_or(usize::MAX))
}

pub struct CanonicalOpenAiTools {
    pub tools: Vec<Value>,
    pub alias_registry: ToolAliasRegistry,
}

pub fn build_canonical_openai_tools_from_aliases(
    aliases: ToolAliasRegistry,
    supports_tools: bool,
) -> CanonicalOpenAiTools {
    CanonicalOpenAiTools {
        tools: crate::tools::tools_list::provider_tool_specs(supports_tools),
        alias_registry: aliases,
    }
}

pub fn build_canonical_openai_tools(tools: &[ToolDesc], supports_tools: bool) -> CanonicalOpenAiTools {
    let tools = if supports_tools { tools } else { &[] };
    let mut aliases = ToolAliasRegistry::new();
    for tool in tools {
        aliases.register(&tool.name);
    }
    build_canonical_openai_tools_from_aliases(aliases, supports_tools)
}

// Only project request-owned messages. Removing the stamp keeps re-preparation idempotent.
pub(crate) fn project_author(message: &mut ChatMessage) {
    let Some((_, name)) = super::author::signed_by(message) else {
        return;
    };
    let prefix = format!("[{name}] ");
    message.extra.shift_remove("author");
    match &mut message.content {
        ChatContent::SimpleText(text) => text.insert_str(0, &prefix),
        ChatContent::Multimodal(parts) => {
            if let Some(text) = parts.iter_mut().find(|part| part.is_text()) {
                text.m_content.insert_str(0, &prefix);
            } else {
                parts.insert(
                    0,
                    refact_core::chat_types::MultimodalElement {
                        m_type: "text".into(),
                        m_content: prefix,
                    },
                );
            }
        }
        ChatContent::ContextFiles(_) => {}
    }
}

fn responses_stateful_tail(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    // For stateful Responses API (previous_response_id), we should send only *new* items.
    // In our chat representation, those are the messages *after* the last assistant message
    // (tool outputs, context_files, new user message, etc.).
    if let Some(last_asst) = messages.iter().rposition(|m| m.role == "assistant") {
        if last_asst + 1 < messages.len() {
            return messages[last_asst + 1..].to_vec();
        }
        return vec![];
    }
    // If we don't have an assistant message yet, keep whatever we have (first turn).
    messages
}

fn last_system_message(messages: &[ChatMessage]) -> Option<ChatMessage> {
    messages.iter().rev().find(|m| m.role == "system").cloned()
}

pub(super) fn review_context_tail_start(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rposition(|message| {
            message.role != "event"
                || message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("source"))
                    .and_then(Value::as_str)
                    != Some("review.context")
        })
        .map_or(0, |index| index + 1)
}

fn detach_trailing_review_context(messages: &mut Vec<ChatMessage>) -> Vec<ChatMessage> {
    messages.split_off(review_context_tail_start(messages))
}

fn narrow_at_command_scan(messages: &mut Vec<ChatMessage>, append_only: bool) -> Vec<ChatMessage> {
    // The separate append-only base retains these notices in their exact provider positions.
    if append_only {
        if messages.last().is_some_and(|message| message.role == "cd_instruction"
            && message.tool_call_id == super::prompts::TOOL_AVAILABILITY_MARKER)
        {
            messages.pop();
        }
        if messages.last().is_some_and(crate::ext::skill_activation::is_skill_update) {
            messages.pop();
        }
    }
    detach_trailing_review_context(messages)
}

pub struct PreparedChat {
    pub llm_request: LlmRequest,
    pub limited_messages: Vec<ChatMessage>,
    pub rag_results: Vec<serde_json::Value>,
    pub(super) skill_window_omissions: Option<Vec<String>>,
}

pub enum PrepareOutcome {
    Ready(PreparedChat),
    Pending {
        receipt: crate::tool_jobs::JobReceipt,
        turn_nonce: String,
    },
}

#[derive(Debug)]
pub(super) enum PrepareError {
    ContextTooLarge {
        input_tokens: usize,
        context_window: usize,
        replay_safe: bool,
    },
    Other(String),
}

impl From<String> for PrepareError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ContextTooLarge { input_tokens, context_window, .. } => write!(f,
                "Estimated input of {input_tokens} tokens leaves no output room in the context window of {context_window} tokens"
            ),
            Self::Other(error) => f.write_str(error),
        }
    }
}

pub struct OptionalSkillCatalog {
    pub message_id: String,
    pub without_catalog: Option<ChatMessage>,
    pub offered: Vec<String>,
}

pub struct ChatPrepareOptions {
    pub prepend_system_prompt: bool,
    pub pinned_mode_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
    pub project_user_inputs: bool,
    pub allow_at_commands: bool,
    pub allow_tool_prerun: bool,
    pub supports_tools: bool,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub cache_control: CacheControl,
    pub append_only_history: bool,
    pub delivery_reconciliation: bool,
    pub frozen_request_prefix: Option<FrozenRequestPrefix>,
    pub code_mode_mcp_lazy: bool,
    pub code_mode_engine_restricted: bool,
    pub code_mode_execution_tools: Option<Vec<ToolDesc>>,
    pub optional_skill_catalog: Option<OptionalSkillCatalog>,
    pub tool_guide: Option<ChatMessage>,
    pub codex_mode: Option<refact_llm::codex::CodexMode>,
    pub codex_notice: Option<ChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    #[serde(rename = "function")]
    Function {
        name: String,
    },
}

impl Default for ChatPrepareOptions {
    fn default() -> Self {
        Self {
            prepend_system_prompt: true,
            pinned_mode_scope: None,
            project_user_inputs: false,
            allow_at_commands: true,
            allow_tool_prerun: true,
            supports_tools: true,
            tool_choice: None,
            parallel_tool_calls: None,
            cache_control: CacheControl::Off,
            append_only_history: false,
            delivery_reconciliation: false,
            frozen_request_prefix: None,
            code_mode_mcp_lazy: false,
            code_mode_engine_restricted: false,
            code_mode_execution_tools: None,
            optional_skill_catalog: None,
            tool_guide: None,
            codex_mode: None,
            codex_notice: None,
        }
    }
}

fn select_canonical_openai_tools(
    supports_tools: bool,
    execution_tools: &[ToolDesc],
) -> CanonicalOpenAiTools {
    let alias_registry = build_registry_from_names(
        &execution_tools.iter().map(|tool| tool.name.clone()).collect::<Vec<_>>(),
    );
    build_canonical_openai_tools_from_aliases(alias_registry, supports_tools)
}

fn apply_frozen_system_prompt(
    mut messages: Vec<ChatMessage>,
    frozen_request_prefix: Option<&FrozenRequestPrefix>,
) -> Vec<ChatMessage> {
    let Some(system_prompt) = frozen_request_prefix
        .and_then(|prefix| prefix.system_prompt.as_ref())
        .filter(|text| !text.is_empty())
    else {
        return messages;
    };

    match messages.iter().position(|message| message.role == "system") {
        Some(0) => {
            messages[0].content = ChatContent::SimpleText(system_prompt.clone());
        }
        Some(idx) => {
            let mut system_message = messages.remove(idx);
            system_message.content = ChatContent::SimpleText(system_prompt.clone());
            messages.insert(0, system_message);
        }
        None => {
            messages.insert(
                0,
                ChatMessage::new("system".to_string(), system_prompt.clone()),
            );
        }
    }

    messages
}

pub async fn prepare_chat_passthrough(
    gcx: Arc<GlobalContext>,
    ccx: Arc<AMutex<AtCommandsContext>>,
    t: &HasTokenizerAndEot,
    messages: Vec<ChatMessage>,
    thread: &ThreadParams,
    model_id: &str,
    mode_id: &str,
    tools: Vec<ToolDesc>,
    meta: &ChatMeta,
    sampling_parameters: &mut SamplingParameters,
    options: &ChatPrepareOptions,
) -> Result<PrepareOutcome, String> {
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.message)?;
    let model = resolve_chat_model(caps, model_id)?;
    prepare_chat_passthrough_with_model(
        gcx, ccx, t, messages, thread, model_id, &model, mode_id, tools, meta,
        sampling_parameters, options,
    )
    .await
    .map_err(|error| error.to_string())
}

pub(super) async fn prepare_chat_passthrough_with_model(
    gcx: Arc<GlobalContext>,
    ccx: Arc<AMutex<AtCommandsContext>>,
    t: &HasTokenizerAndEot,
    messages: Vec<ChatMessage>,
    thread: &ThreadParams,
    model_id: &str,
    model_record: &ChatModelRecord,
    mode_id: &str,
    tools: Vec<ToolDesc>,
    meta: &ChatMeta,
    sampling_parameters: &mut SamplingParameters,
    options: &ChatPrepareOptions,
) -> Result<PrepareOutcome, PrepareError> {
    let companion = crate::chat::companion::is_companion(thread);
    let companion_options;
    let options = if companion {
        companion_options = ChatPrepareOptions {
            prepend_system_prompt: false,
            pinned_mode_scope: None,
            project_user_inputs: false,
            allow_at_commands: false,
            allow_tool_prerun: false,
            supports_tools: options.supports_tools && model_record.supports_tools,
            tool_choice: None,
            parallel_tool_calls: Some(false),
            cache_control: options.cache_control,
            append_only_history: options.append_only_history,
            delivery_reconciliation: options.delivery_reconciliation,
            frozen_request_prefix: None,
            code_mode_mcp_lazy: false,
            code_mode_engine_restricted: false,
            code_mode_execution_tools: None,
            optional_skill_catalog: None,
            tool_guide: None,
            codex_mode: None,
            codex_notice: None,
        };
        &companion_options
    } else {
        options
    };
    let supports_tools = options.supports_tools && model_record.supports_tools;
    let tools = if companion { vec![] } else { tools };
    let messages = if companion {
        let mut messages = crate::wiring::buddy::companion_context(
            gcx.clone(), &meta.chat_id, thread, messages, &model_record.base.id,
            options.delivery_reconciliation,
        )
        .await?;
        let tools = if supports_tools {
            HashSet::from(["python".to_owned()])
        } else {
            HashSet::new()
        };
        if !options.delivery_reconciliation {
            messages.insert(1, super::prompts::tool_availability_notice(&tools));
        }
        messages
    } else {
        messages
    };
    // Boundary projection must precede UI filtering, enrichment, and provider conversion.
    let messages = apply_summarization_linearize(messages)?;
    let mut has_rag_results = HasRagResults::new();
    // A work capsule reaches this request only if it was cleared for the request's resolved
    // destination; one cleared elsewhere stays in history but is never sent.
    let destination = crate::privacy::records::provider_destination(&model_record.base.id).id;
    let messages = messages
        .into_iter()
        .filter(|message| {
            !is_never_model_visible(message)
                && message.role != COMPRESSION_REPORT_ROLE
                && crate::coordination::capsule::sendable_to(message, &destination)
        })
        .collect();
    let execution_tools = options
        .code_mode_execution_tools
        .as_deref()
        .unwrap_or(&tools);
    let tool_names: HashSet<String> = execution_tools.iter().map(|x| x.name.clone()).collect();


    let effective_n_ctx =
        effective_context_window(model_record.base.n_ctx, meta.context_tokens_cap);

    // 2. Adapt sampling parameters for reasoning models BEFORE history limiting
    let pinned = super::draft_settings::ordinary_thread(thread)
        && thread.generation_baseline.as_ref().is_some_and(|b| b.model == model_record.base.id);
    normalize_sampling(sampling_parameters, model_record, effective_n_ctx, pinned);
    if let Some(mode) = options.codex_mode {
        use refact_llm::codex::CodexMode;
        super::codex_modes::validate(thread, model_record)?;
        match mode {
            CodexMode::Persistent | CodexMode::Ultra => {
                sampling_parameters.thinking_budget = None;
                sampling_parameters.boost_reasoning = false;
                sampling_parameters.reasoning_effort = if mode == CodexMode::Ultra {
                    Some(super::codex_modes::ultra_effort(model_record)?)
                } else {
                    None
                };
            }
            CodexMode::Standard => {}
        }
    }

    // 3. System prompt injection (decoupled from allow_at_commands)
    let prompt_tool_names = if options.allow_at_commands {
        tool_names.clone()
    } else {
        HashSet::new()
    };
    let task_meta = ccx.lock().await.task_meta.clone();
    let app = AppState::from_gcx(gcx.clone()).await;
    crate::wiring::features::verify_review_child_binding(&app, &meta.chat_id).await?;
    let mut upload_consent = None;
    let has_project_scope = app.chat.sessions.committed_session(&meta.chat_id);
    if let Some(session) = has_project_scope {
        let project_owned = {
            let session = session.lock().await;
            upload_consent = session
                .settings
                .lock()
                .unwrap()
                .turn_settings
                .as_ref()
                .and_then(|pin| pin.upload_consent.clone());
            crate::coordination::scope::session_source_root(&session)
        };
        if let Some(root) = project_owned {
            if crate::wiring::features::review_has_candidate(root, &meta.chat_id).await? {
                if let Some(receipt) = crate::wiring::features::prepare_review_readiness(
                    &app,
                    &meta.chat_id,
                    &meta.request_attempt_id,
                )
                .await?
                {
                    return Ok(PrepareOutcome::Pending {
                        receipt,
                        turn_nonce: meta.request_attempt_id.clone(),
                    });
                }
                let scope = {
                    let session = session.lock().await;
                    crate::worktrees::scope::ExecutionScope::from_thread(&session.thread)
                };
                ccx.lock().await.execution_scope = scope;
            }
        }
    }
    let mut messages = if options.prepend_system_prompt {
        let scope = options.pinned_mode_scope.clone()
            .or(ccx.lock().await.subchat_scope.clone())
            .or_else(|| crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, thread))
            .ok_or_else(|| crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_string())?;
        let (allowed, _) = crate::tools::tools_list::provider_tool_ceiling(&app, &thread.id).await;
        let pinned = PinnedPrompt { thread, scope: &scope, allowed_tools: &allowed, template: None };
        prepend_with_workspace_discovery(
            app.clone(),
            messages,
            meta,
            &task_meta,
            &mut has_rag_results,
            prompt_tool_names,
            mode_id,
            model_id,
            None,
            Some(&scope),
            Some(&pinned),
        )
        .await?
        .messages
    } else {
        messages
    };
    if options.prepend_system_prompt && options.code_mode_execution_tools.is_some() {
        super::prompts::refresh_code_mode_prompt(
            &app,
            &mut messages,
            thread,
            execution_tools,
            &tools,
            true,
            options.code_mode_mcp_lazy,
            options.code_mode_engine_restricted,
        )
        .await;
    }
    // 4. Run @-commands
    let (mut messages, ran_at_commands) = if options.allow_at_commands {
        let mut messages = messages;
        let append_base = options.append_only_history.then(|| messages.clone());
        let review_context = narrow_at_command_scan(&mut messages, options.append_only_history);
        let first_at_result = has_rag_results.in_json.len();
        // Expand only the new user tail. Including earlier results in the attachment
        // budget would change already-sent artifact references on every append.
        let user_start = messages
            .iter()
            .rposition(|m| m.role != "user")
            .map_or(0, |i| i + 1);
        let (mut at_results, _, ran_at_commands) = run_at_commands_locally(
            ccx.clone(),
            t.tokenizer.clone(),
            sampling_parameters.max_new_tokens,
            messages.split_off(user_start),
            &mut has_rag_results,
        )
        .await;
        if append_base.is_some() {
            at_results.retain(|m| matches!(m.role.as_str(), "context_file" | "plain_text"));
        }
        crate::privacy::filename_filter::check_messages(&gcx, &at_results, &model_record.base.id)
            .map_err(String::from)?;
        crate::python_tool::result_artifact::project_attachments(
            &app,
            &meta.chat_id,
            &model_record.base.id,
            &mut at_results,
            effective_n_ctx,
        )
        .await?;
        let results = &mut has_rag_results.in_json;
        results.truncate(first_at_result);
        results.extend(at_results.iter().map(|message| serde_json::json!(message)));
        if let Some(mut base) = append_base {
            // Match append_prepared_context exactly. ContextFile has transient
            // ranking fields that are omitted from the persisted representation.
            for value in &results[first_at_result..] {
                base.push(serde_json::from_value(value.clone()).map_err(|e| e.to_string())?);
            }
            (base, ran_at_commands)
        } else {
            messages.extend(at_results);
            messages.extend(review_context);
            (messages, ran_at_commands)
        }
    } else {
        (messages, false)
    };

    // 5. Tool prerun: trailing assistant calls still obey the provider declaration and grant.
    // Safety: Only execute tool calls from the last message if:
    //   - It's an assistant message with pending tool calls
    //   - The tool calls have not been answered yet (no subsequent tool result messages)
    // This prevents executing tools from injected/external assistant messages.
    let mut ran_tools = false;
    if supports_tools && options.allow_tool_prerun {
        let authority = crate::tools::tools_list::provider_tool_ceiling(&app, &thread.id).await;
        let unanswered_calls = tool_prerun_calls(&messages, |name| {
            tool_names.contains(name)
                && refact_python_catalog::provider_native_tool_names().any(|tool| tool == name)
                && crate::tools::tools_list::provider_tool_allowed(&authority, name)
        });
        if !unanswered_calls.is_empty() {
            ran_tools = true;
            let mut prerun_thread = thread.clone();
            prerun_thread.context_tokens_cap = Some(effective_n_ctx);
            prerun_thread.model = model_record.base.id.clone();
            let (tool_results, _) = execute_tools(
                app.clone(),
                &unanswered_calls,
                &messages,
                &prerun_thread,
                mode_id,
                Some(&prerun_thread.model),
                super::tools::ExecuteToolsOptions::default(),
            )
            .await;
            crate::privacy::filename_filter::check_messages(
                &gcx, &tool_results, &model_record.base.id,
            ).map_err(String::from)?;
            messages.extend(tool_results);
        }
    }

    if let Some(notice) = &options.codex_notice {
        messages.push(notice.clone());
    }
    let canonical_tools = select_canonical_openai_tools(supports_tools, execution_tools);
    let matching_frozen_prefix = options.frozen_request_prefix.as_ref().filter(|prefix| {
        prefix.tools_canonical.as_ref().and_then(Value::as_array) == Some(&canonical_tools.tools)
    });
    let previous_response_id = if options.append_only_history
        || crate::llm::provider_quirks::is_opencode_responses_endpoint(&model_record.base.endpoint)
        || (matching_frozen_prefix.is_none() && options.frozen_request_prefix.is_some())
    {
        None
    } else {
        thread.previous_response_id.clone()
    };
    let native_web_search_enabled = supports_tools
        && crate::tools::tools_list::native_web_search_for_request(
            gcx.clone(),
            mode_id,
            model_record.base.supports_web_search,
            model_record.base.wire_format,
            execution_tools,
        )
        .await;
    let openai_tools = canonical_tools.tools;
    let alias_registry = canonical_tools.alias_registry;

    // 7. Linearize summarization messages first (suppress summarized sources,
    // inline summaries) so history validation, repair and token budgeting all
    // operate on exactly what reaches the model. Running the limiter first
    // mutates/reorders messages, which previously made suppression unreliable
    // and silently re-sent every summarized source under context pressure.
    let mut linearized_msgs = apply_summarization_linearize(messages)?;
    let attachment_images = if !options.project_user_inputs {
        Default::default()
    } else {
        super::attachments::project(
            &app,
            &meta.chat_id,
            model_record,
            effective_n_ctx,
            upload_consent.as_deref(),
            &mut linearized_msgs,
        )
        .await?
    };
    linearized_msgs.iter_mut().for_each(project_author);

    // 7.5. History validation and fixing
    let limited_msgs = if options.append_only_history {
        validate_chat_history(&linearized_msgs)?
    } else {
        fix_and_limit_messages_history(&linearized_msgs, sampling_parameters)?
    };

    // 8. Strip thinking blocks if thinking is disabled
    let mut limited_adapted_msgs = if options.append_only_history {
        limited_msgs
    } else {
        strip_thinking_blocks_if_disabled(limited_msgs, sampling_parameters, model_record)
    };
    limited_adapted_msgs = replace_images_for_text_only_model(limited_adapted_msgs, model_record);

    // OpenAI Responses API stateful multi-turn: when we chain with previous_response_id,
    // we should send only the new tail items (tool outputs and/or new user message).
    let stateful = !companion
        && model_record.base.wire_format == WireFormat::OpenaiResponses
        && previous_response_id.as_ref().is_some_and(|s| !s.is_empty());
    let full_history = stateful
        .then(|| apply_frozen_system_prompt(limited_adapted_msgs.clone(), matching_frozen_prefix));
    if stateful {
        let tail = responses_stateful_tail(limited_adapted_msgs.clone());
        let mut stitched = Vec::new();
        if let Some(sys) = last_system_message(&limited_adapted_msgs) {
            stitched.push(sys);
        }
        stitched.extend(tail);
        limited_adapted_msgs = stitched;
    }

    limited_adapted_msgs = apply_frozen_system_prompt(limited_adapted_msgs, matching_frozen_prefix);
    limited_adapted_msgs = fit_outbound_images_to_budget(
        limited_adapted_msgs,
        refact_core::image_policy::OUTBOUND_IMAGE_BASE64_BUDGET,
    )?;

    if options.codex_mode.is_some() {
        for message in &mut limited_adapted_msgs {
            if let Some(notice) = refact_llm::codex::TurnNotice::read(message) {
                message.content = ChatContent::SimpleText(notice.render());
            }
        }
    }
    let (input_tokens, skill_window_omissions) = fit_optional_skill_catalog(
        &mut limited_adapted_msgs, full_history.as_deref(), options.optional_skill_catalog.as_ref(),
        effective_n_ctx, |messages| super::context_rebuild::estimate_request_input_tokens(
            messages, &openai_tools, t.tokenizer.clone(), model_record.base.image_token_mode,
        ),
    )?;
    let mut remaining = effective_n_ctx.saturating_sub(input_tokens);
    if remaining == 0 {
        return Err(PrepareError::ContextTooLarge {
            input_tokens,
            context_window: effective_n_ctx,
            replay_safe: !ran_at_commands && !ran_tools,
        });
    }
    // A tool guide uses only spare input room, never the reply budget or catalog space.
    if let Some(guide) = options
        .tool_guide
        .as_ref()
        .filter(|_| supports_tools && skill_window_omissions.is_none())
    {
        let cost = super::context_rebuild::estimate_request_input_tokens(
            std::slice::from_ref(guide),
            &[],
            t.tokenizer.clone(),
            model_record.base.image_token_mode,
        )?;
        if cost <= remaining.saturating_sub(sampling_parameters.max_new_tokens.max(1)) {
            let before_clock = limited_adapted_msgs.last().is_some_and(|last| {
                options
                    .codex_notice
                    .as_ref()
                    .is_some_and(|clock| last.message_id == clock.message_id)
            });
            limited_adapted_msgs.insert(
                limited_adapted_msgs.len() - usize::from(before_clock),
                guide.clone(),
            );
            remaining -= cost;
        }
    }
    sampling_parameters.max_new_tokens = sampling_parameters.max_new_tokens.min(remaining);

    // 10. Build LlmRequest
    // Enforce n=1 for chat - multi-choice not supported in streaming accumulation
    let common_params = CommonParams {
        n_ctx: Some(effective_n_ctx),
        max_tokens: sampling_parameters.max_new_tokens,
        temperature: sampling_parameters.temperature,
        top_p: sampling_parameters.top_p,
        frequency_penalty: sampling_parameters.frequency_penalty,
        stop: sampling_parameters.stop.clone(),
        n: Some(1),
    };

    let reasoning = sampling_params_to_reasoning_intent(sampling_parameters, model_record);

    let tool_choice = options.tool_choice.as_ref().map(|tc| match tc {
        ToolChoice::Auto => CanonicalToolChoice::Auto,
        ToolChoice::None => CanonicalToolChoice::None,
        ToolChoice::Required => CanonicalToolChoice::Required,
        ToolChoice::Function {
            name,
        } => {
            let aliased_name = alias_registry.get_alias(name).unwrap_or(name).to_string();
            CanonicalToolChoice::Function {
                name: aliased_name,
            }
        }
    });

    let mut llm_request = LlmRequest::new(model_id.to_string(), limited_adapted_msgs.clone())
        .with_params(common_params)
        .with_tools(openai_tools, tool_choice)
        .with_reasoning(reasoning)
        .with_parallel_tool_calls(
            options.parallel_tool_calls.unwrap_or(false) && model_record.supports_parallel_tools,
        )
        .with_cache_control(options.cache_control);

    llm_request.attachment_images = attachment_images;
    llm_request.native_web_search_enabled = native_web_search_enabled;
    llm_request.append_only_history = options.append_only_history;
    llm_request.codex_mode = options.codex_mode;
    llm_request.output_token_room = Some(
        remaining.min(
            model_record
                .max_output_tokens
                .filter(|limit| *limit > 0)
                .unwrap_or(remaining),
        ),
    );

    if !companion && model_record.base.wire_format == WireFormat::OpenaiResponses {
        llm_request = llm_request.with_previous_response_id(previous_response_id);
    }

    if model_record.base.id.starts_with("openrouter/")
        && !model_record.available_providers.is_empty()
    {
        if let Some(selected_provider) = model_record.selected_provider.as_ref() {
            let mut extra_body = llm_request.extra_body.unwrap_or_default();
            extra_body.insert(
                "provider".to_string(),
                serde_json::json!({"order": [selected_provider]}),
            );
            llm_request.extra_body = Some(extra_body);
        }
    }

    Ok(PrepareOutcome::Ready(PreparedChat {
        llm_request,
        limited_messages: limited_adapted_msgs,
        rag_results: has_rag_results.in_json,
        skill_window_omissions,
    }))
}

/// Try the same provider budget with just the newly prepared catalog removed.
/// Older notices and active skill bodies are never removed or rewritten here.
fn fit_optional_skill_catalog<E>(
    messages: &mut Vec<ChatMessage>,
    full_history: Option<&[ChatMessage]>,
    catalog: Option<&OptionalSkillCatalog>,
    window: usize,
    mut estimate: impl FnMut(&[ChatMessage]) -> Result<usize, E>,
) -> Result<(usize, Option<Vec<String>>), E> {
    let tokens = estimate(full_history.unwrap_or(messages))?;
    if tokens < window {
        return Ok((tokens, None));
    }
    let Some(catalog) = catalog else { return Ok((tokens, None)); };
    let find = |history: &[ChatMessage]| history.iter().position(|message| {
        message.message_id == catalog.message_id
            && crate::ext::skill_activation::is_skill_update(message)
    });
    let Some(index) = find(messages) else { return Ok((tokens, None)); };
    let replace = |history: &mut Vec<ChatMessage>, index| {
        if let Some(replacement) = &catalog.without_catalog {
            history[index] = replacement.clone();
        } else {
            history.remove(index);
        }
    };
    // For Responses continuations the wire contains just the tail, but the
    // provider's context window also includes the history behind the response ID.
    let context = full_history.unwrap_or(messages);
    let Some(context_index) = find(context) else { return Ok((tokens, None)); };
    let mut reduced = context.to_vec();
    replace(&mut reduced, context_index);
    let smaller = estimate(&reduced)?;
    if smaller < window {
        replace(messages, index);
        Ok((smaller, Some(catalog.offered.clone())))
    } else {
        Ok((tokens, None))
    }
}

#[cfg(test)]
fn adapt_sampling_for_reasoning_models(
    sampling_parameters: &mut SamplingParameters,
    model_record: &ChatModelRecord,
    context_window: usize,
) {
    normalize_sampling(sampling_parameters, model_record, context_window, false);
}

pub(super) fn normalize_sampling(
    sampling_parameters: &mut SamplingParameters,
    model_record: &ChatModelRecord,
    context_window: usize,
    pinned: bool,
) {
    sampling_parameters.max_new_tokens = requested_output_tokens(
        sampling_parameters.max_new_tokens,
        model_record,
        context_window,
    );

    if !pinned && sampling_parameters.temperature.is_none() {
        sampling_parameters.temperature = model_record.default_temperature;
    }

    if !pinned && sampling_parameters.frequency_penalty.is_none() {
        sampling_parameters.frequency_penalty = model_record.default_frequency_penalty;
    }

    if pinned {
        let openai = matches!(model_record.base.wire_format, WireFormat::OpenaiChatCompletions | WireFormat::OpenaiResponses);
        let codex = model_record.base.wire_format == WireFormat::OpenaiResponses
            && model_record.base.endpoint.contains("chatgpt.com/backend-api");
        if openai && (!model_record.supports_temperature || model_record.has_reasoning_support() || codex) {
            sampling_parameters.temperature = None;
            sampling_parameters.top_p = None;
        }
        if codex {
            sampling_parameters.frequency_penalty = None;
        }
    }

    let has_reasoning_support = model_record
        .reasoning_effort_options
        .as_ref()
        .is_some_and(|options| !options.is_empty())
        || model_record.supports_thinking_budget
        || model_record.supports_adaptive_thinking_budget;

    if !has_reasoning_support {
        sampling_parameters.reasoning_effort = None;
        sampling_parameters.thinking = None;
        sampling_parameters.thinking_budget = None;
        sampling_parameters.enable_thinking = None;
        return;
    }

    if let Some(ref options) = model_record.reasoning_effort_options {
        if sampling_parameters
            .reasoning_effort
            .as_ref()
            .is_some_and(|effort| {
                !options
                    .iter()
                    .any(|option| ReasoningEffort::from_str_opt(option).as_ref() == Some(effort))
            })
        {
            sampling_parameters.reasoning_effort = None;
        }
    }

    if sampling_parameters.boost_reasoning {
        if model_record.supports_thinking_budget && sampling_parameters.thinking_budget.is_none() {
            let min_budget = tokens().min_budget_tokens;
            let budget = if sampling_parameters.max_new_tokens > min_budget {
                (sampling_parameters.max_new_tokens / 2).max(min_budget)
            } else {
                min_budget
            };
            sampling_parameters.thinking_budget = Some(budget);
        }

        if let Some(ref options) = model_record.reasoning_effort_options {
            if sampling_parameters.reasoning_effort.is_none() {
                let default_effort = if options.iter().any(|option| option == "medium") {
                    Some(ReasoningEffort::Medium)
                } else {
                    options
                        .last()
                        .and_then(|option| ReasoningEffort::from_str_opt(option))
                };
                sampling_parameters.reasoning_effort = default_effort;
            }
        }
    }

    if !model_record
        .reasoning_effort_options
        .as_ref()
        .is_some_and(|options| !options.is_empty())
    {
        sampling_parameters.reasoning_effort = None;
    }
    if !model_record.supports_thinking_budget && !model_record.supports_adaptive_thinking_budget {
        sampling_parameters.thinking_budget = None;
    }
    sampling_parameters.thinking = None;
    sampling_parameters.enable_thinking = None;
}

fn sampling_params_to_reasoning_intent(
    sampling_parameters: &SamplingParameters,
    model_record: &ChatModelRecord,
) -> ReasoningIntent {
    let has_reasoning_support = model_record
        .reasoning_effort_options
        .as_ref()
        .is_some_and(|options| !options.is_empty())
        || model_record.supports_thinking_budget
        || model_record.supports_adaptive_thinking_budget;

    if !has_reasoning_support {
        return ReasoningIntent::Off;
    }

    if let Some(budget) = sampling_parameters.thinking_budget {
        return ReasoningIntent::BudgetTokens(budget);
    }

    if let Some(ref effort) = sampling_parameters.reasoning_effort {
        return match effort {
            ReasoningEffort::NoReasoning => ReasoningIntent::NoReasoning,
            ReasoningEffort::Minimal => ReasoningIntent::Minimal,
            ReasoningEffort::Low => ReasoningIntent::Low,
            ReasoningEffort::Medium => ReasoningIntent::Medium,
            ReasoningEffort::High => ReasoningIntent::High,
            ReasoningEffort::XHigh => ReasoningIntent::XHigh,
            ReasoningEffort::Max => ReasoningIntent::Max,
        };
    }

    if let Some(ref thinking) = sampling_parameters.thinking {
        if thinking.get("type").and_then(|t| t.as_str()) == Some("enabled") {
            if let Some(budget) = thinking.get("budget_tokens").and_then(|b| b.as_u64()) {
                return ReasoningIntent::BudgetTokens(budget as usize);
            }
            return ReasoningIntent::Medium;
        }
    }

    if sampling_parameters.enable_thinking == Some(true) {
        return ReasoningIntent::Medium;
    }

    if sampling_parameters.boost_reasoning {
        return ReasoningIntent::Medium;
    }

    ReasoningIntent::Off
}

fn is_thinking_enabled(sampling_parameters: &SamplingParameters) -> bool {
    sampling_parameters
        .thinking
        .as_ref()
        .and_then(|t| t.get("type"))
        .and_then(|t| t.as_str())
        .map(|t| t == "enabled")
        .unwrap_or(false)
        || sampling_parameters.reasoning_effort.is_some()
        || sampling_parameters.thinking_budget.is_some()
        || sampling_parameters.enable_thinking == Some(true)
}

fn strip_thinking_blocks_if_disabled(
    messages: Vec<ChatMessage>,
    sampling_parameters: &SamplingParameters,
    model_record: &ChatModelRecord,
) -> Vec<ChatMessage> {
    let has_reasoning = model_record
        .reasoning_effort_options
        .as_ref()
        .is_some_and(|options| !options.is_empty())
        || model_record.supports_thinking_budget
        || model_record.supports_adaptive_thinking_budget;
    if !has_reasoning || !is_thinking_enabled(sampling_parameters) {
        let preserve_cloud_code_signatures =
            model_record.base.wire_format == WireFormat::GoogleCloudCode;
        messages
            .into_iter()
            .map(|mut msg| {
                msg.thinking_blocks = if preserve_cloud_code_signatures {
                    msg.thinking_blocks
                        .take()
                        .map(|blocks| {
                            blocks
                                .into_iter()
                                .filter(|block| {
                                    block.get("provider").and_then(Value::as_str)
                                        == Some("google_cloud_code")
                                        && block
                                            .get("signature")
                                            .and_then(Value::as_str)
                                            .is_some_and(|signature| !signature.is_empty())
                                })
                                .collect::<Vec<_>>()
                        })
                        .filter(|blocks| !blocks.is_empty())
                } else {
                    None
                };
                msg.reasoning_content = None;
                msg
            })
            .collect()
    } else {
        messages
    }
}

pub(crate) const TEXT_ONLY_IMAGE_PLACEHOLDER: &str =
    "[image removed: model does not support image input]";

/// Keep non-image inputs on routes with audio or document support but no vision.
fn replace_images_for_text_only_model(
    messages: Vec<ChatMessage>,
    model_record: &ChatModelRecord,
) -> Vec<ChatMessage> {
    if model_record.supports_vision {
        return messages;
    }
    messages
        .into_iter()
        .map(|mut msg| {
            if let ChatContent::Multimodal(elements) = &mut msg.content {
                for element in elements.iter_mut() {
                    if element.is_image() {
                        element.m_type = "text".to_string();
                        element.m_content = TEXT_ONLY_IMAGE_PLACEHOLDER.to_string();
                    }
                }
            }
            msg
        })
        .collect()
}

fn fit_outbound_images_to_budget(
    mut messages: Vec<ChatMessage>,
    budget: usize,
) -> Result<Vec<ChatMessage>, String> {
    for (message_index, message) in messages.iter_mut().enumerate() {
        let ChatContent::Multimodal(elements) = &mut message.content else {
            continue;
        };
        for element in elements.iter_mut() {
            if !element.m_type.starts_with("image/") {
                continue;
            }
            let fitted = refact_core::image_policy::fit_image_base64_to_budget(
                &element.m_type,
                &element.m_content,
                budget,
            )
            .map_err(|error| {
                format!(
                    "outbound image in {} message #{message_index}: {error}",
                    message.role
                )
            })?;
            if let Some((mime, payload)) = fitted {
                element.m_type = mime;
                element.m_content = payload;
            }
        }
    }
    Ok(messages)
}

#[cfg(test)]
#[path = "author_projection_tests.rs"]
mod author_projection_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    #[tokio::test]
    async fn canonical_tool_builders_ignore_scoped_schemas() {
        use refact_tool_api::{ToolSource, ToolSourceType};

        let descriptor = |name: &str| ToolDesc {
            name: name.to_string(),
            display_name: name.to_string(),
            source: ToolSource { source_type: ToolSourceType::Builtin, config_path: String::new() },
            experimental: false,
            allow_parallel: false,
            description: format!("{name} description"),
            input_schema: json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
            output_schema: None,
            annotations: None,
        };
        let tools = vec![descriptor("du p"), descriptor("abc"), descriptor("du p")];
        let mut aliases = ToolAliasRegistry::new();
        let alias = aliases.register("du p");
        assert_ne!(alias, "du p");

        let from_aliases = build_canonical_openai_tools_from_aliases(aliases.clone(), true);
        let names = |tools: &[Value]| tools.iter().map(|tool| tool["function"]["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(names(&from_aliases.tools), refact_python_catalog::provider_native_tool_names().collect::<Vec<_>>());

        let generated = build_canonical_openai_tools(&tools, true);
        assert_eq!(generated.tools, from_aliases.tools);
        assert_eq!(generated.alias_registry.get_alias("du p"), Some(alias.as_str()));

        let unsupported = build_canonical_openai_tools_from_aliases(aliases, false);
        assert!(unsupported.tools.is_empty());
        assert_eq!(unsupported.alias_registry.get_alias("du p"), Some(alias.as_str()));
        let unsupported = build_canonical_openai_tools(&tools, false);
        assert!(unsupported.tools.is_empty());
        assert!(unsupported.alias_registry.get_alias("du p").is_none());
    }

    #[tokio::test]
    async fn skill_catalog_omission_reaches_provider_wire_without_rewriting_history() {
        use crate::ext::{skill_activation::next_skill_update_with_facts, skill_load_diagnostics::NoticeFacts};
        use refact_llm::adapter::{get_adapter, AdapterSettings};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "test/skill-window";
        let settings = AdapterSettings {
            api_key: String::new(), auth_token: String::new(),
            endpoint: "https://example.invalid/v1/chat/completions".into(),
            extra_headers: Default::default(), model_name: id.into(),
            supports_tools: true, supports_reasoning: false, reasoning_type: None,
            supports_temperature: true, supports_max_completion_tokens: false,
            eof_is_done: false, native_web_search_enabled: false, supports_cache_control: false,
        };
        let original = vec![ChatMessage::new("user".into(), "preserve this turn".into())];
        let entry = "budget-probe-skill".to_owned();
        let candidate = format!("## Available skills\n- {entry}: {}", "catalog word ".repeat(600));
        let notice = next_skill_update_with_facts(&original, &[], Some(&candidate), &[], NoticeFacts {
            offered: vec![entry.clone()], ..Default::default()
        }).unwrap();
        let tools = crate::tools::tools_list::provider_tool_specs(true);
        let small_window = super::super::context_rebuild::estimate_request_input_tokens(
            &original, &tools, None, Default::default(),
        ).unwrap() + 1_024;
        let guide = ChatMessage::new("cd_instruction".into(), "guide-probe".into());
        let options = ChatPrepareOptions {
            prepend_system_prompt: false, allow_at_commands: false, allow_tool_prerun: false,
            append_only_history: true,
            tool_guide: Some(guide),
            optional_skill_catalog: Some(OptionalSkillCatalog {
                message_id: notice.message_id.clone(), without_catalog: None, offered: vec![entry.clone()],
            }),
            ..Default::default()
        };
        for wire in [WireFormat::OpenaiChatCompletions, WireFormat::OpenaiResponses, WireFormat::AnthropicMessages] {
            let model = ChatModelRecord {
                base: crate::caps::BaseModelRecord { id: id.into(), n_ctx: 32_000, wire_format: wire, ..Default::default() },
                supports_tools: true, ..Default::default()
            };
            let thread = ThreadParams { model: id.into(), ..Default::default() };
            let mut messages = original.clone();
            messages.push(notice.clone());
            let reserved_window = super::super::context_rebuild::estimate_request_input_tokens(
                &messages,
                &tools,
                None,
                Default::default(),
            )
            .unwrap()
                + make_sampling_params().max_new_tokens;
            for (window, dropped, show_guide) in [
                (small_window, true, false),
                (reserved_window, false, false),
                (32_000, false, true),
            ] {
                let meta = ChatMeta { chat_id: "skill-window".into(), context_tokens_cap: Some(window), ..Default::default() };
                let ccx = AtCommandsContext::new_from_app(app.clone(), window, 1, false,
                    messages.clone(), meta.chat_id.clone(), None, id.into(), None, None).await;
                let PrepareOutcome::Ready(prepared) = prepare_chat_passthrough_with_model(
                    gcx.clone(), Arc::new(AMutex::new(ccx)), &HasTokenizerAndEot::new(None),
                    messages.clone(), &thread, id, &model, "agent", vec![], &meta,
                    &mut make_sampling_params(), &options,
                ).await.unwrap() else { panic!("unexpected pending request") };
                assert_eq!(prepared.skill_window_omissions, dropped.then(|| vec![entry.clone()]));
                let body = get_adapter(wire).build_http(&prepared.llm_request, &settings).unwrap().body.to_string();
                assert_eq!(body.contains(&entry), !dropped);
                assert_eq!(
                    body.contains("guide-probe"),
                    show_guide,
                    "{wire:?} window={window}"
                );
                if window == reserved_window {
                    assert_eq!(
                        prepared.llm_request.params.max_tokens,
                        make_sampling_params().max_new_tokens
                    );
                }
                assert!(body.contains("preserve this turn"));
                assert!(!body.contains("skill_notice_facts"));
            }
        }
    }

    fn make_model_record_no_reasoning() -> ChatModelRecord {
        ChatModelRecord {
            base: Default::default(),
            default_temperature: Some(0.7),
            ..Default::default()
        }
    }

    fn make_sampling_params() -> SamplingParameters {
        SamplingParameters {
            max_new_tokens: 4096,
            temperature: Some(1.0),
            reasoning_effort: None,
            thinking: None,
            enable_thinking: None,
            boost_reasoning: false,
            ..Default::default()
        }
    }

    #[test]
    fn default_output_budget_is_32k_within_model_and_window_limits() {
        let model = |max_output: Option<usize>, default: Option<usize>| ChatModelRecord {
            max_output_tokens: max_output,
            default_max_tokens: default,
            ..Default::default()
        };
        for (requested, max_output, default, window, expected) in [
            (0, None, None, 1_000_000, 32_768),
            (0, Some(128_000), None, 1_000_000, 32_768),
            (0, Some(8_192), None, 1_000_000, 8_192),
            (0, None, None, 16_384, 8_192),
            (0, Some(500_000), None, 12_000, 6_000),
            (0, Some(16_000), Some(8_192), 1_000_000, 8_192),
            (0, Some(4_096), Some(8_192), 1_000_000, 4_096),
            (50_000, Some(128_000), None, 1_000_000, 50_000),
            (200_000, Some(128_000), None, 1_000_000, 128_000),
        ] {
            assert_eq!(
                requested_output_tokens(requested, &model(max_output, default), window),
                expected,
                "requested {requested}, model max {max_output:?}, model default {default:?}, window {window}"
            );
        }
    }

    #[tokio::test]
    async fn appending_tool_results_never_repackages_the_sent_prefix() {
        let (_dir, app, ccx) = crate::tools::tool_python::tests::fixture().await;
        let model = ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "model".into(),
                n_ctx: 32_768,
                ..Default::default()
            },
            supports_tools: true,
            ..Default::default()
        };
        let meta = ChatMeta {
            chat_id: "python-test".into(),
            ..Default::default()
        };
        let options = ChatPrepareOptions {
            prepend_system_prompt: false,
            allow_at_commands: true,
            allow_tool_prerun: false,
            append_only_history: true,
            ..Default::default()
        };
        // Each result fits on its own. Together they cross the former half-window
        // byte estimate on turn two, and would change the artifact URI again on three.
        let mut history = vec![ChatMessage::new("user".into(), "start".into())];
        let mut sent = Vec::new();
        for (id, size) in [("first", 33_000), ("second", 33_000), ("third", 100)] {
            let call = crate::tools::tool_python::tests::call(id, "print(1)", false);
            history.push(ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(vec![call]),
                ..Default::default()
            });
            let body = format!("{id} {}", "a".repeat(size));
            history.push(ChatMessage {
                role: "tool".into(),
                tool_call_id: id.into(),
                content: ChatContent::SimpleText(body.clone()),
                ..Default::default()
            });
            let prepared = prepare_chat_passthrough_with_model(
                app.gcx.clone(),
                ccx.clone(),
                &HasTokenizerAndEot::new(None),
                history.clone(),
                &ThreadParams::default(),
                "model",
                &model,
                "agent",
                vec![],
                &meta,
                &mut SamplingParameters::default(),
                &options,
            )
            .await
            .unwrap();
            let PrepareOutcome::Ready(prepared) = prepared else {
                panic!("unexpected pending request")
            };
            let messages = prepared.llm_request.messages;
            assert_eq!(messages.len(), history.len());
            assert!(
                serde_json::to_vec(&messages[..sent.len()]).unwrap()
                    == serde_json::to_vec(&sent).unwrap(),
                "prefix changed on {id}"
            );
            assert!(messages.last().unwrap().content.content_text_only() == body);
            sent = messages;
        }
    }

    #[tokio::test]
    async fn request_output_fits_grok_context_with_frozen_prompt_and_tools() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "xai_oauth/grok-4.7";
        let model = ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: id.into(),
                n_ctx: 256_000,
                wire_format: WireFormat::OpenaiResponses,
                ..Default::default()
            },
            max_output_tokens: Some(500_000),
            supports_tools: true,
            ..Default::default()
        };
        let thread = ThreadParams {
            model: id.into(),
            ..Default::default()
        };
        let system = "system prompt ".repeat(700);
        let schemas = crate::tools::tools_list::provider_tool_specs(true);
        let options = ChatPrepareOptions {
            prepend_system_prompt: false,
            allow_at_commands: false,
            allow_tool_prerun: false,
            append_only_history: true,
            frozen_request_prefix: Some(FrozenRequestPrefix {
                schema_version: 1,
                system_prompt: Some(system.clone()),
                tools_canonical: Some(json!(schemas)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut sent = Vec::new();
        for (request_cap, requested) in [
            (Some(14_000), 0),
            (Some(14_000), 1_000),
            (Some(14_000), 500_000),
            (None, 0),
        ] {
            let meta = ChatMeta {
                chat_id: "grok-budget-test".into(),
                context_tokens_cap: request_cap,
                ..Default::default()
            };
            let window = request_cap.unwrap_or(256_000);
            let messages = vec![ChatMessage::new("user".into(), "hello".into())];
            let ccx = AtCommandsContext::new_from_app(
                app.clone(),
                window,
                1,
                false,
                messages.clone(),
                meta.chat_id.clone(),
                None,
                id.into(),
                None,
                None,
            )
            .await;
            let mut sampling = SamplingParameters {
                max_new_tokens: requested,
                ..Default::default()
            };
            let prepared = prepare_chat_passthrough_with_model(
                gcx.clone(),
                Arc::new(AMutex::new(ccx)),
                &HasTokenizerAndEot::new(None),
                messages,
                &thread,
                id,
                &model,
                "agent",
                vec![],
                &meta,
                &mut sampling,
                &options,
            )
            .await
            .unwrap();
            let PrepareOutcome::Ready(prepared) = prepared else {
                panic!("unexpected pending request")
            };
            let req = prepared.llm_request;
            assert_eq!(req.params.n_ctx, Some(window));
            assert_eq!(req.messages[0].content.content_text_only(), system);
            assert_eq!(req.tools.as_deref(), Some(schemas.as_slice()));
            sent.push(req.params.max_tokens);
        }
        // The room left in the 14K request window by the frozen prompt and tools.
        let room = sent[2];
        assert!((1_000..14_000).contains(&room), "{room}");
        // The implicit default (32K, at most half of the window: 7,000) and the
        // inherited 500K ceiling are both clamped to that room.
        assert_eq!(sent[0], room.min(7_000));
        assert_eq!(sent[1], 1_000);
        // Without the request cap the implicit default is the full 32K.
        assert_eq!(sent[3], DEFAULT_OUTPUT_TOKENS);
    }

    #[tokio::test]
    async fn review_context_tail_does_not_reexpand_users_across_boundaries() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tracked");
        std::fs::write(&path, "original\n").unwrap();
        let ccx = AtCommandsContext::new(
            gcx,
            8192,
            1,
            false,
            vec![],
            "review-tail-boundaries".into(),
            None,
            String::new(),
            None,
            None,
        )
        .await;
        assert!(ccx.at_commands.contains_key("@file"));
        let ccx = Arc::new(AMutex::new(ccx));
        let review = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "review.context",
            json!({"id": "review"}),
            "Review context",
        );
        let other = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "exec.registry",
            json!({}),
            "Other event",
        );
        let mut assistant = review.clone();
        assistant.role = "assistant".into();
        let mut tool = review.clone();
        tool.role = "tool".into();
        for boundary in [
            assistant,
            tool,
            other,
            ChatMessage::new("event".into(), "unattributed event".into()),
        ] {
            let original = vec![
                ChatMessage::new("user".into(), format!("Review @file {}", path.display())),
                review.clone(),
                boundary,
                review.clone(),
                review.clone(),
            ];
            let mut prefix = original.clone();
            let tail = detach_trailing_review_context(&mut prefix);
            assert_eq!(tail.len(), 2);
            assert_eq!(prefix.len(), 3);
            let mut rag = HasRagResults::new();
            let (mut expanded, produced, ran_at_commands) =
                run_at_commands_locally(ccx.clone(), None, 1024, prefix, &mut rag).await;
            assert!(!produced);
            assert!(!ran_at_commands);
            assert!(rag.in_json.is_empty());
            expanded.extend(tail);
            assert_eq!(
                serde_json::to_value(expanded).unwrap(),
                serde_json::to_value(original).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn trailing_availability_keeps_review_at_file_visible_to_scratch_parser() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tracked");
        std::fs::write(&path, "reviewable content\n").unwrap();
        let ccx = Arc::new(AMutex::new(AtCommandsContext::new(
            gcx, 8192, 1, false, vec![], "notice-at-command".into(), None,
            String::new(), None, None,
        ).await));
        let review = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "review.context", json!({"id": "review"}), "Review context",
        );
        let notice = super::super::prompts::tool_availability_notice(&Default::default());
        let wire_base = vec![
            ChatMessage::new("user".into(), format!("Review @file {}", path.display())),
            review.clone(), notice.clone(),
        ];
        let mut scratch = wire_base.clone();
        let detached = narrow_at_command_scan(&mut scratch, true);
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].message_id, review.message_id);
        let mut rag = HasRagResults::new();
        let (_, produced, parsed) = run_at_commands_locally(ccx, None, 1024, scratch, &mut rag).await;
        assert!(parsed && produced);
        assert!(!rag.in_json.is_empty());
        assert_eq!(wire_base.last().unwrap().tool_call_id, notice.tool_call_id);
    }

    #[tokio::test]
    async fn cache_stability_search_preserves_frozen_date_and_integration_descriptions() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut tools = crate::tools::tools_list::get_tools_for_mode(gcx.clone(), "agent", None)
            .await
            .into_iter()
            .map(|t| t.tool_description())
            .collect::<Vec<_>>();
        let initial = select_canonical_openai_tools(true, &tools);
        let bytes = serde_json::to_vec(&initial.tools).unwrap();
        for tool in &mut tools {
            tool.description = format!(
                "Changed date 2099-01-01 or MCP description: {}",
                tool.description
            );
        }
        let next = select_canonical_openai_tools(true, &tools);
        assert_eq!(bytes, serde_json::to_vec(&next.tools).unwrap());
    }

    #[tokio::test]
    async fn native_search_prepare_request_matrix() {
        use refact_llm::adapter::{get_adapter, AdapterSettings};
        use refact_tool_api::ToolSourceType;
        for case in [
            "builtin",
            "preferred",
            "no_mode",
            "disabled",
            "incapable",
            "no_tools",
            "integration",
            "collision",
        ] {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            let model_id = "test/claude";
            let model = ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.into(),
                    name: model_id.into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_768,
                    supports_web_search: case != "incapable",
                    wire_format: WireFormat::AnthropicMessages,
                    ..Default::default()
                },
                supports_tools: case != "no_tools",
                ..Default::default()
            };
            let mut caps = crate::caps::CodeAssistantCaps::default();
            caps.chat_models
                .insert(model_id.into(), Arc::new(model.clone()));
            let app = AppState::from_gcx(gcx.clone()).await;
            {
                crate::global_context::tests::install_stamped_caps(
                    &app.gcx,
                    Arc::new(caps),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                )
                .await;
            }
            crate::web_search_settings::save_web_search_settings(
                gcx.clone(),
                json!({"prefer_builtin_over_native": case == "preferred"}),
            )
            .await
            .unwrap();
            if case == "disabled" {
                std::fs::write(
                    gcx.config_dir.join("builtin_tools.yaml"),
                    "tools:\n  web_search:\n    enabled: false\n",
                )
                .unwrap();
            }
            let project = tempfile::tempdir().unwrap();
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
            crate::client_state::refresh::publish_startup_modes(&gcx).await;
            let mode = if case == "no_mode" { "shell" } else { "agent" };
            let mut tools = crate::tools::tools_list::get_tools_for_mode(gcx.clone(), mode, None)
                .await
                .into_iter()
                .map(|t| t.tool_description())
                .collect::<Vec<_>>();
            tools.retain(|t| t.name == "web_search");
            if case == "disabled" {
                assert!(tools.is_empty());
            }
            if case == "integration" {
                tools[0].source.source_type = ToolSourceType::Integration;
            }
            if case == "collision" {
                let mut integration = tools[0].clone();
                integration.source.source_type = ToolSourceType::Integration;
                tools.push(integration);
            }
            let messages = vec![ChatMessage::new("user".into(), "hello".into())];
            let ccx = AtCommandsContext::new_from_app(
                app,
                8192,
                1,
                false,
                messages.clone(),
                "native-matrix".into(),
                None,
                model_id.into(),
                None,
                None,
            )
            .await;
            let tokenizer = crate::tokens::cached_tokenizer(gcx.clone(), &model.base)
                .await
                .unwrap();
            let supports_tools = case != "no_tools";
            let outcome = prepare_chat_passthrough(
                gcx,
                Arc::new(AMutex::new(ccx)),
                &HasTokenizerAndEot::new(tokenizer),
                messages,
                &ThreadParams {
                    model: model_id.into(),
                    ..Default::default()
                },
                model_id,
                mode,
                tools,
                &ChatMeta {
                    chat_id: "native-matrix".into(),
                    request_attempt_id: "attempt".into(),
                    chat_remote: false,
                    chat_mode: mode.into(),
                    current_config_file: String::new(),
                    include_project_info: false,
                    context_tokens_cap: Some(32_768),
                    worktree: None,
                },
                &mut make_sampling_params(),
                &ChatPrepareOptions {
                    prepend_system_prompt: false,
                    allow_at_commands: false,
                    allow_tool_prerun: false,
                    supports_tools,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let PrepareOutcome::Ready(prepared) = outcome else {
                panic!("unexpected pending");
            };
            let expected_native = case == "builtin";
            assert_eq!(
                prepared.llm_request.native_web_search_enabled, expected_native,
                "{case}"
            );
            let settings = AdapterSettings {
                api_key: "test".into(),
                auth_token: String::new(),
                endpoint: "https://api.anthropic.com/v1/messages".into(),
                extra_headers: Default::default(),
                model_name: "claude".into(),
                supports_tools,
                supports_reasoning: false,
                reasoning_type: None,
                supports_temperature: true,
                supports_max_completion_tokens: false,
                eof_is_done: false,
                native_web_search_enabled: prepared.llm_request.native_web_search_enabled,
                supports_cache_control: false,
            };
            let body = get_adapter(WireFormat::AnthropicMessages)
                .build_http(
                    &prepared.llm_request,
                    &settings,
                )
                .unwrap()
                .body;
            let sent = body
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            assert_eq!(
                sent.iter()
                    .filter(|t| t["type"] == "web_search_20250305")
                    .count(),
                usize::from(expected_native),
                "{case}"
            );
            assert_eq!(
                sent.iter()
                    .filter(|t| t["name"] == "web_search" && t.get("input_schema").is_some())
                    .count(),
                0,
                "{case}"
            );
            assert_eq!(
                sent.iter().filter(|tool| tool.get("input_schema").is_some()).map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
                if supports_tools { refact_python_catalog::provider_native_tool_names().collect::<Vec<_>>() } else { Vec::new() },
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn opencode_responses_replay_history_even_with_a_saved_response_id() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "opencode/subq-savant-1.4-free";
        let model = ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: id.into(),
                endpoint: "https://opencode.ai/inference/openai/v1/responses".into(),
                n_ctx: 8192,
                wire_format: WireFormat::OpenaiResponses,
                ..Default::default()
            },
            ..Default::default()
        };
        let thread = ThreadParams {
            model: id.into(),
            previous_response_id: Some("resp_prior".into()),
            ..Default::default()
        };
        let messages = vec![
            ChatMessage::new("user".into(), "Remember pebble".into()),
            ChatMessage::new("assistant".into(), "I will remember pebble".into()),
            ChatMessage::new("user".into(), "What did I ask?".into()),
        ];
        let meta = ChatMeta {
            chat_id: "opencode-history-test".into(),
            ..Default::default()
        };
        let ccx = AtCommandsContext::new_from_app(
            app,
            8192,
            1,
            false,
            messages.clone(),
            meta.chat_id.clone(),
            None,
            id.into(),
            None,
            None,
        )
        .await;
        let options = ChatPrepareOptions {
            prepend_system_prompt: false,
            allow_at_commands: false,
            allow_tool_prerun: false,
            append_only_history: false,
            ..Default::default()
        };
        let outcome = prepare_chat_passthrough_with_model(
            gcx,
            Arc::new(AMutex::new(ccx)),
            &HasTokenizerAndEot::new(None),
            messages,
            &thread,
            id,
            &model,
            "agent",
            vec![],
            &meta,
            &mut make_sampling_params(),
            &options,
        )
        .await
        .unwrap();
        let PrepareOutcome::Ready(prepared) = outcome else {
            panic!("unexpected pending request")
        };
        assert!(prepared.llm_request.previous_response_id.is_none());
        assert_eq!(
            prepared
                .llm_request
                .messages
                .iter()
                .map(|message| message.content.content_text_only())
                .collect::<Vec<_>>(),
            ["Remember pebble", "I will remember pebble", "What did I ask?"],
        );
    }

    #[tokio::test]
    async fn code_mode_frozen_prefix_controls_text_and_responses_chain() {
        use crate::tools::tools_description::Tool;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "test/frozen-responses";
        let base = crate::caps::BaseModelRecord {
            id: id.into(),
            name: id.into(),
            tokenizer: "fake".into(),
            n_ctx: 32_768,
            wire_format: WireFormat::OpenaiResponses,
            ..Default::default()
        };
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            id.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: base.clone(),
                supports_tools: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
        let tools = vec![crate::tools::tool_python::ToolPython::default().tool_description()];
        let tokenizer = HasTokenizerAndEot::new(
            crate::tokens::cached_tokenizer(gcx.clone(), &base)
                .await
                .unwrap(),
        );
        for matches in [true, false] {
            let mut schemas = crate::tools::tools_list::provider_tool_specs(true);
            if !matches {
                schemas[0]["function"]["description"] = json!("stale description");
            }
            let messages = vec![
                ChatMessage::new("system".into(), "fresh text".into()),
                ChatMessage::new("user".into(), "hello".into()),
            ];
            let ccx = AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                1,
                false,
                messages.clone(),
                "frozen-responses".into(),
                None,
                id.into(),
                None,
                None,
            )
            .await;
            let thread = ThreadParams {
                model: id.into(),
                previous_response_id: Some("prior-response".into()),
                ..Default::default()
            };
            let options = ChatPrepareOptions {
                prepend_system_prompt: false,
                allow_at_commands: false,
                allow_tool_prerun: false,
                code_mode_execution_tools: Some(tools.clone()),
                frozen_request_prefix: Some(FrozenRequestPrefix {
                    code_mode: true,
                    system_prompt: Some("frozen text".into()),
                    tools_canonical: Some(json!(schemas)),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let outcome = prepare_chat_passthrough(
                gcx.clone(),
                Arc::new(AMutex::new(ccx)),
                &tokenizer,
                messages,
                &thread,
                id,
                "agent",
                tools.clone(),
                &ChatMeta {
                    chat_id: "frozen-responses".into(),
                    include_project_info: false,
                    ..Default::default()
                },
                &mut make_sampling_params(),
                &options,
            )
            .await
            .unwrap();
            let PrepareOutcome::Ready(prepared) = outcome else {
                panic!("unexpected pending")
            };
            assert_eq!(
                prepared.llm_request.previous_response_id.as_deref(),
                matches.then_some("prior-response")
            );
            assert_eq!(
                prepared.llm_request.messages[0].content.content_text_only(),
                if matches { "frozen text" } else { "fresh text" }
            );
        }
    }

    #[tokio::test]
    async fn python_only_execution_tools_still_send_the_full_canonical_schema() {
        use crate::tools::tools_description::Tool;
        let tools = [crate::tools::tool_python::ToolPython::default().tool_description()];
        let selected = select_canonical_openai_tools(true, &tools);
        assert_eq!(selected.tools, crate::tools::tools_list::provider_tool_specs(true));
    }

    #[tokio::test]
    async fn python_tool_schema_sent_to_claude_has_no_root_combinators() {
        use crate::tools::tools_description::Tool;
        use refact_llm::adapter::{get_adapter, AdapterSettings};

        let tools = [crate::tools::tool_python::ToolPython::default().tool_description()];
        let settings = AdapterSettings {
            api_key: "test".into(),
            auth_token: String::new(),
            endpoint: "https://api.anthropic.com/v1/messages".into(),
            extra_headers: Default::default(),
            model_name: "claude".into(),
            supports_tools: true,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        };
        let canonical = select_canonical_openai_tools(true, &tools);
        let mut req = LlmRequest::new(
            "test/claude".into(),
            vec![ChatMessage::new("user".into(), "hello".into())],
        );
        req.tools = Some(canonical.tools);
        let body = get_adapter(WireFormat::AnthropicMessages)
            .build_http(&req, &settings)
            .unwrap()
            .body;
        let tool = &body["tools"][0];
        assert_eq!(tool["name"], "python");
        let schema = &tool["input_schema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["code"]["type"], "string");
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["hard_restart"])
        );
        for keyword in ["oneOf", "allOf", "anyOf"] {
            assert!(
                schema.get(keyword).is_none(),
                "invalid root keyword {keyword}: {schema}"
            );
        }
    }

    #[tokio::test]
    async fn search_catalog_sends_the_provider_tool_specs() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let tools = crate::tools::tools_list::get_tools_for_mode(gcx.clone(), "agent", None)
            .await
            .into_iter()
            .map(|tool| tool.tool_description())
            .collect::<Vec<_>>();
        let selected = select_canonical_openai_tools(true, &tools);
        assert_eq!(selected.tools, crate::tools::tools_list::provider_tool_specs(true));
        let selected = select_canonical_openai_tools(true, &[]);
        assert!(!selected
            .tools
            .iter()
            .any(
                |tool| tool.pointer("/function/name").and_then(Value::as_str) == Some("web_search")
            ));
    }

    #[tokio::test]
    async fn prepare_fits_oversized_outbound_image_without_touching_small_one() {
        use base64::Engine;
        use refact_core::chat_types::MultimodalElement;

        let model_id = "test/vision";
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model_id.to_string(),
            Arc::new(ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.to_string(),
                    name: model_id.to_string(),
                    n_ctx: 8192,
                    tokenizer: "fake".to_string(),
                    ..Default::default()
                },
                supports_multimodality: true,
                supports_vision: true,
                ..Default::default()
            }),
        );
        {
            let app = AppState::from_gcx(gcx.clone()).await;
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }

        let mut seed = 0x9e37_79b9u32;
        let noise = image::RgbImage::from_fn(1500, 1000, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut png = Vec::new();
        noise
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let large = base64::engine::general_purpose::STANDARD.encode(png);
        assert!(large.len() > 5_000_000);
        let mut small_png = Vec::new();
        image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 128]))
            .write_to(
                &mut std::io::Cursor::new(&mut small_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let small = base64::engine::general_purpose::STANDARD.encode(small_png);
        let element = |m_type: &str, m_content: &str| MultimodalElement {
            m_type: m_type.to_string(),
            m_content: m_content.to_string(),
        };
        let user = ChatMessage {
            role: "user".to_string(),
            content: ChatContent::Multimodal(vec![
                element("text", "look"),
                element("image/png", &large),
                element("image/png", &small),
            ]),
            ..Default::default()
        };
        let messages = vec![user];

        let app = AppState::from_gcx(gcx.clone()).await;
        let ccx = AtCommandsContext::new_from_app(
            app,
            8192,
            1,
            false,
            messages.clone(),
            "image-budget-chat".to_string(),
            None,
            model_id.to_string(),
            None,
            None,
        )
        .await;
        let tokenizer = crate::tokens::cached_tokenizer(
            gcx.clone(),
            &crate::caps::BaseModelRecord {
                id: model_id.to_string(),
                name: model_id.to_string(),
                tokenizer: "fake".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let options = ChatPrepareOptions {
            prepend_system_prompt: false,
            allow_at_commands: false,
            allow_tool_prerun: false,
            ..Default::default()
        };
        let prepared = prepare_chat_passthrough(
            gcx,
            Arc::new(AMutex::new(ccx)),
            &HasTokenizerAndEot::new(tokenizer),
            messages,
            &ThreadParams {
                model: model_id.to_string(),
                ..Default::default()
            },
            model_id,
            "agent",
            vec![],
            &ChatMeta {
                chat_id: "image-budget-chat".to_string(),
                request_attempt_id: "attempt".to_string(),
                chat_remote: false,
                chat_mode: "agent".to_string(),
                current_config_file: String::new(),
                include_project_info: false,
                context_tokens_cap: Some(8192),
                worktree: None,
            },
            &mut make_sampling_params(),
            &options,
        )
        .await
        .unwrap();

        let PrepareOutcome::Ready(prepared) = prepared else {
            panic!("unexpected Review pending");
        };
        let sent = prepared
            .llm_request
            .messages
            .iter()
            .find(|message| message.role == "user")
            .unwrap();
        let ChatContent::Multimodal(elements) = &sent.content else {
            panic!("expected multimodal user content");
        };
        assert_eq!(elements.len(), 3);
        assert_eq!(
            (elements[0].m_type.as_str(), elements[0].m_content.as_str()),
            ("text", "look")
        );
        assert_eq!(elements[1].m_type, "image/jpeg");
        assert!(elements[1].m_content.len() <= 5_000_000);
        let fitted = base64::engine::general_purpose::STANDARD
            .decode(&elements[1].m_content)
            .unwrap();
        assert_eq!(
            refact_core::chat_types::probe_image_dimensions(&fitted).unwrap(),
            (1500, 1000)
        );
        assert_eq!(
            (elements[2].m_type.as_str(), elements[2].m_content.as_str()),
            ("image/png", small.as_str())
        );
    }

    #[test]
    fn outbound_image_budget_propagates_tool_image_errors() {
        let message = ChatMessage {
            role: "tool".to_string(),
            tool_call_id: "screenshot".to_string(),
            content: ChatContent::Multimodal(vec![refact_core::chat_types::MultimodalElement {
                m_type: "image/png".to_string(),
                m_content: "A".repeat(400),
            }]),
            ..Default::default()
        };
        let error = fit_outbound_images_to_budget(vec![message], 100).unwrap_err();
        assert!(
            error.starts_with(
                "outbound image in tool message #0: cannot fit image/png image (400 base64 bytes) into 100"
            ),
            "{error}"
        );
    }

    #[test]
    fn test_strip_thinking_blocks_preserves_cloud_code_signatures() {
        let mut model = make_model_record_no_reasoning();
        model.base.wire_format = WireFormat::GoogleCloudCode;
        let params = make_sampling_params();
        let msgs = vec![ChatMessage {
            reasoning_content: Some("hidden reasoning".into()),
            thinking_blocks: Some(vec![
                serde_json::json!({
                    "type": "thinking",
                    "provider": "google_cloud_code",
                    "thinking": "signed reasoning",
                    "signature": "sig-google"
                }),
                serde_json::json!({
                    "type": "thinking",
                    "thinking": "unsigned reasoning"
                }),
            ]),
            content: ChatContent::SimpleText("answer".into()),
            ..Default::default()
        }];

        let result = strip_thinking_blocks_if_disabled(msgs, &params, &model);

        assert_eq!(result[0].reasoning_content, None);
        let blocks = result[0].thinking_blocks.as_ref().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["provider"], "google_cloud_code");
        assert_eq!(blocks[0]["signature"], "sig-google");
    }
}

#[cfg(test)]
mod thread_sampling_tests {
    use super::*;

    #[test]
    fn inherited_reasoning_normalizes_for_nonreasoning_child_model() {
        let thread = ThreadParams {
            reasoning_effort: Some("high".into()),
            boost_reasoning: Some(true),
            thinking_budget: Some(1234),
            ..Default::default()
        };
        let mut sampling = sampling_parameters_for_thread(
            &Default::default(),
            &Default::default(),
            &thread,
            "plain/model",
        );
        adapt_sampling_for_reasoning_models(&mut sampling, &ChatModelRecord::default(), 8192);
        assert_eq!(sampling.reasoning_effort, None);
        assert_eq!(sampling.thinking_budget, None);
    }

    #[test]
    fn shared_sampling_preserves_all_reasoning_efforts_and_raw_overrides() {
        let mut defaults = refact_core::provider_types::ProviderDefaults::default();
        defaults.chat.temperature = Some(0.2);
        defaults.chat.max_new_tokens = Some(5678);
        defaults.chat.reasoning_effort = Some("high".into());
        let models = crate::caps::DefaultModels {
            chat_default_model: "test/model".into(),
            ..Default::default()
        };
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            let parent = ThreadParams {
                temperature: Some(0.7),
                frequency_penalty: Some(-0.3),
                max_tokens: Some(1234),
                boost_reasoning: Some(true),
                thinking_budget: Some(345),
                reasoning_effort: Some(effort.into()),
                ..Default::default()
            };
            let child = parent.clone();
            let parent_sampling =
                sampling_parameters_for_thread(&defaults, &models, &parent, "test/model");
            let child_sampling =
                sampling_parameters_for_thread(&defaults, &models, &child, "test/model");
            assert_eq!(
                serde_json::to_value(&parent_sampling).unwrap(),
                serde_json::to_value(&child_sampling).unwrap()
            );
            assert_eq!(
                parent_sampling.reasoning_effort,
                ReasoningEffort::from_str_opt(effort)
            );
            assert_eq!(parent_sampling.temperature, Some(0.7));
            assert_eq!(parent_sampling.frequency_penalty, Some(-0.3));
            assert_eq!(parent_sampling.max_new_tokens, 1234);
            assert_eq!(parent_sampling.thinking_budget, Some(345));
            assert!(parent_sampling.boost_reasoning);
        }
        let fallback = sampling_parameters_for_thread(
            &defaults,
            &models,
            &ThreadParams::default(),
            "test/model",
        );
        assert_eq!(fallback.temperature, Some(0.2));
        assert_eq!(fallback.max_new_tokens, 5678);
        assert_eq!(fallback.reasoning_effort, Some(ReasoningEffort::High));
    }
}
