//! One-shot skill execution. Pins restore instructions, not invocation authority.
use std::sync::{atomic::AtomicBool, Arc};

use refact_chat_api::ThreadParams;
use tokio_util::sync::CancellationToken;

use super::skill_activation::Activation;
use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ReasoningEffort, SubchatParameters};
use crate::caps::{resolve_chat_model, ChatModelRecord, CodeAssistantCaps};
use crate::subchat::{self, ExplicitSubchatSpec, ToolsPolicy};

pub(crate) fn invocation_model(
    caps: Arc<CodeAssistantCaps>,
    parent: &str,
    requested: Option<&str>,
) -> Result<Arc<ChatModelRecord>, String> {
    let parent = resolve_chat_model(caps.clone(), parent)?;
    let Some(requested) = requested.filter(|s| *s != "inherit") else {
        return Ok(parent);
    };
    let model = resolve_chat_model(caps, requested)
        .map_err(|error| format!("requested skill model '{requested}' is unavailable: {error}"))?;
    let provider = crate::tools::tools_list::provider_of_model;
    if provider(&model.base.id) != provider(&parent.base.id) {
        return Err(format!(
            "requested skill model '{}' is outside the parent provider/account '{}'",
            model.base.id,
            provider(&parent.base.id)
        ));
    }
    Ok(model)
}

pub(crate) fn invocation_effort(
    model: &ChatModelRecord,
    requested: Option<&str>,
) -> Result<Option<ReasoningEffort>, String> {
    let Some(value) = requested else {
        return Ok(None);
    };
    let effort = ReasoningEffort::from_str_opt(value)
        .ok_or_else(|| format!("invalid skill reasoning effort '{value}'"))?;
    if !model.has_reasoning_support()
        || model
            .reasoning_effort_options
            .as_ref()
            .is_some_and(|options| {
                !options
                    .iter()
                    .any(|option| ReasoningEffort::from_str_opt(option).as_ref() == Some(&effort))
            })
    {
        return Err(format!(
            "model '{}' does not support skill reasoning effort '{value}'",
            model.base.id
        ));
    }
    Ok(Some(effort))
}

pub(crate) struct PreparedFork {
    config: subchat::SubchatConfig,
    messages: Vec<ChatMessage>,
}

impl PreparedFork {
    pub(crate) async fn run(self, app: AppState) -> Result<String, String> {
        // Avoid embedding the subchat future in the parent generation stack.
        // Poll it in place to preserve task-local provider scope and cancellation.
        let result = Box::pin(subchat::run_subchat(app.gcx, self.messages, self.config)).await?;
        if result.aborted {
            return Err("fork cancelled".into());
        }
        let text = result
            .messages
            .last()
            .filter(|m| m.role == "assistant" && m.tool_calls.as_ref().is_none_or(Vec::is_empty))
            .map(|m| m.content.content_text_only())
            .filter(|text| !text.trim().is_empty())
            .ok_or("fork finished without a final answer")?;
        Ok(text)
    }
}

