use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::{timeout, Duration};

use crate::at_commands::execute_at::arguments_with_paths;
use crate::ext::config_dirs::CommandSource;
use crate::ext::slash_commands::SlashCommand;
use crate::global_context::GlobalContext;
use crate::integrations::mcp::session_mcp::SessionMCP;

pub use crate::wiring::integrations::MCP_PROMPT_PREFIX;

pub fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn server_name_from_session(session: &SessionMCP) -> String {
    if let Some(info) = session
        .server_info
        .as_ref()
        .and_then(|info| info.server_info.as_ref())
    {
        let name = sanitize_name(&info.name);
        if !name.is_empty() {
            return name;
        }
    }
    let path = std::path::Path::new(&session.config_path);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("mcp");
    sanitize_name(stem)
}

pub fn mcp_prompt_command_name(server_name: &str, prompt_name: &str) -> String {
    format!(
        "{}{}_{}",
        MCP_PROMPT_PREFIX,
        server_name,
        sanitize_name(prompt_name)
    )
}

pub async fn mcp_prompts_as_slash_commands(gcx: Arc<GlobalContext>) -> Vec<SlashCommand> {
    let sessions: Vec<
        Arc<tokio::sync::Mutex<Box<dyn crate::integrations::sessions::IntegrationSession>>>,
    > = {
        let integration_sessions = gcx.integration_sessions.clone();
        let integration_sessions = integration_sessions.lock().await;
        integration_sessions.values().cloned().collect()
    };

    let mut result = Vec::new();
    for session_arc in sessions {
        let mut session_locked = session_arc.lock().await;
        let mcp_session = match session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
            Some(s) => s,
            None => continue,
        };
        if mcp_session.mcp_prompts.is_empty() {
            continue;
        }
        let server_name = server_name_from_session(mcp_session);
        for prompt in &mcp_session.mcp_prompts {
            let cmd_name = mcp_prompt_command_name(&server_name, &prompt.name);
            let description = prompt.description.clone().unwrap_or_default();
            let argument_hint = build_argument_hint(prompt);
            result.push(SlashCommand {
                name: cmd_name,
                description,
                argument_hint,
                allowed_tools: vec![],
                model: None,
                body: String::new(),
                source: CommandSource::GlobalRefact,
                file_path: PathBuf::new(),
            });
        }
    }
    result
}

fn build_argument_hint(prompt: &rmcp::model::Prompt) -> String {
    let args = match &prompt.arguments {
        Some(a) if !a.is_empty() => a,
        _ => return String::new(),
    };
    let parts: Vec<String> = args
        .iter()
        .map(|a| {
            if a.required.unwrap_or(false) {
                format!("<{}>", a.name)
            } else {
                format!("[{}]", a.name)
            }
        })
        .collect();
    parts.join(" ")
}

pub struct McpPromptParsed {
    pub server_config_path: String,
    pub prompt_name: String,
    pub args_map: HashMap<String, String>,
}

pub async fn parse_mcp_prompt_command(
    gcx: Arc<GlobalContext>,
    cmd_name: &str,
    args_str: &str,
) -> Option<McpPromptParsed> {
    if !cmd_name.starts_with(MCP_PROMPT_PREFIX) {
        return None;
    }
    let sessions: Vec<(
        String,
        Arc<tokio::sync::Mutex<Box<dyn crate::integrations::sessions::IntegrationSession>>>,
    )> = {
        let integration_sessions = gcx.integration_sessions.clone();
        let integration_sessions = integration_sessions.lock().await;
        integration_sessions
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };

    for (config_path, session_arc) in sessions {
        let mut session_locked = session_arc.lock().await;
        let mcp_session = match session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
            Some(s) => s,
            None => continue,
        };
        let server_name = server_name_from_session(mcp_session);
        for prompt in &mcp_session.mcp_prompts {
            let expected_name = mcp_prompt_command_name(&server_name, &prompt.name);
            if expected_name == cmd_name {
                let args_map = build_args_map(prompt, args_str);
                return Some(McpPromptParsed {
                    server_config_path: config_path,
                    prompt_name: prompt.name.clone(),
                    args_map,
                });
            }
        }
    }
    None
}

