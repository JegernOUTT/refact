use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation;
use crate::files_correction::{
    get_unscoped_project_dirs, normalize_path_for_unscoped_root_selection,
    registered_worktree_path_mappings,
};
use crate::scratchpads::scratchpad_utils::HasRagResults;
use super::system_context::{
    self, create_instruction_files_message_with, create_memories_message, generate_git_info_prompt,
    gather_git_info, PROJECT_CONTEXT_MARKER,
};
use crate::ext::skills_context::SkillsTrackingInfo;
use crate::tools::tool_task_memory::{MemoryKind, MemoryNamespace, MemoryStatus, TaskMemoryFrontmatter};
use crate::yaml_configs::project_information::load_project_information_config;
use crate::call_validation::{ChatMessage, ChatContent, ContextFile, canonical_mode_id};
use crate::tasks::storage::infer_task_id_from_chat_id;
use crate::yaml_configs::customization_registry::map_legacy_mode_to_id;
use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope};

const BUDDY_PERSONALITY_MARKER: &str = "%BUDDY_PERSONALITY%";
const BUDDY_PULSE_MARKER: &str = "buddy_project_memory_pulse";

pub(crate) const BASE_SYSTEM_PROMPT: &str = include_str!("base_system_prompt.md");
pub(crate) const TOOL_AVAILABILITY_MARKER: &str = "refact_tool_availability";
const RUNTIME_CONTEXT_MARKER: &str = "refact_runtime_context";

pub(crate) fn base_system_message() -> ChatMessage {
    ChatMessage::new("system".into(), BASE_SYSTEM_PROMPT.into())
}

/// Effective scoped catalog with mode-level denial rules applied. `allow` further narrows
/// live requests by their active skill, without coupling detached runs to a parent session.
pub(super) async fn scoped_tool_availability(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    descriptions: &[refact_tool_api::ToolDesc],
    mcp_lazy: bool,
    authority: &ProviderToolCeiling,
    scope: &ModeScope,
    allow: impl Fn(&str) -> bool,
) -> crate::python_tool::catalog_binding::EffectiveTools {
    use crate::python_tool::catalog_binding::{effective_tools, BindOptions};
    let names = descriptions.iter().map(|tool| tool.name.clone()).collect();
    let mut visible = crate::tools::tool_python::prompt_tool_names_in_scope(app, &names, thread, Some(scope)).await;
    visible.retain(|name| allow(name));
    visible.insert("python".into());
    let options = BindOptions::for_bound_project(scope.root()).await;
    let mut effective = effective_tools(thread, descriptions, mcp_lazy, authority, options);
    effective.native.retain(|name| visible.contains(name));
    effective.python.functions.retain(|item| visible.contains(&item.tool_name));
    effective.python.helpers.retain(|item| match item.tool_name.as_str() {
        "mcp_search" => visible.contains("mcp_tool_search"),
        "mcp_call" => visible.contains("mcp_call"),
        refact_python_catalog::RUN_HELPER => visible.contains(refact_python_catalog::RUN_TOOL),
        _ => true,
    });
    effective
}

pub(crate) async fn effective_tool_availability_names(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    descriptions: &[refact_tool_api::ToolDesc],
    mcp_lazy: bool,
    authority: &ProviderToolCeiling,
    scope: &ModeScope,
) -> HashSet<String> {
    let inventory = scoped_tool_availability(app, thread, descriptions, mcp_lazy, authority, scope, |_| true)
        .await.inventory();
    inventory.native.into_iter().chain(inventory.python).collect()
}

pub(crate) fn tool_availability_notice(tool_names: &HashSet<String>) -> ChatMessage {
    const MAX_INLINE_TOOLS: usize = 24;
    let mut names = tool_names.iter().map(String::as_str).collect::<Vec<_>>();
    names.sort_unstable();
    let summary = match names.len() {
        0 => "No tools are available in this run. Answer without tools.".to_owned(),
        1..=MAX_INLINE_TOOLS => format!("Available tools: {}.", names.join(", ")),
        n => format!("{n} tools are available. Use `available_tools()` in Python for the complete inventory."),
    };
    ChatMessage {
        role: "cd_instruction".into(),
        tool_call_id: TOOL_AVAILABILITY_MARKER.into(),
        content: ChatContent::SimpleText(format!("## Tool availability\n{summary}")),
        ..Default::default()
    }
}

#[derive(Clone)]
struct BuddyPersonaCacheEntry {
    version: u64,
    identity_name: String,
    rendered: Arc<str>,
}

static BUDDY_PERSONA_CACHE: OnceLock<AMutex<HashMap<(Option<PathBuf>, String, String), BuddyPersonaCacheEntry>>> =
    OnceLock::new();

fn buddy_persona_cache() -> &'static AMutex<HashMap<(Option<PathBuf>, String, String), BuddyPersonaCacheEntry>> {
    BUDDY_PERSONA_CACHE.get_or_init(|| AMutex::new(HashMap::new()))
}

pub(crate) fn mode_unavailable_reason(mode_id: &str) -> String {
    format!(
        "Mode '{mode_id}' is unavailable: its definition was removed or cannot be loaded. \
         Choose another mode for this chat and try again."
    )
}

/// The mode's own prompt in the chat's scope (a new chat's scope when unknown), or the reason a
/// turn in this mode must be refused.
pub(crate) async fn resolve_mode_system_prompt(
    app: AppState,
    scope: Option<&ModeScope>,
    mode_id: &str,
    model_id: Option<&str>,
) -> Result<String, String> {
    let scope = scope
        .cloned()
        .unwrap_or_else(|| ModeScope::for_new_chat(&app.gcx));
    committed_mode_config(&app.gcx, &scope, mode_id, model_id)
        .await
        .map(|mode_config| mode_config.prompt)
        .ok_or_else(|| mode_unavailable_reason(map_legacy_mode_to_id(mode_id)))
}

/// Estimates only; a request must use `resolve_mode_system_prompt`.
pub async fn get_mode_system_prompt(
    app: AppState,
    mode_id: &str,
    model_id: Option<&str>,
) -> String {
    resolve_mode_system_prompt(app, None, mode_id, model_id)
        .await
        .unwrap_or_else(|reason| {
            tracing::warn!("{reason} Using an empty prompt.");
            String::new()
        })
}

pub async fn render_mode_plan_template(
    app: AppState,
    template: &str,
    mode_name: &str,
    include_project_info: bool,
    task_meta: &Option<crate::chat::types::TaskMeta>,
) -> String {
    let mut rendered = template.replace("%MODE_NAME%", mode_name);

    if rendered.contains("%PROJECT_TREE%") {
        if include_project_info {
            match system_context::generate_compact_project_tree(app.gcx.clone(), 1).await {
                Ok(tree) if !tree.is_empty() => {
                    let first_level = tree
                        .lines()
                        .filter(|line| !line.starts_with("    "))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let tree_content = truncate_to_chars(&first_level, 600);
                    rendered = rendered.replace("%PROJECT_TREE%", &tree_content);
                }
                _ => {
                    rendered = rendered.replace("%PROJECT_TREE%", "");
                }
            }
        } else {
            rendered = rendered.replace("%PROJECT_TREE%", "");
        }
    }

    if rendered.contains("%TASK_BRIEF%") {
        let task_brief = task_brief_for_plan_template(&app, task_meta).await;
        rendered = rendered.replace("%TASK_BRIEF%", &task_brief);
    }

    rendered
}

async fn task_brief_for_plan_template(
    app: &AppState,
    task_meta: &Option<crate::chat::types::TaskMeta>,
) -> String {
    let Some(meta) = task_meta else {
        return String::new();
    };
    if meta.role == "linked" {
        return String::new();
    }
    if meta.role == "planner" {
        return "The task goal owns the plan. Read get_goal and update goal.plan; task documents are reference artifacts, not a second planning authority.".into();
    }

    match crate::tasks::storage::load_task_meta(app.gcx.clone(), &meta.task_id).await {
        Ok(task) => {
            let mut lines = vec![format!("Task: {} ({:?})", task.name, task.status)];
            if let Some(card_id) = meta.card_id.as_deref() {
                if let Ok(board) =
                    crate::tasks::storage::load_board(app.gcx.clone(), &meta.task_id).await
                {
                    if let Some(card) = board.get_card(card_id) {
                        lines.push(format!(
                            "Card: {} — {} ({}, {})",
                            card.id, card.title, card.column, card.priority
                        ));
                        if !card.target_files.is_empty() {
                            lines.push(format!(
                                "Target files ({}): {}",
                                crate::agents::path_scope::scope_for_mode(
                                    card.scope_guard_mode,
                                    &card.target_files,
                                    &crate::file_activity::settings(),
                                )
                                .is_enforced()
                                .then_some("enforced")
                                .unwrap_or("declared intent, not enforced"),
                                card.target_files.join(", ")
                            ));
                        }
                        if !card.instructions.trim().is_empty() {
                            lines.push(
                                crate::llm::safe_truncate(card.instructions.trim(), 500)
                                    .to_string(),
                            );
                        }
                    }
                }
            }
            crate::llm::safe_truncate(&lines.join("\n"), 700).to_string()
        }
        Err(_) => String::new(),
    }
}

async fn _workspace_info(workspace_dirs: &[String], active_file_path: &Option<PathBuf>) -> String {
    async fn get_vcs_info(detect_vcs_at: &PathBuf) -> String {
        let mut info = String::new();
        if let Some((vcs_path, vcs_type)) =
            crate::files_in_workspace::detect_vcs_for_a_file_path(detect_vcs_at).await
        {
            info.push_str(&format!(
                "\nThe project is under {} version control, located at:\n{}",
                vcs_type,
                vcs_path.display()
            ));
        } else {
            info.push_str("\nThere's no version control detected, complain to user if they want to use anything git/hg/svn/etc.");
        }
        info
    }
    let mut info = String::new();
    if !workspace_dirs.is_empty() {
        info.push_str(&format!(
            "The current IDE workspace has these project directories:\n{}",
            workspace_dirs.join("\n")
        ));
    }
    let detect_vcs_at_option = active_file_path
        .clone()
        .or_else(|| workspace_dirs.get(0).map(PathBuf::from));
    if let Some(detect_vcs_at) = detect_vcs_at_option {
        let vcs_info = get_vcs_info(&detect_vcs_at).await;
        if let Some(active_file) = active_file_path {
            info.push_str(&format!(
                "\n\nThe active IDE file is:\n{}",
                active_file.display()
            ));
        } else {
            info.push_str("\n\nThere is no active file currently open in the IDE.");
        }
        info.push_str(&vcs_info);
    } else {
        info.push_str("\n\nThere is no active file with version control, complain to user if they want to use anything git/hg/svn/etc and ask to open a file in IDE for you to know which project is active.");
    }
    info
}

async fn workspace_files_info(app: &AppState) -> (Vec<String>, Option<PathBuf>) {
    let documents_state = &app.workspace.documents_state;
    let workspace_dirs: Vec<String> = get_unscoped_project_dirs(app.gcx.clone())
        .await
        .iter()
        .map(|x| x.to_string_lossy().to_string())
        .collect();
    let worktree_mappings = registered_worktree_path_mappings(app.paths.cache_dir.as_path());
    let active_file_path = documents_state
        .active_file_path
        .lock()
        .await
        .clone()
        .and_then(|path| normalize_path_for_unscoped_root_selection(&path, &worktree_mappings));
    (workspace_dirs, active_file_path)
}

fn truncate_to_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{}\n[TRUNCATED]", truncated)
    }
}

const MAX_MODELS_INFO_CHAT_MODELS: usize = 30;

fn models_info_model_details(model: &crate::caps::ChatModelRecord) -> String {
    let reasoning = model
        .reasoning_type_string()
        .map(|kind| format!(", reasoning {kind}"))
        .unwrap_or_default();
    let context = if model.base.n_ctx >= 10_000 {
        format!("{}k", (model.base.n_ctx + 500) / 1000)
    } else {
        model.base.n_ctx.to_string()
    };
    format!(
        "ctx {context}, tools {}, agent {}{reasoning}",
        if model.supports_tools { "✓" } else { "✗" },
        if model.supports_agent { "✓" } else { "✗" },
    )
}

