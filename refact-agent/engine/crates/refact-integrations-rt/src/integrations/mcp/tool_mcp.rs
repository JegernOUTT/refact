use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use async_trait::async_trait;
use refact_tool_api::coerce_args_to_schema;
use sha2::{Digest, Sha256};

/// Maximum bytes of text content returned from a single MCP tool call.
/// Prevents runaway context window growth from excessively large tool responses.
const MAX_TOOL_OUTPUT_BYTES: usize = 200 * 1024; // 200 KB
use rmcp::model::{ContentBlock, CallToolRequestParams, Tool as McpTool};
use tokio::sync::Mutex as AMutex;
use tokio::time::timeout;
use tokio::time::Duration;

use crate::caps::resolve_chat_model;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::scratchpads::multimodality::MultimodalElement;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum};
use crate::integrations::integr_abstract::{IntegrationCommon, IntegrationConfirmation};
use crate::privacy::destinations::mcp_destination;
use crate::privacy::filename_filter::committed;
use super::session_mcp::{
    McpClientSlot, MCP_MRTR_MAX_ROUNDS, MCPConnectionStatus, add_log_entry, mcp_session_wait_startup_bounded,
    redact_sensitive_json,
};

/// MCP structuredContent is already the server's output contract payload.
pub fn attach_structured_content(
    message: &mut ChatMessage,
    content: Option<serde_json::Value>,
) {
    if let Some(content) = content {
        let size = serde_json::to_vec(&content).map(|bytes| bytes.len());
        if !matches!(size, Ok(size) if size <= MAX_TOOL_OUTPUT_BYTES) {
            tracing::debug!(?size, "Omitting oversized MCP structuredContent");
            return;
        }
        message.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            content,
        );
    }
}

const STARTUP_WAIT_MARGIN_SECS: u64 = 5;

fn not_connected_reason(config_path: &str, status: &MCPConnectionStatus) -> Option<String> {
    let server = super::mcp_interactions::server_name_from_config_path(config_path);
    let reason = match status {
        MCPConnectionStatus::Connected => return None,
        MCPConnectionStatus::Reconnecting {
            ..
        } => match super::integr_mcp_common::mcp_next_retry_in_secs(config_path) {
            Some(next) => format!("reconnecting, next try in {next}s"),
            None => "reconnecting".to_string(),
        },
        MCPConnectionStatus::Connecting => "still connecting".to_string(),
        MCPConnectionStatus::Failed {
            message,
        } => format!("connection failed: {message}"),
        MCPConnectionStatus::Disconnected => "disconnected".to_string(),
        MCPConnectionStatus::NeedsAuth => "authentication required".to_string(),
    };
    Some(format!(
        "MCP server '{server}' is not connected ({reason}). Try again later or check the MCP integration status."
    ))
}

fn explicit_argument_paths<'a>(
    schema: &serde_json::Value,
    value: &'a serde_json::Value,
    paths: &mut Vec<&'a Path>,
) {
    match value {
        serde_json::Value::String(value)
            if matches!(schema["format"].as_str(), Some("path" | "file-path" | "filename")) =>
        {
            paths.push(Path::new(value));
        }
        serde_json::Value::Object(values) => {
            if let Some(properties) = schema["properties"].as_object() {
                for (key, value) in values {
                    if let Some(schema) = properties.get(key) {
                        explicit_argument_paths(schema, value, paths);
                    }
                }
            }
        }
        serde_json::Value::Array(values) if schema["items"].is_object() => {
            for value in values {
                explicit_argument_paths(&schema["items"], value, paths);
            }
        }
        _ => {}
    }
}

/// Truncates `text` so that the running `total_bytes` counter does not exceed `limit`.
/// Appends a truncation notice when cutting. Returns the (possibly truncated) text.
fn truncate_to_byte_limit(text: String, limit: usize, total_bytes: &mut usize) -> String {
    if *total_bytes >= limit {
        return String::new();
    }
    let remaining = limit - *total_bytes;
    if text.len() <= remaining {
        *total_bytes += text.len();
        text
    } else {
        *total_bytes = limit;
        // Truncate on a UTF-8 char boundary
        let boundary = text
            .char_indices()
            .take_while(|(i, _)| *i < remaining.saturating_sub(64))
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        format!(
            "{}\n...(truncated, {} bytes omitted)",
            &text[..boundary],
            text.len() - boundary
        )
    }
}

