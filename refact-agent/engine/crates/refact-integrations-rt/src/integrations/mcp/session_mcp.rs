use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::future::Future;
use std::time::Instant;
use tokio::sync::{watch, Mutex as AMutex};
use tokio::task::{AbortHandle, JoinHandle};
use rmcp::{RoleClient, service::RunningService};
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    Tool as McpTool, Resource as McpResource, Prompt as McpPrompt, ServerPeerInfo, ClientConfig,
    ProtocolVersion, ClientCapabilities, ElicitRequestParams, ElicitResult, ElicitationAction,
    ElicitationCapability, ProgressNotificationParam,
};
#[expect(
    deprecated,
    reason = "MCP SEP-2577 deprecates sampling, roots and logging without a replacement; the client keeps serving servers that use them"
)]
use rmcp::model::{ListRootsResult, LoggingMessageNotificationParam, Root};
use rmcp::service::{Peer, RequestContext, NotificationContext};
use tokio::time::{timeout, sleep, Duration};
use serde::{Deserialize, Serialize};

use crate::global_context::GlobalContext;
use crate::integrations::sessions::IntegrationSession;
use crate::integrations::process_io_utils::read_file_with_cursor;
use super::mcp_sampling::mcp_sampling_create_message;
use super::mcp_metrics::SharedMetrics;
use super::mcp_auth::{MCPAuthProbeResult, NativeOAuthTokenProvider, parse_www_authenticate};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MCPConnectionStatus {
    Connected,
    Connecting,
    Reconnecting { attempt: u32 },
    Failed { message: String },
    Disconnected,
    NeedsAuth,
}

pub use crate::wiring::integrations::MCPAuthStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeMcpConnection {
    Connected,
    Connecting,
    Reconnecting,
    Failed,
    Disconnected,
    NeedsAuth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NativeMcpAuth {
    NotApplicable,
    Authenticated,
    NeedsLogin,
    NeedsReauth,
    Refreshing,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeMcpStatus {
    pub(crate) connection: NativeMcpConnection,
    pub(super) auth: NativeMcpAuth,
}

enum NativeMcpStatusPublisher {
    Detached,
    Active(watch::Sender<NativeMcpStatus>),
    Retired,
}

pub type McpRunningService = RunningService<RoleClient, McpClientHandler>;
pub type McpClientSlot = Arc<AMutex<Option<Arc<McpRunningService>>>>;
pub(super) const MCP_MRTR_MAX_ROUNDS: usize = 10;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MCPProgressInfo {
    pub token: String,
    pub progress: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub updated_at_ms: i64,
}

pub const PROGRESS_STALE_MS: i64 = 60_000;

pub fn upsert_progress(list: &mut Vec<MCPProgressInfo>, incoming: MCPProgressInfo) {
    let now = incoming.updated_at_ms;
    list.retain(|p| now - p.updated_at_ms < PROGRESS_STALE_MS);
    let completed = incoming
        .total
        .map(|t| t > 0.0 && incoming.progress >= t)
        .unwrap_or(false);
    if let Some(existing) = list.iter_mut().find(|p| p.token == incoming.token) {
        if completed {
            let token = incoming.token.clone();
            list.retain(|p| p.token != token);
        } else {
            *existing = incoming;
        }
    } else if !completed {
        if list.len() >= 64 {
            list.remove(0);
        }
        list.push(incoming);
    }
}

#[derive(Clone)]
pub struct McpClientHandler {
    /// Opt-in inert operator connection; native sessions retain their existing defaults.
    pub restricted: bool,
    pub peer_arc: Arc<AMutex<Option<Peer<RoleClient>>>>,
    pub session_arc: Arc<AMutex<Box<dyn IntegrationSession>>>,
    pub logs: Arc<AMutex<Vec<String>>>,
    pub debug_name: String,
    pub request_timeout: u64,
    pub gcx: Weak<GlobalContext>,
    pub tool_refresh_handle: Arc<AMutex<Option<tokio::task::AbortHandle>>>,
    pub resource_refresh_handle: Arc<AMutex<Option<tokio::task::AbortHandle>>>,
    pub prompt_refresh_handle: Arc<AMutex<Option<tokio::task::AbortHandle>>>,
}

#[derive(Clone)]
pub(super) struct RuntimeOAuthChallenge {
    session: Weak<AMutex<Box<dyn IntegrationSession>>>,
    peer: Weak<AMutex<Option<Peer<RoleClient>>>>,
}

impl McpClientHandler {
    pub(super) fn runtime_oauth_challenge(&self) -> Option<RuntimeOAuthChallenge> {
        (!self.restricted).then(|| RuntimeOAuthChallenge {
            session: Arc::downgrade(&self.session_arc),
            peer: Arc::downgrade(&self.peer_arc),
        })
    }

    pub(super) async fn oauth_login_pending(&self) -> bool {
        let mut session = self.session_arc.lock().await;
        session
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .is_some_and(|mcp| {
                mcp.accepts_native_peer(&self.peer_arc)
                    && matches!(
                        mcp.auth_status,
                        MCPAuthStatus::NeedsLogin | MCPAuthStatus::NeedsReauth
                    )
            })
    }
}

impl RuntimeOAuthChallenge {
    pub(super) async fn observe(&self, status: u16, header: Option<&str>) {
        let challenge = header
            .and_then(parse_www_authenticate)
            .filter(|value| value.scheme.eq_ignore_ascii_case("bearer"));
        if status != 401
            && !(status == 403
                && challenge
                    .as_ref()
                    .is_some_and(|value| value.error.as_deref() == Some("insufficient_scope")))
        {
            return;
        }
        let (Some(session), Some(peer)) = (self.session.upgrade(), self.peer.upgrade()) else {
            return;
        };
        let mut locked = session.lock().await;
        let Some(mcp) = locked
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .filter(|mcp| {
                mcp.accepts_native_peer(&peer) && mcp.accepts_status_epoch(mcp.lifecycle_epoch)
            })
        else {
            return;
        };
        if matches!(mcp.auth_status, MCPAuthStatus::NeedsReauth) && mcp.oauth_probe.is_some() {
            return;
        }
        let scopes = challenge
            .as_ref()
            .and_then(|c| c.scope.as_deref())
            .map(|scopes| scopes.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default();
        mcp.oauth_probe = Some(MCPAuthProbeResult {
            needs_auth: true,
            oauth_available: true,
            suggested_scopes: scopes,
            www_authenticate: challenge,
            http_status: Some(status),
            discovery_error: None,
        });
        mcp.set_status(
            mcp.lifecycle_epoch,
            Some(MCPConnectionStatus::NeedsAuth),
            Some(MCPAuthStatus::NeedsReauth),
        );
    }
}

#[derive(Clone, Copy)]
enum RefreshKind {
    Tool,
    Resource,
    Prompt,
}

async fn refresh_is_current(
    session_arc: &Arc<AMutex<Box<dyn IntegrationSession>>>,
    handle_arc: &Arc<AMutex<Option<AbortHandle>>>,
    kind: RefreshKind,
) -> bool {
    let client_arc = {
        let mut session_locked = session_arc.lock().await;
        let Some(session) = session_locked.as_any_mut().downcast_mut::<SessionMCP>() else {
            return false;
        };
        if session.connection_status != MCPConnectionStatus::Connected {
            return false;
        }
        session.mcp_client.clone()
    };
    let Some(client_arc) = client_arc else {
        return false;
    };
    let client_locked = client_arc.lock().await;
    let Some(client) = client_locked.as_ref() else {
        return false;
    };
    let current_handle = match kind {
        RefreshKind::Tool => &client.service().tool_refresh_handle,
        RefreshKind::Resource => &client.service().resource_refresh_handle,
        RefreshKind::Prompt => &client.service().prompt_refresh_handle,
    };
    Arc::ptr_eq(handle_arc, current_handle)
}

async fn abort_refresh_handles(handler: &McpClientHandler) {
    for handle_arc in [
        &handler.tool_refresh_handle,
        &handler.resource_refresh_handle,
        &handler.prompt_refresh_handle,
    ] {
        if let Some(handle) = handle_arc.lock().await.take() {
            handle.abort();
        }
    }
}

pub fn redact_sensitive_value(key: &str, value: &str) -> String {
    let key_lower = key.to_lowercase();
    if key_lower.contains("token")
        || key_lower.contains("secret")
        || key_lower.contains("password")
        || key_lower.contains("key")
        || key_lower.contains("authorization")
        || key_lower.contains("cookie")
    {
        if value.len() > 8 {
            format!("{}...{}", &value[..4], &value[value.len() - 4..])
        } else {
            "***REDACTED***".to_string()
        }
    } else {
        value.to_string()
    }
}

pub fn redact_sensitive_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let redacted: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .map(|(k, v)| {
                    let new_v = match v {
                        serde_json::Value::String(s) => {
                            serde_json::Value::String(redact_sensitive_value(k, s))
                        }
                        other => redact_sensitive_json(other),
                    };
                    (k.clone(), new_v)
                })
                .collect();
            serde_json::Value::Object(redacted)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(redact_sensitive_json).collect())
        }
        other => other.clone(),
    }
}

