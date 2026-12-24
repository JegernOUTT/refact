use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::ext::config_dirs::{get_chat_skill_roots, get_skill_roots};
use crate::ext::lent_skills;
use crate::ext::skill_activation::{activate_resolved, find_skill};
use crate::ext::skills::{builtin, validate_available_skill_id};
use crate::wiring::integrations::{is_own_chat_turn, mcp_skills};
use crate::worktrees::scope::ExecutionScope;
use refact_chat_api::SkillActivationOrigin;
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};

pub struct ToolActivateSkill {
    pub config_path: String,
    /// Set in a mode that does not list this tool. The chat has it for the skills its editor lends.
    pub only_lent: bool,
}

const ONLY_LENT: &str = "Load a skill that the user's editor lends to this chat, by its `ide:` ID. For an active one, supply `resource` for one of its supporting text files. Skills do not grant tools or change approvals.";

/// Whether a chat with these tools can load only the skills its editor lends.
pub(crate) fn loads_only_lent(tools: &[ToolDesc]) -> bool {
    let mut tools = tools.iter();
    tools.any(|tool| tool.name == "activate_skill" && tool.description == ONLY_LENT)
}

const BUILTIN_LIST: &str = "builtin:catalog:capabilities";

fn list_builtin_capabilities() -> String {
    let mut text = String::from("Capabilities shipped with Refact (optional guidance; tools and approvals do not change):\n");
    for entry in builtin::index()
        .iter()
        .filter(|entry| entry.kind == builtin::BuiltinSkillKind::Capability)
    {
        // Compact one-line metadata only. No skill bodies are loaded here.
        text.push_str(&format!("- {}: {}\n", entry.id, entry.description));
    }
    text
}

fn tool_message(tool_call_id: &str, text: String) -> (bool, Vec<ContextEnum>) {
    (
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".into(),
            content: ChatContent::SimpleText(text),
            tool_call_id: tool_call_id.into(),
            ..Default::default()
        })],
    )
}