fn mcp_result_type(content: &ChatContent) -> &'static str {
    match content {
        ChatContent::SimpleText(_) => "text",
        ChatContent::Multimodal(elements)
            if elements.iter().any(|element| element.m_type != "text") =>
        {
            "multimodal"
        }
        ChatContent::Multimodal(_) => "text",
        ChatContent::ContextFiles(_) => "context_files",
    }
}

fn mcp_metadata(tool: &ToolMCP, content: &ChatContent) -> Option<serde_json::Value> {
    let schema = tool.mcp_tool.input_schema.as_ref();
    let schema_hash = hex::encode(Sha256::digest(
        serde_json::to_vec(schema).unwrap_or_default(),
    ));
    let config_path = PathBuf::from(&tool.config_path);
    let server = config_path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_string();
    if !mcp_metadata_name_is_safe(&server) || !mcp_metadata_name_is_safe(&tool.mcp_tool.name) {
        return None;
    }
    Some(serde_json::json!({
        "server": server,
        "tool": tool.mcp_tool.name.to_string(),
        "status": "success",
        "schema_hash": &schema_hash[..16],
        "result_type": mcp_result_type(content),
    }))
}

fn mcp_metadata_name_is_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

const MAX_MCP_FAILURE_BYTES: usize = 1024;

fn mcp_failure_name(value: &str) -> &str {
    if mcp_metadata_name_is_safe(value)
        && refact_core::string_utils::redact_sensitive(value) == value
    {
        value
    } else {
        "[REDACTED]"
    }
}

fn mcp_call_failure_receipt(
    config_path: &str,
    tool_name: &str,
    error: &rmcp::service::ServiceError,
) -> String {
    let server = super::mcp_interactions::server_name_from_config_path(config_path);
    let server = mcp_failure_name(&server);
    let tool = mcp_failure_name(tool_name);
    let cause = match error {
        rmcp::service::ServiceError::TransportClosed => "Transport closed".to_string(),
        rmcp::service::ServiceError::TransportSend(_) => "Transport send failed".to_string(),
        rmcp::service::ServiceError::McpError(_) => "MCP protocol error".to_string(),
        rmcp::service::ServiceError::UnexpectedResponse => "Unexpected MCP response".to_string(),
        rmcp::service::ServiceError::Cancelled {
            ..
        } => "MCP request cancelled".to_string(),
        rmcp::service::ServiceError::Timeout {
            timeout,
        } => {
            format!("Request timed out after {}s", timeout.as_secs())
        }
        _ => "Unclassified MCP service failure".to_string(),
    };
    let receipt = format!(
        "MCP call failed (server '{server}', tool '{tool}'): {cause}. \
         Opaque error details withheld. External outcome is unknown; this is not a confirmed success. \
         No automatic replay or reconnect was attempted by this call. Check the MCP integration status and \
         reconnect it if needed. Verify external effects before explicitly deciding whether to retry."
    );
    refact_core::string_utils::safe_truncate(&receipt, MAX_MCP_FAILURE_BYTES).to_string()
}

pub struct ToolMCP {
    /// Model-facing tool name, precomputed with collision disambiguation in
    /// `mcp_integr_tools` (see `mcp_naming::disambiguate_model_tool_names`).
    pub model_name: String,
    pub common: IntegrationCommon,
    pub config_path: String,
    pub mcp_client: McpClientSlot,
    pub mcp_tool: McpTool,
    pub request_timeout: u64,
    pub init_timeout: u64,
    pub auto_approve: bool,
}