fn models_info_snapshot_from(
    caps: Option<&crate::caps::CodeAssistantCaps>,
    policy: &refact_privacy::PrivacyPolicy,
    privacy_policy_load_failed: bool,
) -> String {
    let mut lines = vec!["## Models & Access Snapshot".to_string()];
    lines.push("### Model types (slots)".to_string());
    match caps {
        Some(caps) => {
            let slots = [
                ("default", caps.defaults.chat_default_model.as_str()),
                ("light", caps.defaults.chat_light_model.as_str()),
                ("thinking", caps.defaults.chat_thinking_model.as_str()),
                ("buddy", caps.defaults.chat_buddy_model.as_str()),
                ("model_2", caps.defaults.chat_model_2.as_str()),
                (
                    "task_planner",
                    caps.defaults.task_planner_agent_model.as_str(),
                ),
            ];
            let mut rendered_slots = Vec::new();
            for (slot, model_id) in slots {
                let model_id = model_id.trim();
                if model_id.is_empty() {
                    continue;
                }
                let details = caps
                    .chat_models
                    .get(model_id)
                    .map(|model| format!(" ({})", models_info_model_details(model)))
                    .unwrap_or_else(|| " (not in catalog)".to_string());
                rendered_slots.push(format!("- {slot} → {model_id}{details}"));
            }
            if rendered_slots.is_empty() {
                lines.push("- (no model type slots configured)".to_string());
            } else {
                lines.extend(rendered_slots);
            }

            lines.push("### Available chat models".to_string());
            if caps.chat_models.is_empty() {
                lines.push("- (no chat models configured)".to_string());
            } else {
                for (model_id, model) in caps.chat_models.iter().take(MAX_MODELS_INFO_CHAT_MODELS) {
                    lines.push(format!(
                        "- {model_id} — {}",
                        models_info_model_details(model)
                    ));
                }
                let remaining = caps
                    .chat_models
                    .len()
                    .saturating_sub(MAX_MODELS_INFO_CHAT_MODELS);
                if remaining > 0 {
                    lines.push(format!("- +{remaining} more"));
                }
            }
        }
        None => {
            lines.push("- (models unavailable — caps not loaded)".to_string());
        }
    }

    lines.push("### Privacy & access".to_string());
    if privacy_policy_load_failed {
        lines.push(
            "- Privacy policy: (load failed — treating as restrictive; check config)".to_string(),
        );
    }
    if !policy.blocked.is_empty() {
        lines.push(format!(
            "- Blocked patterns: {} configured (never sent anywhere)",
            policy.blocked.len()
        ));
    }
    let zones = policy
        .zones
        .iter()
        .filter(|zone| !zone.send_to.iter().any(|destination| destination == "*"))
        .map(|zone| {
            let mut destinations = zone.send_to.clone();
            destinations.sort();
            let destinations = if destinations.is_empty() {
                "no destinations".to_string()
            } else {
                destinations.join(", ")
            };
            format!("{} → {destinations}", zone.name)
        })
        .collect::<Vec<_>>();
    let zones = if zones.is_empty() {
        "no restricted zones configured".to_string()
    } else {
        zones.join("; ")
    };
    lines.push(format!("- Privacy zones: {zones}"));

    if policy.tool_access.providers.is_empty() {
        lines.push("- MCP access per provider: no MCP restrictions".to_string());
    } else {
        let providers = policy
            .tool_access
            .providers
            .iter()
            .map(|(provider, access)| {
                let mut servers = access.mcp.clone();
                servers.sort();
                let servers = if servers.iter().any(|server| server == "*") {
                    "all servers".to_string()
                } else if servers.is_empty() {
                    "no servers".to_string()
                } else {
                    servers.join(", ")
                };
                format!("{provider} → {servers}")
            })
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!("- MCP access per provider: {providers}"));
    }
    lines.join("\n")
}

pub(crate) async fn models_info_snapshot(app: &AppState) -> String {
    let published = app.gcx.published_chat_caps.load();
    let policy_load = app.gcx.privacy_policy_load.read().unwrap().clone();
    models_info_snapshot_from(
        published.as_ref().map(|published| published.caps.as_ref()),
        &policy_load.policy,
        policy_load.error.is_some(),
    )
}

pub const ARTIFACTS_INSTRUCTIONS_MARKER: &str = "%ARTIFACTS_INSTRUCTIONS%";

fn artifacts_can_write(tool_names: &HashSet<String>) -> bool {
    tool_names.iter().any(|name| {
        matches!(
            name.as_str(),
            "create_textdoc"
                | "update_textdoc"
                | "update_textdoc_by_lines"
                | "update_textdoc_regex"
                | "update_textdoc_anchored"
                | "apply_patch"
                | "python"
                | "shell"
                | "process_start"
        )
    })
}

pub(crate) fn replace_artifacts_in_content(content: &mut ChatContent, rendered: &str) {
    match content {
        ChatContent::SimpleText(text) => {
            if text.contains(ARTIFACTS_INSTRUCTIONS_MARKER) {
                *text = text.replace(ARTIFACTS_INSTRUCTIONS_MARKER, rendered);
            }
        }
        ChatContent::Multimodal(parts) => {
            for part in parts.iter_mut().filter(|part| part.m_type == "text") {
                if part.m_content.contains(ARTIFACTS_INSTRUCTIONS_MARKER) {
                    part.m_content = part
                        .m_content
                        .replace(ARTIFACTS_INSTRUCTIONS_MARKER, rendered);
                }
            }
        }
        ChatContent::ContextFiles(_) => {}
    }
}

pub async fn expand_artifacts_instructions(
    app: &AppState,
    prompt: &str,
    chat_id: &str,
    tool_names: &HashSet<String>,
    mode_id: &str,
) -> String {
    if !prompt.contains(ARTIFACTS_INSTRUCTIONS_MARKER) {
        return prompt.to_owned();
    }
    let workspace = if chat_id.is_empty() {
        None
    } else {
        crate::python_tool::workspace::PythonWorkspace::for_chat(app, chat_id)
            .await
            .ok()
    };
    render_artifacts_instructions(prompt, chat_id, tool_names, mode_id, workspace.as_ref())
}

pub(crate) fn render_artifacts_instructions(
    prompt: &str,
    chat_id: &str,
    tool_names: &HashSet<String>,
    _mode_id: &str,
    workspace: Option<&crate::python_tool::workspace::PythonWorkspace>,
) -> String {
    let rendered = match workspace {
        Some(workspace) => {
            let template = if artifacts_can_write(tool_names) {
                super::prompt_snippets::ARTIFACTS_INSTRUCTIONS_FULL
            } else {
                super::prompt_snippets::ARTIFACTS_INSTRUCTIONS_READ_ONLY
            };
            template
                .replace(
                    "{ARTIFACTS_DIR}",
                    &workspace.artifacts_dir().display().to_string(),
                )
                .replace("{CHAT_ID}", chat_id)
        }
        None => super::prompt_snippets::ARTIFACTS_INSTRUCTIONS_UNAVAILABLE.to_string(),
    };
    prompt.replace(ARTIFACTS_INSTRUCTIONS_MARKER, rendered.trim_end())
}

pub async fn rewrite_artifacts_for_fork(
    app: &AppState,
    prompt: &str,
    source_chat_id: &str,
    destination_chat_id: &str,
) -> String {
    let Some(start) = prompt.find("## Artifacts for the user\n") else {
        return prompt.to_owned();
    };
    if source_chat_id.is_empty() || destination_chat_id.is_empty() {
        return prompt.to_owned();
    }
    let (Ok(source), Ok(destination)) = (
        crate::python_tool::workspace::PythonWorkspace::for_chat(app, source_chat_id).await,
        crate::python_tool::workspace::PythonWorkspace::for_chat(app, destination_chat_id).await,
    ) else {
        return prompt.to_owned();
    };
    let end = prompt[start + 3..]
        .find("\n## ")
        .map_or(prompt.len(), |offset| start + 3 + offset);
    let section = prompt[start..end]
        .replace(
            &source.artifacts_dir().display().to_string(),
            &destination.artifacts_dir().display().to_string(),
        )
        .replace(
            &format!("refact://artifact/{source_chat_id}/"),
            &format!("refact://artifact/{destination_chat_id}/"),
        );
    format!("{}{}{}", &prompt[..start], section, &prompt[end..])
}

pub async fn system_prompt_add_extra_instructions(
    app: AppState,
    system_prompt: String,
    tool_names: HashSet<String>,
    chat_meta: &call_validation::ChatMeta,
    task_meta: &Option<crate::chat::types::TaskMeta>,
    mode_id: &str,
) -> String {
    system_prompt_add_extra_instructions_for(
        app,
        system_prompt,
        tool_names,
        chat_meta,
        task_meta,
        mode_id,
        None,
    )
    .await
}

/// The project a prompt describes: the turn's scope when pinned, else the workspace's.
async fn prompt_project_dirs(app: &AppState, pinned: Option<&PinnedPrompt<'_>>) -> Vec<std::path::PathBuf> {
    match pinned {
        Some(pinned) => pinned
            .scope
            .root()
            .map(|root| vec![root.to_path_buf()])
            .unwrap_or_default(),
        None => get_unscoped_project_dirs(app.gcx.clone()).await,
    }
}

/// A turn's pinned inputs to its prompt: its settings, its chat's mode scope and its command's
/// tool allowance. With them, preparation reads nothing the chat may change meanwhile and never
/// waits for the chat's lock.
pub(crate) struct PinnedPrompt<'a> {
    pub(crate) thread: &'a refact_chat_api::ThreadParams,
    pub(crate) scope: &'a ModeScope,
    pub(crate) allowed_tools: &'a [String],
    /// The mode's prompt template the turn's policy was decided on: preparation renders it
    /// instead of resolving the mode again.
    pub(crate) template: Option<&'a str>,
}

