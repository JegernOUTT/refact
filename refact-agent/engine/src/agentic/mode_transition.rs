pub use refact_agentic::mode_transition::{
    ConversationMetadata, FileReference, ParsedDecisions, TransitionContextBudget,
    assemble_new_chat as assemble_new_chat_pure, calculate_transition_context_budget,
    carried_goal_messages, carried_plan_messages, context_file_rendered_symbols,
    count_images_in_messages, current_base_goal_message, extract_conversation_metadata,
    extract_initial_plan_text, format_annotated_messages, format_budget_summary, format_file_list,
    format_memory_list, insert_goal_messages_before_plan, is_goal_delta_event,
    is_live_agents_snapshot, message_symbols, normalize_control_metadata,
    normalize_goal_message_content, parse_llm_response, push_context_file_with_budget,
    text_symbols, transfer_goal_ownership, GoalTransferResult, truncate_utf8,
};

use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use refact_context_api::PathsAccess;
use refact_core::chat_types::REBUILT_SUMMARY_EXTRA_KEY;

use crate::call_validation::{ChatContent, ChatMessage};
use crate::global_context::GlobalContext;
use crate::subchat::{
    run_subchat, resolve_subchat_config_with_explicit_params, resolve_subchat_model,
    ExplicitSubchatSpec, TraceParent, AUXILIARY_TEXT_STEPS,
};
use crate::yaml_configs::mode_scope::{committed_subagent_config, ModeScope};

const SUBAGENT_ID: &str = "mode_transition";

#[derive(Clone, Debug)]
pub struct AgenticPathContext {
    cache_dir: PathBuf,
    config_dir: PathBuf,
    workspace_folders: Vec<PathBuf>,
}

impl AgenticPathContext {
    pub fn from_context<T: PathsAccess + ?Sized>(context: &T) -> Self {
        Self {
            cache_dir: context.cache_dir(),
            config_dir: context.config_dir(),
            workspace_folders: context.workspace_folders(),
        }
    }
}

impl PathsAccess for AgenticPathContext {
    fn cache_dir(&self) -> PathBuf {
        self.cache_dir.clone()
    }

    fn config_dir(&self) -> PathBuf {
        self.config_dir.clone()
    }

    fn workspace_folders(&self) -> Vec<PathBuf> {
        self.workspace_folders.clone()
    }
}

pub type ReconstructionHints = ParsedDecisions;

pub struct ReconstructionRequest<'a> {
    pub messages: &'a [ChatMessage],
    pub target_mode: &'a str,
    pub target_mode_description: &'a str,
    pub parent_chat_id: Option<&'a str>,
    pub model_override: Option<String>,
    pub chat_model: Option<String>,
    pub abort_flag: Option<Arc<AtomicBool>>,
    pub abort_token: Option<tokio_util::sync::CancellationToken>,
    pub hints: Option<ReconstructionHints>,
    pub preserve_goal_messages: bool,
    pub live_agents_scope: Option<&'a str>,
    /// The initiating chat's bound project scope, used for transition prompt and subagent policy.
    pub mode_scope: Option<ModeScope>,
}

pub struct ReconstructionOutcome {
    pub messages: Vec<ChatMessage>,
    pub decisions: ParsedDecisions,
    pub model: String,
    pub budget: TransitionContextBudget,
    pub reread_paths: Vec<String>,
}

fn check_cancelled(request: &ReconstructionRequest<'_>) -> Result<(), String> {
    if request
        .abort_flag
        .as_ref()
        .is_some_and(|f| f.load(Ordering::Acquire))
        || request
            .abort_token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
    {
        Err("Context reconstruction cancelled".into())
    } else {
        Ok(())
    }
}

const ANALYSIS_PREVIEW_CAP: usize = 16_000;

struct AnalysisEntry<'a> {
    id: &'a str,
    message: &'a ChatMessage,
    text: String,
    mandatory: bool,
}

fn is_control_message(message: &ChatMessage) -> bool {
    matches!(message.role.as_str(), "plan" | "goal")
        || message
            .extra
            .get("event")
            .and_then(|e| e.get("subkind"))
            .and_then(|s| s.as_str())
            .is_some_and(|s| matches!(s, "plan_delta" | "goal_delta" | "goal_pursuit"))
}

pub(crate) fn replace_live_agents_context(
    messages: &[ChatMessage],
    snapshot: Option<ChatMessage>,
) -> Vec<ChatMessage> {
    messages
        .iter()
        .filter(|message| !is_live_agents_snapshot(message))
        .cloned()
        .chain(snapshot)
        .collect()
}

