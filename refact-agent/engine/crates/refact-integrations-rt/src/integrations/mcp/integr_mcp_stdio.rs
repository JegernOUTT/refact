use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;
use std::process::Stdio;
use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;
use tokio::time::timeout;
use tokio::time::Duration;
use rmcp::{RoleClient, service::serve_client_with_lifecycle};
use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, DiscoverRequestMethod, ErrorData, RequestId,
    ServerJsonRpcMessage,
};
use rmcp::transport::Transport;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::global_context::GlobalContext;
use crate::integrations::integr_abstract::{IntegrationTrait, IntegrationCommon};
use super::session_mcp::{McpClientHandler, McpRunningService, SessionMCP, add_log_entry};
use super::mcp_path_resolution;
use super::integr_mcp_common::{
    CommonMCPSettings, MCPTransportInitializer, impl_mcp_integration_trait, discovery_budget,
    modern_client_lifecycle,
};

struct DiscoveryDeadline<T> {
    inner: T,
    budget: Duration,
    probe: Option<(RequestId, tokio::time::Instant)>,
    expired: Option<RequestId>,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for DiscoveryDeadline<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let ClientJsonRpcMessage::Request(request) = &message {
            if matches!(&request.request, ClientRequest::DiscoverRequest(_)) {
                self.probe = Some((
                    request.id.clone(),
                    tokio::time::Instant::now() + self.budget,
                ));
            }
        }
        self.inner.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            let message = if let Some((id, deadline)) = self.probe.clone() {
                match tokio::time::timeout_at(deadline, self.inner.receive()).await {
                    Ok(message) => message?,
                    Err(_) => {
                        self.probe = None;
                        self.expired = Some(id.clone());
                        return Some(ServerJsonRpcMessage::error(
                            ErrorData::method_not_found::<DiscoverRequestMethod>(),
                            Some(id),
                        ));
                    }
                }
            } else {
                self.inner.receive().await?
            };
            let response_id = match &message {
                ServerJsonRpcMessage::Response(response) => Some(&response.id),
                ServerJsonRpcMessage::Error(error) => error.id.as_ref(),
                _ => None,
            };
            if response_id.is_some() && response_id == self.expired.as_ref() {
                continue;
            }
            if response_id.is_some() && response_id == self.probe.as_ref().map(|(id, _)| id) {
                self.probe = None;
            }
            return Some(message);
        }
    }

    fn close(&mut self) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Default, Debug)]
pub struct SettingsMCPStdio {
    #[serde(rename = "command", default)]
    pub mcp_command: String,
    #[serde(default, rename = "env")]
    pub mcp_env: HashMap<String, String>,
    #[serde(flatten)]
    pub common: CommonMCPSettings,
}

#[derive(Default, Clone)]
pub struct IntegrationMCPStdio {
    pub gcx_option: Option<Weak<GlobalContext>>,
    pub cfg: SettingsMCPStdio,
    pub common: IntegrationCommon,
    pub config_path: String,
}

#[async_trait]
impl MCPTransportInitializer for IntegrationMCPStdio {
    async fn init_mcp_transport(
        &self,
        logs: Arc<AMutex<Vec<String>>>,
        debug_name: String,
        init_timeout: u64,
        _request_timeout: u64,
        session_arc_clone: Arc<AMutex<Box<dyn crate::integrations::sessions::IntegrationSession>>>,
        handler: McpClientHandler,
    ) -> Option<McpRunningService> {
        let log = async |level: tracing::Level, msg: String| {
            match level {
                tracing::Level::ERROR => tracing::error!("{msg} for {debug_name}"),
                tracing::Level::WARN => tracing::warn!("{msg} for {debug_name}"),
                _ => tracing::info!("{msg} for {debug_name}"),
            }
            add_log_entry(logs.clone(), msg).await;
        };

        let command = self.cfg.mcp_command.trim();
        if command.is_empty() {
            log(
                tracing::Level::ERROR,
                "Command is empty for STDIO transport".to_string(),
            )
            .await;
            return None;
        }

        let parsed_args = match shell_words::split(&command) {
            Ok(args) => {
                if args.is_empty() {
                    log(tracing::Level::ERROR, "Empty command".to_string()).await;
                    return None;
                }
                args
            }
            Err(e) => {
                log(
                    tracing::Level::ERROR,
                    format!("Failed to parse command: {}", e),
                )
                .await;
                return None;
            }
        };

        let resolved = match mcp_path_resolution::resolve_command(
            &parsed_args[0],
            command,
            self.cfg.mcp_env.get("PATH").map(|s| s.as_str()),
        ) {
            Ok(r) => r,
            Err(e) => {
                log(tracing::Level::ERROR, e.to_user_message()).await;
                return None;
            }
        };

        let mut command = tokio::process::Command::new(&resolved.program);
        command.args(&parsed_args[1..]);
        command.env("PATH", &resolved.effective_path);
        for (key, value) in &self.cfg.mcp_env {
            command.env(key, value);
        }

        match NamedTempFile::new().map(|f| f.keep()) {
            Ok(Ok((file, path))) => {
                {
                    let mut session_locked = session_arc_clone.lock().await;
                    if let Some(mcp_session) = session_locked
                        .as_any_mut()
                        .downcast_mut::<super::session_mcp::SessionMCP>()
                    {
                        mcp_session.stderr_file_path = Some(path.clone());
                        mcp_session.stderr_cursor = Arc::new(AMutex::new(0));
                    }
                }
                command.stderr(Stdio::from(file));
            }
            Ok(Err(e)) => tracing::error!("Failed to persist stderr file for {debug_name}: {e}"),
            Err(e) => tracing::error!("Failed to create stderr file for {debug_name}: {e}"),
        }

        let transport = match rmcp::transport::TokioChildProcess::new(command) {
            Ok(t) => t,
            Err(e) => {
                log(
                    tracing::Level::ERROR,
                    format!(
                        "Failed to start MCP server process '{}': {}. Resolved binary: {}",
                        &parsed_args[0],
                        e,
                        resolved.program.display()
                    ),
                )
                .await;
                return None;
            }
        };

        #[cfg(target_os = "linux")]
        {
            let process_id = transport.id();
            let mut session_locked = session_arc_clone.lock().await;
            if let Some(session) = session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
                if let Some(process_id) = process_id {
                    session.metrics.lock().await.set_pid(process_id);
                }
            }
        }