/// `pinned` carries the turn's inputs when the caller holds them, as turn preparation does;
/// otherwise they are read from the chat without waiting.
pub(crate) async fn system_prompt_add_extra_instructions_for(
    app: AppState,
    system_prompt: String,
    tool_names: HashSet<String>,
    chat_meta: &call_validation::ChatMeta,
    task_meta: &Option<crate::chat::types::TaskMeta>,
    mode_id: &str,
    pinned: Option<&PinnedPrompt<'_>>,
) -> String {
    let include_project_info = chat_meta.include_project_info;

    // Load project information config to respect user settings
    let config = load_project_information_config(app.gcx.clone()).await;
    // If config is globally disabled, treat as if include_project_info is false
    let include_project_info = include_project_info && config.enabled;

    let mut system_prompt = expand_artifacts_instructions(
        &app,
        &system_prompt,
        &chat_meta.chat_id,
        &tool_names,
        mode_id,
    )
    .await;

    if system_prompt.contains(BUDDY_PERSONALITY_MARKER) {
        let persona_only = system_prompt.trim() == BUDDY_PERSONALITY_MARKER;
        let buddy_block = buddy_persona_block(
            app.clone(),
            mode_id,
            pinned.map(|pinned| pinned.scope),
            persona_only,
        )
        .await;
        system_prompt = system_prompt.replace(BUDDY_PERSONALITY_MARKER, &buddy_block);
    }

    // %SYSTEM_INFO% - OS, datetime, username, architecture
    // Respects config.sections.system_info.enabled and max_chars
    if system_prompt.contains("%SYSTEM_INFO%") {
        if include_project_info && config.sections.system_info.enabled {
            let system_info = system_context::SystemInfo::gather();
            let mut content = system_info.to_prompt_string();
            if let Some(max_chars) = config.sections.system_info.max_chars {
                content = truncate_to_chars(&content, max_chars);
            }
            system_prompt = system_prompt.replace("%SYSTEM_INFO%", &content);
        } else {
            system_prompt = system_prompt.replace("%SYSTEM_INFO%", "");
        }
    }

    let thread = match pinned {
        Some(pinned) => refact_chat_api::ThreadParams {
            mode: mode_id.into(),
            ..pinned.thread.clone()
        },
        None => crate::tools::tool_python::prompt_thread(&app, &chat_meta.chat_id, mode_id).await,
    };
    let python_instructions = python_instructions_for_tools(
        &app,
        &thread,
        &tool_names,
        None,
        false,
        false,
        pinned.map_or(PromptAuthority::Live, |pinned| {
            PromptAuthority::Allowance(pinned.allowed_tools, pinned.scope)
        }),
    )
    .await;
    system_prompt = system_prompt.replace("%CODE_MODE%", &python_instructions);

    if system_prompt.contains("%MODELS_INFO%") {
        if include_project_info && config.sections.models_info.enabled {
            let mut models_info = models_info_snapshot(&app).await;
            if let Some(max_chars) = config.sections.models_info.max_chars {
                models_info = truncate_to_chars(&models_info, max_chars);
            }
            system_prompt = system_prompt.replace("%MODELS_INFO%", &models_info);
        } else {
            system_prompt = system_prompt.replace("%MODELS_INFO%", "");
        }
    }

    // %ENVIRONMENT_INFO% - Detected environments and usage instructions
    // Respects config.sections.environment_instructions.enabled and max_chars
    if system_prompt.contains("%ENVIRONMENT_INFO%") {
        if include_project_info && config.sections.environment_instructions.enabled {
            let project_dirs = prompt_project_dirs(&app, pinned).await;
            let environments = system_context::detect_environments(&project_dirs).await;
            let mut env_instructions =
                system_context::generate_environment_instructions(&environments);
            if let Some(max_chars) = config.sections.environment_instructions.max_chars {
                env_instructions = truncate_to_chars(&env_instructions, max_chars);
            }
            system_prompt = system_prompt.replace("%ENVIRONMENT_INFO%", &env_instructions);
        } else {
            system_prompt = system_prompt.replace("%ENVIRONMENT_INFO%", "");
        }
    }

    // %PROJECT_CONFIGS% - Detected project configuration files
    // Respects config.sections.project_configs.enabled and max_items
    if system_prompt.contains("%PROJECT_CONFIGS%") {
        if include_project_info && config.sections.project_configs.enabled {
            let project_dirs = prompt_project_dirs(&app, pinned).await;
            let configs = system_context::find_project_configs(&project_dirs).await;
            let max_items = config.sections.project_configs.max_items.unwrap_or(30);
            let configs_to_show: Vec<_> = configs.into_iter().take(max_items).collect();
            if !configs_to_show.is_empty() {
                let config_list = configs_to_show
                    .iter()
                    .map(|c| format!("- {} ({})", c.file_name, c.category))
                    .collect::<Vec<_>>()
                    .join("\n");
                let config_section = format!("## Project Configuration Files\n{}", config_list);
                system_prompt = system_prompt.replace("%PROJECT_CONFIGS%", &config_section);
            } else {
                system_prompt = system_prompt.replace("%PROJECT_CONFIGS%", "");
            }
        } else {
            system_prompt = system_prompt.replace("%PROJECT_CONFIGS%", "");
        }
    }

    // %PROJECT_TREE% - Project file tree
    // Respects config.sections.project_tree.enabled, max_depth, and max_chars
    if system_prompt.contains("%PROJECT_TREE%") {
        if include_project_info && config.sections.project_tree.enabled {
            let max_depth = config.sections.project_tree.max_depth.unwrap_or(4);
            let max_chars = config.sections.project_tree.max_chars.unwrap_or(16000);
            match system_context::generate_compact_project_tree(app.gcx.clone(), max_depth).await {
                Ok(tree) if !tree.is_empty() => {
                    let tree_content = truncate_to_chars(&tree, max_chars);
                    let tree_section = format!("## Project Structure\n```\n{}```", tree_content);
                    system_prompt = system_prompt.replace("%PROJECT_TREE%", &tree_section);
                }
                _ => {
                    system_prompt = system_prompt.replace("%PROJECT_TREE%", "");
                }
            }
        } else {
            system_prompt = system_prompt.replace("%PROJECT_TREE%", "");
        }
    }

    // %GIT_INFO% - Git repository information
    // Respects config.sections.git_info.enabled and max_chars
    if system_prompt.contains("%GIT_INFO%") {
        if include_project_info && config.sections.git_info.enabled {
            let project_dirs = get_unscoped_project_dirs(app.gcx.clone()).await;
            let git_infos = gather_git_info(&project_dirs).await;
            let mut git_section = generate_git_info_prompt(&git_infos);
            if let Some(max_chars) = config.sections.git_info.max_chars {
                git_section = truncate_to_chars(&git_section, max_chars);
            }
            system_prompt = system_prompt.replace("%GIT_INFO%", &git_section);
        } else {
            system_prompt = system_prompt.replace("%GIT_INFO%", "");
        }
    }

    if system_prompt.contains("%WORKSPACE_INFO%") {
        if include_project_info {
            let (workspace_dirs, active_file_path) = workspace_files_info(&app).await;
            let info = _workspace_info(&workspace_dirs, &active_file_path).await;
            system_prompt = system_prompt.replace("%WORKSPACE_INFO%", &info);
        } else {
            system_prompt = system_prompt.replace("%WORKSPACE_INFO%", "");
        }
    }

    if system_prompt.contains("%AGENT_WORKTREE%") {
        let worktree_info = if let Some(tm) = task_meta {
            if let Some(ref card_id) = tm.card_id {
                match crate::tasks::storage::load_board(app.gcx.clone(), &tm.task_id).await {
                    Ok(board) => {
                        if let Some(card) = board.get_card(card_id) {
                            if let Some(ref worktree) = card.agent_worktree {
                                format!("## Your Working Directory\nYou are working in an isolated git worktree at:\n`{}`\n\nAll your file operations should be within this directory. Changes here don't affect the main repository until merged.", worktree)
                            } else {
                                String::new()
                            }
                        } else {
                            String::new()
                        }
                    }
                    Err(_) => String::new(),
                }
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        system_prompt = system_prompt.replace("%AGENT_WORKTREE%", &worktree_info);
    }

    if system_prompt.contains("%KNOWLEDGE_INSTRUCTIONS%") {
        system_prompt = system_prompt.replace("%KNOWLEDGE_INSTRUCTIONS%", "");
    }

    if system_prompt.contains("%PROJECT_SUMMARY%") {
        system_prompt = system_prompt.replace("%PROJECT_SUMMARY%", "");
    }

    system_prompt = system_prompt.replace("%SKILLS_INSTRUCTIONS%", "");

    if system_prompt.contains("%EXPLORE_FILE_EDIT_INSTRUCTIONS%") {
        let replacement =
            if tool_names.contains("create_textdoc") || tool_names.contains("update_textdoc") {
                "- Then use `*_textdoc()` tools to make changes.\n"
            } else {
                ""
            };

        system_prompt = system_prompt.replace("%EXPLORE_FILE_EDIT_INSTRUCTIONS%", replacement);
    }

    if system_prompt.contains("%AGENT_EXPLORATION_INSTRUCTIONS%") {
        system_prompt = system_prompt.replace(
            "%AGENT_EXPLORATION_INSTRUCTIONS%",
            super::prompt_snippets::AGENT_EXPLORATION_INSTRUCTIONS,
        );
    }

    if system_prompt.contains("%CODEGRAPH_INSTRUCTIONS%") {
        let has_codegraph_tools = [
            "codegraph_overview",
            "code_health",
            "git_risk",
            "code_why",
            "code_duplication",
            "dead_code",
            "security_scan",
            "pr_blast",
            "code_map",
        ]
        .iter()
        .any(|tool| tool_names.contains(*tool));
        let replacement = if has_codegraph_tools {
            super::prompt_snippets::CODEGRAPH_INSTRUCTIONS
        } else {
            ""
        };
        system_prompt = system_prompt.replace("%CODEGRAPH_INSTRUCTIONS%", replacement);
    }

    if system_prompt.contains("%TRAJECTORY_LABEL_INSTRUCTIONS%") {
        let replacement = if tool_names.contains("set_trajectory_label") {
            "## Conversation Label\nUse `set_trajectory_label` once the user's goal is clear to give this conversation a short, specific label. Update it only if the goal substantially changes."
        } else {
            ""
        };
        system_prompt = system_prompt.replace("%TRAJECTORY_LABEL_INSTRUCTIONS%", replacement);
    }

    if system_prompt.contains("%AGENT_EXECUTION_INSTRUCTIONS%") {
        let has_edit_tools =
            tool_names.contains("create_textdoc") || tool_names.contains("update_textdoc");
        let replacement = if has_edit_tools {
            super::prompt_snippets::AGENT_EXECUTION_INSTRUCTIONS
        } else {
            super::prompt_snippets::AGENT_EXECUTION_INSTRUCTIONS_NO_TOOLS
        };
        system_prompt = system_prompt.replace("%AGENT_EXECUTION_INSTRUCTIONS%", replacement);
    }

    if system_prompt.contains("%CD_INSTRUCTIONS%") {
        system_prompt =
            system_prompt.replace("%CD_INSTRUCTIONS%", super::prompt_snippets::CD_INSTRUCTIONS);
    }

    if system_prompt.contains("%SHELL_INSTRUCTIONS%") {
        system_prompt = system_prompt.replace(
            "%SHELL_INSTRUCTIONS%",
            super::prompt_snippets::SHELL_INSTRUCTIONS,
        );
    }

    for placeholder in ["%HANDOFF_INSTRUCTIONS%", "%COMPRESS_HANDOFF_INSTRUCTIONS%"] {
        system_prompt = system_prompt.replace(placeholder, "");
    }

    if system_prompt.contains("%RICH_CONTENT_INSTRUCTIONS%") {
        system_prompt = system_prompt.replace(
            "%RICH_CONTENT_INSTRUCTIONS%",
            super::prompt_snippets::RICH_CONTENT_INSTRUCTIONS,
        );
    }

    system_prompt
}

/// The persona is a project-bound snapshot. Never wait for a live Buddy writer: use the latest
/// rendered snapshot committed for this project and refresh opportunistically when available.
async fn buddy_persona_block(
    app: AppState,
    mode_id: &str,
    scope: Option<&ModeScope>,
    _persona_only: bool,
) -> Arc<str> {
    let mode_id = map_legacy_mode_to_id(mode_id).to_string();
    let project = scope.and_then(ModeScope::root).map(std::path::Path::to_path_buf);
    let known = &app.gcx.preamble_cache;
    let last = known.last_persona(&project);
    let Some(snapshot) = app.buddy_event_sink.snapshot_nowait() else {
        return last.unwrap_or_else(|| Arc::from(""));
    };
    let snapshot_project = snapshot.storage.as_ref().map(|storage| {
        let root = std::path::Path::new(&storage.project_root);
        std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
    });
    let foreign = snapshot_project != project;
    if foreign {
        return last.unwrap_or_else(|| Arc::from(""));
    }
    let archetype_id = snapshot.state.personality.archetype_id.clone();
    let identity_name = snapshot.state.identity.name.clone();
    let version = refact_buddy_core::state::persona_cache_version();
    let cache_key = (project.clone(), archetype_id, mode_id.clone());
    let cache = buddy_persona_cache();
    let mut cache = cache.lock().await;
    if let Some(entry) = cache.get(&cache_key) {
        if entry.version == version && entry.identity_name == identity_name {
            let rendered = Arc::clone(&entry.rendered);
            known.commit_persona(project, Arc::clone(&rendered));
            return rendered;
        }
    }
    let rendered: Arc<str> = refact_buddy_core::state::render_persona_block_with_style(
        &snapshot.state,
        snapshot.settings.personality_prompt.as_deref(),
    )
    .into();
    known.commit_persona(project, Arc::clone(&rendered));
    cache.insert(
        cache_key,
        BuddyPersonaCacheEntry {
            version,
            identity_name,
            rendered: Arc::clone(&rendered),
        },
    );
    rendered
}

#[cfg(test)]
pub(crate) fn clear_buddy_persona_cache_for_tests() {
    if let Some(cache) = BUDDY_PERSONA_CACHE.get() {
        if let Ok(mut cache) = cache.try_lock() {
            cache.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_buddy_core::runtime_queue::RuntimeQueue;
    use refact_buddy_core::settings::BuddySettings;
    use refact_privacy::{
        PolicyLoad, PrivacyPolicy, ProviderToolAccess, ToolAccess, Zone,
    };
    use crate::call_validation::{ChatContent, ChatMeta};
    use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
    use crate::tasks::types::{BoardCard, TaskBoard};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::sync::broadcast;

    struct ModePromptCase {
        label: &'static str,
        lookup_mode: &'static str,
        model_id: Option<&'static str>,
        cache_mode: &'static str,
    }

    const SPECIFIED_MODES: &[ModePromptCase] = &[
        ModePromptCase {
            label: "agent",
            lookup_mode: "agent",
            model_id: None,
            cache_mode: "agent",
        },
        ModePromptCase {
            label: "explore",
            lookup_mode: "explore",
            model_id: None,
            cache_mode: "explore",
        },
        ModePromptCase {
            label: "buddy",
            lookup_mode: "buddy",
            model_id: None,
            cache_mode: "buddy",
        },
        ModePromptCase {
            label: "task_planner",
            lookup_mode: "task_planner",
            model_id: None,
            cache_mode: "task_planner",
        },
        ModePromptCase {
            label: "task_agent",
            lookup_mode: "task_agent",
            model_id: None,
            cache_mode: "task_agent",
        },
        ModePromptCase {
            label: "setup",
            lookup_mode: "setup",
            model_id: None,
            cache_mode: "setup",
        },
        ModePromptCase {
            label: "learn",
            lookup_mode: "learn",
            model_id: None,
            cache_mode: "learn",
        },
        ModePromptCase {
            label: "plan",
            lookup_mode: "plan",
            model_id: None,
            cache_mode: "plan",
        },
    ];

    fn prompt_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    async fn make_gcx_with_buddy() -> AppState {
        clear_buddy_persona_cache_for_tests();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let (tx, _) = broadcast::channel(16);
        let mut state = refact_buddy_core::state::default_buddy_state();
        state.identity.name = "Pixel".to_string();
        state.personality.archetype_id = "helper_sprite".to_string();
        state.personality.archetype_label = "Helper Sprite".to_string();
        state.personality.vibe = "Playful, quirky, helpful".to_string();
        state.personality.summary = "An energetic helper.".to_string();
        state.personality.prompt = "Use warm humor.".to_string();
        let service = crate::buddy::actor::BuddyService::new(
            std::env::temp_dir().join(format!("buddy-persona-test-{}", uuid::Uuid::new_v4())),
            state,
            BuddySettings::default(),
            Vec::new(),
            RuntimeQueue::new(),
            tx,
            None,
        );
        let buddy_arc = app.buddy.buddy.clone();
        *buddy_arc.lock().await = Some(service);
        app
    }

    #[tokio::test]
    async fn same_named_persona_snapshots_do_not_cross_project_cache() {
        let _lock = prompt_test_lock().lock().await;
        clear_buddy_persona_cache_for_tests();
        let (_temp_a, app_a, project_a) = task_memory_test_app("persona-scope-a").await;
        let (_temp_b, app_b, project_b) = task_memory_test_app("persona-scope-b").await;
        async fn install_buddy(app: &AppState, root: &Path, name: &str) {
            let mut state = refact_buddy_core::state::default_buddy_state();
            state.identity.name = name.to_string();
            state.personality.archetype_id = "helper_sprite".to_string();
            state.personality.archetype_label = "Helper Sprite".to_string();
            state.personality.vibe = "Playful, quirky, helpful".to_string();
            state.personality.summary = "An energetic helper.".to_string();
            state.personality.prompt = "Use warm humor.".to_string();
            let (tx, _) = broadcast::channel(16);
            let service = crate::buddy::actor::BuddyService::new(
                root.canonicalize().unwrap(), state, BuddySettings::default(), Vec::new(),
                RuntimeQueue::new(), tx, None,
            );
            *app.buddy.buddy.lock().await = Some(service);
        }
        install_buddy(&app_a, &project_a, "Project A Persona").await;
        install_buddy(&app_b, &project_b, "Project B Persona").await;
        let scope_a = ModeScope::Project(project_a.canonicalize().unwrap());
        let scope_b = ModeScope::Project(project_b.canonicalize().unwrap());
        let a = buddy_persona_block(app_a, "agent", Some(&scope_a), false).await;
        let b = buddy_persona_block(app_b, "agent", Some(&scope_b), false).await;
        assert!(a.contains("Project A Persona"), "{a}");
        assert!(b.contains("Project B Persona"), "{b}");
        assert!(!b.contains("Project A Persona"), "cross-project persona leak: {b}");
    }

    async fn set_buddy_name(app: &AppState, name: &str) {
        let buddy_arc = app.buddy.buddy.clone();
        let mut lock = buddy_arc.lock().await;
        let service = lock.as_mut().unwrap();
        service.state.identity.name = name.to_string();
    }

    #[tokio::test]
    async fn existing_multimodal_head_is_unchanged_and_artifact_context_preserves_parts() {
        let (_temp, app, _) = task_memory_test_app("multimodal-artifacts").await;
        for text in ["no marker", ARTIFACTS_INSTRUCTIONS_MARKER] {
            let mut message = ChatMessage::new("system".into(), "".into());
            message.content = ChatContent::Multimodal(vec![
                call_validation::MultimodalElement {
                    m_type: "text".into(),
                    m_content: text.into(),
                },
                call_validation::MultimodalElement {
                    m_type: "image".into(),
                    m_content: "opaque-image".into(),
                },
            ]);
            let before = serde_json::to_vec(&message).unwrap();
            let (messages, _) = prepend_the_right_system_prompt_and_maybe_more_initial_messages(
                app.clone(),
                vec![message],
                &ChatMeta {
                    chat_id: "multimodal-chat".into(),
                    include_project_info: false,
                    ..Default::default()
                },
                &None,
                &mut HasRagResults::new(),
                HashSet::new(),
                "agent",
                "model",
                None,
            )
            .await
            .unwrap();
            assert_eq!(serde_json::to_vec(&messages[0]).unwrap(), before);
            // Artifact retargeting remains available for contextual messages without changing
            // any non-text parts in a legacy message already in history.
            let mut contextual_content = messages[0].content.clone();
            replace_artifacts_in_content(&mut contextual_content, "contextual artifact instructions");
            let ChatContent::Multimodal(parts) = contextual_content else { panic!("lost multimodal content") };
            assert_eq!(parts[0].m_content, if text == "no marker" { text } else { "contextual artifact instructions" });
            assert_eq!(parts[1].m_type, "image");
            assert_eq!(parts[1].m_content, "opaque-image");
        }
    }

    #[tokio::test]
    async fn modes_and_model_specific_context_share_one_governing_message() {
        let (_temp, app, project) = task_memory_test_app("shared-base").await;
        let scope = ModeScope::Project(project.canonicalize().unwrap());
        for (mode, model, template) in [
            ("agent", "model/a", "private custom workflow A\n%ARTIFACTS_INSTRUCTIONS%"),
            ("ask", "model/b", "private custom workflow B"),
            ("agent", "model/c", ""),
        ] {
            let thread = refact_chat_api::ThreadParams { mode: mode.into(), model: model.into(), ..Default::default() };
            let pinned = PinnedPrompt { thread: &thread, scope: &scope, allowed_tools: &[], template: Some(template) };
            let prepared = prepend_with_workspace_discovery(
                app.clone(), vec![ChatMessage::new("user".into(), "test question".into())],
                &ChatMeta { chat_id: "shared-base".into(), chat_mode: mode.into(), include_project_info: false, ..Default::default() },
                &None, &mut HasRagResults::new(), HashSet::new(), mode, model, None, Some(&scope), Some(&pinned),
            ).await.unwrap();
            assert_eq!(prepared.messages[0].content.content_text_only().as_bytes(), BASE_SYSTEM_PROMPT.as_bytes());
            assert_eq!(prepared.messages.iter().filter(|message| message.role == "system").count(), 1);
            if let Some(workflow) = template.lines().next() {
                let context = &prepared.messages[1];
                assert_eq!(context.role, "cd_instruction");
                assert!(context.content.content_text_only().contains(workflow));
                assert!(!BASE_SYSTEM_PROMPT.contains(workflow));
            } else {
                assert_eq!(prepared.messages[1].role, "user");
            }
        }
    }

    #[tokio::test]
    async fn artifacts_renderer_variants_and_normal_chat_identity() {
        let (_temp, app, _) = task_memory_test_app("artifact-renderer").await;
        let marker = ARTIFACTS_INSTRUCTIONS_MARKER;
        let names = HashSet::from(["create_textdoc".to_string()]);
        let full =
            expand_artifacts_instructions(&app, marker, "artifact-chat", &names, "agent").await;
        let workspace =
            crate::python_tool::workspace::PythonWorkspace::for_chat(&app, "artifact-chat")
                .await
                .unwrap();
        assert!(full.contains(&workspace.artifacts_dir().display().to_string()));
        assert!(full.contains("refact://artifact/artifact-chat/"));
        assert!(full.contains("Link every artifact"));
        assert!(!workspace.artifacts_dir().exists());
        let readonly = expand_artifacts_instructions(
            &app,
            marker,
            "artifact-chat",
            &HashSet::new(),
            "explore",
        )
        .await;
        assert!(readonly.contains("You cannot create files in this mode"));
        for id in ["", "../invalid"] {
            let unavailable =
                expand_artifacts_instructions(&app, marker, id, &names, "agent").await;
            assert!(unavailable.contains("This chat has no artifacts folder"));
            assert!(!unavailable.contains(marker));
        }
        assert_eq!(
            expand_artifacts_instructions(&app, "unchanged", "", &names, "agent").await,
            "unchanged"
        );
        let meta = ChatMeta {
            chat_id: "normal-artifacts".into(),
            include_project_info: false,
            ..Default::default()
        };
        let normal =
            system_prompt_add_extra_instructions(app, marker.into(), names, &meta, &None, "agent")
                .await;
        assert!(normal.contains("refact://artifact/normal-artifacts/"));
        assert!(!normal.contains(marker));
    }

    #[test]
    fn artifacts_write_capabilities_follow_native_tools() {
        for name in [
            "create_textdoc",
            "update_textdoc",
            "update_textdoc_by_lines",
            "update_textdoc_regex",
            "update_textdoc_anchored",
            "apply_patch",
            "python",
        ] {
            assert!(artifacts_can_write(&HashSet::from([name.into()])));
        }
        assert!(!artifacts_can_write(&HashSet::from(["cat".into()])));
    }

    async fn task_memory_test_app(task_id: &str) -> (tempfile::TempDir, AppState, PathBuf) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![temp.path().to_path_buf()];
        }
        let task_dir = temp.path().join(".refact/tasks").join(task_id);
        tokio::fs::create_dir_all(task_dir.join("memories"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(task_dir.join("documents"))
            .await
            .unwrap();
        let app = AppState::from_gcx(gcx).await;
        (temp, app, task_dir)
    }

    async fn write_task_memory(task_dir: &Path, name: &str, frontmatter: &str, body: &str) {
        tokio::fs::write(
            task_dir.join("memories").join(name),
            format!("---\n{}\n---\n\n{}", frontmatter.trim(), body),
        )
        .await
        .unwrap();
    }

    async fn write_task_document(task_dir: &Path, name: &str, frontmatter: &str, body: &str) {
        tokio::fs::write(
            task_dir.join("documents").join(name),
            format!("---\n{}\n---\n\n{}", frontmatter.trim(), body),
        )
        .await
        .unwrap();
    }

    async fn reset_task_briefing_tests() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = prompt_test_lock().lock().await;
        clear_task_briefing_cache_for_tests().await;
        clear_task_briefing_test_state().await;
        guard
    }

    fn task_meta(task_id: &str, role: &str, card_id: Option<&str>) -> crate::chat::types::TaskMeta {
        crate::chat::types::TaskMeta {
            task_id: task_id.to_string(),
            role: role.to_string(),
            agent_id: None,
            card_id: card_id.map(|id| id.to_string()),
            planner_chat_id: None,
        }
    }

    fn agent_task_meta(
        task_id: &str,
        agent_id: &str,
        card_id: Option<&str>,
    ) -> crate::chat::types::TaskMeta {
        crate::chat::types::TaskMeta {
            task_id: task_id.to_string(),
            role: "agents".to_string(),
            agent_id: Some(agent_id.to_string()),
            card_id: card_id.map(|id| id.to_string()),
            planner_chat_id: None,
        }
    }

    fn board_card(id: &str, column: &str, depends_on: Vec<&str>) -> BoardCard {
        let now = chrono::Utc::now().to_rfc3339();
        BoardCard {
            id: id.to_string(),
            title: id.to_string(),
            column: column.to_string(),
            priority: "P1".to_string(),
            depends_on: depends_on.into_iter().map(str::to_string).collect(),
            instructions: String::new(),
            assignee: None,
            agent_chat_id: None,
            status_updates: Vec::new(),
            comments: vec![],
            final_report: None,
            final_report_structured: None,
            verifier_report: None,
            created_at: now,
            started_at: None,
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: None,
            agent_branch: None,
            agent_worktree: None,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: Vec::new(),
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    async fn injected_task_memory_files(
        app: &AppState,
        task_id: &str,
        task_meta: Option<&crate::chat::types::TaskMeta>,
    ) -> Vec<ContextFile> {
        injected_task_context_files(app, task_id, task_meta, TASK_MEMORIES_CONTEXT_MARKER).await
    }

    async fn injected_task_context_files(
        app: &AppState,
        task_id: &str,
        task_meta: Option<&crate::chat::types::TaskMeta>,
        marker: &str,
    ) -> Vec<ContextFile> {
        let mut messages = vec![ChatMessage {
            role: "user".to_string(),
            content: ChatContent::SimpleText("hello".to_string()),
            ..Default::default()
        }];
        let mut stream_back_to_user = HasRagResults::new();
        inject_task_memories(
            app,
            &mut messages,
            &mut stream_back_to_user,
            Some(task_id.to_string()),
            task_meta,
        )
        .await
        .unwrap();
        let message = messages
            .iter()
            .find(|message| message.tool_call_id == marker)
            .unwrap();
        match &message.content {
            ChatContent::ContextFiles(files) => files.clone(),
            _ => panic!("task context must be context files"),
        }
    }

    fn combined_task_memory_content(files: &[ContextFile]) -> String {
        files
            .iter()
            .map(|file| file.file_content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn models_info_test_model(
        id: &str,
        n_ctx: usize,
        supports_tools: bool,
        supports_agent: bool,
    ) -> Arc<ChatModelRecord> {
        Arc::new(ChatModelRecord {
            base: BaseModelRecord {
                id: id.to_string(),
                name: id.to_string(),
                n_ctx,
                ..Default::default()
            },
            supports_tools,
            supports_agent,
            reasoning_effort_options: Some(vec!["high".to_string()]),
            ..Default::default()
        })
    }

    async fn models_info_test_app() -> (tempfile::TempDir, AppState) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        (temp, app)
    }

    async fn set_models_info_config(root: &Path, enabled: bool, max_chars: Option<usize>) {
        let max_chars = max_chars
            .map(|max_chars| format!("\n    max_chars: {max_chars}"))
            .unwrap_or_default();
        let config = format!(
            "enabled: true\nsections:\n  models_info:\n    enabled: {enabled}{max_chars}\n"
        );
        let config_dir = root.join(".refact");
        tokio::fs::create_dir_all(&config_dir).await.unwrap();
        tokio::fs::write(config_dir.join("project_information.yaml"), config)
            .await
            .unwrap();
    }

    async fn install_models_info_caps(app: &AppState) {
        let mut caps = CodeAssistantCaps::default();
        let default = "anthropic/claude-sonnet-4.5";
        let light = "openai/gpt-5-mini";
        caps.chat_models.insert(
            default.to_string(),
            models_info_test_model(default, 200_000, true, true),
        );
        caps.chat_models.insert(
            light.to_string(),
            models_info_test_model(light, 128_000, false, true),
        );
        caps.defaults.chat_default_model = default.to_string();
        caps.defaults.chat_light_model = light.to_string();
        caps.defaults.chat_thinking_model = default.to_string();
        caps.defaults.chat_buddy_model = light.to_string();
        caps.defaults.chat_model_2 = default.to_string();
        caps.defaults.task_planner_agent_model = light.to_string();
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
    }

    #[tokio::test]
    async fn models_info_uses_committed_caps_during_publication() {
        let (_temp, app) = models_info_test_app().await;
        install_models_info_caps(&app).await;
        install_models_info_policy(&app);
        let _publication = app.gcx.caps_state.write().await;
        let result = futures::FutureExt::now_or_never(models_info_snapshot(&app))
            .expect("prompt model info must not wait for the caps writer");
        assert!(result.contains("default → anthropic/claude-sonnet-4.5"));
        assert!(result.contains("light → openai/gpt-5-mini"));
    }

    fn install_models_info_policy(app: &AppState) {
        *app.gcx.privacy_policy_load.write().unwrap() = PolicyLoad {
            policy: Arc::new(PrivacyPolicy {
                zones: vec![
                    Zone {
                        name: "secrets".to_string(),
                        send_to: vec!["anthropic".to_string(), "openai".to_string()],
                        ..Default::default()
                    },
                    Zone {
                        name: "normal".to_string(),
                        send_to: vec!["*".to_string()],
                        ..Default::default()
                    },
                ],
                tool_access: ToolAccess {
                    providers: BTreeMap::from([
                        (
                            "openai".to_string(),
                            ProviderToolAccess {
                                mcp: vec!["github".to_string(), "postgres".to_string()],
                            },
                        ),
                        (
                            "anthropic".to_string(),
                            ProviderToolAccess {
                                mcp: vec!["*".to_string()],
                            },
                        ),
                    ]),
                },
                ..Default::default()
            }),
            error: None,
            source_paths: Vec::new(),
            ..Default::default()
        };
    }

    #[tokio::test]
    async fn task_memory_injection_hides_another_agents_private_memory() {
        let task_id = "task-memory-agent-private";
        let (_temp, app, task_dir) = task_memory_test_app(task_id).await;
        write_task_memory(
            &task_dir,
            "shared.md",
            "namespace: task\nkind: decision",
            "SHARED_MEMORY",
        )
        .await;
        write_task_memory(
            &task_dir,
            "private.md",
            "namespace: agent:A-1\nkind: decision\ntitle: AGENT_ONE_SECRET_TITLE",
            "PRIVATE_MEMORY",
        )
        .await;

        let meta = agent_task_meta(task_id, "A-2", Some("T-1"));
        let files = injected_task_memory_files(&app, task_id, Some(&meta)).await;
        let content = combined_task_memory_content(&files);

        assert!(content.contains("SHARED_MEMORY"));
        assert!(!content.contains("PRIVATE_MEMORY"));
    }

    #[tokio::test]
    async fn task_memory_injection_pinned_agent_memory_stays_private() {
        let task_id = "task-memory-agent-pinned-private";
        let (_temp, app, task_dir) = task_memory_test_app(task_id).await;
        write_task_memory(
            &task_dir,
            "pinned-private.md",
            "namespace: agent:A-1\nkind: decision\npinned: true\ntitle: AGENT_ONE_SECRET_TITLE",
            "PINNED_PRIVATE_MEMORY",
        )
        .await;
        write_task_memory(&task_dir, "task.md", "namespace: task", "TASK_MEMORY").await;

        let agent_meta = agent_task_meta(task_id, "A-2", Some("T-1"));
        let agent_content = combined_task_memory_content(
            &injected_task_memory_files(&app, task_id, Some(&agent_meta)).await,
        );
        assert!(agent_content.contains("TASK_MEMORY"));
        assert!(!agent_content.contains("PINNED_PRIVATE_MEMORY"));

        let planner_meta = task_meta(task_id, "planner", None);
        let planner_content = combined_task_memory_content(
            &injected_task_memory_files(&app, task_id, Some(&planner_meta)).await,
        );
        assert!(!planner_content.contains("PINNED_PRIVATE_MEMORY"));
    }

    #[tokio::test]
    async fn task_memory_injection_keeps_own_agent_private_memory() {
        let task_id = "task-memory-agent-owner";
        let (_temp, app, task_dir) = task_memory_test_app(task_id).await;
        write_task_memory(
            &task_dir,
            "private.md",
            "namespace: agent:A-1\nkind: decision\npinned: true",
            "OWN_PRIVATE_MEMORY",
        )
        .await;

        let meta = agent_task_meta(task_id, "A-1", Some("T-1"));
        let files = injected_task_memory_files(&app, task_id, Some(&meta)).await;
        let content = combined_task_memory_content(&files);

        assert!(content.contains("OWN_PRIVATE_MEMORY"));
    }

    #[tokio::test]
    async fn task_memory_injection_denied_memory_leaves_no_count_or_marker() {
        let task_id = "task-memory-agent-no-trace";
        let (_temp, app, task_dir) = task_memory_test_app(task_id).await;
        write_task_memory(&task_dir, "task.md", "namespace: task", "TASK_MEMORY").await;
        write_task_memory(
            &task_dir,
            "private.md",
            "namespace: agent:A-1\nkind: decision\ntitle: AGENT_ONE_SECRET_TITLE",
            "PRIVATE_MEMORY",
        )
        .await;

        let meta = agent_task_meta(task_id, "A-2", Some("T-1"));
        let files = injected_task_memory_files(&app, task_id, Some(&meta)).await;
        let content = combined_task_memory_content(&files);

        assert!(content.contains(
            "Showing 1 of 1 memories (0 archived/superseded skipped, 0 dropped over budget)."
        ));
        assert!(!content.contains("AGENT_ONE_SECRET_TITLE"));
        assert!(!content.contains("outside scope skipped"));
        assert!(files
            .iter()
            .all(|file| !file.file_name.contains("private.md")));
    }

    #[tokio::test]
    async fn task_memory_injection_supervisor_override_is_explicit_and_audited() {
        let task_id = "task-memory-agent-override";
        let (temp, app, task_dir) = task_memory_test_app(task_id).await;
        write_task_memory(&task_dir, "task.md", "namespace: task", "TASK_MEMORY").await;
        write_task_memory(
            &task_dir,
            "private.md",
            "namespace: agent:A-1\nkind: decision",
            "PRIVATE_MEMORY",
        )
        .await;

        let planner_meta = task_meta(task_id, "planner", None);
        let without_override = combined_task_memory_content(
            &injected_task_memory_files(&app, task_id, Some(&planner_meta)).await,
        );
        assert!(without_override.contains("TASK_MEMORY"));
        assert!(!without_override.contains("PRIVATE_MEMORY"));

        let refact_dir = temp.path().join(".refact");
        tokio::fs::create_dir_all(&refact_dir).await.unwrap();
        tokio::fs::write(
            refact_dir.join("coordination.yaml"),
            "memory_supervisor_override: true\n",
        )
        .await
        .unwrap();

        let with_override = combined_task_memory_content(
            &injected_task_memory_files(&app, task_id, Some(&planner_meta)).await,
        );
        assert!(with_override.contains("PRIVATE_MEMORY"));

        let audit = tokio::fs::read_to_string(task_dir.join(".mem_access_audit.jsonl"))
            .await
            .unwrap();
        assert!(audit.contains("supervisor_override"));
        assert!(audit.contains("task_context_injection"));
        assert!(audit.contains("agent:A-1"));
    }

    #[tokio::test]
    async fn code_mode_placeholder_expands_only_when_python_tool_present() {
        let (_temp, app, _) = crate::tools::tool_python::tests::fixture().await;
        let meta = ChatMeta {
            chat_id: "python-test".into(),
            ..Default::default()
        };
        for present in [false, true] {
            let tools = if present {
                HashSet::from(["python".to_string()])
            } else {
                HashSet::new()
            };
            let rendered = system_prompt_add_extra_instructions(
                app.clone(),
                "%CODE_MODE%".to_string(),
                tools.clone(),
                &meta,
                &None,
                "agent",
            )
            .await;
            assert_eq!(
                rendered,
                if present {
                    crate::chat::prompt_snippets::python_tool_instructions(&tools, true, true)
                } else {
                    String::new()
                }
            );
        }
    }

    #[tokio::test]
    async fn code_mode_only_describes_run_where_shell_is_allowed_and_always_explains_writes() {
        let (_temp, app, _) = crate::tools::tool_python::tests::fixture().await;
        let tools = HashSet::from(["python".to_string(), "shell".to_string()]);
        let meta = ChatMeta {
            chat_id: "python-test".into(),
            ..Default::default()
        };
        let task = None;
        let render = |mode: &'static str| {
            system_prompt_add_extra_instructions(
                app.clone(),
                "%CODE_MODE%".to_string(),
                tools.clone(),
                &meta,
                &task,
                mode,
            )
        };
        let allowed = render("agent").await;
        assert!(allowed.contains("await run("), "{allowed}");
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(app.gcx.clone())
                .await
                .unwrap();
        let mut mode = registry.modes["agent"].clone();
        mode.id = "no_shell_fixture".into();
        mode.tool_confirm.rules = vec![crate::yaml_configs::customization_types::ToolConfirmRule {
            match_pattern: "shell".into(),
            action: "deny".into(),
        }];
        registry.modes.insert(mode.id.clone(), mode);
        let root = crate::files_correction::get_project_dirs(app.gcx.clone())
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| app.gcx.config_dir.clone());
        app.gcx
            .project_registry_cache
            .write()
            .unwrap()
            .insert(root, registry);
        app.gcx.tool_catalog_generations.advance_customization();
        let denied = render("no_shell_fixture").await;
        assert!(!denied.contains("await run("), "{denied}");
        for rendered in [allowed, denied] {
            assert!(rendered.contains("Direct file writes outside ARTIFACTS_DIR require auto-approval under this chat's write policy."), "{rendered}");
            assert!(
                rendered.contains("Tools called from a script follow their own approval rules."),
                "{rendered}"
            );
            assert!(
                !rendered.contains("cannot change files outside ARTIFACTS_DIR"),
                "{rendered}"
            );
        }
    }


}

use crate::tools::tools_list::ProviderToolCeiling;

#[derive(Clone, Copy)]
pub(super) enum PromptAuthority<'a> {
    Live,
    Allowance(&'a [String], &'a ModeScope),
    Projected(&'a ProviderToolCeiling, &'a ModeScope),
}

async fn python_instructions_for_tools(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    tool_names: &HashSet<String>,
    controls: Option<&[String]>,
    mcp_lazy: bool,
    restricted: bool,
    authority: PromptAuthority<'_>,
) -> String {
    use crate::tools::tools_list::{
        provider_tool_ceiling, provider_tool_ceiling_with, provider_tools_restricted,
    };
    if !tool_names.contains("python") {
        return String::new();
    }
    let owned;
    let owned_scope;
    let (authority, scope) = match authority {
        PromptAuthority::Projected(authority, scope) => (authority, scope),
        PromptAuthority::Allowance(allowed, scope) => {
            owned = provider_tool_ceiling_with(app, &thread.id, allowed.to_vec()).await;
            (&owned, scope)
        }
        PromptAuthority::Live => {
            let Ok(Some(binding)) = crate::yaml_configs::mode_scope::provider_scope_binding(&app.gcx, thread) else {
                return String::new();
            };
            owned_scope = binding.resolve(&app.gcx);
            owned = provider_tool_ceiling(app, &thread.id).await;
            (&owned, &owned_scope)
        }
    };
    let options = crate::python_tool::catalog_binding::BindOptions::for_bound_project(scope.root()).await;
    let engine = options.engine && !restricted && !provider_tools_restricted(authority);
    let names = tool_names
        .iter()
        .filter(|name| crate::tools::tools_list::provider_tool_allowed(authority, name))
        .cloned()
        .collect();
    let names = crate::tools::tool_python::prompt_tool_names_in_scope(app, &names, thread, Some(scope)).await;
    if !names.contains("python") {
        return String::new();
    }
    match controls {
        Some(controls) => super::prompt_snippets::code_mode_tool_instructions(
            &names,
            options.llm,
            engine,
            controls,
            mcp_lazy,
        ),
        None => super::prompt_snippets::python_tool_instructions(&names, options.llm, engine),
    }
}

pub(crate) async fn refresh_code_mode_prompt(
    app: &AppState,
    messages: &mut [ChatMessage],
    thread: &refact_chat_api::ThreadParams,
    execution_tools: &[refact_tool_api::ToolDesc],
    provider_tools: &[refact_tool_api::ToolDesc],
    active: bool,
    mcp_lazy: bool,
    restricted: bool,
) {
    refresh_code_mode_prompt_with(
        app, messages, thread, execution_tools, provider_tools, active, mcp_lazy, restricted,
        PromptAuthority::Live,
    )
    .await;
}

pub(super) async fn refresh_code_mode_prompt_with(
    app: &AppState,
    messages: &mut [ChatMessage],
    thread: &refact_chat_api::ThreadParams,
    execution_tools: &[refact_tool_api::ToolDesc],
    provider_tools: &[refact_tool_api::ToolDesc],
    active: bool,
    mcp_lazy: bool,
    restricted: bool,
    authority: PromptAuthority<'_>,
) {
    let Some(system) = messages
        .first_mut()
        .filter(|message| message.role == "system")
    else {
        return;
    };
    let ChatContent::SimpleText(text) = &mut system.content else {
        return;
    };
    let range = super::prompt_snippets::python_instructions_range(text);
    if range.is_none() && !text.contains("%CODE_MODE%") {
        return;
    }
    let controls = provider_tools
        .iter()
        .filter(|tool| tool.name != "python")
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    let names = execution_tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    let rendered = python_instructions_for_tools(
        app,
        thread,
        &names,
        active.then_some(controls.as_slice()),
        mcp_lazy,
        restricted,
        authority,
    )
    .await;
    if let Some(range) = range {
        text.replace_range(range, rendered.trim_end());
    } else {
        *text = text.replace("%CODE_MODE%", &rendered);
    }
}

pub async fn prepend_the_right_system_prompt_and_maybe_more_initial_messages(
    app: AppState,
    messages: Vec<call_validation::ChatMessage>,
    chat_meta: &call_validation::ChatMeta,
    task_meta: &Option<crate::chat::types::TaskMeta>,
    stream_back_to_user: &mut HasRagResults,
    tool_names: HashSet<String>,
    mode_id: &str,
    model_id: &str,
    scope: Option<&ModeScope>,
) -> Result<(Vec<call_validation::ChatMessage>, SkillsTrackingInfo), String> {
    prepend_with_workspace_discovery(
        app,
        messages,
        chat_meta,
        task_meta,
        stream_back_to_user,
        tool_names,
        mode_id,
        model_id,
        None,
        scope,
        None,
    )
    .await
    .map(|prepared| (prepared.messages, prepared.skills))
}

pub(super) struct PreparedPreamble {
    pub(super) messages: Vec<call_validation::ChatMessage>,
    pub(super) skills: SkillsTrackingInfo,
    /// Project memories were skipped: the index was busy and had no committed read.
    pub(super) memories_deferred: bool,
}

/// Render runtime-only context from the committed mode, for startup or migration. This never
/// produces a system message or includes the conversation passed by the requesting user.
pub(super) async fn render_mode_runtime_context(
    app: &AppState,
    meta: &call_validation::ChatMeta,
    template: &str,
    tool_names: HashSet<String>,
    pinned: &PinnedPrompt<'_>,
) -> Vec<ChatMessage> {
    let mode_id = &pinned.thread.mode;
    let canonical = canonical_mode_id(mode_id).unwrap_or_else(|_| mode_id.clone());
    let setup = canonical == "setup";
    let configurator = canonical == "configurator";
    let template = if setup {
        crate::integrations::setup_chat::expand_setup_prompt(app.gcx.clone(), template.to_owned()).await
    } else if canonical == "agent" && crate::ext::skills::builtin::workflow_instructions("agent")
        .is_some_and(|shipped| shipped.prompt == template) {
        // Generic Agent behavior is already in the base prompt.
        "%ARTIFACTS_INSTRUCTIONS%\n\n%SYSTEM_INFO%\n\n%MODELS_INFO%\n\n%ENVIRONMENT_INFO%\n\n%WORKSPACE_INFO%\n\n%PROJECT_CONFIGS%\n\n%PROJECT_TREE%".into()
    } else {
        template.to_owned()
    };
    let content = system_prompt_add_extra_instructions_for(
        app.clone(), template.replace("%CODE_MODE%", ""), tool_names, meta,
        &pinned.thread.task_meta, mode_id, Some(pinned),
    ).await;
    let mut context = if configurator {
        let mut scratch = vec![ChatMessage::new("user".into(), String::new())];
        crate::integrations::config_chat::mix_config_messages(
            app.gcx.clone(), meta, content, pinned.scope, &mut scratch, &mut HasRagResults::new(),
        ).await;
        scratch.pop();
        scratch
    } else {
        vec![ChatMessage::new("cd_instruction".into(), content)]
    };
    let mode_context = &mut context[0];
    mode_context.role = "cd_instruction".into();
    mode_context.tool_call_id = RUNTIME_CONTEXT_MARKER.into();
    if mode_context.content.content_text_only().trim().is_empty() {
        context.remove(0);
    }
    context
}

/// Prepare the shared governing message and separately render the committed mode's context.
/// Err refuses an unresolved mode; a valid mode may intentionally have no extra context.
pub(super) async fn prepend_with_workspace_discovery(
    app: AppState,
    mut messages: Vec<call_validation::ChatMessage>,
    chat_meta: &call_validation::ChatMeta,
    task_meta: &Option<crate::chat::types::TaskMeta>,
    stream_back_to_user: &mut HasRagResults,
    tool_names: HashSet<String>,
    mode_id: &str,
    model_id: &str,
    discovery: Option<&system_context::WorkspaceInstructionDiscovery>,
    scope: Option<&ModeScope>,
    pinned: Option<&PinnedPrompt<'_>>,
) -> Result<PreparedPreamble, String> {
    if messages.is_empty() {
        tracing::error!("What's that? Messages list is empty");
        return Ok(PreparedPreamble {
            messages,
            skills: SkillsTrackingInfo::default(),
            memories_deferred: false,
        });
    }

    let have_system = messages
        .first()
        .map(|m| m.role == "system")
        .unwrap_or(false);
    let have_project_context = messages
        .iter()
        .any(|m| m.role == "context_file" && m.tool_call_id == PROJECT_CONTEXT_MARKER);

    if !have_system {
        let canonical_mode =
            canonical_mode_id(&chat_meta.chat_mode).unwrap_or_else(|_| chat_meta.chat_mode.clone());
        let template = match pinned.and_then(|pinned| pinned.template) {
            Some(template) => template.to_owned(),
            None => resolve_mode_system_prompt(app.clone(), scope, mode_id, Some(model_id)).await?,
        };
        let startup = crate::ext::skill_activation::StartupWorkflow::for_prompt(&canonical_mode, &template);
        let mut base = base_system_message();
        if let Some(startup) = startup {
            startup.mark_preamble(&mut base);
        }
        let (owned_thread, owned_scope, allowance);
        let pinned = match pinned {
            Some(pinned) => pinned,
            None => {
                owned_thread = refact_chat_api::ThreadParams {
                    id: chat_meta.chat_id.clone(),
                    mode: mode_id.to_owned(),
                    model: model_id.to_owned(),
                    task_meta: task_meta.clone(),
                    worktree: chat_meta.worktree.clone(),
                    ..Default::default()
                };
                owned_scope = scope.cloned().unwrap_or_else(|| ModeScope::for_new_chat(&app.gcx));
                allowance = PinnedPrompt { thread: &owned_thread, scope: &owned_scope, allowed_tools: &[], template: None };
                &allowance
            }
        };
        let context = render_mode_runtime_context(&app, chat_meta, &template, tool_names, pinned).await;
        for message in std::iter::once(&base).chain(&context) {
            stream_back_to_user.push_in_json(serde_json::json!(message));
        }
        messages.splice(0..0, std::iter::once(base).chain(context));
    }

    let skills_tracking = SkillsTrackingInfo::default();
    let mut memories_deferred = false;
    if chat_meta.include_project_info && !have_project_context {
        let roots = match scope {
            Some(scope) => scope
                .root()
                .map(|root| vec![root.to_path_buf()])
                .unwrap_or_default(),
            None => get_unscoped_project_dirs(app.gcx.clone()).await,
        };
        match gather_and_inject_system_context(
            &app,
            &mut messages,
            stream_back_to_user,
            &roots,
            discovery,
        )
        .await
        {
            Ok(deferred) => {
                memories_deferred = deferred;
            }
            Err(e) => {
                tracing::warn!("Failed to gather system context: {}", e);
            }
        }
    } else if !chat_meta.include_project_info {
        tracing::info!("Skipping project/system context injection (include_project_info=false)");
    }

    let canonical_chat_mode =
        canonical_mode_id(&chat_meta.chat_mode).unwrap_or_else(|_| chat_meta.chat_mode.clone());
    if matches!(canonical_chat_mode.as_str(), "task_planner" | "task_agent") {
        let task_id_opt = task_meta
            .as_ref()
            .map(|m| m.task_id.clone())
            .or_else(|| infer_task_id_from_chat_id(&chat_meta.chat_id));
        match inject_task_memories(
            &app,
            &mut messages,
            stream_back_to_user,
            task_id_opt,
            task_meta.as_ref(),
        )
        .await
        {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!("Failed to inject task memories: {}", e);
            }
        }
    }

    tracing::info!(
        "\n\nSYSTEM PROMPT MIXER chat_mode={:?}",
        chat_meta.chat_mode
    );
    Ok(PreparedPreamble {
        messages,
        skills: skills_tracking,
        memories_deferred,
    })
}

const TASK_MEMORIES_CONTEXT_MARKER: &str = "task_memories_context";
const TASK_BRIEFING_CONTEXT_MARKER: &str = "task_briefing";
const TASK_CONTEXT_INJECTION_SURFACE: &str = "task_context_injection";
const MAX_TASK_MEMORY_CONTENT_SIZE: usize = 3000;
const MAX_TASK_MEMORIES_TOTAL_SIZE: usize = 25_000;
const MIN_TASK_BRIEFING_SOURCE_SIZE: usize = 2_000;
const MAX_TASK_BRIEFING_SIZE: usize = 5_000;

#[derive(Clone)]
struct TaskBriefingCacheEntry {
    briefing: Arc<str>,
}

static TASK_BRIEFING_CACHE: OnceLock<AMutex<HashMap<(String, String), TaskBriefingCacheEntry>>> =
    OnceLock::new();

fn task_briefing_cache() -> &'static AMutex<HashMap<(String, String), TaskBriefingCacheEntry>> {
    TASK_BRIEFING_CACHE.get_or_init(|| AMutex::new(HashMap::new()))
}

#[cfg(test)]
#[derive(Default)]
struct TaskBriefingTestState {
    enabled_task_id: Option<String>,
    calls: usize,
    responses: std::collections::VecDeque<Result<String, String>>,
}

#[cfg(test)]
static TASK_BRIEFING_TEST_STATE: OnceLock<AMutex<TaskBriefingTestState>> = OnceLock::new();

#[cfg(test)]
fn task_briefing_test_state() -> &'static AMutex<TaskBriefingTestState> {
    TASK_BRIEFING_TEST_STATE.get_or_init(|| AMutex::new(TaskBriefingTestState::default()))
}