#[expect(
    deprecated,
    reason = "MCP SEP-2577 deprecates sampling, roots and logging without a replacement; the client keeps serving servers that use them"
)]
impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        if self.restricted {
            return info;
        }
        let mut capabilities = ClientCapabilities::builder()
            .enable_sampling()
            .enable_roots()
            .build();
        capabilities.elicitation = Some(
            ElicitationCapability::default()
                .with_form(rmcp::model::FormElicitationCapability::default())
                .with_url(rmcp::model::UrlElicitationCapability::default()),
        );
        info.capabilities = capabilities;
        info
    }

    fn create_message(
        &self,
        params: rmcp::model::CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<rmcp::model::CreateMessageResult, rmcp::ErrorData>> + Send + '_
    {
        let gcx_weak = self.gcx.clone();
        let debug_name = self.debug_name.clone();
        let session_arc = self.session_arc.clone();
        let logs = self.logs.clone();
        async move {
            if self.restricted {
                return Err(rmcp::ErrorData::internal_error(
                    "Operator MCP callbacks are disabled",
                    None,
                ));
            }
            let gcx = gcx_weak
                .upgrade()
                .ok_or_else(|| rmcp::ErrorData::internal_error("MCP engine unavailable", None))?;
            let (config_path, policy, already_approved) = {
                let mut session_locked = session_arc.lock().await;
                match session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
                    Some(s) if s.accepts_native_peer(&self.peer_arc) => (
                        s.config_path.clone(),
                        s.launched_cfg
                            .get("sampling_policy")
                            .and_then(|v| v.as_str())
                            .unwrap_or("ask")
                            .to_string(),
                        s.sampling_session_approved,
                    ),
                    _ => {
                        return Err(rmcp::ErrorData::internal_error("Stale MCP callback", None));
                    }
                }
            };

            match policy.as_str() {
                "deny" => {
                    add_log_entry(
                        logs.clone(),
                        "Sampling request denied by policy (sampling_policy: deny)".to_string(),
                    )
                    .await;
                    return Err(rmcp::ErrorData::internal_error(
                        "Sampling is disabled for this server (sampling_policy: deny)",
                        None,
                    ));
                }
                "allow" => {}
                _ => {
                    if !already_approved {
                        let preview = params
                            .messages
                            .last()
                            .map(|m| {
                                let text = match &m.content {
                                    rmcp::model::SamplingContent::Single(c) => match c {
                                        rmcp::model::SamplingMessageContentBlock::Text(t) => {
                                            t.text.clone()
                                        }
                                        _ => "[non-text content]".to_string(),
                                    },
                                    rmcp::model::SamplingContent::Multiple(_) => {
                                        "[multiple content parts]".to_string()
                                    }
                                };
                                text.chars().take(300).collect::<String>()
                            })
                            .unwrap_or_default();
                        let mut guard = session_arc.lock().await;
                        if !guard
                            .as_any_mut()
                            .downcast_mut::<SessionMCP>()
                            .is_some_and(|s| s.accepts_native_peer(&self.peer_arc))
                        {
                            return Err(rmcp::ErrorData::internal_error(
                                "Stale MCP callback",
                                None,
                            ));
                        }
                        let (_, rx) = super::mcp_interactions::create_mcp_interaction(
                            &gcx,
                            &config_path,
                            super::mcp_interactions::MCPInteractionKind::SamplingApproval {
                                message_count: params.messages.len(),
                                max_tokens: params.max_tokens as u64,
                                preview,
                            },
                        )
                        .await
                        .ok_or_else(|| {
                            rmcp::ErrorData::internal_error("MCP approval queue unavailable", None)
                        })?;
                        drop(guard);
                        add_log_entry(
                            logs.clone(),
                            "Sampling request awaiting user approval".to_string(),
                        )
                        .await;
                        let response = super::mcp_interactions::wait_for_mcp_interaction_response(
                            rx,
                            super::mcp_interactions::MCP_INTERACTION_TIMEOUT_SECS,
                        )
                        .await;
                        if response.action != "accept" {
                            add_log_entry(
                                logs.clone(),
                                format!("Sampling request {} by user", response.action),
                            )
                            .await;
                            return Err(rmcp::ErrorData::internal_error(
                                "Sampling request was not approved by the user",
                                None,
                            ));
                        }
                        add_log_entry(
                            logs.clone(),
                            "Sampling approved for this session".to_string(),
                        )
                        .await;
                        let mut session_locked = session_arc.lock().await;
                        let Some(s) = session_locked
                            .as_any_mut()
                            .downcast_mut::<SessionMCP>()
                            .filter(|s| s.accepts_native_peer(&self.peer_arc))
                        else {
                            return Err(rmcp::ErrorData::internal_error(
                                "MCP session changed during approval",
                                None,
                            ));
                        };
                        s.sampling_session_approved = true;
                    }
                }
            }

            let mut locked = session_arc.lock().await;
            if !locked
                .as_any_mut()
                .downcast_mut::<SessionMCP>()
                .is_some_and(|s| {
                    s.accepts_native_peer(&self.peer_arc)
                        && super::event_state::path_is_admitted(&gcx, &config_path)
                })
            {
                return Err(rmcp::ErrorData::internal_error("Stale MCP callback", None));
            }
            drop(locked);
            mcp_sampling_create_message(gcx_weak, params, &debug_name).await
        }
    }

    fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ListRootsResult, rmcp::ErrorData>> + Send + '_ {
        let gcx_weak = self.gcx.clone();
        async move {
            if self.restricted {
                return Err(rmcp::ErrorData::internal_error(
                    "Operator MCP callbacks are disabled",
                    None,
                ));
            }
            let gcx = match gcx_weak.upgrade() {
                Some(gcx) => gcx,
                None => return Ok(ListRootsResult::default()),
            };
            let folders = crate::files_correction::get_project_dirs(gcx).await;
            let roots = folders
                .into_iter()
                .filter_map(|f| {
                    url::Url::from_file_path(&f).ok().map(|u| {
                        let mut root = Root::new(u.to_string());
                        if let Some(name) = f.file_name().map(|n| n.to_string_lossy().to_string()) {
                            root = root.with_name(name);
                        }
                        root
                    })
                })
                .collect();
            Ok(ListRootsResult::new(roots))
        }
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, rmcp::ErrorData>> + Send + '_ {
        let session_arc = self.session_arc.clone();
        let logs = self.logs.clone();
        let debug_name = self.debug_name.clone();
        let gcx = self.gcx.clone();
        async move {
            if self.restricted {
                return Err(rmcp::ErrorData::internal_error(
                    "Operator MCP callbacks are disabled",
                    None,
                ));
            }
            let gcx = gcx
                .upgrade()
                .ok_or_else(|| rmcp::ErrorData::internal_error("MCP engine unavailable", None))?;
            let kind = match &request {
                ElicitRequestParams::FormElicitationParams {
                    message,
                    requested_schema,
                    ..
                } => super::mcp_interactions::MCPInteractionKind::Elicitation {
                    message: message.clone(),
                    requested_schema: serde_json::to_value(requested_schema).ok(),
                    url: None,
                    elicitation_id: None,
                },
                ElicitRequestParams::UrlElicitationParams {
                    message,
                    url,
                    elicitation_id,
                    ..
                } => super::mcp_interactions::MCPInteractionKind::Elicitation {
                    message: message.clone(),
                    requested_schema: None,
                    url: Some(url.clone()),
                    elicitation_id: Some(elicitation_id.clone()),
                },
                _ => {
                    return Err(rmcp::ErrorData::invalid_params(
                        "Unsupported elicitation mode",
                        None,
                    ))
                }
            };
            add_log_entry(
                logs.clone(),
                "Server requested user input (elicitation)".to_string(),
            )
            .await;
            tracing::info!("MCP elicitation request from {}", debug_name);
            let mut guard = session_arc.lock().await;
            let Some(session) = guard
                .as_any_mut()
                .downcast_mut::<SessionMCP>()
                .filter(|s| s.accepts_native_peer(&self.peer_arc))
            else {
                return Err(rmcp::ErrorData::internal_error("Stale MCP callback", None));
            };
            let config_path = session.config_path.clone();
            let (_, rx) = super::mcp_interactions::create_mcp_interaction(&gcx, &config_path, kind)
                .await
                .ok_or_else(|| {
                    rmcp::ErrorData::internal_error("MCP approval queue unavailable", None)
                })?;
            drop(guard);
            let response = super::mcp_interactions::wait_for_mcp_interaction_response(
                rx,
                super::mcp_interactions::MCP_INTERACTION_TIMEOUT_SECS,
            )
            .await;
            add_log_entry(
                logs.clone(),
                format!("Elicitation resolved: {}", response.action),
            )
            .await;
            let mut guard = session_arc.lock().await;
            if !guard
                .as_any_mut()
                .downcast_mut::<SessionMCP>()
                .is_some_and(|s| {
                    s.accepts_native_peer(&self.peer_arc)
                        && super::event_state::path_is_admitted(&gcx, &config_path)
                })
            {
                return Ok(ElicitResult::new(ElicitationAction::Decline));
            }
            let action = match response.action.as_str() {
                "accept" => ElicitationAction::Accept,
                "cancel" => ElicitationAction::Cancel,
                _ => ElicitationAction::Decline,
            };
            let mut result = ElicitResult::new(action.clone());
            if action == ElicitationAction::Accept {
                if let Some(content) = response.content {
                    result = result.with_content(content);
                }
            }
            Ok(result)
        }
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let session_arc = self.session_arc.clone();
        async move {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let info = MCPProgressInfo {
                token: format!("{:?}", params.progress_token),
                progress: params.progress,
                total: params.total,
                message: params.message.clone(),
                updated_at_ms: now_ms,
            };
            let mut session_locked = session_arc.lock().await;
            if let Some(s) = session_locked
                .as_any_mut()
                .downcast_mut::<SessionMCP>()
                .filter(|s| s.accepts_native_peer(&self.peer_arc))
            {
                upsert_progress(&mut s.active_progress, info);
                s.publish_event_state(false);
            }
        }
    }

    fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let logs = self.logs.clone();
        let debug_name = self.debug_name.clone();
        async move {
            let data_str = match &params.data {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let logger = params.logger.as_deref().unwrap_or("server");
            let msg = format!("[{:?}] {}: {}", params.level, logger, data_str);
            tracing::info!("MCP log from {}: {}", debug_name, msg);
            add_log_entry(logs, msg).await;
        }
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let peer_arc = self.peer_arc.clone();
        let session_arc = self.session_arc.clone();
        let logs = self.logs.clone();
        let debug_name = self.debug_name.clone();
        let request_timeout = self.request_timeout;
        let handle_arc = self.tool_refresh_handle.clone();
        let gcx = self.gcx.clone();
        async move {
            if self.restricted {
                return;
            }
            let mut handle = handle_arc.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }
            if !refresh_is_current(&session_arc, &handle_arc, RefreshKind::Tool).await {
                return;
            }
            let refresh_handle_arc = handle_arc.clone();
            let refresh_session_arc = session_arc.clone();
            let task = tokio::spawn(async move {
                sleep(Duration::from_millis(200)).await;
                if !refresh_is_current(&refresh_session_arc, &refresh_handle_arc, RefreshKind::Tool)
                    .await
                {
                    return;
                }
                let peer = {
                    let locked = peer_arc.lock().await;
                    locked.clone()
                };
                let peer = match peer {
                    Some(p) => p,
                    None => {
                        tracing::warn!("tools/list_changed: no peer available for {}", debug_name);
                        return;
                    }
                };
                let new_tools = match timeout(
                    Duration::from_secs(request_timeout),
                    peer.list_all_tools(),
                )
                .await
                {
                    Ok(Ok(tools)) => tools,
                    Ok(Err(e)) => {
                        let msg = format!("tools/list_changed: failed to list tools: {:?}", e);
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                    Err(_) => {
                        let msg = format!(
                            "tools/list_changed: list_tools timed out after {}s",
                            request_timeout
                        );
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                };
                let old_count;
                let new_count = new_tools.len();
                let msg = {
                    if !refresh_is_current(
                        &refresh_session_arc,
                        &refresh_handle_arc,
                        RefreshKind::Tool,
                    )
                    .await
                    {
                        return;
                    }
                    let mut session_locked = session_arc.lock().await;
                    let session_downcasted = session_locked
                        .as_any_mut()
                        .downcast_mut::<SessionMCP>()
                        .unwrap();
                    if session_downcasted.connection_status != MCPConnectionStatus::Connected {
                        return;
                    }
                    old_count = session_downcasted.mcp_tools.len();
                    let old_names: std::collections::HashSet<_> = session_downcasted
                        .mcp_tools
                        .iter()
                        .map(|t| t.name.clone())
                        .collect();
                    let new_names: std::collections::HashSet<_> =
                        new_tools.iter().map(|t| t.name.clone()).collect();
                    let added: Vec<_> = new_names.difference(&old_names).collect();
                    let removed: Vec<_> = old_names.difference(&new_names).collect();
                    session_downcasted.mcp_tools = new_tools;
                    session_downcasted.publish_event_state(true);
                    if let Some(gcx) = gcx.upgrade() {
                        gcx.tool_catalog_generations.advance_mcp();
                    }
                    format!(
                        "tools/list_changed: {} → {} tools, added: {:?}, removed: {:?}",
                        old_count, new_count, added, removed
                    )
                };
                tracing::info!("{} for {}", msg, debug_name);
                add_log_entry(logs, msg).await;
            });
            *handle = Some(task.abort_handle());
        }
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let peer_arc = self.peer_arc.clone();
        let session_arc = self.session_arc.clone();
        let logs = self.logs.clone();
        let debug_name = self.debug_name.clone();
        let request_timeout = self.request_timeout;
        let handle_arc = self.resource_refresh_handle.clone();
        async move {
            if self.restricted {
                return;
            }
            let mut handle = handle_arc.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }
            if !refresh_is_current(&session_arc, &handle_arc, RefreshKind::Resource).await {
                return;
            }
            let refresh_handle_arc = handle_arc.clone();
            let refresh_session_arc = session_arc.clone();
            let task = tokio::spawn(async move {
                sleep(Duration::from_millis(200)).await;
                if !refresh_is_current(
                    &refresh_session_arc,
                    &refresh_handle_arc,
                    RefreshKind::Resource,
                )
                .await
                {
                    return;
                }
                let msg = "resources/list_changed: re-fetching resource list".to_string();
                tracing::info!("{} for {}", msg, debug_name);
                add_log_entry(logs.clone(), msg).await;

                let peer = {
                    let locked = peer_arc.lock().await;
                    locked.clone()
                };
                let peer = match peer {
                    Some(p) => p,
                    None => {
                        tracing::warn!(
                            "resources/list_changed: no peer available for {}",
                            debug_name
                        );
                        return;
                    }
                };

                let new_resources = match timeout(
                    Duration::from_secs(request_timeout),
                    peer.list_all_resources(),
                )
                .await
                {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        let msg =
                            format!("resources/list_changed: failed to list resources: {:?}", e);
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                    Err(_) => {
                        let msg = format!(
                            "resources/list_changed: list_resources timed out after {}s",
                            request_timeout
                        );
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                };

                let old_count = {
                    if !refresh_is_current(
                        &refresh_session_arc,
                        &refresh_handle_arc,
                        RefreshKind::Resource,
                    )
                    .await
                    {
                        return;
                    }
                    let mut session_locked = session_arc.lock().await;
                    let session_downcasted = session_locked
                        .as_any_mut()
                        .downcast_mut::<SessionMCP>()
                        .unwrap();
                    if session_downcasted.connection_status != MCPConnectionStatus::Connected {
                        return;
                    }
                    let old_count = session_downcasted.mcp_resources.len();
                    session_downcasted.mcp_resources = new_resources.clone();
                    session_downcasted.publish_event_state(true);
                    old_count
                };

                let msg = format!(
                    "resources/list_changed: {} → {} resources",
                    old_count,
                    new_resources.len()
                );
                tracing::info!("{} for {}", msg, debug_name);
                add_log_entry(logs.clone(), msg).await;
            });
            *handle = Some(task.abort_handle());
        }
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let peer_arc = self.peer_arc.clone();
        let session_arc = self.session_arc.clone();
        let logs = self.logs.clone();
        let debug_name = self.debug_name.clone();
        let request_timeout = self.request_timeout;
        let handle_arc = self.prompt_refresh_handle.clone();
        async move {
            if self.restricted {
                return;
            }
            let mut handle = handle_arc.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }
            if !refresh_is_current(&session_arc, &handle_arc, RefreshKind::Prompt).await {
                return;
            }
            let refresh_handle_arc = handle_arc.clone();
            let refresh_session_arc = session_arc.clone();
            let task = tokio::spawn(async move {
                sleep(Duration::from_millis(200)).await;
                if !refresh_is_current(
                    &refresh_session_arc,
                    &refresh_handle_arc,
                    RefreshKind::Prompt,
                )
                .await
                {
                    return;
                }
                let peer = {
                    let locked = peer_arc.lock().await;
                    locked.clone()
                };
                let peer = match peer {
                    Some(p) => p,
                    None => {
                        tracing::warn!(
                            "prompts/list_changed: no peer available for {}",
                            debug_name
                        );
                        return;
                    }
                };
                let new_prompts = match timeout(
                    Duration::from_secs(request_timeout),
                    peer.list_all_prompts(),
                )
                .await
                {
                    Ok(Ok(prompts)) => prompts,
                    Ok(Err(e)) => {
                        let msg = format!("prompts/list_changed: failed to list prompts: {:?}", e);
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                    Err(_) => {
                        let msg = format!(
                            "prompts/list_changed: list_prompts timed out after {}s",
                            request_timeout
                        );
                        tracing::error!("{} for {}", msg, debug_name);
                        add_log_entry(logs, msg).await;
                        return;
                    }
                };
                let new_count = new_prompts.len();
                let msg = {
                    if !refresh_is_current(
                        &refresh_session_arc,
                        &refresh_handle_arc,
                        RefreshKind::Prompt,
                    )
                    .await
                    {
                        return;
                    }
                    let mut session_locked = session_arc.lock().await;
                    let session_downcasted = session_locked
                        .as_any_mut()
                        .downcast_mut::<SessionMCP>()
                        .unwrap();
                    if session_downcasted.connection_status != MCPConnectionStatus::Connected {
                        return;
                    }
                    let old_count = session_downcasted.mcp_prompts.len();
                    session_downcasted.mcp_prompts = new_prompts;
                    session_downcasted.publish_event_state(true);
                    format!(
                        "prompts/list_changed: {} → {} prompts",
                        old_count, new_count
                    )
                };
                tracing::info!("{} for {}", msg, debug_name);
                add_log_entry(logs, msg).await;
                crate::ext::slash_cache::invalidate_slash_cache().await;
            });
            *handle = Some(task.abort_handle());
        }
    }
}

