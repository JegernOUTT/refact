use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::ext::config_dirs::get_skill_roots;
use crate::ext::skills::{builtin, validate_available_skill_id};
use refact_chat_api::SkillActivationOrigin;
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};

pub struct ToolActivateSkill {
    pub config_path: String,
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
            description: "Load a relevant skill by canonical ID. Use name='builtin:catalog:capabilities' to list optional guides shipped with Refact, or 'builtin:capability:refact-python-code-mode' for the Code Mode guide. Python does not require that guide. Skills do not grant tools or change approvals.".into(),
            input_schema: json_schema_from_params(
                &[("name", "string", "Canonical ID of the skill to activate"), ("arguments", "string", "Optional raw arguments for the skill template")],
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
        if name != BUILTIN_LIST {
            validate_available_skill_id(&name)
                .map_err(|e| format!("Invalid skill name '{name}': {e}"))?;
        }

        let arguments = match args.get("arguments") {
            Some(Value::String(value)) => value.as_str(),
            None => "",
            _ => return Err("argument `arguments` is not a string".into()),
        };
        let (app, chat_id, scope) = {
            let context = ccx.lock().await;
            (
                context.app.clone(),
                context.chat_id.clone(),
                context.execution_scope.clone(),
            )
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
        let roots = get_skill_roots(app.clone(), scope.as_ref()).await;
        let projects = crate::ext::config_dirs::skill_project_dirs(&app, scope.as_ref()).await;
        let activated = crate::ext::skill_activation::activate(
            &roots,
            &name,
            SkillActivationOrigin::Model,
            arguments,
            &chat_id,
            projects.last().map(|dir| dir.as_path()),
        )
        .await?;
        let mut live = session.lock().await;
        if live.closed
            || crate::worktrees::scope::ExecutionScope::from_thread(&live.thread) != scope
        {
            return Err("Skill activation scope changed".into());
        }
        let invocation = activated.requires_invocation();
        let changed = live.admit_skill_invocation(activated)?;
        Ok(tool_message(
            tool_call_id,
            if invocation {
                format!("Skill '{name}' accepted for this reply.")
            } else if changed {
                format!("Skill '{name}' activated.")
            } else {
                format!("Skill '{name}' is already active.")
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
        };
        assert!(
            !tool.tool_description().allow_parallel,
            "activate_skill must have allow_parallel = false"
        );
    }
}