#[cfg(test)]
async fn task_briefing_test_response(task_id: &str) -> Result<String, String> {
    let mut state = task_briefing_test_state().lock().await;
    if state.enabled_task_id.as_deref() != Some(task_id) {
        return Err("task briefing subchat disabled in tests".to_string());
    }
    state.calls += 1;
    state
        .responses
        .pop_front()
        .unwrap_or_else(|| Err("task briefing test response missing".to_string()))
}

#[cfg(test)]
async fn set_task_briefing_test_responses(task_id: &str, responses: Vec<Result<String, String>>) {
    let mut state = task_briefing_test_state().lock().await;
    state.enabled_task_id = Some(task_id.to_string());
    state.calls = 0;
    state.responses = responses.into_iter().collect();
}

#[cfg(test)]
async fn clear_task_briefing_test_state() {
    if let Some(state) = TASK_BRIEFING_TEST_STATE.get() {
        let mut state = state.lock().await;
        *state = TaskBriefingTestState::default();
    }
}

#[cfg(test)]
async fn task_briefing_test_calls() -> usize {
    task_briefing_test_state().lock().await.calls
}

#[cfg(test)]
async fn clear_task_briefing_cache_for_tests() {
    if let Some(cache) = TASK_BRIEFING_CACHE.get() {
        cache.lock().await.clear();
    }
}