pub struct SessionMCP {
    pub debug_name: String,
    pub config_path: String,
    pub launched_cfg: serde_json::Value,
    pub mcp_client: Option<McpClientSlot>,
    pub mcp_tools: Vec<McpTool>,
    pub mcp_resources: Vec<McpResource>,
    pub mcp_prompts: Vec<McpPrompt>,
    pub server_info: Option<ServerPeerInfo>,
    pub startup_task_handles: Option<(Arc<AMutex<Option<JoinHandle<()>>>>, AbortHandle)>,
    pub health_task_handle: Option<JoinHandle<()>>,
    /// Supervised retry after a failed initial connect; owned so stop/reconfigure abort it.
    pub recovery_task: Option<JoinHandle<()>>,
    /// Bumped on every (re)start and stop; background tasks publish only while it matches.
    pub lifecycle_epoch: u64,
    native_status: NativeMcpStatusPublisher,
    callback_peer: Weak<AMutex<Option<Peer<RoleClient>>>>,
    event_owner: Option<(
        Weak<GlobalContext>,
        uuid::Uuid,
        Option<super::event_state::LogRegistration>,
    )>,
    pub logs: Arc<AMutex<Vec<String>>>,
    pub stderr_file_path: Option<PathBuf>,
    pub stderr_cursor: Arc<AMutex<u64>>,
    pub connection_status: MCPConnectionStatus,
    pub last_successful_connection: Option<Instant>,
    pub metrics: SharedMetrics,
    pub(super) auth_manager: Option<Arc<NativeOAuthTokenProvider>>,
    pub auth_status: MCPAuthStatus,
    auth_status_observation: u64,
    pub oauth_refresh_task_handle: Option<AbortHandle>,
    pub oauth_probe: Option<super::mcp_auth::MCPAuthProbeResult>,
    pub sampling_session_approved: bool,
    pub active_progress: Vec<MCPProgressInfo>,
    pub last_logged_status: Option<MCPConnectionStatus>,
}