        let lifecycle = if handler.restricted {
            rmcp::service::ClientLifecycleMode::Initialize
        } else {
            modern_client_lifecycle()
        };
        match timeout(
            Duration::from_secs(init_timeout),
            serve_client_with_lifecycle(
                handler,
                DiscoveryDeadline {
                    inner: transport,
                    budget: discovery_budget(init_timeout),
                    probe: None,
                    expired: None,
                },
                lifecycle,
            ),
        )
        .await
        {
            Ok(Ok(client)) => Some(client),
            Ok(Err(e)) => {
                log(
                    tracing::Level::ERROR,
                    format!("Failed to init stdio server: {}", e),
                )
                .await;
                None
            }
            Err(_) => {
                log(
                    tracing::Level::ERROR,
                    format!("Request timed out after {} seconds", init_timeout),
                )
                .await;
                None
            }
        }
    }
}

impl_mcp_integration_trait!(IntegrationMCPStdio, "mcp_stdio_schema.yaml");

#[derive(Clone)]
pub enum UnifiedMCPInner {
    Stdio(IntegrationMCPStdio),
    Http(super::integr_mcp_http::IntegrationMCPHttp),
}

impl Default for UnifiedMCPInner {
    fn default() -> Self {
        UnifiedMCPInner::Stdio(IntegrationMCPStdio::default())
    }
}

/// Decides which transport a unified-schema config should use.
/// `url` selects the remote (Streamable HTTP with legacy SSE fallback)
/// transport, `command` selects stdio; setting both is an error.
pub fn unified_transport_choice(value: &serde_json::Value) -> Result<&'static str, String> {
    let url = value
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let command = value
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !url.is_empty() && !command.is_empty() {
        return Err(
            "provide either `command` (local stdio server) or `url` (remote server), not both"
                .to_string(),
        );
    }
    if !url.is_empty() {
        Ok("http")
    } else {
        Ok("stdio")
    }
}

#[derive(Default, Clone)]
pub struct IntegrationMCPUnified {
    pub inner: UnifiedMCPInner,
}

#[async_trait]
impl IntegrationTrait for IntegrationMCPUnified {
    async fn integr_settings_apply(
        &mut self,
        gcx: Arc<GlobalContext>,
        config_path: String,
        value: &serde_json::Value,
    ) -> Result<(), serde_json::Error> {
        use serde::de::Error as _;
        let choice = unified_transport_choice(value).map_err(serde_json::Error::custom)?;
        if choice == "http" {
            let mut http = super::integr_mcp_http::IntegrationMCPHttp::default();
            http.integr_settings_apply(gcx, config_path, value).await?;
            self.inner = UnifiedMCPInner::Http(http);
        } else {
            let mut stdio = IntegrationMCPStdio::default();
            stdio.integr_settings_apply(gcx, config_path, value).await?;
            self.inner = UnifiedMCPInner::Stdio(stdio);
        }
        Ok(())
    }

    fn integr_settings_as_json(&self) -> serde_json::Value {
        match &self.inner {
            UnifiedMCPInner::Stdio(integration) => integration.integr_settings_as_json(),
            UnifiedMCPInner::Http(integration) => integration.integr_settings_as_json(),
        }
    }

    fn integr_common(&self) -> crate::integrations::integr_abstract::IntegrationCommon {
        match &self.inner {
            UnifiedMCPInner::Stdio(integration) => integration.integr_common(),
            UnifiedMCPInner::Http(integration) => integration.integr_common(),
        }
    }

    fn mcp_config_path(&self) -> Option<&str> {
        match &self.inner {
            UnifiedMCPInner::Stdio(integration) => integration.mcp_config_path(),
            UnifiedMCPInner::Http(integration) => integration.mcp_config_path(),
        }
    }

    async fn integr_tools(
        &self,
        integr_name: &str,
    ) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
        match &self.inner {
            UnifiedMCPInner::Stdio(integration) => integration.integr_tools(integr_name).await,
            UnifiedMCPInner::Http(integration) => integration.integr_tools(integr_name).await,
        }
    }

    fn integr_schema(&self) -> &str {
        include_str!("mcp_unified_schema.yaml")
    }
}

#[cfg(test)]
mod unified_tests {
    use super::*;

    #[test]
    fn test_unified_transport_choice_url_selects_http() {
        let value = serde_json::json!({"url": "https://mcp.example.com/mcp", "command": ""});
        assert_eq!(unified_transport_choice(&value).unwrap(), "http");
        let value = serde_json::json!({"url": "  https://mcp.example.com/mcp  "});
        assert_eq!(unified_transport_choice(&value).unwrap(), "http");
    }

    #[test]
    fn test_unified_transport_choice_command_selects_stdio() {
        let value = serde_json::json!({"command": "npx -y @org/mcp-server", "url": ""});
        assert_eq!(unified_transport_choice(&value).unwrap(), "stdio");
    }

    #[test]
    fn test_unified_transport_choice_rejects_both() {
        let value = serde_json::json!({
            "command": "npx -y @org/mcp-server",
            "url": "https://mcp.example.com/mcp"
        });
        assert!(unified_transport_choice(&value).is_err());
    }
}