struct TaskMemoryForInjection {
    path: PathBuf,
    content: String,
    frontmatter: TaskMemoryFrontmatter,
    updated_at: String,
}

#[derive(Clone, Copy)]
enum TaskContextEntryKind {
    Memory,
    Document,
}

struct TaskContextEntry {
    path: PathBuf,
    content: String,
    kind: TaskContextEntryKind,
    updated_at: String,
    fingerprint_content: String,
}

struct TaskContextInjectionPlan {
    entries: Vec<TaskContextEntry>,
    footer: String,
    included_memories: usize,
    pinned_documents: usize,
    archived_skipped: usize,
    dropped_over_budget: usize,
    scope_skipped: usize,
}

fn split_task_memory_frontmatter(content: &str) -> Result<(Option<&str>, &str), String> {
    let delimiter_len = if content.starts_with("---\r\n") {
        5
    } else if content.starts_with("---\n") {
        4
    } else {
        return Ok((None, content));
    };

    let mut position = delimiter_len;
    while position < content.len() {
        let line_end = content[position..]
            .find('\n')
            .map(|offset| position + offset + 1)
            .unwrap_or(content.len());
        let line = &content[position..line_end];
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).trim();
        if trimmed == "---" {
            return Ok((
                Some(&content[delimiter_len..position]),
                &content[line_end..],
            ));
        }
        position = line_end;
    }

    Err("Invalid memory file: missing closing frontmatter delimiter".to_string())
}