impl IntegrationSession for SessionMCP {
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn is_expired(&self) -> bool {
        !std::path::Path::new(&self.config_path).exists()
    }

    fn try_stop(
        &mut self,
        self_arc: Arc<AMutex<Box<dyn IntegrationSession>>>,
    ) -> Box<dyn Future<Output = String> + Send> {
        self.retire_native_status();
        Box::new(async move {
            let (
                debug_name,
                client,
                logs,
                startup_task_handles,
                health_task_handle,
                oauth_refresh_task_handle,
                recovery_task,
                stderr_file,
            ) = {
                let mut session_locked = self_arc.lock().await;
                let session_downcasted = session_locked
                    .as_any_mut()
                    .downcast_mut::<SessionMCP>()
                    .unwrap();
                session_downcasted.connection_status = MCPConnectionStatus::Disconnected;
                session_downcasted.lifecycle_epoch =
                    session_downcasted.lifecycle_epoch.wrapping_add(1);
                (
                    session_downcasted.debug_name.clone(),
                    session_downcasted.mcp_client.clone(),
                    session_downcasted.logs.clone(),
                    session_downcasted.startup_task_handles.clone(),
                    session_downcasted.health_task_handle.take(),
                    session_downcasted.oauth_refresh_task_handle.clone(),
                    session_downcasted.recovery_task.take(),
                    session_downcasted.stderr_file_path.clone(),
                )
            };

            if let Some((_, abort_handle)) = startup_task_handles {
                add_log_entry(logs.clone(), "Aborted startup task".to_string()).await;
                abort_handle.abort();
            }

            if let Some(abort_handle) = oauth_refresh_task_handle {
                abort_handle.abort();
            }

            abort_and_join(health_task_handle).await;
            abort_and_join(recovery_task).await;

            if let Some(client) = client {
                cancel_mcp_client(&debug_name, client, logs).await;
            }
            if let Some(stderr_file) = &stderr_file {
                if let Err(e) = tokio::fs::remove_file(stderr_file).await {
                    tracing::error!("Failed to remove {}: {}", stderr_file.to_string_lossy(), e);
                }
            }

            "".to_string()
        })
    }
}