fn build_args_map(prompt: &rmcp::model::Prompt, args_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let positional = arguments_with_paths(args_str.split_whitespace().map(str::to_owned));
    if let Some(arguments) = &prompt.arguments {
        for (arg, val) in arguments.iter().zip(positional) {
            map.insert(arg.name.clone(), val);
        }
    }
    map
}

pub async fn execute_mcp_prompt(
    gcx: Arc<GlobalContext>,
    cmd_name: &str,
    args_str: &str,
    request_timeout: u64,
) -> Result<String, String> {
    let parsed = match parse_mcp_prompt_command(gcx.clone(), cmd_name, args_str).await {
        Some(p) => p,
        None => return Err(format!("MCP prompt not found: {}", cmd_name)),
    };

    let session_arc = {
        let integration_sessions = gcx.integration_sessions.clone();
        let integration_sessions = integration_sessions.lock().await;
        integration_sessions
            .get(&parsed.server_config_path)
            .cloned()
    };

    let session_arc = match session_arc {
        Some(s) => s,
        None => {
            return Err(format!(
                "MCP session not found: {}",
                parsed.server_config_path
            ))
        }
    };

    let client_arc = {
        let mut session_locked = session_arc.lock().await;
        let mcp_session = session_locked
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .ok_or("not an MCP session")?;
        mcp_session.mcp_client.clone()
    };

    let client_arc = match client_arc {
        Some(c) => c,
        None => {
            return Err(format!(
                "MCP client not connected: {}",
                parsed.server_config_path
            ))
        }
    };

    let args_obj: Option<serde_json::Map<String, serde_json::Value>> = if parsed.args_map.is_empty()
    {
        None
    } else {
        Some(
            parsed
                .args_map
                .into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v)))
                .collect(),
        )
    };

    let params = if let Some(args) = args_obj {
        rmcp::model::GetPromptRequestParams::new(parsed.prompt_name).with_arguments(args)
    } else {
        rmcp::model::GetPromptRequestParams::new(parsed.prompt_name)
    };

    let client = client_arc
        .lock()
        .await
        .clone()
        .ok_or("MCP client disconnected")?;

    let result = match timeout(
        Duration::from_secs(request_timeout),
        client.get_prompt_with_mrtr_max_rounds(params, super::session_mcp::MCP_MRTR_MAX_ROUNDS),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Err(format!("get_prompt failed: {:?}", e)),
        Err(_) => return Err(format!("get_prompt timed out after {}s", request_timeout)),
    };

    Ok(format_prompt_result(result))
}

fn format_prompt_result(result: rmcp::model::GetPromptResult) -> String {
    let mut parts = Vec::new();
    for msg in result.messages {
        use rmcp::model::{ContentBlock, ResourceContents};
        let text = match &msg.content {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(_) => "[image]".to_owned(),
            ContentBlock::Audio(_) => "[audio]".to_owned(),
            ContentBlock::Resource(resource) => match &resource.resource {
                ResourceContents::TextResourceContents {
                    text, ..
                } => text.clone(),
                ResourceContents::BlobResourceContents {
                    ..
                } => "[blob resource]".to_owned(),
                _ => "[unsupported resource]".to_owned(),
            },
            ContentBlock::ResourceLink(_) => "[resource link]".to_owned(),
            _ => "[unsupported content]".to_owned(),
        };
        match msg.role {
            rmcp::model::Role::User => parts.push(text),
            rmcp::model::Role::Assistant => {
                parts.push(format!("[assistant]: {}", text));
            }
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use rmcp::model::{Prompt, PromptArgument};

    use super::*;

    #[test]
    fn a_file_with_its_path_is_one_argument() {
        let arguments = ["target", "topic", "depth"].map(PromptArgument::new);
        let prompt = Prompt::new("audit", None::<String>, Some(arguments.to_vec()));
        let given = build_args_map(&prompt, "@file /p/a.py  speed");
        let expected = [("target", "@file /p/a.py"), ("topic", "speed")];
        let expected = expected.map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(given, HashMap::from(expected));
    }
}