fn frontmatter_string_value(mapping: &serde_yaml::Mapping, key: &str) -> Option<String> {
    mapping
        .get(&serde_yaml::Value::String(key.to_string()))
        .and_then(|value| match value {
            serde_yaml::Value::String(value) => Some(value.clone()),
            serde_yaml::Value::Number(value) => Some(value.to_string()),
            serde_yaml::Value::Bool(value) => Some(value.to_string()),
            _ => None,
        })
}

fn frontmatter_updated_at(frontmatter: &str) -> Option<String> {
    match serde_yaml::from_str::<serde_yaml::Value>(frontmatter).ok()? {
        serde_yaml::Value::Mapping(mapping) => frontmatter_string_value(&mapping, "updated_at")
            .or_else(|| frontmatter_string_value(&mapping, "created_at")),
        _ => None,
    }
}

fn parse_task_memory_for_injection(path: &PathBuf, content: &str) -> TaskMemoryForInjection {
    let (frontmatter, parsed) = match split_task_memory_frontmatter(content) {
        Ok((frontmatter, _)) => {
            let parsed = frontmatter
                .and_then(|text| TaskMemoryFrontmatter::from_yaml(text).ok())
                .unwrap_or_default();
            (frontmatter, parsed)
        }
        Err(err) => {
            tracing::warn!("Failed to parse task memory {}: {}", path.display(), err);
            (None, TaskMemoryFrontmatter::default())
        }
    };
    let updated_at = frontmatter
        .and_then(frontmatter_updated_at)
        .or_else(|| parsed.created_at.clone())
        .or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .unwrap_or_default();

    TaskMemoryForInjection {
        path: path.clone(),
        content: content.to_string(),
        frontmatter: parsed,
        updated_at,
    }
}