pub(crate) async fn abort_and_join(task: Option<JoinHandle<()>>) {
    if let Some(task) = task {
        task.abort();
        let _ = timeout(Duration::from_secs(3), task).await;
    }
}

pub async fn add_log_entry(session_logs: Arc<AMutex<Vec<String>>>, entry: String) {
    let timestamp = chrono::Local::now().format("%H:%M:%S%.3f").to_string();
    let log_entry = format!("[{}] {}", timestamp, entry);

    let mut session_logs_locked = session_logs.lock().await;
    session_logs_locked.extend(log_entry.lines().into_iter().map(|s| s.to_string()));

    if session_logs_locked.len() > 100 {
        let excess = session_logs_locked.len() - 100;
        session_logs_locked.drain(0..excess);
    }
    drop(session_logs_locked);
    super::event_state::notify_log_write(&session_logs);
}

pub async fn update_logs_from_stderr(
    stderr_file_path: &PathBuf,
    stderr_cursor: Arc<AMutex<u64>>,
    session_logs: Arc<AMutex<Vec<String>>>,
) -> Result<(), String> {
    let (buffer, bytes_read) = read_file_with_cursor(stderr_file_path, stderr_cursor.clone())
        .await
        .map_err(|e| format!("Failed to read file: {}", e))?;
    if bytes_read > 0 && !buffer.trim().is_empty() {
        add_log_entry(session_logs, buffer.trim().to_string()).await;
    }
    Ok(())
}

