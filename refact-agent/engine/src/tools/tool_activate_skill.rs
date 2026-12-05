use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::ext::config_dirs::get_skill_roots;
use crate::ext::skills::validate_skill_invocation_id;
use refact_chat_api::SkillActivationOrigin;
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};

pub struct ToolActivateSkill {
    pub config_path: String,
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
            description: "Load a skill's full instructions into the current context. Use when you determine a skill from the available index is relevant to the user's request. Once activated, the skill's instructions guide your approach.".to_string(),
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
        if let Err(e) = validate_skill_invocation_id(&name) {
            return Err(format!("Invalid skill name '{}': {}", name, e));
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
        let changed = live.apply_skill_activation(activated)?;
        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".into(),
                content: ChatContent::SimpleText(if changed {
                    format!("Skill '{name}' activated.")
                } else {
                    format!("Skill '{name}' is already active.")
                }),
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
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