/// Redact before *any* analyzer input (including derived file lists and size estimates).
/// Keep source indices: MSG_IDs in the analyzer's response address the original history.
fn capsule_free_history(messages: &[ChatMessage]) -> std::borrow::Cow<'_, [ChatMessage]> {
    let capsule = |m: &ChatMessage| {
        m.extra
            .contains_key(crate::coordination::capsule::CAPSULE_MARKER_KEY)
    };
    if !messages
        .iter()
        .any(|m| capsule(m) || crate::chat::author::signed_by(m).is_some())
    {
        return std::borrow::Cow::Borrowed(messages);
    }
    std::borrow::Cow::Owned(
        messages
            .iter()
            .map(|m| {
                if capsule(m) {
                    let mut empty = ChatMessage::default();
                    empty.extra.insert("_ui_only".into(), true.into());
                    empty
                } else {
                    let mut projected = m.clone();
                    crate::chat::prepare::project_author(&mut projected);
                    projected
                }
            })
            .collect(),
    )
}

/// The current request and plan/goal controls stay whole, even on retries.
fn analysis_entries(metadata: &ConversationMetadata) -> Vec<AnalysisEntry<'_>> {
    let latest_user = metadata.annotated_messages.iter().rposition(|(_, m)| {
        m.role == "user" && !refact_chat_api::diagnostics::is_never_model_visible(m)
    });
    metadata
        .annotated_messages
        .iter()
        .enumerate()
        .filter(|(_, (_, message))| !refact_chat_api::diagnostics::is_never_model_visible(message))
        .map(|(index, (id, message))| AnalysisEntry {
            id,
            message,
            text: if is_live_agents_snapshot(message) {
                format!(
                    "{}\n{}",
                    message.content.content_text_only(),
                    message
                        .extra
                        .get("event")
                        .and_then(|event| event.get("payload"))
                        .map(|payload| payload.to_string())
                        .unwrap_or_default()
                )
            } else {
                refact_core::edit_results::project_edit_result(message)
                    .content
                    .content_text_only()
            },
            mandatory: Some(index) == latest_user
                || is_control_message(message)
                || is_live_agents_snapshot(message),
        })
        .collect()
}

/// Start with the normal analysis previews. Only a provider rejection permits dropping
/// the largest output, then shortening the other previews on further rejections.
fn render_annotated_messages(entries: &[AnalysisEntry<'_>], retry_cap: Option<usize>) -> String {
    let omitted = retry_cap.and_then(|_| {
        entries
            .iter()
            .filter(|entry| {
                !entry.mandatory
                    && entry.message.preserve != Some(true)
                    && matches!(
                        entry.message.role.as_str(),
                        "tool" | "context_file" | "plain_text" | "diff"
                    )
            })
            .max_by_key(|entry| entry.text.len())
            .map(|entry| entry.id)
    });
    let mut out = String::new();
    for entry in entries {
        let cap = if entry.mandatory || entry.message.preserve == Some(true) {
            ANALYSIS_PREVIEW_CAP
        } else {
            retry_cap.unwrap_or(ANALYSIS_PREVIEW_CAP)
        };
        out.push_str(&format!("[{}] [{}]\n", entry.id, entry.message.role));
        if Some(entry.id) == omitted {
            out.push_str("...\n");
            continue;
        }
        if entry.mandatory {
            out.push_str(&entry.text);
        } else {
            out.push_str(&truncate_utf8(&entry.text, cap));
        }
        out.push('\n');
        for call in entry.message.tool_calls.iter().flatten() {
            out.push_str(&format!(
                "tool: {} {}\n",
                call.function.name,
                truncate_utf8(&call.function.arguments, cap)
            ));
        }
    }
    out
}

#[derive(Debug)]
pub(crate) struct ReconstructionFailure {
    pub(crate) message: String,
    pub(crate) context_rejected: bool,
}

impl From<String> for ReconstructionFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            context_rejected: false,
        }
    }
}