fn high_signal_memory_kind(kind: MemoryKind) -> bool {
    matches!(
        kind,
        MemoryKind::Decision
            | MemoryKind::Spec
            | MemoryKind::Gotcha
            | MemoryKind::Risk
            | MemoryKind::Handoff
            | MemoryKind::Brief
            | MemoryKind::Postmortem
    )
}

fn truncate_task_memory_content(content: &str) -> String {
    if content.len() > MAX_TASK_MEMORY_CONTENT_SIZE {
        format!(
            "{}\n\n[TRUNCATED]",
            content
                .chars()
                .take(MAX_TASK_MEMORY_CONTENT_SIZE)
                .collect::<String>()
        )
    } else {
        content.to_string()
    }
}

fn task_memory_context_file(path: &PathBuf, content: String, usefulness: f32) -> ContextFile {
    let line_count = content.lines().count().max(1);
    ContextFile {
        file_name: path.to_string_lossy().to_string(),
        file_content: content,
        line1: 1,
        line2: line_count,
        file_rev: None,
        symbols: vec![],
        gradient_type: -1,
        usefulness,
        skip_pp: true,
    }
}

fn task_memory_summary_context_file(content: String) -> ContextFile {
    task_memory_context_file(&PathBuf::from("(task memories summary)"), content, 50.0)
}

fn task_briefing_context_file(content: &str) -> ContextFile {
    task_memory_context_file(
        &PathBuf::from("(task briefing)"),
        content.to_string(),
        100.0,
    )
}

fn task_context_entry_context_file(entry: &TaskContextEntry) -> ContextFile {
    let usefulness = match entry.kind {
        TaskContextEntryKind::Memory => 95.0,
        TaskContextEntryKind::Document => 90.0,
    };
    task_memory_context_file(&entry.path, entry.content.clone(), usefulness)
}

fn sort_task_memory_bucket(bucket: &mut [TaskMemoryForInjection]) {
    bucket.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.path.cmp(&a.path))
    });
}

fn include_task_memory_bucket(
    bucket: Vec<TaskMemoryForInjection>,
    force_include: bool,
    entries: &mut Vec<TaskContextEntry>,
    total_size: &mut usize,
    included_count: &mut usize,
    dropped_over_budget: &mut usize,
) {
    for memory in bucket {
        let truncated_content = truncate_task_memory_content(&memory.content);
        let content_size = truncated_content.len();
        if !force_include && *total_size + content_size > MAX_TASK_MEMORIES_TOTAL_SIZE {
            *dropped_over_budget += 1;
            continue;
        }
        *total_size += content_size;
        *included_count += 1;
        let content = format!(
            "{}\n{}",
            crate::tools::tool_task_memory::memory_provenance_line(&memory.frontmatter),
            truncated_content
        );
        entries.push(TaskContextEntry {
            path: memory.path,
            content,
            kind: TaskContextEntryKind::Memory,
            updated_at: memory.updated_at,
            fingerprint_content: memory.content,
        });
    }
}

fn frontmatter_bool_value(mapping: &serde_yaml::Mapping, key: &str) -> Option<bool> {
    mapping
        .get(&serde_yaml::Value::String(key.to_string()))
        .and_then(|value| match value {
            serde_yaml::Value::Bool(value) => Some(*value),
            serde_yaml::Value::String(value) => match value.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        })
}

fn pinned_task_document_for_injection(path: PathBuf, content: String) -> Option<TaskContextEntry> {
    let (frontmatter, _) = split_task_memory_frontmatter(&content).ok()?;
    let frontmatter = frontmatter?;
    let mapping = match serde_yaml::from_str::<serde_yaml::Value>(frontmatter).ok()? {
        serde_yaml::Value::Mapping(mapping) => mapping,
        _ => return None,
    };
    if !frontmatter_bool_value(&mapping, "pinned").unwrap_or(false) {
        return None;
    }
    let updated_at = frontmatter_string_value(&mapping, "updated_at")
        .or_else(|| frontmatter_string_value(&mapping, "created_at"))
        .or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .unwrap_or_default();
    Some(TaskContextEntry {
        path,
        content: truncate_task_memory_content(&content),
        kind: TaskContextEntryKind::Document,
        updated_at,
        fingerprint_content: content,
    })
}

async fn load_pinned_task_documents(
    app: &AppState,
    task_id: &str,
) -> Result<Vec<TaskContextEntry>, String> {
    let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), task_id).await?;
    let documents_dir = task_dir.join("documents");
    if !documents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = tokio::fs::read_dir(&documents_dir)
        .await
        .map_err(|e| format!("failed to read {}: {}", documents_dir.display(), e))?;
    let mut documents = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("failed to read {}: {}", documents_dir.display(), e))?
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if extension != "md" && extension != "mdx" {
            continue;
        }
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => {
                if let Some(document) = pinned_task_document_for_injection(path, content) {
                    documents.push(document);
                }
            }
            Err(e) => {
                tracing::warn!("Failed to read task document file {:?}: {}", path, e);
            }
        }
    }
    documents.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.path.cmp(&a.path))
    });
    Ok(documents)
}

async fn build_task_context_injection_plan(
    app: &AppState,
    task_id: &str,
    task_meta: Option<&crate::chat::types::TaskMeta>,
) -> Result<Option<TaskContextInjectionPlan>, String> {
    if task_meta.is_some_and(|meta| meta.role == "linked") {
        return Ok(None);
    }
    let access =
        crate::tools::tool_task_memory::memory_access_context(app.gcx.clone(), task_meta, task_id)
            .await;
    let memories = crate::tools::tool_task_memory::load_task_memories(
        app.gcx.clone(),
        task_id,
        &access,
        TASK_CONTEXT_INJECTION_SURFACE,
    )
    .await?;
    let pinned_documents = load_pinned_task_documents(app, task_id).await?;
    if memories.is_empty() && pinned_documents.is_empty() {
        return Ok(None);
    }

    let board = crate::tasks::storage::load_board(app.gcx.clone(), task_id)
        .await
        .ok();
    let role = task_meta
        .map(|meta| meta.role.as_str())
        .unwrap_or("planner");
    let current_card_id = task_meta.and_then(|meta| meta.card_id.as_deref());
    let dependency_cards: HashSet<String> = if role == "agents" {
        board
            .as_ref()
            .and_then(|board| current_card_id.and_then(|card_id| board.get_card(card_id)))
            .map(|card| card.depends_on.iter().cloned().collect())
            .unwrap_or_default()
    } else {
        HashSet::new()
    };
    let doing_cards: HashSet<String> = board
        .as_ref()
        .map(|board| {
            board
                .cards
                .iter()
                .filter(|card| card.column == "doing")
                .map(|card| card.id.clone())
                .collect()
        })
        .unwrap_or_default();

    let mut always_bucket = Vec::new();
    let mut scoped_bucket = Vec::new();
    let mut less_relevant_bucket = Vec::new();
    let mut archived_skipped = 0usize;
    let mut scope_skipped = 0usize;

    for (path, content) in &memories {
        let memory = parse_task_memory_for_injection(path, content);
        if matches!(
            memory.frontmatter.status,
            MemoryStatus::Archived | MemoryStatus::Superseded
        ) {
            archived_skipped += 1;
            continue;
        }

        if memory.frontmatter.pinned || high_signal_memory_kind(memory.frontmatter.kind) {
            always_bucket.push(memory);
            continue;
        }

        let scope_relevant = match &memory.frontmatter.namespace {
            MemoryNamespace::Global | MemoryNamespace::Task => true,
            MemoryNamespace::Card(card_id) if role == "planner" => doing_cards.contains(card_id),
            MemoryNamespace::Card(card_id) if role == "agents" => {
                current_card_id == Some(card_id.as_str()) || dependency_cards.contains(card_id)
            }
            MemoryNamespace::Card(_) => false,
            MemoryNamespace::Agent(_) => false,
        };

        if scope_relevant {
            scoped_bucket.push(memory);
        } else if matches!(
            memory.frontmatter.kind,
            MemoryKind::Progress | MemoryKind::Freeform
        ) && !matches!(memory.frontmatter.namespace, MemoryNamespace::Card(_))
        {
            less_relevant_bucket.push(memory);
        } else {
            scope_skipped += 1;
        }
    }

    sort_task_memory_bucket(&mut always_bucket);
    sort_task_memory_bucket(&mut scoped_bucket);
    sort_task_memory_bucket(&mut less_relevant_bucket);

    let mut entries = Vec::new();
    let mut total_size = 0usize;
    let mut included_count = 0usize;
    let mut dropped_over_budget = 0usize;

    include_task_memory_bucket(
        always_bucket,
        true,
        &mut entries,
        &mut total_size,
        &mut included_count,
        &mut dropped_over_budget,
    );
    include_task_memory_bucket(
        scoped_bucket,
        false,
        &mut entries,
        &mut total_size,
        &mut included_count,
        &mut dropped_over_budget,
    );
    include_task_memory_bucket(
        less_relevant_bucket,
        false,
        &mut entries,
        &mut total_size,
        &mut included_count,
        &mut dropped_over_budget,
    );

    let pinned_document_count = pinned_documents.len();
    entries.extend(pinned_documents);

    let mut footer = format!(
        "{}\nShowing {} of {} memories ({} archived/superseded skipped, {} dropped over budget). Search more with task_mem_search().",
        crate::tools::tool_task_memory::MEMORY_TRUST_NOTE,
        included_count,
        memories.len(),
        archived_skipped,
        dropped_over_budget
    );
    if scope_skipped > 0 {
        footer.push_str(&format!(" {} outside scope skipped.", scope_skipped));
    }
    if pinned_document_count > 0 {
        footer.push_str(&format!(
            " {} pinned task document{} included.",
            pinned_document_count,
            if pinned_document_count == 1 { "" } else { "s" }
        ));
    }

    Ok(Some(TaskContextInjectionPlan {
        entries,
        footer,
        included_memories: included_count,
        pinned_documents: pinned_document_count,
        archived_skipped,
        dropped_over_budget,
        scope_skipped,
    }))
}

fn task_context_raw_files(plan: &TaskContextInjectionPlan) -> Vec<ContextFile> {
    let mut context_files = plan
        .entries
        .iter()
        .map(task_context_entry_context_file)
        .collect::<Vec<_>>();
    context_files.push(task_memory_summary_context_file(plan.footer.clone()));
    context_files
}