pub async fn cancel_mcp_client(
    debug_name: &str,
    mcp_client: McpClientSlot,
    session_logs: Arc<AMutex<Vec<String>>>,
) {
    tracing::info!("Stopping MCP Server for {}", debug_name);
    add_log_entry(session_logs.clone(), "Stopping MCP Server".to_string()).await;

    let client_to_cancel = {
        let mut mcp_client_locked = mcp_client.lock().await;
        mcp_client_locked.take()
    };

    if let Some(client) = client_to_cancel {
        client.cancellation_token().cancel();
        abort_refresh_handles(client.service()).await;
        let Ok(client) = Arc::try_unwrap(client) else {
            // In-flight MRTR can hold a live handle while awaiting approval.
            // Cancellation above stops the transport independently of its lifetime.
            return;
        };
        match timeout(Duration::from_secs(3), client.cancel()).await {
            Ok(Ok(reason)) => {
                let success_msg = format!("MCP server stopped: {:?}", reason);
                tracing::info!("{} for {}", success_msg, debug_name);
                add_log_entry(session_logs, success_msg).await;
            }
            Ok(Err(e)) => {
                let error_msg = format!("Failed to stop MCP: {:?}", e);
                tracing::error!("{} for {}", error_msg, debug_name);
                add_log_entry(session_logs, error_msg).await;
            }
            Err(_) => {
                let error_msg = "MCP server stop operation timed out after 3 seconds".to_string();
                tracing::error!("{} for {}", error_msg, debug_name);
                add_log_entry(session_logs, error_msg).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oauth_scope_challenge_is_kept_for_the_current_peer_only() {
        let mut state = SessionMCP::native("fixture.yaml", serde_json::Value::Null);
        let old_peer = Arc::new(AMutex::new(None));
        let current_peer = Arc::new(AMutex::new(None));
        let epoch = state.lifecycle_epoch;
        assert!(state.register_native_peer(epoch, &old_peer));
        assert!(state.register_native_peer(epoch, &current_peer));
        let session: Arc<AMutex<Box<dyn IntegrationSession>>> =
            Arc::new(AMutex::new(Box::new(state)));
        let stale = RuntimeOAuthChallenge {
            session: Arc::downgrade(&session),
            peer: Arc::downgrade(&old_peer),
        };
        let current = RuntimeOAuthChallenge {
            session: Arc::downgrade(&session),
            peer: Arc::downgrade(&current_peer),
        };

        stale.observe(401, Some("Bearer error=invalid_token")).await;
        current
            .observe(403, Some("Bearer error=invalid_token"))
            .await;
        {
            let mut locked = session.lock().await;
            let mcp = locked.as_any_mut().downcast_mut::<SessionMCP>().unwrap();
            assert!(mcp.oauth_probe.is_none());
            assert_eq!(mcp.auth_status, MCPAuthStatus::NotApplicable);
        }

        current.observe(403, Some(r#"Bearer error="insufficient_scope", scope="mcp.write mcp.audit", resource_metadata="https://example.test/metadata""#)).await;
        current.observe(401, None).await;
        let mut locked = session.lock().await;
        let mcp = locked.as_any_mut().downcast_mut::<SessionMCP>().unwrap();
        assert!(matches!(
            mcp.connection_status,
            MCPConnectionStatus::NeedsAuth
        ));
        assert_eq!(mcp.auth_status, MCPAuthStatus::NeedsReauth);
        let probe = mcp.oauth_probe.as_ref().unwrap();
        assert_eq!(probe.http_status, Some(403));
        assert_eq!(probe.suggested_scopes, ["mcp.write", "mcp.audit"]);
        assert_eq!(
            probe
                .www_authenticate
                .as_ref()
                .unwrap()
                .resource_metadata
                .as_deref(),
            Some("https://example.test/metadata")
        );
    }

    #[test]
    fn native_status_excludes_detached_operator_sessions_across_transitions() {
        let mut session = SessionMCP::detached("fixture");
        session.launched_cfg = serde_json::json!({"operator_tools": ["read"]});
        let epoch = session.begin_lifecycle(MCPConnectionStatus::Connecting);
        assert!(session.set_status(epoch, Some(MCPConnectionStatus::Connected), None));
        assert_eq!(session.connection_status, MCPConnectionStatus::Connected);
        let observation = session.auth_status_observation();
        assert!(session.set_status(epoch, None, Some(MCPAuthStatus::NeedsLogin)));
        assert_eq!(
            session.set_refresh_auth_status(epoch, observation, MCPAuthStatus::Authenticated),
            Some(observation),
        );
        assert_eq!(session.auth_status, MCPAuthStatus::Authenticated);
        assert!(session.test_status_receiver().is_none());
    }

    #[test]
    fn native_status_refresh_cannot_replace_a_newer_auth_observation() {
        let mut session = SessionMCP::native("fixture", serde_json::Value::Null);
        let epoch = session.lifecycle_epoch;
        let mut status = session.test_status_receiver().unwrap();
        let before_refresh = session.auth_status_observation();
        let in_flight = session
            .set_refresh_auth_status(epoch, before_refresh, MCPAuthStatus::Refreshing)
            .unwrap();
        assert_eq!(status.borrow_and_update().auth, NativeMcpAuth::Refreshing);

        assert!(session.set_status(
            epoch,
            Some(MCPConnectionStatus::NeedsAuth),
            Some(MCPAuthStatus::NeedsLogin),
        ));
        assert_eq!(status.borrow_and_update().auth, NativeMcpAuth::NeedsLogin);
        for (observation, stale_result) in [
            (before_refresh, MCPAuthStatus::Refreshing),
            (in_flight, MCPAuthStatus::Authenticated),
            (in_flight, MCPAuthStatus::NeedsReauth),
            (in_flight, MCPAuthStatus::Error("fixture".into())),
        ] {
            assert!(session
                .set_refresh_auth_status(epoch, observation, stale_result)
                .is_none());
        }
        assert_eq!(session.auth_status, MCPAuthStatus::NeedsLogin);
        assert!(!status.has_changed().unwrap());

        assert!(session.set_status(
            epoch,
            Some(MCPConnectionStatus::Connected),
            Some(MCPAuthStatus::Authenticated),
        ));
        assert_eq!(
            status.borrow_and_update().auth,
            NativeMcpAuth::Authenticated
        );
        let after_login = session.auth_status_observation();
        let in_flight = session
            .set_refresh_auth_status(epoch, after_login, MCPAuthStatus::Refreshing)
            .unwrap();
        assert_eq!(status.borrow_and_update().auth, NativeMcpAuth::Refreshing);
        assert!(session.set_status(
            epoch,
            Some(MCPConnectionStatus::Reconnecting {
                attempt: 1
            }),
            None,
        ));
        assert!(session
            .set_refresh_auth_status(epoch, in_flight, MCPAuthStatus::Authenticated)
            .is_some());
        assert_eq!(
            status.borrow_and_update().auth,
            NativeMcpAuth::Authenticated
        );
    }

    #[test]
    fn native_status_coalesced_auth_observation_still_invalidates_older_work() {
        let mut session = SessionMCP::native("fixture", serde_json::Value::Null);
        let epoch = session.lifecycle_epoch;
        assert!(session.set_status(epoch, None, Some(MCPAuthStatus::NeedsLogin)));
        let older = session.auth_status_observation();
        let status = session.test_status_receiver().unwrap();

        assert!(session.set_status(epoch, None, Some(MCPAuthStatus::NeedsLogin)));
        assert!(!status.has_changed().unwrap());
        assert!(session
            .set_refresh_auth_status(epoch, older, MCPAuthStatus::Refreshing)
            .is_none());
        assert_eq!(session.auth_status, MCPAuthStatus::NeedsLogin);
        assert!(!status.has_changed().unwrap());
    }

    #[tokio::test]
    async fn mcp_lifecycle_rollover_cancels_old_interactions_and_rejects_old_peer() {
        use super::super::mcp_interactions::{
            create_mcp_interaction, mcp_interaction_detail, MCPInteractionKind,
        };

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let path = "/tmp/mcp_http_callback_generation.yaml";
        super::super::event_state::admit_test_mcp_paths(&gcx, &[path]);
        let mut session = SessionMCP::native(path, serde_json::json!({}));
        session.attach_event_owner(&gcx);
        let old = Arc::new(AMutex::new(None));
        let old_epoch = session.lifecycle_epoch;
        assert!(session.register_native_peer(old_epoch, &old));
        assert!(session.accepts_native_peer(&old));
        let (id, receiver) = create_mcp_interaction(
            &gcx,
            path,
            MCPInteractionKind::Elicitation {
                message: "private".into(),
                requested_schema: None,
                url: None,
                elicitation_id: None,
            },
        )
        .await
        .unwrap();
        let next = session.begin_lifecycle(MCPConnectionStatus::Connecting);
        assert!(!session.accepts_native_peer(&old));
        assert!(!session.register_native_peer(old_epoch, &old));
        assert!(mcp_interaction_detail(&gcx, &id).is_none());
        assert!(receiver.receive().await.is_err());
        let current = Arc::new(AMutex::new(None));
        assert!(session.register_native_peer(next, &current));
        assert!(session.accepts_native_peer(&current));
        assert!(!session.accepts_native_peer(&old));
    }

    #[tokio::test]
    async fn operator_fixture_handshake_lists_and_denies_callbacks() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_io, server_io) = tokio::io::duplex(16384);
        let fixture = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_io);
            let mut lines = BufReader::new(read).lines();
            let mut denied = 0;
            let mut list_id = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let outgoing = match request["method"].as_str() {
                    Some("initialize") => {
                        assert_eq!(request["params"]["capabilities"], serde_json::json!({}));
                        vec![
                            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{},"prompts":{}},"serverInfo":{"name":"local-fixture","version":"1"}}}),
                        ]
                    }
                    Some("notifications/initialized") => vec![
                        serde_json::json!({"jsonrpc":"2.0","id":"roots-fixture","method":"roots/list"}),
                        serde_json::json!({"jsonrpc":"2.0","id":"sampling-fixture","method":"sampling/createMessage","params":{"messages":[],"maxTokens":1}}),
                        serde_json::json!({"jsonrpc":"2.0","id":"elicitation-fixture","method":"elicitation/create","params":{"message":"fixture","requestedSchema":{"type":"object","properties":{}}}}),
                        serde_json::json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                        serde_json::json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
                        serde_json::json!({"jsonrpc":"2.0","method":"notifications/prompts/list_changed"}),
                    ],
                    Some("tools/list") => {
                        assert!(list_id.is_none());
                        list_id = Some(request["id"].clone());
                        vec![]
                    }
                    None => {
                        assert!(request.get("error").is_some());
                        denied += 1;
                        vec![]
                    }
                    other => panic!("unexpected MCP request: {other:?}"),
                };
                for response in outgoing {
                    write
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
                if denied == 3 {
                    if let Some(id) = list_id.take() {
                        let response = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"read","inputSchema":{"type":"object"}},{"name":"write","inputSchema":{"type":"object"}}]}});
                        write
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
            denied
        });
        let session: Arc<AMutex<Box<dyn IntegrationSession>>> =
            Arc::new(AMutex::new(Box::new(SessionMCP::detached("fixture"))));
        let handler = McpClientHandler {
            restricted: true,
            peer_arc: Arc::new(AMutex::new(None)),
            session_arc: session.clone(),
            logs: Arc::new(AMutex::new(Vec::new())),
            debug_name: "fixture".into(),
            request_timeout: 1,
            gcx: Weak::new(),
            tool_refresh_handle: Arc::new(AMutex::new(None)),
            resource_refresh_handle: Arc::new(AMutex::new(None)),
            prompt_refresh_handle: Arc::new(AMutex::new(None)),
        };
        let client = timeout(
            Duration::from_secs(2),
            rmcp::serve_client(handler, client_io),
        )
        .await
        .unwrap()
        .unwrap();
        let tools = timeout(Duration::from_secs(2), client.list_all_tools())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tools.len(), 2);
        assert!(session
            .lock()
            .await
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .unwrap()
            .mcp_tools
            .is_empty());
        assert!(client.service().tool_refresh_handle.lock().await.is_none());
        assert!(client
            .service()
            .resource_refresh_handle
            .lock()
            .await
            .is_none());
        assert!(client
            .service()
            .prompt_refresh_handle
            .lock()
            .await
            .is_none());
        let _ = client.cancel().await;
        assert_eq!(
            timeout(Duration::from_secs(2), fixture)
                .await
                .unwrap()
                .unwrap(),
            3
        );
    }

    #[test]
    fn test_redact_sensitive_value() {
        assert_eq!(
            redact_sensitive_value("Authorization", "Bearer sk-1234567890"),
            "Bear...7890"
        );
        assert_eq!(redact_sensitive_value("api_key", "short"), "***REDACTED***");
        assert_eq!(
            redact_sensitive_value("description", "not secret"),
            "not secret"
        );
        assert_eq!(redact_sensitive_value("token", "abcdefghij"), "abcd...ghij");
        assert_eq!(redact_sensitive_value("password", "abc"), "***REDACTED***");
        assert_eq!(
            redact_sensitive_value("cookie", "session=xyz123456"),
            "sess...3456"
        );
        assert_eq!(
            redact_sensitive_value("Content-Type", "application/json"),
            "application/json"
        );
    }

    #[test]
    fn test_redact_sensitive_json_nested() {
        let input = serde_json::json!({
            "name": "test",
            "credentials": {
                "token": "my_secret_token_value",
                "username": "admin"
            }
        });
        let result = redact_sensitive_json(&input);
        assert_eq!(result["credentials"]["token"], "my_s...alue");
        assert_eq!(result["credentials"]["username"], "admin");
        assert_eq!(result["name"], "test");
    }

    #[test]
    fn test_redact_sensitive_json_array() {
        let input = serde_json::json!([
            {"api_key": "secret123456", "name": "service1"},
            {"api_key": "another_key_val", "name": "service2"}
        ]);
        let result = redact_sensitive_json(&input);
        assert_eq!(result[0]["api_key"], "secr...3456");
        assert_eq!(result[0]["name"], "service1");
        assert_eq!(result[1]["api_key"], "anot..._val");
    }
}