fn analysis_edit_paths(message: &ChatMessage) -> Vec<PathBuf> {
    if !matches!(message.role.as_str(), "diff" | "tool") {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if message.role == "diff" || message.extra.contains_key("edit_result") {
        if let ChatContent::SimpleText(text) = &message.content {
            for chunk in serde_json::from_str::<Vec<crate::call_validation::DiffChunk>>(text)
                .unwrap_or_default()
            {
                paths.push(PathBuf::from(chunk.file_name));
                paths.extend(
                    chunk
                        .file_name_rename
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from),
                );
            }
        }
        if let Some(files) = message
            .extra
            .get(refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY)
            .and_then(|output| output.get("files"))
            .and_then(serde_json::Value::as_array)
        {
            paths.extend(
                files
                    .iter()
                    .flat_map(|file| {
                        ["path", "renamed_from"].into_iter().filter_map(|key| {
                            file.get(key)
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                    })
                    .map(PathBuf::from),
            );
        }
    }
    paths
}

async fn analyze_reconstruction(
    gcx: Arc<GlobalContext>,
    request: &ReconstructionRequest<'_>,
) -> Result<(ParsedDecisions, String, TransitionContextBudget), ReconstructionFailure> {
    check_cancelled(request)?;
    if request.messages.is_empty() {
        return Err("The provided chat is empty".to_owned().into());
    }
    let scope = request
        .mode_scope
        .clone()
        .unwrap_or_else(|| ModeScope::for_new_chat(&gcx));
    let subagent = committed_subagent_config(&gcx, &scope, SUBAGENT_ID, None)
        .await
        .ok_or_else(|| "mode_transition config not found".to_owned())?;
    let template = subagent
        .messages
        .user_template
        .as_ref()
        .ok_or_else(|| "Missing reconstruction prompt".to_owned())?;
    let params =
        crate::subchat::load_subchat_params_in_scope(gcx.clone(), SUBAGENT_ID, &scope).await?;
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.to_string())?;
    let candidates = analysis_model_candidates(
        request.model_override.as_deref(),
        request.chat_model.as_deref(),
        &caps.defaults,
    );
    let budget = calculate_transition_context_budget(request.messages);
    let metadata = extract_conversation_metadata(request.messages);
    let hints = request
        .hints
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let entries = analysis_entries(&metadata);
    let file_list = format_file_list(&metadata);
    let memory_list = format_memory_list(&metadata);
    let budget_summary = format_budget_summary(budget, request.messages);
    let render = |retry_cap| {
        format!(
            "{}\nCaller preservation hints (source-grounded only): {}",
            template
                .replace("{target_mode}", request.target_mode)
                .replace("{target_mode_description}", request.target_mode_description)
                .replace(
                    "{annotated_message_list}",
                    &render_annotated_messages(&entries, retry_cap),
                )
                .replace("{file_list}", &file_list)
                .replace("{memory_list}", &memory_list)
                .replace("{budget_summary}", &budget_summary)
                .replace(
                    "{live_agents_policy}",
                    if request.live_agents_scope.is_some() {
                        "A fresh live-subagents event (source agents.compression_context) is carried verbatim by the backend. Reference its exact agent IDs and pending questions where they drive next actions; do not restate its payload."
                    } else {
                        "Any live-subagents event in source history is historical context, not a mandatory carried snapshot. Preserve relevant exact agent IDs, ownership and pending questions in the summary/pending tasks. Agents remain owned by their original chat; do not imply transfer."
                    },
                ),
            hints
        )
    };
    let edit_paths: Vec<_> = entries
        .iter()
        .flat_map(|entry| analysis_edit_paths(entry.message))
        .collect();
    let paths: Arc<[PathBuf]> = metadata
        .context_files
        .iter()
        .chain(&metadata.edited_files)
        .map(|file| Path::new(&file.path))
        .chain(metadata.memory_paths.iter().map(Path::new))
        .chain(edit_paths.iter().map(PathBuf::as_path))
        .chain(entries.iter().flat_map(|entry| {
            crate::privacy::filename_filter::context_file_paths(std::slice::from_ref(entry.message))
                .chain(crate::agents::launch_spec::launch_source_paths(
                    entry.message,
                ))
        }))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .map(Path::to_owned)
        .collect();
    let mut last_error = String::from("No analysis model is configured").into();
    for model in candidates {
        check_cancelled(request)?;
        if let Some(dispatch) = crate::chat::stream_core::reconstruction_dispatch() {
            dispatch.verify(&gcx.provider_dispatch_authority)?;
        }
        let mut params = params.clone();
        params.subchat_model = model.clone();
        match analyze_with_model(gcx.clone(), request, params, &paths, &render).await {
            Ok((decisions, resolved)) => return Ok((decisions, resolved, budget)),
            Err(error) => {
                check_cancelled(request)?;
                if crate::subchat::terminal_provider_delivery_failure(&error.message) {
                    return Err(error);
                }
                tracing::warn!(
                    "reconstruction analysis with '{model}' failed: {}",
                    refact_chat_api::diagnostics::safe_provider_error_diagnostic(&error.message)
                );
                last_error = error;
            }
        }
    }
    Err(last_error)
}

/// An explicitly requested model is used as-is; otherwise the chat's own model is tried
/// first, then the default chat slots.
fn analysis_model_candidates(
    explicit: Option<&str>,
    chat_model: Option<&str>,
    defaults: &crate::caps::DefaultModels,
) -> Vec<String> {
    if let Some(explicit) = explicit.map(str::trim).filter(|model| !model.is_empty()) {
        return vec![explicit.to_string()];
    }
    let mut candidates: Vec<String> = Vec::new();
    for model in [
        chat_model,
        Some(defaults.chat_default_model.as_str()),
        Some(defaults.chat_model_2.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    {
        if !model.is_empty() && !candidates.iter().any(|known| known == model) {
            candidates.push(model.to_string());
        }
    }
    candidates
}

async fn analyze_with_model(
    gcx: Arc<GlobalContext>,
    request: &ReconstructionRequest<'_>,
    params: crate::call_validation::SubchatParameters,
    paths: &Arc<[PathBuf]>,
    render: impl Fn(Option<usize>) -> String,
) -> Result<(ParsedDecisions, String), ReconstructionFailure> {
    let model = resolve_subchat_model(gcx.clone(), &params).await?;
    let spec = ExplicitSubchatSpec {
        params,
        model: model.clone(),
        autonomous_no_confirm: false,
    };
    let mut config = resolve_subchat_config_with_explicit_params(
        gcx.clone(),
        SUBAGENT_ID,
        &spec,
        false,
        None,
        None,
        None,
        None,
        None,
        Some(vec![]),
        AUXILIARY_TEXT_STEPS,
        false,
        "agent".into(),
        None,
        None,
        None,
        None,
        request.abort_flag.clone(),
        0,
    )
    .await?;
    config.bound_scope = request.mode_scope.clone().or(config.bound_scope);
    config.trace_parent = TraceParent::from_parts(request.parent_chat_id, None);
    config.abort_token = request.abort_token.clone();
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.to_string())?;
    let model_rec = crate::caps::resolve_chat_model(caps, &model)?;
    let mut prompt = render(None);
    let mut retries = [ANALYSIS_PREVIEW_CAP, 2_000, 250]
        .into_iter()
        .map(|cap| render(Some(cap)));
    let result = loop {
        check_cancelled(request)?;
        let sent_len = prompt.len();
        let analysis = ChatMessage::new("user".into(), prompt);
        let send = crate::chat::stream_core::RECONSTRUCTION_DELIVERY_FENCE.scope(
            (),
            crate::chat::stream_core::FLATTENED_CONTEXT_PATHS.scope(
                paths.clone(),
                run_subchat(gcx.clone(), vec![analysis], config.clone()),
            ),
        );
        let response = if let Some(dispatch) = crate::chat::stream_core::reconstruction_dispatch() {
            dispatch.with_candidate(&gcx, &model_rec.base, send).await?
        } else {
            send.await
        };
        let message = match response {
            Ok(result) => break result,
            Err(message) => message,
        };
        if crate::subchat::terminal_provider_delivery_failure(&message)
            || !refact_core::retry_policy::classify_llm_error_for_retry(&message).is_context_limit()
        {
            return Err(message.into());
        }
        check_cancelled(request)?;
        let Some(smaller) = retries.find(|candidate| candidate.len() < sent_len) else {
            return Err(ReconstructionFailure {
                message,
                context_rejected: true,
            });
        };
        tracing::warn!(
            "reconstruction analysis rejected as too long, retrying with less history: {}",
            refact_chat_api::diagnostics::safe_provider_error_diagnostic(&message)
        );
        prompt = smaller;
    };
    check_cancelled(request)?;
    let response = result
        .messages
        .last()
        .filter(|m| m.role == "assistant" && m.tool_calls.as_ref().is_none_or(|c| c.is_empty()))
        .ok_or_else(|| "No reconstruction analysis answer generated".to_owned())?;
    let decisions = parse_llm_response(&response.content.content_text_only());
    refact_agentic::mode_transition::validate_decisions(&decisions, request.messages)?;
    Ok((decisions, model))
}

pub async fn reconstruct_context(
    gcx: Arc<GlobalContext>,
    request: ReconstructionRequest<'_>,
) -> Result<ReconstructionOutcome, String> {
    reconstruct_context_with_failure(gcx, request, &[])
        .await
        .map_err(|error| error.message)
}

pub(crate) async fn reconstruct_context_with_failure(
    gcx: Arc<GlobalContext>,
    request: ReconstructionRequest<'_>,
    verbatim_continuation: &[ChatMessage],
) -> Result<ReconstructionOutcome, ReconstructionFailure> {
    reconstruct_context_inner(gcx, request, false, &[], verbatim_continuation).await
}

pub async fn reconstruct_context_with_carried_skills(
    gcx: Arc<GlobalContext>,
    request: ReconstructionRequest<'_>,
    carried_skills: &[ChatMessage],
) -> Result<ReconstructionOutcome, String> {
    reconstruct_context_inner(gcx, request, true, carried_skills, &[])
        .await
        .map_err(|error| error.message)
}

async fn reconstruct_context_inner(
    gcx: Arc<GlobalContext>,
    request: ReconstructionRequest<'_>,
    enforce_symbol_budget: bool,
    carried_skills: &[ChatMessage],
    verbatim_continuation: &[ChatMessage],
) -> Result<ReconstructionOutcome, ReconstructionFailure> {
    check_cancelled(&request)?;
    let live_before = match request.live_agents_scope {
        Some(scope) => {
            Some(crate::agents::compression_context::collect_live_agents(gcx.clone(), scope).await?)
        }
        None => None,
    };
    let source = match &live_before {
        Some(snapshot) => replace_live_agents_context(request.messages, snapshot.to_message()),
        None => request.messages.to_vec(),
    };
    let source = capsule_free_history(&source);
    let request = ReconstructionRequest {
        messages: &source,
        target_mode: request.target_mode,
        target_mode_description: request.target_mode_description,
        parent_chat_id: request.parent_chat_id,
        model_override: request.model_override,
        chat_model: request.chat_model,
        abort_flag: request.abort_flag,
        abort_token: request.abort_token,
        hints: request.hints,
        preserve_goal_messages: request.preserve_goal_messages,
        live_agents_scope: request.live_agents_scope,
        mode_scope: request.mode_scope.clone(),
    };
    let (mut decisions, model, budget) = analyze_reconstruction(gcx.clone(), &request).await?;
    let live_agents = match (request.live_agents_scope, live_before) {
        (Some(scope), Some(before)) => {
            let after =
                crate::agents::compression_context::collect_live_agents(gcx.clone(), scope).await?;
            after.merged_with_earlier(before).to_message()
        }
        _ => None,
    };
    let workspace_dirs = gcx.workspace_folders();
    let metadata = extract_conversation_metadata(request.messages);
    let allowed: std::collections::HashSet<_> = metadata
        .context_files
        .iter()
        .chain(&metadata.edited_files)
        .map(|f| f.path.clone())
        .chain(metadata.memory_paths.iter().cloned())
        .collect();
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.to_string())?;
    let model_rec = crate::caps::resolve_chat_model(caps, &model)?;
    let mut preloaded = std::collections::HashMap::new();
    // Only canonical, conversation-allowlisted, runtime-cleared paths may be read by assembly.
    for paths in [
        &mut decisions.files_to_open,
        &mut decisions.memories_to_include,
    ] {
        let mut safe = Vec::new();
        for path in paths.iter() {
            check_cancelled(&request)?;
            if !allowed.contains(path) {
                continue;
            }
            let full = PathBuf::from(path);
            let full = if full.is_absolute() {
                full
            } else if let Some(root) = workspace_dirs.first() {
                root.join(full)
            } else {
                continue;
            };
            let Ok(canonical) = full.canonicalize() else {
                continue;
            };
            let in_workspace = workspace_dirs.iter().any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| canonical.starts_with(root))
            });
            let in_refact = canonical
                .components()
                .any(|c| matches!(c, std::path::Component::Normal(name) if name == ".refact"));
            if !in_workspace && !in_refact {
                continue;
            }
            crate::files_in_workspace::check_file_privacy_for_model_context(
                gcx.clone(),
                &canonical,
            )
            .await?;
            crate::privacy::filename_filter::check_path(&gcx, &model_rec.base.id, &canonical)?;
            // Read the same canonical path that was cleared, once; pure assembly must
            // never resolve the original alias again after the privacy check.
            if tokio::fs::metadata(&canonical)
                .await
                .map_err(|e| e.to_string())?
                .len()
                > 1024 * 1024
            {
                continue;
            }
            let content = tokio::fs::read_to_string(&canonical)
                .await
                .map_err(|e| e.to_string())?;
            preloaded.insert(path.clone(), content);
            safe.push(path.clone());
        }
        *paths = safe;
    }
    let mandatory: Vec<_> = live_agents
        .into_iter()
        .chain(carried_skills.iter().cloned())
        .collect();
    // The analyzer sees the pending turn. Do not also render its selected source
    // excerpts when the continuation carries those same messages verbatim.
    let mut assembly_source = None;
    if !verbatim_continuation.is_empty() {
        let carried_ids: std::collections::HashSet<_> = verbatim_continuation
            .iter()
            .map(|message| message.message_id.as_str())
            .collect();
        let mut source = request.messages.to_vec();
        let mut carried_indices = std::collections::HashSet::new();
        for (index, message) in source.iter_mut().enumerate() {
            if carried_ids.contains(message.message_id.as_str()) {
                carried_indices.insert(index);
                message.preserve = None;
            }
        }
        let not_carried = |reference: &String| {
            reference
                .trim_start_matches("MSG_ID:")
                .parse::<usize>()
                .map_or(true, |index| !carried_indices.contains(&index))
        };
        decisions.messages_to_preserve.retain(not_carried);
        decisions.tool_outputs_to_include.retain(not_carried);
        assembly_source = Some(source);
    }
    let mut messages = refact_agentic::mode_transition::assemble_reconstruction_with_mandatory(
        assembly_source.as_deref().unwrap_or(request.messages),
        &decisions,
        request.target_mode,
        &workspace_dirs,
        budget,
        request.preserve_goal_messages,
        &preloaded,
        &mandatory,
        enforce_symbol_budget,
    )
    .await?;
    let reread_paths = messages
        .iter()
        .filter_map(|m| match &m.content {
            ChatContent::ContextFiles(f) => Some(f.iter().map(|f| f.file_name.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    mark_reconstructed_messages(&mut messages);
    if let Some(summary) = messages
        .iter_mut()
        .find(|message| message.extra.contains_key(REBUILT_SUMMARY_EXTRA_KEY))
    {
        summary.extra.insert(REBUILT_SUMMARY_EXTRA_KEY.into(), serde_json::json!({
            "generated_at": chrono::Utc::now().to_rfc3339(),
            "source_first_message_id": request.messages.first().map(|message| &message.message_id),
            "source_last_message_id": request.messages.last().map(|message| &message.message_id),
            "source_message_count": request.messages.len(),
        }));
    }
    check_cancelled(&request)?;
    Ok(ReconstructionOutcome {
        messages,
        decisions,
        model,
        budget,
        reread_paths,
    })
}

fn mark_reconstructed_messages(messages: &mut [ChatMessage]) {
    for message in messages.iter_mut() {
        if !message.message_id.is_empty() {
            continue;
        }
        message.message_id = uuid::Uuid::new_v4().to_string();
        if message.role == "user" && !matches!(&message.content, ChatContent::ContextFiles(_)) {
            message
                .extra
                .insert(REBUILT_SUMMARY_EXTRA_KEY.into(), serde_json::json!({}));
        }
    }
}

pub async fn analyze_mode_transition(
    gcx: Arc<GlobalContext>,
    messages: &[ChatMessage],
    target_mode: &str,
    target_mode_description: &str,
    parent_chat_id: Option<&str>,
) -> Result<ParsedDecisions, String> {
    let source = capsule_free_history(messages);
    analyze_reconstruction(
        gcx,
        &ReconstructionRequest {
            messages: &source,
            target_mode,
            target_mode_description,
            parent_chat_id,
            model_override: None,
            chat_model: None,
            abort_flag: None,
            abort_token: None,
            hints: None,
            preserve_goal_messages: false,
            live_agents_scope: None,
            mode_scope: None,
        },
    )
    .await
    .map(|(decisions, _, _)| decisions)
    .map_err(|error| error.message)
}

pub async fn assemble_new_chat<T: PathsAccess + ?Sized>(
    context: &T,
    original_messages: &[ChatMessage],
    decisions: &ParsedDecisions,
    target_mode: &str,
) -> Result<Vec<ChatMessage>, String> {
    let workspace_dirs = context.workspace_folders();
    assemble_new_chat_pure(original_messages, decisions, target_mode, &workspace_dirs).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_user_row_that_a_rebuild_writes_is_marked_as_its_summary() {
        let mut kept = ChatMessage::new("user".into(), "A pending question".into());
        kept.message_id = "kept".into();
        let mut rows = vec![
            ChatMessage::new("user".into(), "## Previous Conversation".into()),
            ChatMessage::new("user".into(), "## Summary".into()),
            kept,
        ];
        mark_reconstructed_messages(&mut rows);
        let marked = rows
            .iter()
            .map(|row| row.extra.contains_key(REBUILT_SUMMARY_EXTRA_KEY));
        assert_eq!(marked.collect::<Vec<_>>(), [true, true, false]);
    }

    #[test]
    fn author_projection_reaches_the_actual_reconstruction_prompt() {
        let mut user = ChatMessage::new("user".into(), "continue".into());
        user.extra.insert(
            "author".into(),
            serde_json::json!({
                "name": "Alice", "id": "private-id", "at_ms": 42,
            }),
        );
        let source = [user];
        let clean = capsule_free_history(&source);
        let metadata = extract_conversation_metadata(&clean);
        let entries = analysis_entries(&metadata);
        let text = render_annotated_messages(&entries, None);
        assert_eq!(text, "[MSG_ID:0] [user]\n[Alice] continue\n");
        assert_eq!(source[0].content.content_text_only(), "continue");
        assert_eq!(source[0].extra["author"]["id"], "private-id");
    }

    #[test]
    fn capsule_metadata_and_size_do_not_enter_analysis() {
        let mut capsule = crate::coordination::capsule::test_capsule_cleared_for(
            "x/default",
            "+++ b/CAPSULE-PATH.py\n",
        );
        capsule.role = "diff".into();
        let user = ChatMessage::new("user".into(), "continue".into());
        let source = [capsule, user.clone()];
        let clean = capsule_free_history(&source);
        let metadata = extract_conversation_metadata(&clean);
        assert!(metadata.edited_files.is_empty());
        assert_eq!(analysis_entries(&metadata)[0].id, "MSG_ID:1");
        assert_eq!(
            calculate_transition_context_budget(&clean).previous_symbols,
            message_symbols(&user)
        );
    }

    #[test]
    fn reconstruction_analysis_excludes_bare_errors_and_preserves_source_ids() {
        let mut hidden = ChatMessage::new("assistant".into(), "UI_SECRET".into());
        hidden
            .extra
            .insert("_ui_only".into(), serde_json::json!(true));
        let messages = vec![
            ChatMessage::new("error".into(), "ERROR_SECRET".into()),
            hidden,
            ChatMessage::new("user".into(), "question".into()),
        ];
        let metadata = extract_conversation_metadata(&messages);
        let entries = analysis_entries(&metadata);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "MSG_ID:2");
        let text = render_annotated_messages(&entries, None);
        assert!(!text.contains("ERROR_SECRET"));
        assert!(!text.contains("UI_SECRET"));
        assert!(text.contains("question"));
    }

    use crate::call_validation::ChatMessage;

    #[test]
    fn reconstruction_cancellation_is_checked_before_work() {
        let flag = Arc::new(AtomicBool::new(true));
        let request = ReconstructionRequest {
            messages: &[],
            target_mode: "agent",
            target_mode_description: "",
            parent_chat_id: None,
            model_override: None,
            chat_model: None,
            abort_flag: Some(flag.clone()),
            abort_token: None,
            hints: None,
            preserve_goal_messages: true,
            live_agents_scope: None,
            mode_scope: None,
        };
        assert!(check_cancelled(&request).is_err());
        flag.store(false, Ordering::Release);
        assert!(check_cancelled(&request).is_ok());
    }

    #[test]
    fn replacing_empty_agent_context_removes_stale_snapshot_but_keeps_other_events() {
        let old = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            refact_agentic::mode_transition::LIVE_AGENTS_EVENT_SOURCE,
            serde_json::json!({"agents": [{"agent_id": "old-agent"}]}),
            "old snapshot",
        );
        let other = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "other.source",
            serde_json::json!({}),
            "keep me",
        );
        let history = vec![text_message("user", "request"), old, other];
        let replaced = replace_live_agents_context(&history, None);
        assert_eq!(replaced.len(), 2);
        assert_eq!(
            serde_json::to_value(&replaced[1]).unwrap(),
            serde_json::to_value(&history[2]).unwrap()
        );
        assert!(!replaced.iter().any(is_live_agents_snapshot));
    }

    fn text_message(role: &str, text: &str) -> ChatMessage {
        ChatMessage::new(role.to_string(), text.to_string())
    }

    #[test]
    fn analysis_prompt_never_carries_python_run_metadata() {
        let mut python = text_message("tool", "Result:\n3");
        python.extra.insert(
            "python".into(),
            serde_json::json!({"displays":[{"rows":[["DISPLAY_CELL_MARKER"]]}],"stdout_preview":"PREVIEW_MARKER","run_dir":"/RUN_DIR_MARKER"}),
        );
        let messages = vec![text_message("user", "go"), python];
        let metadata = extract_conversation_metadata(&messages);
        let rendered = render_annotated_messages(&analysis_entries(&metadata), None);
        assert!(rendered.contains("Result:\n3"), "{rendered}");
        for marker in ["DISPLAY_CELL_MARKER", "PREVIEW_MARKER", "RUN_DIR_MARKER"] {
            assert!(
                !rendered.contains(marker),
                "{marker} reached the analyzer prompt"
            );
        }
    }

    #[test]
    fn analyzer_retry_drops_heaviest_output_before_shortening_other_previews() {
        let plan = "PLAN BODY".repeat(100);
        let user = "latest request".repeat(100);
        let messages = vec![
            text_message("tool", "small tool output"),
            text_message("plan", &plan),
            text_message("context_file", &"large file".repeat(1_000)),
            text_message("assistant", &"older answer".repeat(500)),
            text_message("user", &user),
        ];
        let metadata = extract_conversation_metadata(&messages);
        let entries = analysis_entries(&metadata);
        let original = render_annotated_messages(&entries, None);
        let retry = render_annotated_messages(&entries, Some(ANALYSIS_PREVIEW_CAP));
        assert!(original.contains("large file"));
        assert!(!retry.contains("large file"));
        assert!(retry.contains(&"older answer".repeat(500)));
        let smaller = render_annotated_messages(&entries, Some(250));
        assert!(smaller.len() < retry.len());
        for prompt in [&retry, &smaller] {
            assert!(prompt.contains("[MSG_ID:0] [tool]\nsmall tool output"));
            assert!(prompt.contains(&format!("[MSG_ID:1] [plan]\n{plan}")));
            assert!(prompt.contains("[MSG_ID:2] [context_file]\n..."));
            assert!(prompt.ends_with(&format!("[MSG_ID:4] [user]\n{user}\n")));
        }
    }

    #[test]
    fn analyzer_privacy_includes_structured_edit_paths_and_rename_sources() {
        let chunk = crate::call_validation::DiffChunk {
            file_name: "old-private.txt".into(),
            file_name_rename: Some("new-name.txt".into()),
            ..Default::default()
        };
        let diff = text_message("diff", &serde_json::to_string(&[chunk]).unwrap());
        assert_eq!(
            analysis_edit_paths(&diff),
            vec![
                PathBuf::from("old-private.txt"),
                PathBuf::from("new-name.txt"),
            ]
        );

        let mut tool = text_message("tool", "edited file");
        tool.extra.insert(
            "edit_result".into(),
            serde_json::json!({"version": 1, "model_content": "excerpt"}),
        );
        tool.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            serde_json::json!({
                "files": [{"path": "new-name.txt", "renamed_from": "old-private.txt"}],
            }),
        );
        assert_eq!(
            analysis_edit_paths(&tool),
            vec![
                PathBuf::from("new-name.txt"),
                PathBuf::from("old-private.txt"),
            ]
        );
    }

    #[test]
    fn reconstruction_analysis_renders_edit_excerpt_not_raw_diff() {
        let mut diff = text_message("diff", "RAW_RECONSTRUCTION_DIFF_SENTINEL");
        diff.extra.insert(
            "edit_result".into(),
            serde_json::json!({
                "version": 1, "model_content": "FINAL excerpt: safe replacement"
            }),
        );
        let messages = vec![text_message("user", "request"), diff];
        let metadata = extract_conversation_metadata(&messages);
        let entries = analysis_entries(&metadata);
        let rendered = render_annotated_messages(&entries, None);
        assert!(rendered.contains("FINAL excerpt: safe replacement"));
        assert!(!rendered.contains("RAW_RECONSTRUCTION_DIFF_SENTINEL"));
        assert_eq!(
            messages[1].content.content_text_only(),
            "RAW_RECONSTRUCTION_DIFF_SENTINEL"
        );
    }

    /// The body of one HTTP request with a Content-Length.
    async fn request_body(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0, "the request ended early");
            request.extend_from_slice(&chunk[..count]);
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let length = std::str::from_utf8(&request[..end])
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("a fixed-length request");
            if request.len() >= end + 4 + length {
                return String::from_utf8(request[end + 4..end + 4 + length].to_vec()).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn an_analysis_prompt_never_carries_a_work_capsule() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use tokio::io::AsyncWriteExt;
        // Not even to the destination it was cleared for: a summary built from it would carry
        // its content into the reconstructed chat, where no clearance applies.
        for analysis_model in ["y/b", "x/default"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = tokio::spawn({
                let bodies = bodies.clone();
                async move {
                    loop {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let body = request_body(&mut socket).await;
                        bodies.lock().unwrap().push(body);
                        let answer = concat!(
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"no decisions\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n",
                        );
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                    }
                }
            });
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
            crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
                .await
                .expect("load fixture analyzer policy");
            let mut caps = CodeAssistantCaps::default();
            for id in ["x/default", "y/b"] {
                caps.chat_models.insert(
                    id.into(),
                    Arc::new(ChatModelRecord {
                        base: BaseModelRecord {
                            id: id.into(),
                            name: id.into(),
                            endpoint: format!("http://{address}/v1/chat/completions"),
                            wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                            tokenizer: "fake".into(),
                            n_ctx: 64_000,
                            ..Default::default()
                        },
                        max_output_tokens: Some(256),
                        ..Default::default()
                    }),
                );
            }
            caps.defaults.chat_default_model = analysis_model.into();
            crate::global_context::tests::install_stamped_caps(
                &gcx,
                Arc::new(caps),
                chrono::Utc::now().timestamp() as u64,
            )
            .await;
            let messages = vec![
                ChatMessage::new("user".into(), "continue the work".into()),
                crate::coordination::capsule::test_capsule_cleared_for(
                    "x/default",
                    "CAPSULE-CLEARED-FOR-X",
                ),
                ChatMessage::new("assistant".into(), "working on it".into()),
            ];
            let _ = analyze_mode_transition(gcx, &messages, "agent", "Agent mode", None).await;
            provider.abort();
            let bodies = bodies.lock().unwrap().clone();
            assert!(
                !bodies.is_empty(),
                "the analysis never reached {analysis_model}"
            );
            assert!(
                !bodies
                    .iter()
                    .any(|body| body.contains("CAPSULE-CLEARED-FOR-X")),
                "analysis on {analysis_model} saw the capsule"
            );
        }
    }
}