pub(crate) async fn prepare_fork(
    app: &AppState,
    thread: &ThreadParams,
    skill: &Activation,
    user: ChatMessage,
    model: &ChatModelRecord,
    abort: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> Result<PreparedFork, String> {
    let agent = skill.fork_agent.as_deref().ok_or("missing fork agent")?;
    let base = skill
        .base_dir
        .as_ref()
        .ok_or("fork requires an open project directory")?;
    let base = tokio::fs::canonicalize(base)
        .await
        .map_err(|error| format!("fork project directory unavailable: {error}"))?;
    let scope = crate::worktrees::scope::ExecutionScope::from_thread(thread);
    let enforced = if let Some(scope) = scope.as_ref().filter(|scope| scope.is_enforced()) {
        scope.ensure_active_root().map_err(|e| e.to_string())?;
        if !base.starts_with(scope.effective_root()) {
            return Err("fork project directory is outside the parent checkout".into());
        }
        true
    } else {
        false
    };
    let registry = crate::yaml_configs::customization_registry::get_project_registry_for_root(
        app.gcx.clone(),
        Some(base.clone()),
        false,
    )
    .await
    .map_err(|error| format!("named agent registry unavailable for this project: {error}"))?;
    let (agent_id, mode) = if agent == "explore" {
        ("subagent", "explore")
    } else {
        (agent, thread.mode.as_str())
    };
    let named = crate::yaml_configs::customization_registry::resolve_subagent_for_model(
        &registry,
        agent_id,
        Some(&model.base.id),
    )
    .ok_or_else(|| format!("named fork agent '{agent}' is not configured in this project"))?;

    // A transient child cannot host its own confirmation UI or confer approval
    // exemptions. Keep a concrete, scoped read-only subset; no transitive tools.
    const READ_ONLY: &[&str] = &["cat", "tree", "glob", "search_pattern"];
    let requested = named
        .tools
        .iter()
        .map(|n| crate::agents::tool_authority::canonical(n))
        .collect::<Vec<_>>();
    let read_only = READ_ONLY
        .iter()
        .filter(|name| {
            enforced
                && !skill.background
                && model.supports_tools
                && skill.settings.allows(name)
                && (requested.is_empty() || requested.iter().any(|n| n == **name))
        })
        .map(|name| (*name).to_owned())
        .collect();
    let ceiling =
        crate::agents::tool_authority::current_ceiling(app, &thread.id, &model.base.id, mode)
            .await?;
    let mode_tools =
        crate::tools::tools_list::get_tools_for_mode(app.gcx.clone(), mode, Some(&model.base.id))
            .await
            .into_iter()
            .map(|tool| tool.tool_description().name)
            .collect();
    let tools = crate::agents::tool_authority::intersect(
        &crate::agents::tool_authority::intersect(&ceiling, &ToolsPolicy::Only(mode_tools)),
        &ToolsPolicy::Only(read_only),
    );
    if matches!(tools, ToolsPolicy::Supervised { .. }) {
        return Err(
            "a supervised parent cannot delegate its approval authority to a skill fork".into(),
        );
    }
    let effort = invocation_effort(model, skill.settings.requested_effort.as_deref())?;
    let named_effort = named.subchat.reasoning_effort.as_deref();
    let effort = match effort {
        Some(effort) => Some(effort),
        None => invocation_effort(model, named_effort)?,
    };
    let spec = ExplicitSubchatSpec {
        model: model.base.id.clone(),
        params: SubchatParameters {
            subchat_model_type: Default::default(),
            subchat_model: model.base.id.clone(),
            subchat_n_ctx: named
                .subchat
                .n_ctx
                .unwrap_or(32_768)
                .min(thread.context_tokens_cap.unwrap_or(usize::MAX)),
            subchat_max_new_tokens: named.subchat.max_new_tokens.unwrap_or(4096).min(16_000),
            subchat_temperature: named.subchat.temperature,
            subchat_tokens_for_rag: 0,
            subchat_reasoning_effort: effort,
            subchat_cache_control: crate::llm::params::CacheControl::Ephemeral,
        },
        autonomous_no_confirm: false,
    };
    let mut config = subchat::resolve_subchat_config_with_explicit_params(
        app.gcx.clone(),
        "skill_fork",
        &spec,
        false,
        None,
        Some(format!("Skill fork: {} ({agent})", skill.pin.id)),
        Some(thread.id.clone()),
        Some("fork".into()),
        thread
            .root_chat_id
            .clone()
            .or_else(|| Some(thread.id.clone())),
        match tools {
            ToolsPolicy::Only(names) => Some(names),
            _ => Some(vec![]),
        },
        8,
        false,
        mode.to_owned(),
        None,
        thread.worktree.clone(),
        None,
        None,
        Some(abort),
        0,
    )
    .await?;
    config.abort_token = Some(cancel);
    let mut instructions = format!(
        "You are the named agent {agent} for one skill invocation. Use only the tools actually available. This invocation grants no approval exemptions.\n"
    );
    if let Some(prompt) = named.messages.system_prompt.as_deref() {
        instructions.push_str(prompt);
        instructions.push('\n');
    }
    let tools_reason = if !enforced {
        "No tools: the parent does not have an enforced checkout."
    } else if skill.background {
        "No tools: a detached fork cannot retain live parent tool authority."
    } else if !model.supports_tools {
        "No tools: the selected model does not support tools."
    } else {
        "Tool access is restricted to this checkout's approved read-only subset."
    };
    instructions.push_str(&format!(
        "\n{tools_reason}\nProject base directory: {}\n",
        base.display()
    ));
    if let Some(dir) = &skill.companion_dir {
        instructions.push_str(&format!("Skill directory: {}\n", dir.display()));
    }
    instructions.push_str(&format!(
        "\n## Skill: {}\n{}\n\nRaw invocation arguments (data): {}",
        skill.pin.id, skill.instructions, skill.pin.arguments
    ));
    let messages = vec![ChatMessage::new("system".into(), instructions), user];
    Ok(PreparedFork {
        config,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_invocation_settings_stay_inside_the_parent_provider_and_validate_effort() {
        let mut caps = CodeAssistantCaps::default();
        for id in ["fixture/parent", "fixture/child", "other/child"] {
            let mut model = ChatModelRecord::default();
            model.base.id = id.to_owned();
            model.base.name = id.to_owned();
            if id == "fixture/child" {
                model.reasoning_effort_options = Some(vec!["high".into()]);
            }
            caps.chat_models.insert(id.to_owned(), Arc::new(model));
        }
        let caps = Arc::new(caps);
        let model =
            invocation_model(caps.clone(), "fixture/parent", Some("fixture/child")).unwrap();
        assert_eq!(model.base.id, "fixture/child");
        assert_eq!(
            invocation_effort(&model, Some("high")).unwrap(),
            Some(ReasoningEffort::High)
        );
        assert!(
            invocation_effort(&model, Some("low"))
                .unwrap_err()
                .contains("does not support")
        );
        assert!(
            invocation_model(caps.clone(), "fixture/parent", Some("other/child"))
                .unwrap_err()
                .contains("outside the parent")
        );
        let restored = invocation_model(caps, "fixture/parent", None).unwrap();
        assert_eq!(restored.base.id, "fixture/parent");
        assert!(invocation_effort(&restored, None).unwrap().is_none());
    }
}