#[async_trait]
impl Tool for ToolActivateSkill {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "activate_skill".to_string(),
            display_name: "Activate Skill".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: if self.only_lent {
                ONLY_LENT
            } else {
                "Load a relevant skill by canonical ID. Use name='builtin:catalog:capabilities' for optional Refact guides; Python does not require a guide. For an already active MCP or `ide:` skill, supply `resource` for one of its supporting text files. MCP activation requires the user to type the slash command. Skills do not grant tools or change approvals."
            }
            .into(),
            input_schema: json_schema_from_params(
                &[("name", "string", "Canonical ID of the skill to activate"), ("arguments", "string", "Optional raw arguments for the local skill template"), ("resource", "string", "Listed URI or relative path of a supporting file of an active MCP or `ide:` skill")],
                &["name"],
            ),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let name = match args.get("name") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => return Err(format!("argument `name` is not a string: {:?}", v)),
            None => return Err("argument `name` is missing".to_string()),
        };
        if self.only_lent && name.contains(':') && !lent_skills::is_id(&name) {
            return Err("Only skills lent by the editor can be loaded in this chat mode".into());
        }
        if mcp_skills::is_id(&name) {
            let uri = args.get("resource").and_then(Value::as_str)
                .ok_or("Ask the user to invoke the MCP skill by its slash command first; only resource reads are available here")?;
            let (app, chat_id, scope, model, child) = {
                let context = ccx.lock().await;
                (
                    context.app.clone(),
                    context.chat_id.clone(),
                    context.execution_scope.clone(),
                    context.current_model.clone(),
                    context.child_tool_ceiling.is_some() || context.background_agent_id.is_some(),
                )
            };
            let session = app
                .chat
                .sessions
                .committed_session(&chat_id)
                .ok_or("No live chat")?;
            let (remote, mode) = {
                let live = session.lock().await;
                let effective = live.effective_thread();
                if child
                    || live.closed
                    || !mcp_skills::eligible(&live.thread)
                    || ExecutionScope::from_thread(&live.thread) != scope
                    || effective.model != model
                    || !live.skill_allows_tool("activate_skill")
                {
                    return Err(
                        "MCP skill resource access is not available in this chat context".into(),
                    );
                }
                let remote = live
                    .active_skill_instances
                    .iter()
                    .find(|skill| skill.pin.id == name)
                    .and_then(|skill| skill.remote.clone())
                    .ok_or("MCP skill is not active in this chat")?;
                (remote, effective.mode)
            };
            if !mcp_skills::mode_allowed(&app, &mode, &model).await {
                return Err("This chat mode does not allow MCP skills".into());
            }
            let text =
                mcp_skills::supporting_text(&app, &model, scope.as_ref(), &name, &remote, uri)
                    .await?;
            let live = session.lock().await;
            let effective = live.effective_thread();
            if live.closed
                || !mcp_skills::eligible(&live.thread)
                || effective.model != model
                || effective.mode != mode
                || ExecutionScope::from_thread(&live.thread) != scope
                || !live.skill_allows_tool("activate_skill")
                || !live.active_skill_instances.iter().any(|skill| {
                    skill.pin.id == name
                        && skill
                            .remote
                            .as_ref()
                            .is_some_and(|active| active.same_activation(&remote))
                })
            {
                return Err("MCP skill resource approval is no longer current".into());
            }
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".into(),
                    content: ChatContent::SimpleText(text),
                    tool_call_id: tool_call_id.clone(),
                    extra: serde_json::Map::from_iter([(
                        mcp_skills::PROVENANCE_KEY.into(),
                        serde_json::json!([remote.server_name()]),
                    )]),
                    ..Default::default()
                })],
            ));
        }
        let (app, chat_id, scope, model, own_turn) = {
            let context = ccx.lock().await;
            (
                context.app.clone(),
                context.chat_id.clone(),
                context.execution_scope.clone(),
                context.current_model.clone(),
                is_own_chat_turn(&context, &context.chat_id),
            )
        };
        if let Some(file) = args.get("resource") {
            let file = file.as_str().ok_or("argument `resource` is not a string")?;
            let session = app
                .chat
                .sessions
                .committed_session(&chat_id)
                .filter(|_| own_turn)
                .ok_or("Only the chat itself can read the files of its editor's skills")?;
            let (path, text) =
                lent_skills::read_file(&app, &session, scope.as_ref(), &model, &name, file).await?;
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".into(),
                    content: ChatContent::SimpleText(text),
                    tool_call_id: tool_call_id.clone(),
                    extra: serde_json::Map::from_iter([(
                        "result_sources".into(),
                        serde_json::json!([path.to_string_lossy()]),
                    )]),
                    ..Default::default()
                })],
            ));
        }
        if name != BUILTIN_LIST {
            validate_available_skill_id(&name)
                .map_err(|e| format!("Invalid skill name '{name}': {e}"))?;
        }

        let arguments = match args.get("arguments") {
            Some(Value::String(value)) => value.as_str(),
            None => "",
            _ => return Err("argument `arguments` is not a string".into()),
        };
        let session = app
            .chat
            .sessions
            .committed_session(&chat_id)
            .ok_or("No live chat to activate a skill in")?;
        if name == BUILTIN_LIST {
            if !arguments.is_empty() {
                return Err("Use builtin:catalog:capabilities without arguments".into());
            }
            return Ok(tool_message(tool_call_id, list_builtin_capabilities()));
        }
        let mut roots = if own_turn {
            get_chat_skill_roots(app.clone(), scope.as_ref(), &chat_id).await
        } else {
            get_skill_roots(app.clone(), scope.as_ref()).await
        };
        if self.only_lent {
            roots.0.retain(|root| lent_skills::is_lent(&root.source));
        }
        let projects = crate::ext::config_dirs::skill_project_dirs(&app, scope.as_ref()).await;
        let project = projects.last().map(|dir| dir.as_path());
        let activation = match find_skill(&roots, &name).await {
            Ok(pack) => {
                let origin = SkillActivationOrigin::Model;
                activate_resolved(&pack, origin, arguments, &chat_id, project).await
            }
            Err(reason) => Err(reason),
        };
        let mut live = session.lock().await;
        if live.closed
            || crate::worktrees::scope::ExecutionScope::from_thread(&live.thread) != scope
        {
            return Err("Skill activation scope changed".into());
        }
        let activated = match activation {
            Ok(activated) => activated,
            Err(reason) => {
                live.record_skill_rejection(&name, SkillActivationOrigin::Model, reason);
                return Err(reason.into());
            }
        };
        let id = activated.pin.id.clone();
        let invocation = activated.requires_invocation();
        let changed = live.admit_skill_invocation(activated)?;
        Ok(tool_message(
            tool_call_id,
            if invocation {
                format!("Skill '{id}' accepted for this reply.")
            } else if changed {
                format!("Skill '{id}' activated.")
            } else {
                format!("Skill '{id}' is already active.")
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_activate_skill_not_parallel() {
        let tool = ToolActivateSkill {
            config_path: String::new(),
            only_lent: false,
        };
        assert!(
            !tool.tool_description().allow_parallel,
            "activate_skill must have allow_parallel = false"
        );
    }
}