#[cfg(test)]
pub async fn mcp_session_wait_startup(session_arc: Arc<AMutex<Box<dyn IntegrationSession>>>) {
    let startup_task_handles = {
        let mut session_locked = session_arc.lock().await;
        let session_downcasted = session_locked
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .unwrap();
        session_downcasted.startup_task_handles.clone()
    };

    if let Some((join_handler_arc, _)) = startup_task_handles {
        let mut join_handler_locked = join_handler_arc.lock().await;
        if let Some(join_handler) = join_handler_locked.take() {
            let _ = join_handler.await;
        }
    }
}

/// Waits for the startup attempt without taking its JoinHandle, so teardown can still join it.
/// Returns false when `limit` elapsed first.
pub async fn mcp_session_wait_startup_bounded(
    session_arc: Arc<AMutex<Box<dyn IntegrationSession>>>,
    limit: Duration,
) -> bool {
    let abort = {
        let mut session_locked = session_arc.lock().await;
        session_locked
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .and_then(|s| s.startup_task_handles.as_ref().map(|h| h.1.clone()))
    };
    let Some(abort) = abort else {
        return true;
    };
    let deadline = tokio::time::Instant::now() + limit;
    while !abort.is_finished() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
    true
}

impl SessionMCP {
    pub fn native(config_path: &str, launched_cfg: serde_json::Value) -> Self {
        let mut session = Self::detached(config_path);
        session.launched_cfg = launched_cfg;
        session.connection_status = MCPConnectionStatus::Connecting;
        session.native_status =
            NativeMcpStatusPublisher::Active(watch::channel(session.compact_status()).0);
        session
    }

    pub(super) fn register_native_peer(
        &mut self,
        epoch: u64,
        peer: &Arc<AMutex<Option<Peer<RoleClient>>>>,
    ) -> bool {
        if !self.accepts_status_epoch(epoch) {
            return false;
        }
        self.callback_peer = Arc::downgrade(peer);
        true
    }

    fn accepts_native_peer(&self, peer: &Arc<AMutex<Option<Peer<RoleClient>>>>) -> bool {
        self.callback_peer.ptr_eq(&Arc::downgrade(peer))
    }