fn task_context_source_text(entries: &[TaskContextEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            let entry_type = match entry.kind {
                TaskContextEntryKind::Memory => "Memory",
                TaskContextEntryKind::Document => "Document",
            };
            format!(
                "### {} [{}]\n{}\n",
                entry_type,
                entry.path.to_string_lossy(),
                entry.content.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn task_briefing_cache_hash(source: &str) -> String {
    let mut h = Sha256::new();
    h.update(source.as_bytes());
    hex::encode(h.finalize())
}

fn task_context_cache_material(entries: &[TaskContextEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            let entry_type = match entry.kind {
                TaskContextEntryKind::Memory => "Memory",
                TaskContextEntryKind::Document => "Document",
            };
            format!(
                "{}\n{}\n{}\n",
                entry_type,
                entry.path.to_string_lossy(),
                entry.fingerprint_content
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn task_briefing_prompt(role: &str, source: &str) -> String {
    format!(
        "Summarize the following project memories and task documents into a \"What you need to know\" briefing for the {} on this task.\n\nFormat:\n## Active Plans\n- bullet\n\n## Key Decisions\n- bullet (cite source [path])\n\n## Gotchas / Risks\n- bullet (cite source [path])\n\n## Current State\n- bullet\n\nKeep to 8 bullets total. Cite memory paths in [brackets] so the agent can cat them.\n\nMemories and documents:\n{}",
        role, source
    )
}

async fn run_task_briefing_subchat(
    app: &AppState,
    _task_id: &str,
    role: &str,
    source: &str,
) -> Result<String, String> {
    #[cfg(test)]
    {
        let _ = (app, role, source);
        let briefing = task_briefing_test_response(_task_id).await?;
        return Ok(crate::llm::safe_truncate(&briefing, MAX_TASK_BRIEFING_SIZE)
            .trim()
            .to_string());
    }

    #[cfg(not(test))]
    {
        let app = app.clone();
        let role = role.to_string();
        let source = source.to_string();
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed to start task briefing runtime: {}", e))?;
            runtime.block_on(async move {
                let caps =
                    crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
                        .await
                        .map_err(|e| e.message.clone())?;
                let model = if !caps.defaults.chat_light_model.is_empty() {
                    caps.defaults.chat_light_model.clone()
                } else if !caps.defaults.chat_default_model.is_empty() {
                    caps.defaults.chat_default_model.clone()
                } else {
                    return Err("no model available for task briefing".to_string());
                };
                let model_rec = crate::caps::resolve_chat_model(caps, &model)?;
                let model_n_ctx = if model_rec.base.n_ctx > 0 {
                    model_rec.base.n_ctx
                } else {
                    16384
                };
                let messages = vec![ChatMessage::new(
                    "user".to_string(),
                    task_briefing_prompt(&role, &source),
                )];
                let config = crate::subchat::SubchatConfig {
                    parent_inherited_launch: None,
                    runner_lease_token: None,
                    native_job_fence: None,
                    unlimited_configured_steps: false,
                    history_source_model: None,
                    tool_name: TASK_BRIEFING_CONTEXT_MARKER.to_string(),
                    stateful: false,
                    autonomous_no_confirm: false,
                    auto_approve_editing_tools: false,
                    auto_approve_dangerous_commands: false,
                    chat_id: None,
                    title: None,
                    parent_id: None,
                    link_type: None,
                    root_chat_id: None,
                    tools: crate::subchat::ToolsPolicy::None,
                    max_steps: 1,
                    prepend_system_prompt: false,
                    wrap_up: None,
                    task_meta: None,
                    worktree: None,
                    model,
                    mode: "NO_TOOLS".to_string(),
                    n_ctx: model_n_ctx,
                    implicit_context_window: false,
                    max_new_tokens: 1536,
                    temperature: Some(0.0),
                    reasoning_effort: None,
                    cache_control: crate::llm::params::CacheControl::Ephemeral,
                    parent_tool_call_id: None,
                    parent_subchat_tx: None,
                    abort_flag: None,
                    abort_token: None,
                    soft_abort: false,
                    activity_stamp: None,
                    background_agent_id: None,
                    subchat_depth: 0,
                    final_step_force_answer: false,
                    buddy_meta: None,
                    step_progress: None,
                    trace_parent: crate::subchat::TraceParent::unattributed(),
                    bound_scope: None,
                };
                let result = crate::subchat::run_subchat(app.gcx.clone(), messages, config).await?;
                let briefing = result
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .map(|m| m.content.content_text_only())
                    .ok_or_else(|| {
                        "task briefing subchat produced no assistant message".to_string()
                    })?;
                Ok(crate::llm::safe_truncate(&briefing, MAX_TASK_BRIEFING_SIZE)
                    .trim()
                    .to_string())
            })
        })
        .await
        .map_err(|e| format!("task briefing worker failed: {}", e))?
    }
}

async fn task_briefing_for_plan(
    app: &AppState,
    task_id: &str,
    role: &str,
    plan: &TaskContextInjectionPlan,
) -> Result<Option<Arc<str>>, String> {
    if plan.entries.is_empty() {
        return Ok(None);
    }
    let content_size = plan
        .entries
        .iter()
        .map(|entry| entry.content.len())
        .sum::<usize>();
    if content_size < MIN_TASK_BRIEFING_SOURCE_SIZE {
        return Ok(None);
    }
    let source = task_context_source_text(&plan.entries);
    let content_hash = task_briefing_cache_hash(&task_context_cache_material(&plan.entries));
    let cache_key = (task_id.to_string(), content_hash.clone());
    if let Some(briefing) = task_briefing_cache()
        .lock()
        .await
        .get(&cache_key)
        .map(|entry| Arc::clone(&entry.briefing))
    {
        return Ok(Some(briefing));
    }
    let prompt_source = source;
    let briefing: Arc<str> = run_task_briefing_subchat(app, task_id, role, &prompt_source)
        .await?
        .into();
    task_briefing_cache().lock().await.insert(
        cache_key,
        TaskBriefingCacheEntry {
            briefing: Arc::clone(&briefing),
        },
    );
    Ok(Some(briefing))
}

fn insert_task_context_message(
    messages: &mut Vec<ChatMessage>,
    stream_back_to_user: &mut HasRagResults,
    message: ChatMessage,
) -> usize {
    let insert_pos = messages
        .iter()
        .position(|m| {
            m.role == "user"
                || m.role == "assistant"
                || m.role == crate::chat::internal_roles::EVENT_ROLE
        })
        .unwrap_or(messages.len());
    stream_back_to_user.push_in_json(serde_json::json!(message));
    messages.insert(insert_pos, message);
    insert_pos
}

/// Also reports whether project memories were deferred because the index was busy.
async fn gather_and_inject_system_context(
    app: &AppState,
    messages: &mut Vec<ChatMessage>,
    stream_back_to_user: &mut HasRagResults,
    roots: &[PathBuf],
    discovery: Option<&system_context::WorkspaceInstructionDiscovery>,
) -> Result<bool, String> {
    let (instruction_files, memories) =
        system_context::gather_preamble_context(app.gcx.clone(), roots, discovery).await;
    let memories_deferred = memories.is_none();
    let memories = memories.unwrap_or_default();

    if !instruction_files.is_empty() {
        let committed = discovery.map(system_context::WorkspaceInstructionDiscovery::contents);
        match create_instruction_files_message_with(&instruction_files, committed).await {
            Ok(instr_msg) => {
                let insert_pos = messages
                    .iter()
                    .position(|m| {
                        m.role == "user"
                            || m.role == "assistant"
                            || m.role == crate::chat::internal_roles::EVENT_ROLE
                    })
                    .unwrap_or(messages.len());

                stream_back_to_user.push_in_json(serde_json::json!(instr_msg));
                messages.insert(insert_pos, instr_msg);

                tracing::info!(
                    "Injected {} instruction files at position {}: {:?}",
                    instruction_files.len(),
                    insert_pos,
                    instruction_files
                        .iter()
                        .map(|f| &f.file_name)
                        .collect::<Vec<_>>()
                );
            }
            Err(e) => {
                tracing::warn!("Failed to create instruction files message: {}", e);
            }
        }
    }

    if !memories.is_empty() {
        if let Some(memories_msg) = create_memories_message(&memories) {
            let insert_pos = messages
                .iter()
                .position(|m| {
                    m.role == "user"
                        || m.role == "assistant"
                        || m.role == crate::chat::internal_roles::EVENT_ROLE
                })
                .unwrap_or(messages.len());

            stream_back_to_user.push_in_json(serde_json::json!(memories_msg));
            messages.insert(insert_pos, memories_msg);

            tracing::info!(
                "Injected {} memories at position {}",
                memories.len(),
                insert_pos
            );
        }
    }

    let have_buddy_pulse = messages
        .iter()
        .any(|m| m.role == "context_file" && m.tool_call_id == BUDDY_PULSE_MARKER);
    if !have_buddy_pulse {
        let pulse = app.buddy_event_sink.build_pulse_message().await;
        // A pulse from another project's Buddy never informs this chat's scope.
        let pulse = pulse.filter(|message| {
            crate::buddy::pulse_inject::pulse_project(message).is_none_or(|project| {
                let project = std::fs::canonicalize(&project).unwrap_or(project);
                roots
                    .iter()
                    .any(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()) == project)
            })
        });
        if let Some(pulse_msg) = pulse {
            let insert_pos = messages
                .iter()
                .position(|m| {
                    m.role == "user"
                        || m.role == "assistant"
                        || m.role == crate::chat::internal_roles::EVENT_ROLE
                })
                .unwrap_or(messages.len());
            stream_back_to_user.push_in_json(serde_json::json!(pulse_msg));
            messages.insert(insert_pos, pulse_msg);
            tracing::info!("Injected Buddy pulse at position {}", insert_pos);
        }
    }

    // Skill activation is refreshed at dispatch, not inserted into the preamble.
    Ok(memories_deferred)
}

pub async fn inject_task_memories(
    app: &AppState,
    messages: &mut Vec<ChatMessage>,
    stream_back_to_user: &mut HasRagResults,
    task_id_opt: Option<String>,
    task_meta: Option<&crate::chat::types::TaskMeta>,
) -> Result<(), String> {
    let task_id = match task_id_opt {
        Some(id) => id,
        None => return Ok(()),
    };

    let Some(plan) = build_task_context_injection_plan(app, &task_id, task_meta).await? else {
        return Ok(());
    };

    let role = task_meta
        .map(|meta| meta.role.as_str())
        .unwrap_or("planner");
    let briefing = task_briefing_for_plan(app, &task_id, role, &plan).await;

    match briefing {
        Ok(Some(briefing)) => {
            let task_briefing_msg = ChatMessage {
                role: "context_file".to_string(),
                content: ChatContent::ContextFiles(vec![task_briefing_context_file(&briefing)]),
                tool_call_id: TASK_BRIEFING_CONTEXT_MARKER.to_string(),
                ..Default::default()
            };
            let insert_pos =
                insert_task_context_message(messages, stream_back_to_user, task_briefing_msg);
            tracing::info!(
                "Injected task briefing at position {} for task {} from {} memories and {} pinned documents ({} archived/superseded skipped, {} dropped over budget, {} outside scope skipped)",
                insert_pos,
                task_id,
                plan.included_memories,
                plan.pinned_documents,
                plan.archived_skipped,
                plan.dropped_over_budget,
                plan.scope_skipped
            );
        }
        Ok(None) => {
            let task_memories_msg = ChatMessage {
                role: "context_file".to_string(),
                content: ChatContent::ContextFiles(task_context_raw_files(&plan)),
                tool_call_id: TASK_MEMORIES_CONTEXT_MARKER.to_string(),
                ..Default::default()
            };
            let insert_pos =
                insert_task_context_message(messages, stream_back_to_user, task_memories_msg);
            tracing::info!(
                "Injected {} task memories and {} pinned documents at position {} for task {} ({} archived/superseded skipped, {} dropped over budget, {} outside scope skipped)",
                plan.included_memories,
                plan.pinned_documents,
                insert_pos,
                task_id,
                plan.archived_skipped,
                plan.dropped_over_budget,
                plan.scope_skipped
            );
        }
        Err(e) => {
            tracing::warn!(
                "Task briefing failed for task {}, falling back to raw context: {}",
                task_id,
                e
            );
            let task_memories_msg = ChatMessage {
                role: "context_file".to_string(),
                content: ChatContent::ContextFiles(task_context_raw_files(&plan)),
                tool_call_id: TASK_MEMORIES_CONTEXT_MARKER.to_string(),
                ..Default::default()
            };
            let insert_pos =
                insert_task_context_message(messages, stream_back_to_user, task_memories_msg);
            tracing::info!(
                "Injected raw task context fallback at position {} for task {} from {} memories and {} pinned documents",
                insert_pos,
                task_id,
                plan.included_memories,
                plan.pinned_documents
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod python_foreground_prompt_tests {
    #[test]
    fn python_instructions_explain_task_agent_foreground_wait() {
        assert!(crate::chat::prompt_snippets::PYTHON_TOOL_INSTRUCTIONS
            .contains("in chats whose tools always run in the foreground (bound task planners, task agents, supervised subagents) the call waits for the run to finish instead"));
    }
}