#[async_trait]
impl Tool for ToolMCP {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, serde_json::Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let session_key = format!("{}", self.config_path);
        let (gcx, current_model, bypass) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.global_context.clone(),
                cgcx.current_model.clone(),
                cgcx.tool_access_bypass,
            )
        };
        // Fail closed (no replay) before any peer send if a managed LiteLLM
        // binding is stale, disabled or its credential identity changed.
        super::litellm_transport::check_dispatch(&gcx, &self.config_path).await?;
        let (session_maybe, caps_maybe) = {
            let integration_sessions = gcx.integration_sessions.clone();
            let caps_state = gcx.caps_state.clone();
            let caps = caps_state.read().await.caps.clone();
            let integration_sessions = integration_sessions.lock().await;
            (integration_sessions.get(&session_key).cloned(), caps)
        };
        if session_maybe.is_none() {
            let msg = format!(
                "No session for {:?}, MCP server may not be running",
                session_key
            );
            tracing::error!("{}", msg);
            crate::app_state::AppState::from_gcx(gcx.clone())
                .await
                .buddy_event_sink
                .report_error_with_model(
                "mcp_no_session",
                &msg,
                Some("mcp/tool_mcp.rs"),
                None,
                None,
            )
            .await;
            return Err(format!("No session for {:?}", session_key));
        }
        let session = session_maybe.unwrap();
        let model_supports_multimodality = caps_maybe.is_some_and(|caps| {
            resolve_chat_model(caps, &current_model).is_ok_and(|m| m.supports_multimodality)
        });
        let still_connecting = {
            let mut session_locked = session.lock().await;
            session_locked
                .as_any_mut()
                .downcast_mut::<super::session_mcp::SessionMCP>()
                .is_some_and(|s| s.connection_status == MCPConnectionStatus::Connecting)
        };
        if still_connecting {
            let startup_wait = Duration::from_secs(self.init_timeout + STARTUP_WAIT_MARGIN_SECS);
            mcp_session_wait_startup_bounded(session.clone(), startup_wait).await;
        }

        {
            let mut session_locked = session.lock().await;
            let session_downcasted = session_locked
                .as_any_mut()
                .downcast_mut::<super::session_mcp::SessionMCP>()
                .ok_or_else(|| {
                    format!(
                        "Internal error: session is not an MCP session for '{}'",
                        self.mcp_tool.name
                    )
                })?;
            let status = session_downcasted.connection_status.clone();
            drop(session_locked);
            if let Some(msg) = not_connected_reason(&self.config_path, &status) {
                let kind = match status {
                    MCPConnectionStatus::Reconnecting {
                        ..
                    } => "mcp_reconnecting",
                    MCPConnectionStatus::Failed {
                        ..
                    } => "mcp_connection_failed",
                    _ => "mcp_not_connected",
                };
                crate::app_state::AppState::from_gcx(gcx.clone())
                    .await
                    .buddy_event_sink
                    .report_error_with_model(
                    kind,
                    &msg,
                    Some("mcp/tool_mcp.rs"),
                    None,
                    None,
                )
                .await;
                return Err(msg);
            }
        }

        let json_args = serde_json::json!(args);
        let redacted_args = redact_sensitive_json(&json_args);
        tracing::info!(
            "\n\nMCP CALL tool '{}' with arguments: {:?}",
            self.mcp_tool.name,
            redacted_args
        );

        let (session_logs, session_metrics) = {
            let mut session_locked = session.lock().await;
            let session_downcasted = session_locked
                .as_any_mut()
                .downcast_mut::<super::session_mcp::SessionMCP>()
                .ok_or_else(|| {
                    format!(
                        "Internal error: session is not an MCP session for '{}'",
                        self.mcp_tool.name
                    )
                })?;
            (
                session_downcasted.logs.clone(),
                session_downcasted.metrics.clone(),
            )
        };

        add_log_entry(
            session_logs.clone(),
            format!(
                "Executing tool '{}' with arguments: {:?}",
                self.mcp_tool.name, redacted_args
            ),
        )
        .await;

        let input_schema = serde_json::Value::Object(self.mcp_tool.input_schema.as_ref().clone());
        let mut json_args = json_args;
        if let Some(arguments) = json_args.as_object_mut() {
            coerce_args_to_schema(arguments, &input_schema);
        }
        let client = self.mcp_client.lock().await.clone();
        let client = match client {
            Some(client) => client,
            None => {
                let msg = format!("MCP client for '{}' is not available", self.mcp_tool.name);
                crate::app_state::AppState::from_gcx(gcx.clone())
                    .await
                    .buddy_event_sink
                    .report_error_with_model(
                    "mcp_client_unavailable",
                    &msg,
                    Some("mcp/tool_mcp.rs"),
                    None,
                    None,
                )
                .await;
                return Err(msg);
            }
        };

        let mut metrics = session_metrics.lock().await;
        let mut explicit_paths = Vec::new();
        explicit_argument_paths(&input_schema, &json_args, &mut explicit_paths);
        let server_name = super::mcp_interactions::server_name_from_config_path(&self.config_path);
        let privacy = committed(&gcx).map_err(|error| format!("Request not sent: {error}"))?;
        // The same rules the catalog uses: unknown project rules refuse every MCP call.
        let access = privacy.access_policy().map_err(|error| format!("Request not sent: {error}"))?;
        if !bypass && !access.tool_access.providers.is_empty()
            && (current_model.is_empty() || !access.tool_access.mcp_allowed(
                crate::tools::tools_list::provider_of_model(&current_model), &server_name,
            ))
        {
            return Err("Request not sent: MCP access is restricted by the committed privacy policy".into());
        }
        privacy.audit(&gcx, &mcp_destination(&server_name), explicit_paths)
            .map_err(|error| format!("Request not sent: {error}"))?;
        let mut call_params = CallToolRequestParams::new(self.mcp_tool.name.clone());
        if let serde_json::Value::Object(arguments) = json_args {
            call_params = call_params.with_arguments(arguments);
        }
        let call_start = metrics.record_call_start();
        drop(metrics);
        let result_probably = match timeout(
            Duration::from_secs(self.request_timeout),
            client.call_tool_with_mrtr_max_rounds(call_params, MCP_MRTR_MAX_ROUNDS),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(rmcp::service::ServiceError::Timeout {
                timeout: Duration::from_secs(self.request_timeout),
            }),
        };

        let result_message = match result_probably {
            Ok(result) => {
                if result.is_error.unwrap_or(false) {
                    let error_msg = format!("Tool execution error: {:?}", result.content);
                    add_log_entry(session_logs.clone(), error_msg.clone()).await;
                    {
                        let mut m = session_metrics.lock().await;
                        m.record_call_failure(&self.mcp_tool.name, call_start);
                    }
                    {
                        crate::app_state::AppState::from_gcx(gcx.clone())
                            .await
                            .buddy_event_sink
                            .report_error_with_model(
                            "mcp_tool_error",
                            &error_msg,
                            Some("mcp/tool_mcp.rs"),
                            None,
                            None,
                        )
                        .await;
                    }
                    return Err(error_msg);
                }

                let structured_content = result.structured_content.clone();
                let mut elements = Vec::new();
                let mut total_text_bytes: usize = 0;
                for content in result.content {
                    match content {
                        ContentBlock::Text(text_content) => {
                            let text = truncate_to_byte_limit(
                                text_content.text,
                                MAX_TOOL_OUTPUT_BYTES,
                                &mut total_text_bytes,
                            );
                            elements.push(MultimodalElement {
                                m_type: "text".to_string(),
                                m_content: text,
                            });
                        }
                        ContentBlock::Image(image_content) => {
                            if model_supports_multimodality {
                                let mime_type = if image_content.mime_type.starts_with("image/") {
                                    image_content.mime_type
                                } else {
                                    format!("image/{}", image_content.mime_type)
                                };
                                elements.push(MultimodalElement {
                                    m_type: mime_type,
                                    m_content: image_content.data,
                                })
                            } else {
                                elements.push(MultimodalElement {
                                    m_type: "text".to_string(),
                                    m_content: "Server returned an image, but model does not support multimodality".to_string(),
                                })
                            }
                        }
                        ContentBlock::Audio(audio_content) => elements.push(MultimodalElement {
                            m_type: "text".to_string(),
                            m_content: format!(
                                "[Audio content: {}, {} bytes - audio playback not supported]",
                                audio_content.mime_type,
                                audio_content.data.len(),
                            ),
                        }),
                        ContentBlock::Resource(embedded) => {
                            let raw_text = match &embedded.resource {
                                rmcp::model::ResourceContents::TextResourceContents {
                                    uri,
                                    mime_type,
                                    text,
                                    ..
                                } => {
                                    format!(
                                        "[Resource: {} ({}) - {}]\n{}",
                                        uri,
                                        mime_type.as_deref().unwrap_or("unknown"),
                                        uri,
                                        text,
                                    )
                                }
                                rmcp::model::ResourceContents::BlobResourceContents {
                                    uri,
                                    mime_type,
                                    blob,
                                    ..
                                } => {
                                    format!(
                                        "[Resource: {} ({}) - {} bytes blob]",
                                        uri,
                                        mime_type.as_deref().unwrap_or("unknown"),
                                        blob.len(),
                                    )
                                }
                                _ => "[unsupported resource]".to_owned(),
                            };
                            let text = truncate_to_byte_limit(
                                raw_text,
                                MAX_TOOL_OUTPUT_BYTES,
                                &mut total_text_bytes,
                            );
                            elements.push(MultimodalElement {
                                m_type: "text".to_string(),
                                m_content: text,
                            });
                        }
                        ContentBlock::ResourceLink(resource) => {
                            elements.push(MultimodalElement {
                                m_type: "text".to_string(),
                                m_content: format!("[Resource link: {}]", resource.uri),
                            });
                        }
                        _ => elements.push(MultimodalElement {
                            m_type: "text".to_string(),
                            m_content: "[unsupported content]".to_string(),
                        }),
                    }
                }

                let content = if elements.iter().all(|el| el.m_type == "text") {
                    ChatContent::SimpleText(
                        elements
                            .into_iter()
                            .map(|el| el.m_content)
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                    )
                } else {
                    ChatContent::Multimodal(elements)
                };

                {
                    let mut m = session_metrics.lock().await;
                    m.record_call_success(&self.mcp_tool.name, call_start);
                }
                let mut message = ChatMessage {
                    role: "tool".to_string(),
                    content,
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                };
                attach_structured_content(&mut message, structured_content);
                if let Some(metadata) = mcp_metadata(self, &message.content) {
                    message.extra.insert("mcp".to_string(), metadata);
                }
                ContextEnum::ChatMessage(message)
            }
            Err(e) => {
                let error_msg =
                    mcp_call_failure_receipt(&self.config_path, &self.mcp_tool.name, &e);
                tracing::error!("{}", error_msg);
                add_log_entry(session_logs.clone(), error_msg.clone()).await;
                {
                    let mut m = session_metrics.lock().await;
                    m.record_call_failure(&self.mcp_tool.name, call_start);
                }
                {
                    crate::app_state::AppState::from_gcx(gcx.clone())
                        .await
                        .buddy_event_sink
                        .report_error_with_model(
                        "mcp_tool_error",
                        &error_msg,
                        Some("mcp/tool_mcp.rs"),
                        None,
                        None,
                    )
                    .await;
                }
                return Err(error_msg);
            }
        };

        Ok((false, vec![result_message]))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }

    fn tool_description(&self) -> ToolDesc {
        let input_schema = {
            let mut map = self.mcp_tool.input_schema.as_ref().clone();
            if !map.contains_key("type") {
                map.insert("type".to_string(), serde_json::json!("object"));
            }
            serde_json::Value::Object(map)
        };

        let tool_name = self.model_name.clone();

        let annotations = self
            .mcp_tool
            .annotations
            .as_ref()
            .and_then(|a| serde_json::to_value(a).ok());

        ToolDesc {
            name: tool_name,
            display_name: self.mcp_tool.name.to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Integration,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: self
                .mcp_tool
                .description
                .to_owned()
                .unwrap_or_default()
                .to_string(),
            input_schema,
            output_schema: self
                .mcp_tool
                .output_schema
                .as_ref()
                .map(|schema| serde_json::Value::Object(schema.as_ref().clone())),
            annotations,
        }
    }

    async fn command_to_match_against_confirm_deny(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _args: &HashMap<String, serde_json::Value>,
    ) -> Result<String, String> {
        let command = self.mcp_tool.name.clone();
        tracing::info!(
            "MCP command_to_match_against_confirm_deny() returns {:?}",
            command
        );
        Ok(command.to_string())
    }

    fn confirm_deny_rules(&self) -> Option<IntegrationConfirmation> {
        let mut confirmation = self.common.confirmation.clone();
        if self.auto_approve {
            let tool_name = self.mcp_tool.name.to_string();
            confirmation
                .ask_user
                .retain(|p| p != &tool_name && p != "*");
        }
        Some(confirmation)
    }

    fn has_config_path(&self) -> Option<String> {
        Some(self.config_path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::mcp::session_mcp::McpRunningService;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_tool_mcp(schema: serde_json::Value) -> ToolMCP {
        let mcp_tool: McpTool = serde_json::from_value(json!({
            "name": "test_tool",
            "description": "A test tool",
            "inputSchema": schema
        }))
        .expect("failed to deserialize McpTool");
        ToolMCP {
            model_name: "mcp_server_test_tool".to_string(),
            common: crate::integrations::integr_abstract::IntegrationCommon::default(),
            config_path: "mcp_stdio_server.yaml".to_string(),
            mcp_client: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            mcp_tool,
            request_timeout: 30,
            init_timeout: 1,
            auto_approve: false,
        }
    }

    #[test]
    fn mcp_failure_receipt_withholds_opaque_details_and_unsafe_identity() {
        use rmcp::service::ServiceError;

        let private = "https://private.example.test/path?token=abc123 MY_ENV=hidden /opt/private/config server-stderr";
        let errors = [
            (ServiceError::TransportClosed, "Transport closed"),
            (
                ServiceError::TransportSend(rmcp::transport::DynamicTransportError::from_parts(
                    private.to_string(),
                    std::any::TypeId::of::<std::io::Error>(),
                    Box::new(std::io::Error::new(std::io::ErrorKind::BrokenPipe, private)),
                )),
                "Transport send failed",
            ),
            (ServiceError::UnexpectedResponse, "Unexpected MCP response"),
            (
                ServiceError::Timeout {
                    timeout: Duration::from_secs(u64::MAX),
                },
                "Request timed out",
            ),
            (
                ServiceError::Cancelled {
                    reason: Some(private.repeat(10_000)),
                },
                "MCP request cancelled",
            ),
            (
                ServiceError::McpError(rmcp::ErrorData::internal_error(
                    private.repeat(10_000),
                    Some(json!({"env": private, "stderr": private})),
                )),
                "MCP protocol error",
            ),
        ];
        for (error, cause) in errors {
            let receipt = mcp_call_failure_receipt(
                "/opt/private/mcp_stdio_sk-serversecret123.yaml",
                "ghp_toolsecret1234567890",
                &error,
            );
            assert!(receipt.contains("server '[REDACTED]', tool '[REDACTED]'"));
            assert!(receipt.contains(cause));
            assert!(receipt.contains("Opaque error details withheld"));
            assert!(receipt.contains("External outcome is unknown"));
            assert!(receipt.len() <= MAX_MCP_FAILURE_BYTES);
            for secret in [
                "private",
                "abc123",
                "MY_ENV",
                "hidden",
                "server-stderr",
                "serversecret",
                "toolsecret",
            ] {
                assert!(!receipt.contains(secret), "leaked {secret}: {receipt}");
            }
        }
        for name in [
            "token=hidden",
            "https://private.test",
            "/opt/private",
            "bad\nname",
        ] {
            assert_eq!(mcp_failure_name(name), "[REDACTED]");
        }
        assert_eq!(mcp_failure_name(&"a".repeat(129)), "[REDACTED]");
        let receipt = mcp_call_failure_receipt(
            &format!("/opt/private/mcp_stdio_{}.yaml", "a".repeat(128)),
            &"b".repeat(128),
            &ServiceError::Timeout {
                timeout: Duration::from_secs(u64::MAX),
            },
        );
        assert!(receipt.len() <= MAX_MCP_FAILURE_BYTES);
        assert!(receipt.ends_with("whether to retry."));
    }

    #[tokio::test]
    async fn mcp_wrapper_closed_peer_and_secret_error_receipts() {
        use super::super::session_mcp::{McpClientHandler, SessionMCP};
        use crate::integrations::sessions::IntegrationSession;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for (fail_closed, expected_cause, revoke_policy) in [
            (true, "Transport closed", 0),
            (false, "MCP protocol error", 0),
            (false, "Filename privacy rules could not be loaded", 1),
            (false, "Project privacy rules in", 2),
        ]
        {
            let gcx = crate::global_context::tests::make_test_gcx().await;

            let mut tool = make_tool_mcp(json!({"type": "object"}));
            tool.config_path = "/opt/private/mcp_stdio_local_fixture.yaml".into();
            tool.request_timeout = 2;
            let mut session = SessionMCP::detached(&tool.config_path);
            session.connection_status = MCPConnectionStatus::Connected;
            session.mcp_client = Some(tool.mcp_client.clone());
            let logs = session.logs.clone();
            let metrics = session.metrics.clone();
            let session: Arc<AMutex<Box<dyn IntegrationSession>>> =
                Arc::new(AMutex::new(Box::new(session)));
            gcx.integration_sessions
                .lock()
                .await
                .insert(tool.config_path.clone(), session.clone());
            let handler = McpClientHandler {
                restricted: true,
                peer_arc: Arc::new(AMutex::new(None)),
                session_arc: session,
                logs: logs.clone(),
                debug_name: "local_fixture".into(),
                request_timeout: 2,
                gcx: Arc::downgrade(&gcx),
                tool_refresh_handle: Arc::new(AMutex::new(None)),
                resource_refresh_handle: Arc::new(AMutex::new(None)),
                prompt_refresh_handle: Arc::new(AMutex::new(None)),
            };
            let (client_io, server_io) = tokio::io::duplex(16384);
            let calls = Arc::new(AtomicUsize::new(0));
            let server_calls = calls.clone();
            let fixture = tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(server_io);
                let mut lines = BufReader::new(read).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let response = match request["method"].as_str() {
                        Some("initialize") => {
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"local_fixture","version":"1"}}})
                        }
                        Some("tools/call") => {
                            server_calls.fetch_add(1, Ordering::Relaxed);
                            if fail_closed {
                                break;
                            }
                            json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"Transport closed https://private.example.test?token=abc123 MY_ENV=hidden /opt/private/config server-stderr","data":{"token":"private-token"}}})
                        }
                        _ => continue,
                    };
                    write
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });
            let client = timeout(
                Duration::from_secs(2),
                rmcp::serve_client(handler, client_io),
            )
            .await
            .unwrap()
            .unwrap();
            *tool.mcp_client.lock().await = Some(Arc::new(client));
            if revoke_policy == 1 {
                tokio::fs::write(gcx.config_dir.join("privacy.yaml"), "privacy_rules: [")
                    .await.unwrap();
                crate::privacy::reload_privacy(gcx.clone()).await.unwrap();
            }
            if revoke_policy == 2 {
                // A root with a cold broken policy, added after the tool was resolved.
                let broken = gcx.cache_dir.join("broken-project");
                tokio::fs::create_dir_all(broken.join(".refact")).await.unwrap();
                tokio::fs::write(broken.join(".refact/privacy.yaml"), "privacy_rules: [")
                    .await.unwrap();
                assert!(crate::privacy::change_workspace_roots(&gcx, |roots| {
                    roots.push(broken.clone());
                    true
                }).await.unwrap());
            }
            let ccx = AtCommandsContext::new_with_abort(
                crate::app_state::AppState::from_gcx(gcx.clone()).await,
                4096,
                20,
                false,
                Vec::new(),
                "mcp-wrapper-fixture".into(),
                None,
                "model".into(),
                None,
                None,
                None,
            )
            .await;
            let result = timeout(
                Duration::from_secs(3),
                tool.tool_execute(Arc::new(AMutex::new(ccx)), &"call".into(), &HashMap::new()),
            )
            .await
            .unwrap();
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("MCP failure must not be accepted as success"),
            };
            if revoke_policy != 0 {
                assert!(error.contains(expected_cause), "{error}");
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                fixture.abort();
                continue;
            }
            assert!(error.contains("server 'local_fixture', tool 'test_tool'"));
            assert!(error.contains(expected_cause));
            assert!(error.contains("External outcome is unknown"));
            assert!(error.contains("No automatic replay or reconnect was attempted by this call"));
            assert!(error.contains("Check the MCP integration status"));
            assert!(error.ends_with("whether to retry."));
            assert!(error.len() <= MAX_MCP_FAILURE_BYTES);
            let rendered_logs = serde_json::to_string(&*logs.lock().await).unwrap();
            assert!(rendered_logs.contains(&error));
            for secret in ["private", "abc123", "MY_ENV", "hidden", "server-stderr"] {
                assert!(!error.contains(secret));
                assert!(!rendered_logs.contains(secret));
            }
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            {
                let recorded = metrics.lock().await;
                assert_eq!(recorded.metrics.failed_calls, 1);
                assert_eq!(recorded.metrics.successful_calls, 0);
                assert_eq!(recorded.metrics.reconnect_count, 0);
            }
            let client = Arc::try_unwrap(tool.mcp_client.lock().await.take().unwrap()).ok().unwrap();
            let _ = timeout(Duration::from_secs(2), client.cancel())
                .await
                .unwrap();
            timeout(Duration::from_secs(2), fixture)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[test]
    fn metadata_hashes_schema_and_uses_only_allowlisted_descriptors() {
        let tool = make_tool_mcp(serde_json::json!({"type": "object"}));
        let content = ChatContent::SimpleText("{\"ok\":true}".to_string());

        let metadata = mcp_metadata(&tool, &content).unwrap();

        assert_eq!(metadata["server"], "mcp_stdio_server");
        assert_eq!(metadata["tool"], "test_tool");
        assert_eq!(metadata["result_type"], "text");
        assert_eq!(metadata["schema_hash"].as_str().unwrap().len(), 16);
        assert!(!metadata.to_string().contains("args"));
    }

    #[test]
    fn metadata_rejects_secret_like_tool_names() {
        let mut tool = make_tool_mcp(serde_json::json!({"type": "object"}));
        tool.mcp_tool.name = "get secret=token".into();

        assert!(mcp_metadata(&tool, &ChatContent::SimpleText("ok".to_string())).is_none());
    }

    #[derive(Clone)]
    struct OfflineTransport;

    #[async_trait::async_trait]
    impl super::super::integr_mcp_common::MCPTransportInitializer for OfflineTransport {
        async fn init_mcp_transport(
            &self,
            _logs: Arc<AMutex<Vec<String>>>,
            _name: String,
            _init_timeout: u64,
            _request_timeout: u64,
            _session: Arc<AMutex<Box<dyn crate::integrations::sessions::IntegrationSession>>>,
            _handler: super::super::session_mcp::McpClientHandler,
        ) -> Option<McpRunningService> {
            None
        }
    }

    async fn fixture_ccx(
        gcx: &Arc<crate::global_context::GlobalContext>,
    ) -> Arc<AMutex<AtCommandsContext>> {
        Arc::new(AMutex::new(
            AtCommandsContext::new_with_abort(
                crate::app_state::AppState::from_gcx(gcx.clone()).await,
                4096,
                20,
                false,
                Vec::new(),
                "mcp-offline-fixture".into(),
                None,
                "model".into(),
                None,
                None,
                None,
            )
            .await,
        ))
    }

    #[tokio::test]
    async fn offline_server_with_cached_catalog_fails_tool_call_promptly() {
        use super::super::integr_mcp_common::{
            mcp_integr_tools, mcp_session_setup, remove_mcp_session_for_config,
            tool_catalog_cache_store, CommonMCPSettings,
        };
        let gcx = crate::global_context::tests::make_test_gcx().await;

        let path = "/tmp/mcp_http_offline_cached_fixture.yaml";
        let cached: McpTool =
            serde_json::from_value(json!({"name": "read", "inputSchema": {"type": "object"}}))
                .unwrap();
        tool_catalog_cache_store(path, &[cached]);
        mcp_session_setup(
            gcx.clone(),
            path.into(),
            json!({}),
            OfflineTransport,
            1,
            1,
            30,
            3,
            true,
        )
        .await;
        let mcp_common = CommonMCPSettings {
            init_timeout: 1,
            request_timeout: 1,
            ..Default::default()
        };
        let mut tools = Vec::new();
        timeout(Duration::from_secs(5), async {
            loop {
                tools = mcp_integr_tools(
                    Some(Arc::downgrade(&gcx)),
                    path,
                    &IntegrationCommon::default(),
                    &mcp_common,
                )
                .await;
                if !tools.is_empty()
                    && super::super::integr_mcp_common::mcp_next_retry_in_secs(path).is_some()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cached catalog must be served while reconnecting");
        let started = std::time::Instant::now();
        let error = match timeout(
            Duration::from_secs(5),
            tools[0].tool_execute(fixture_ccx(&gcx).await, &"call".into(), &HashMap::new()),
        )
        .await
        .expect("tool call must not wait for the reconnect supervisor")
        {
            Err(error) => error,
            Ok(_) => panic!("offline MCP call must fail"),
        };
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            error.contains("MCP server 'offline_cached_fixture' is not connected (reconnecting"),
            "{error}"
        );
        remove_mcp_session_for_config(gcx, path).await;
    }

    #[tokio::test(start_paused = true)]
    async fn startup_wait_in_tool_call_is_bounded() {
        use super::super::session_mcp::SessionMCP;
        use crate::integrations::sessions::IntegrationSession;
        let gcx = crate::global_context::tests::make_test_gcx().await;

        let mut tool = make_tool_mcp(json!({"type": "object"}));
        tool.config_path = "/tmp/mcp_stdio_hung_startup_fixture.yaml".into();
        let startup = tokio::spawn(std::future::pending::<()>());
        let abort = startup.abort_handle();
        let mut session = SessionMCP::detached(&tool.config_path);
        session.connection_status = MCPConnectionStatus::Connecting;
        session.startup_task_handles = Some((Arc::new(AMutex::new(Some(startup))), abort.clone()));
        let session: Arc<AMutex<Box<dyn IntegrationSession>>> =
            Arc::new(AMutex::new(Box::new(session)));
        gcx.integration_sessions
            .lock()
            .await
            .insert(tool.config_path.clone(), session);
        let started = tokio::time::Instant::now();
        let result = tool
            .tool_execute(fixture_ccx(&gcx).await, &"call".into(), &HashMap::new())
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("unconnected MCP call must fail"),
        };
        let waited = started.elapsed();
        assert!(waited >= Duration::from_secs(tool.init_timeout + STARTUP_WAIT_MARGIN_SECS));
        assert!(waited < Duration::from_secs(tool.init_timeout + STARTUP_WAIT_MARGIN_SECS + 2));
        assert!(
            error.contains("is not connected (still connecting)"),
            "{error}"
        );
        abort.abort();
    }

}