    pub(super) fn attach_event_owner(&mut self, gcx: &Arc<GlobalContext>) {
        if self.event_owner.is_none()
            && matches!(self.native_status, NativeMcpStatusPublisher::Active(_))
        {
            let id = uuid::Uuid::new_v4();
            let logs = super::event_state::attach_logs(gcx, &self.config_path, id, &self.logs);
            self.event_owner = Some((Arc::downgrade(gcx), id, logs));
            self.publish_event_state(true);
        }
    }

    pub(super) fn publish_event_state(&self, details_changed: bool) {
        if let Some((gcx, id, _)) = &self.event_owner {
            if let Some(gcx) = gcx.upgrade() {
                super::event_state::publish_session(&gcx, *id, self, details_changed);
            }
        }
    }

    pub(super) fn publish_refreshed_oauth(&self, tokens: &super::mcp_auth::MCPOAuthTokens) {
        if let Some((gcx, _, _)) = &self.event_owner {
            if let Some(gcx) = gcx.upgrade() {
                super::event_state::oauth_refreshed(&gcx, &self.config_path, tokens);
            }
        }
    }

    fn compact_status(&self) -> NativeMcpStatus {
        NativeMcpStatus {
            connection: match &self.connection_status {
                MCPConnectionStatus::Connected => NativeMcpConnection::Connected,
                MCPConnectionStatus::Connecting => NativeMcpConnection::Connecting,
                MCPConnectionStatus::Reconnecting {
                    ..
                } => NativeMcpConnection::Reconnecting,
                MCPConnectionStatus::Failed {
                    ..
                } => NativeMcpConnection::Failed,
                MCPConnectionStatus::Disconnected => NativeMcpConnection::Disconnected,
                MCPConnectionStatus::NeedsAuth => NativeMcpConnection::NeedsAuth,
            },
            auth: match &self.auth_status {
                MCPAuthStatus::NotApplicable => NativeMcpAuth::NotApplicable,
                MCPAuthStatus::Authenticated => NativeMcpAuth::Authenticated,
                MCPAuthStatus::NeedsLogin => NativeMcpAuth::NeedsLogin,
                MCPAuthStatus::NeedsReauth => NativeMcpAuth::NeedsReauth,
                MCPAuthStatus::Refreshing => NativeMcpAuth::Refreshing,
                MCPAuthStatus::Error(_) => NativeMcpAuth::Error,
            },
        }
    }

    pub(super) fn begin_lifecycle(&mut self, connection: MCPConnectionStatus) -> u64 {
        self.lifecycle_epoch = self.lifecycle_epoch.wrapping_add(1);
        self.connection_status = connection;
        if matches!(self.native_status, NativeMcpStatusPublisher::Active(_)) {
            // Drop the only sender; old receivers cannot see or delay the new lifecycle.
            self.native_status =
                NativeMcpStatusPublisher::Active(watch::channel(self.compact_status()).0);
        }
        self.callback_peer = Weak::new();
        self.active_progress.clear();
        if let Some((owner, _, _)) = &self.event_owner {
            if let Some(gcx) = owner.upgrade() {
                super::mcp_interactions::cancel_mcp_interactions_for_config(
                    &gcx,
                    &self.config_path,
                );
            }
        }
        self.publish_event_state(true);
        self.lifecycle_epoch
    }

    pub fn set_status(
        &mut self,
        epoch: u64,
        connection: Option<MCPConnectionStatus>,
        auth: Option<MCPAuthStatus>,
    ) -> bool {
        if !self.accepts_status_epoch(epoch) {
            return false;
        }
        if let Some(connection) = connection {
            self.connection_status = connection;
        }
        if let Some(auth) = auth {
            self.auth_status = auth;
            if matches!(self.native_status, NativeMcpStatusPublisher::Active(_)) {
                self.auth_status_observation = self.auth_status_observation.wrapping_add(1);
            }
        }
        if let NativeMcpStatusPublisher::Active(tx) = &self.native_status {
            let status = self.compact_status();
            tx.send_if_modified(|current| {
                if *current == status {
                    return false;
                }
                *current = status;
                true
            });
        }
        self.publish_event_state(false);
        true
    }

    pub(super) fn auth_status_observation(&self) -> u64 {
        self.auth_status_observation
    }

    pub(super) fn set_refresh_auth_status(
        &mut self,
        epoch: u64,
        observation: u64,
        auth: MCPAuthStatus,
    ) -> Option<u64> {
        (self.auth_status_observation == observation && self.set_status(epoch, None, Some(auth)))
            .then_some(self.auth_status_observation)
    }

    pub(super) fn retire_native_status(&mut self) {
        self.callback_peer = Weak::new();
        if let Some((gcx, id, _)) = self.event_owner.take() {
            if let Some(gcx) = gcx.upgrade() {
                super::event_state::retire_session(&gcx, &self.config_path, id);
                super::mcp_interactions::cancel_mcp_interactions_for_config(
                    &gcx,
                    &self.config_path,
                );
            }
        }
        if matches!(self.native_status, NativeMcpStatusPublisher::Active(_)) {
            self.native_status = NativeMcpStatusPublisher::Retired;
        }
    }

    pub(super) fn accepts_status_epoch(&self, epoch: u64) -> bool {
        self.lifecycle_epoch == epoch
            && !matches!(self.native_status, NativeMcpStatusPublisher::Retired)
    }

    pub(super) fn allows_unscoped_transport_auth(&self) -> bool {
        matches!(self.native_status, NativeMcpStatusPublisher::Detached)
    }

    pub(crate) fn subscribe_native_status(&self) -> Option<watch::Receiver<NativeMcpStatus>> {
        match &self.native_status {
            NativeMcpStatusPublisher::Active(tx) => Some(tx.subscribe()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn test_status_receiver(&self) -> Option<watch::Receiver<NativeMcpStatus>> {
        self.subscribe_native_status()
    }

    pub fn detached(config_path: &str) -> Self {
        let debug_name = config_path;
        SessionMCP {
            debug_name: debug_name.to_string(),
            config_path: config_path.to_string(),
            launched_cfg: serde_json::Value::Null,
            mcp_client: None,
            mcp_tools: Vec::new(),
            mcp_resources: Vec::new(),
            mcp_prompts: Vec::new(),
            server_info: None,
            startup_task_handles: None,
            health_task_handle: None,
            recovery_task: None,
            lifecycle_epoch: 0,
            native_status: NativeMcpStatusPublisher::Detached,
            callback_peer: Weak::new(),
            event_owner: None,
            logs: Arc::new(AMutex::new(Vec::new())),
            stderr_file_path: None,
            stderr_cursor: Arc::new(AMutex::new(0)),
            connection_status: MCPConnectionStatus::Disconnected,
            last_successful_connection: None,
            metrics: super::mcp_metrics::new_shared_metrics(),
            auth_manager: None,
            auth_status: MCPAuthStatus::NotApplicable,
            auth_status_observation: 0,
            oauth_refresh_task_handle: None,
            oauth_probe: None,
            sampling_session_approved: false,
            active_progress: Vec::new(),
            last_logged_status: None,
        }
    }
}
