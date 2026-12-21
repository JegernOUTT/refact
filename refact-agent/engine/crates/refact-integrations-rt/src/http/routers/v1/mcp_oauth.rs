use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Response, StatusCode};
use axum::{Extension, Router};
use hyper::Body;
use refact_providers::litellm::MCP_OAUTH_CALLBACK_PATH;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::custom_error::ScratchError;
use crate::integrations::mcp::{event_state, mcp_auth::gateway_oauth};
use crate::integrations::mcp::mcp_auth::{
    MCPAuthSettings, MCPOAuthSessionManager, clear_tokens_from_config,
    ensure_oauth2_pkce_auth_type, load_private_tokens, save_private_tokens, clear_private_tokens,
    validate_native_config,
};

#[derive(Clone, Default)]
pub struct WorkerCallbacks(Arc<parking_lot::Mutex<tokio::task::JoinSet<()>>>);

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn json_response(
    status: StatusCode,
    body: &impl Serialize,
) -> Result<Response<Body>, ScratchError> {
    let json = serde_json::to_string(body).map_err(|e| {
        ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("JSON: {}", e))
    })?;
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(json))
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response build failed: {}", e),
            )
        })
}

fn html_response(
    title: &str,
    heading: &str,
    heading_color: &str,
    message: &str,
) -> Result<Response<Body>, ScratchError> {
    let html = format!(
        r#"<!DOCTYPE html>
<html><head><title>{title}</title></head>
<body style="font-family: system-ui; display: flex; justify-content: center; align-items: center; height: 100vh; margin: 0; background: #1a1a2e; color: #e0e0e0;">
<div style="text-align: center;">
<h1 style="color: {heading_color};">{heading}</h1>
<p>{message}</p>
</div>
</body></html>"#,
        title = html_escape(title),
        heading = html_escape(heading),
        heading_color = heading_color,
        message = html_escape(message),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/html")
        .header(
            "Content-Security-Policy",
            "default-src 'none'; style-src 'unsafe-inline'",
        )
        .body(Body::from(html))
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response build failed: {}", e),
            )
        })
}

fn reject_path_traversal(config_path: &str) -> Result<(), ScratchError> {
    if config_path.contains("..") {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid config_path: path traversal not allowed".to_string(),
        ));
    }
    Ok(())
}

async fn validate_mcp_config_path(
    gcx: &Arc<GlobalContext>,
    config_path: &str,
) -> Result<String, ScratchError> {
    reject_path_traversal(config_path)?;
    if !event_state::path_is_admitted(gcx, config_path) {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            "MCP config not found".into(),
        ));
    }
    let integration_sessions = gcx.integration_sessions.clone();
    let session = integration_sessions.lock().await.get(config_path).cloned();
    let exists = if let Some(session) = session {
        session
            .lock()
            .await
            .as_any_mut()
            .is::<crate::integrations::mcp::session_mcp::SessionMCP>()
    } else {
        false
    };
    if !exists {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("No active MCP session for config: {}", config_path),
        ));
    }
    Ok(config_path.to_string())
}

async fn persist_native_tokens(
    gcx: &Arc<GlobalContext>,
    config_path: &str,
    session_id: &str,
    tokens: &crate::integrations::mcp::mcp_auth::MCPOAuthTokens,
) -> Result<(), String> {
    let _lifecycle =
        crate::integrations::mcp::integr_mcp_common::mcp_lifecycle_lock(config_path).await;
    if event_state::oauth_flow_path(gcx, session_id).as_deref() != Some(config_path) {
        return Err("OAuth sign-in expired or was cancelled; start again".into());
    }
    event_state::forget_oauth_flows_for_config(gcx, config_path);
    let resource = tokens
        .bound_url
        .as_deref()
        .ok_or("Missing MCP resource binding")?;
    validate_native_config(config_path, resource).await?;
    clear_tokens_from_config(config_path).await?;
    save_private_tokens(&gcx.config_dir, config_path, tokens).await?;
    event_state::oauth_token_changed(gcx, config_path, Some(tokens));
    Ok(())
}

async fn reload_mcp_integration(gcx: Arc<GlobalContext>, config_path: &str) {
    let session = gcx
        .integration_sessions
        .lock()
        .await
        .get(config_path)
        .cloned();
    if let Some(session) = session {
        let mut guard = session.lock().await;
        if let Some(mcp) = guard
            .as_any_mut()
            .downcast_mut::<crate::integrations::mcp::session_mcp::SessionMCP>()
        {
            mcp.launched_cfg = serde_json::Value::Null;
        }
    }
    let config_filename = std::path::Path::new(config_path)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    let _ = crate::integrations::running_integrations::load_integrations(
        gcx,
        &[format!("**/integrations.d/{}", config_filename)],
    )
    .await;
}

#[derive(Deserialize)]
pub struct McpOAuthStartRequest {
    pub config_path: String,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Serialize)]
struct McpOAuthStartResponse {
    session_id: String,
    authorize_url: String,
}

struct LoopbackCallback {
    owner: WorkerCallbacks,
    server: hyper::server::Builder<hyper::server::conn::AddrIncoming>,
}

fn callback_target(
    configured: Option<String>,
    worker: Option<Extension<WorkerCallbacks>>,
    http_port: u16,
) -> Result<(String, Option<LoopbackCallback>), ScratchError> {
    if let Some(url) = configured {
        return Ok((url, None));
    }
    let Some(Extension(owner)) = worker else {
        return Ok((native_callback_url(None, http_port)?, None));
    };
    let server =
        hyper::Server::try_bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).map_err(|e| {
            ScratchError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Bind MCP OAuth loopback callback: {e}"),
            )
        })?;
    let url = native_callback_url(None, server.local_addr().port())?;
    Ok((
        url,
        Some(LoopbackCallback {
            owner,
            server,
        }),
    ))
}

fn register_flow(app: &AppState, id: &str, path: &str, callback: Option<LoopbackCallback>) -> bool {
    let Some(LoopbackCallback {
        owner,
        server,
    }) = callback
    else {
        return event_state::remember_oauth_flow(&app.gcx, id, path, None);
    };
    let stop = app.gcx.shutdown.child_token();
    if !event_state::remember_oauth_flow(&app.gcx, id, path, Some(stop.clone().drop_guard())) {
        return false;
    }
    let host = server.local_addr().to_string();
    let router = Router::new()
        .route(
            MCP_OAUTH_CALLBACK_PATH,
            axum::routing::get(loopback_callback).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .with_state((app.clone(), id.to_string(), host));
    let mut tasks = owner.0.lock();
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            warn!("MCP OAuth callback task: {error}");
        }
    }
    tasks.spawn(async move {
        let server = server
            .http1_only(true)
            .http1_keepalive(false)
            .http1_header_read_timeout(Duration::from_secs(10))
            .serve(router.into_make_service())
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = stop.cancelled() => (),
                    _ = tokio::time::sleep(event_state::OAUTH_FLOW_TTL) => (),
                }
            });
        if let Err(error) = server.await {
            warn!("MCP OAuth callback server: {error}");
        }
    });
    true
}

async fn loopback_callback(
    State((app, id, host)): State<(AppState, String, String)>,
    headers: HeaderMap,
    Query(query): Query<McpOAuthCallbackQuery>,
) -> Result<Response<Body>, ScratchError> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let refused = || ScratchError::new(StatusCode::BAD_REQUEST, "Invalid OAuth callback".into());
    if hosts.next().and_then(|v| v.to_str().ok()) != Some(host.as_str()) || hosts.next().is_some() {
        return Err(refused());
    }
    let state = query.state.as_deref().ok_or_else(refused)?;
    if gateway_oauth::find_session_by_state(state).await.as_deref() != Some(&id)
        && MCPOAuthSessionManager::find_session_id_by_state(state)
            .await
            .as_deref()
            != Some(&id)
    {
        return Err(refused());
    }
    handle_v1_mcp_oauth_callback(State(app), Query(query)).await
}

pub async fn handle_v1_mcp_oauth_start(
    State(app): State<AppState>,
    worker: Option<Extension<WorkerCallbacks>>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    event_state::authorize_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    let req: McpOAuthStartRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    validate_mcp_config_path(&gcx, &req.config_path).await?;
    let managed_identity = gateway_oauth::managed_identity(&req.config_path)
        .await
        .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;

    let http_port = gcx.local_http_port();
    let configured = match managed_identity {
        Some(_) => crate::providers::litellm_mcp::gateway_callback_override(&req.config_path)
            .await
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        None => gcx
            .cmdline
            .mcp_oauth_callback_url
            .as_deref()
            .map(|url| native_callback_url(Some(url), http_port))
            .transpose()?,
    };
    let (redirect_uri, callback) = callback_target(configured, worker, http_port)?;

    let config_content = tokio::fs::read_to_string(&req.config_path)
        .await
        .map_err(|e| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Read config {}: {}", req.config_path, e),
            )
        })?;
    let config_yaml: serde_yaml::Value = serde_yaml::from_str(&config_content).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Parse config: {}", e),
        )
    })?;
    let mcp_url = config_yaml
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Config has no 'url' field; stdio transport does not support OAuth".to_string(),
            )
        })?
        .trim()
        .to_string();

    let probe = {
        let session_opt = {
            let sessions = gcx.integration_sessions.lock().await;
            sessions.get(&req.config_path).cloned()
        };
        match session_opt {
            Some(session_arc) => {
                let mut session_locked = session_arc.lock().await;
                session_locked
                    .as_any_mut()
                    .downcast_mut::<crate::integrations::mcp::session_mcp::SessionMCP>()
                    .and_then(|s| s.oauth_probe.clone())
            }
            None => None,
        }
    };

    let config_auth_type = config_yaml
        .get("auth_type")
        .and_then(|v| v.as_str())
        .unwrap_or("none")
        .to_string();
    if config_auth_type != "oauth2_pkce" {
        ensure_oauth2_pkce_auth_type(&req.config_path)
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        event_state::oauth_login_started(&gcx, &req.config_path);
    }

    if let Some(identity) = managed_identity {
        let config_scopes = serde_yaml::from_value::<MCPAuthSettings>(config_yaml.clone())
            .map(|auth| auth.oauth2_scopes)
            .unwrap_or_default();
        let effective_scopes = if !req.scopes.is_empty() {
            req.scopes.clone()
        } else if !config_scopes.is_empty() {
            config_scopes
        } else {
            probe
                .map(|probe| probe.suggested_scopes)
                .unwrap_or_default()
        };
        gateway_oauth::revalidate_binding(&req.config_path, &identity, &mcp_url)
            .await
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        let (session_id, authorize_url) = gateway_oauth::start_flow(
            &req.config_path,
            &identity,
            &mcp_url,
            &effective_scopes,
            &redirect_uri,
        )
        .await
        .map_err(|e| ScratchError::new(StatusCode::BAD_GATEWAY, e))?;
        if !register_flow(&app, &session_id, &req.config_path, callback) {
            gateway_oauth::cancel(&session_id).await;
            return Err(ScratchError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many OAuth sessions".into(),
            ));
        }
        return json_response(
            StatusCode::OK,
            &McpOAuthStartResponse {
                session_id,
                authorize_url,
            },
        );
    }

    let config_headers = config_yaml
        .get("headers")
        .cloned()
        .map(serde_yaml::from_value::<HashMap<String, String>>)
        .transpose()
        .map_err(|e| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Invalid MCP headers: {e}"),
            )
        })?
        .unwrap_or_default();
    let auth = serde_yaml::from_value::<MCPAuthSettings>(config_yaml).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid MCP OAuth settings: {e}"),
        )
    })?;
    let previous = load_private_tokens(&gcx.config_dir, &req.config_path)
        .await
        .map_err(|error| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let (session_id, authorize_url) = MCPOAuthSessionManager::start_oauth_flow(
        &mcp_url,
        &req.config_path,
        &auth,
        previous.as_ref(),
        &config_headers,
        &req.scopes,
        probe.as_ref(),
        &redirect_uri,
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::BAD_GATEWAY, e))?;

    if !register_flow(&app, &session_id, &req.config_path, callback) {
        MCPOAuthSessionManager::cancel_oauth_flow(&session_id).await;
        return Err(ScratchError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many OAuth sessions".into(),
        ));
    }
    json_response(
        StatusCode::OK,
        &McpOAuthStartResponse {
            session_id,
            authorize_url,
        },
    )
}

fn native_callback_url(
    value: Option<&std::ffi::OsStr>,
    http_port: u16,
) -> Result<String, ScratchError> {
    let Some(value) = value else {
        return Ok(format!(
            "http://127.0.0.1:{http_port}{MCP_OAUTH_CALLBACK_PATH}"
        ));
    };
    let invalid = || {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "REFACT_MCP_OAUTH_CALLBACK_URL must be an HTTPS URL ending in /v1/mcp/oauth/callback"
                .into(),
        )
    };
    let value = value.to_str().ok_or_else(invalid)?;
    let url =
        refact_providers::litellm::validate_mcp_oauth_callback_url(value).map_err(|_| invalid())?;
    if !url.starts_with("https://") {
        return Err(invalid());
    }
    Ok(url)
}

#[derive(Deserialize)]
pub struct McpOAuthExchangeRequest {
    pub session_id: String,
    #[serde(default)]
    pub code: String,
    pub callback_url: Option<String>,
    #[serde(default)]
    pub iss: Option<String>,
}

pub async fn handle_v1_mcp_oauth_exchange(
    State(app): State<AppState>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    event_state::authorize_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    let req: McpOAuthExchangeRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    let path = event_state::oauth_flow_path(&gcx, &req.session_id).ok_or_else(|| {
        ScratchError::new(StatusCode::NOT_FOUND, "No pending OAuth session".into())
    })?;
    validate_mcp_config_path(&gcx, &path).await?;
    let managed = gateway_oauth::has_session(&req.session_id).await;
    let pasted = if let Some(callback_url) = &req.callback_url {
        crate::http::oauth_transport::require_secure_exchange(&headers)?;
        if !req.code.is_empty() || req.iss.is_some() {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Supply a callback URL or a code and issuer, not both".into(),
            ));
        }
        Some(
            if managed {
                gateway_oauth::parse_pending_callback(&req.session_id, callback_url).await
            } else {
                MCPOAuthSessionManager::parse_pending_callback(&req.session_id, callback_url).await
            }
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?,
        )
    } else {
        None
    };
    let (code, issuer) = match &pasted {
        Some(callback) => (callback.code.as_str(), callback.issuer.as_deref()),
        None => (req.code.as_str(), req.iss.as_deref()),
    };
    let exchange_error = |error: String| {
        ScratchError::new(
            StatusCode::BAD_REQUEST,
            if pasted.is_some() {
                "Could not complete this OAuth callback. Start sign-in again.".into()
            } else {
                error
            },
        )
    };
    if managed {
        event_state::forget_oauth_flow(&gcx, &req.session_id);
        let (tokens, config_path) = gateway_oauth::complete_flow(&req.session_id, code, issuer)
            .await
            .map_err(exchange_error)?;
        event_state::oauth_token_changed(&gcx, &config_path, Some(&tokens));
        reload_mcp_integration(gcx, &config_path).await;
        return json_response(StatusCode::OK, &serde_json::json!({"success": true}));
    }

    let (tokens, config_path) =
        MCPOAuthSessionManager::exchange_code(&req.session_id, code, issuer)
            .await
            .map_err(exchange_error)?;

    persist_native_tokens(&gcx, &config_path, &req.session_id, &tokens)
        .await
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Save tokens: {}", e),
            )
        })?;

    reload_mcp_integration(gcx, &config_path).await;

    json_response(StatusCode::OK, &serde_json::json!({"success": true}))
}

const SAFE_OAUTH_ERROR_CODES: &[&str] = &[
    "access_denied",
    "invalid_request",
    "unauthorized_client",
    "unsupported_response_type",
    "invalid_scope",
    "server_error",
    "temporarily_unavailable",
    "login_required",
    "consent_required",
    "interaction_required",
];

fn sanitized_oauth_error_code(err: &str) -> &'static str {
    SAFE_OAUTH_ERROR_CODES
        .iter()
        .copied()
        .find(|code| *code == err)
        .unwrap_or("unknown_error")
}

async fn callback_provider_error(
    gcx: &GlobalContext,
    state: Option<&str>,
    err: &str,
) -> Result<Response<Body>, ScratchError> {
    let code = sanitized_oauth_error_code(err);
    if let Some(state) = state.filter(|state| !state.is_empty()) {
        if let Some(id) = gateway_oauth::find_session_by_state(state).await {
            if event_state::oauth_flow_path(gcx, &id).is_some() {
                event_state::forget_oauth_flow(gcx, &id);
                gateway_oauth::cancel(&id).await;
            }
        } else if let Some(id) = MCPOAuthSessionManager::find_session_id_by_state(state).await {
            if event_state::oauth_flow_path(gcx, &id).is_some() {
                event_state::forget_oauth_flow(gcx, &id);
                MCPOAuthSessionManager::cancel_oauth_flow(&id).await;
            }
        }
    }
    warn!("MCP OAuth sign-in failed at the authorization server ({code})");
    html_response(
        "Authentication Failed",
        "✗ Authentication Failed",
        "#ef4444",
        &format!(
            "The authorization server did not complete sign-in ({code}). Please start the OAuth flow again."
        ),
    )
}

#[derive(Deserialize)]
pub struct McpOAuthCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub iss: Option<String>,
}

pub async fn handle_v1_mcp_oauth_callback(
    State(app): State<AppState>,
    Query(query): Query<McpOAuthCallbackQuery>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    if let Some(err) = &query.error {
        return callback_provider_error(&gcx, query.state.as_deref(), err).await;
    }

    let code = match &query.code {
        Some(c) if !c.is_empty() => c.clone(),
        _ => {
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                "No authorization code received. Please try again.",
            );
        }
    };

    let state = match &query.state {
        Some(s) if !s.is_empty() => s.clone(),
        _ => {
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                "Missing state parameter. Please start the OAuth flow again.",
            );
        }
    };

    let managed_session = gateway_oauth::find_session_by_state(&state).await;
    let session_id = match managed_session
        .clone()
        .or(MCPOAuthSessionManager::find_session_id_by_state(&state).await)
    {
        Some(id) => id,
        None => {
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                "OAuth session expired or not found. Please start the OAuth flow again.",
            );
        }
    };

    let path = event_state::oauth_flow_path(&gcx, &session_id);
    if path.is_none()
        || validate_mcp_config_path(&gcx, path.as_deref().unwrap_or_default())
            .await
            .is_err()
    {
        return html_response(
            "Authentication Failed",
            "✗ Authentication Failed",
            "#ef4444",
            "OAuth session expired or not found. Please start the OAuth flow again.",
        );
    }
    let exchange = if managed_session.is_some() {
        event_state::forget_oauth_flow(&gcx, &session_id);
        gateway_oauth::complete_flow(&session_id, &code, query.iss.as_deref()).await
    } else {
        MCPOAuthSessionManager::exchange_code(&session_id, &code, query.iss.as_deref()).await
    };
    let (tokens, config_path) = match exchange {
        Ok(result) => result,
        Err(e) => {
            warn!("MCP OAuth exchange failed: {}", e);
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                &format!("Token exchange failed: {}", e),
            );
        }
    };

    if managed_session.is_none() {
        if let Err(e) = persist_native_tokens(&gcx, &config_path, &session_id, &tokens).await {
            warn!("MCP OAuth: failed to save tokens: {}", e);
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                "Tokens received but failed to save. Please try again.",
            );
        }
    } else {
        event_state::oauth_token_changed(&gcx, &config_path, Some(&tokens));
    }
    reload_mcp_integration(gcx, &config_path).await;

    html_response(
        "Authentication Successful",
        "✓ Authentication Successful",
        "#4ade80",
        "You can close this window and return to the application.",
    )
}

#[derive(Deserialize)]
pub struct McpOAuthLogoutRequest {
    pub config_path: String,
}

/// Removes stored OAuth tokens of an MCP session (or signs a managed gateway out) and reconnects.
pub async fn mcp_oauth_logout(
    gcx: Arc<GlobalContext>,
    config_path: &str,
) -> Result<(), ScratchError> {
    validate_mcp_config_path(&gcx, config_path).await?;

    let managed = crate::providers::litellm_mcp::logout_gateway(config_path)
        .await
        .map_err(|_| {
            ScratchError::new(
                StatusCode::CONFLICT,
                "Cannot sign out managed MCP session".to_string(),
            )
        })?;
    if !managed {
        let _lifecycle =
            crate::integrations::mcp::integr_mcp_common::mcp_lifecycle_lock(config_path).await;
        event_state::forget_oauth_flows_for_config(&gcx, config_path);
        clear_private_tokens(&gcx.config_dir, config_path)
            .await
            .map_err(|error| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error))?;
        clear_tokens_from_config(config_path).await.map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Clear tokens: {}", e),
            )
        })?;
        event_state::oauth_token_changed(&gcx, config_path, None);
    } else {
        event_state::oauth_token_changed(&gcx, config_path, None);
    }
    reload_mcp_integration(gcx, config_path).await;
    Ok(())
}

pub async fn handle_v1_mcp_oauth_logout(
    State(app): State<AppState>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    event_state::authorize_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    let req: McpOAuthLogoutRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    mcp_oauth_logout(gcx, &req.config_path).await?;

    json_response(StatusCode::OK, &serde_json::json!({"success": true}))
}

#[derive(Deserialize)]
pub struct McpOAuthCancelRequest {
    pub session_id: String,
}

pub async fn handle_v1_mcp_oauth_cancel(
    State(app): State<AppState>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    event_state::authorize_operator(&app, &headers)?;
    let req: McpOAuthCancelRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;
    let cancelled = if event_state::oauth_flow_path(&app.gcx, &req.session_id).is_some() {
        event_state::forget_oauth_flow(&app.gcx, &req.session_id);
        gateway_oauth::cancel(&req.session_id).await
            | MCPOAuthSessionManager::cancel_oauth_flow(&req.session_id).await
    } else {
        false
    };
    json_response(StatusCode::OK, &serde_json::json!({"cancelled": cancelled}))
}

#[derive(Serialize)]
pub struct McpOAuthStatusResponse {
    auth_type: String,
    authenticated: bool,
    expires_at: i64,
    scopes: Vec<String>,
    needs_login: bool,
    oauth_available: bool,
    suggested_scopes: Vec<String>,
}

pub async fn mcp_oauth_status(
    gcx: &Arc<GlobalContext>,
    config_path: &str,
) -> Result<McpOAuthStatusResponse, ScratchError> {
    validate_mcp_config_path(gcx, config_path).await?;

    let config_content = tokio::fs::read_to_string(config_path).await.map_err(|e| {
        ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("Read config {}: {}", config_path, e),
        )
    })?;
    let config_yaml: serde_yaml::Value = serde_yaml::from_str(&config_content).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Parse config: {}", e),
        )
    })?;
    let auth_type = config_yaml
        .get("auth_type")
        .and_then(|v| v.as_str())
        .unwrap_or("none")
        .to_string();
    let config_url = config_yaml
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim);
    let tokens = load_private_tokens(&gcx.config_dir, config_path)
        .await
        .map_err(|error| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let invalid_binding = tokens.as_ref().is_some_and(|tokens| {
        !crate::integrations::mcp::mcp_auth::oauth_token_matches(config_path, config_url, tokens)
    });
    let tokens = tokens.filter(|_| !invalid_binding);
    let (authenticated, expires_at, scopes) = match &tokens {
        Some(t) => {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let authenticated = t.expires_at == 0 || t.expires_at > now_ms;
            (authenticated, t.expires_at, t.scopes.clone())
        }
        None => (false, 0, vec![]),
    };

    let (session_needs_login, probe_oauth_available, probe_scopes) = {
        let session_opt = {
            let sessions = gcx.integration_sessions.lock().await;
            sessions.get(config_path).cloned()
        };
        match session_opt {
            Some(session_arc) => {
                let mut session_locked = session_arc.lock().await;
                match session_locked
                    .as_any_mut()
                    .downcast_mut::<crate::integrations::mcp::session_mcp::SessionMCP>()
                {
                    Some(s) => {
                        let needs = matches!(
                            s.auth_status,
                            crate::integrations::mcp::session_mcp::MCPAuthStatus::NeedsLogin
                                | crate::integrations::mcp::session_mcp::MCPAuthStatus::NeedsReauth
                        );
                        let (avail, pscopes) = match s.oauth_probe.as_ref() {
                            Some(p) => (p.oauth_available, p.suggested_scopes.clone()),
                            None => (false, vec![]),
                        };
                        (needs, avail, pscopes)
                    }
                    None => (false, false, vec![]),
                }
            }
            None => (false, false, vec![]),
        }
    };

    let authenticated = authenticated && !session_needs_login;
    let needs_login =
        invalid_binding || session_needs_login || (auth_type == "oauth2_pkce" && !authenticated);
    let oauth_available = auth_type == "oauth2_pkce" || probe_oauth_available;
    let suggested_scopes = if session_needs_login && !probe_scopes.is_empty() {
        probe_scopes
    } else if !scopes.is_empty() {
        scopes.clone()
    } else {
        probe_scopes
    };

    Ok(McpOAuthStatusResponse {
        auth_type,
        authenticated,
        expires_at,
        scopes,
        needs_login,
        oauth_available,
        suggested_scopes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_callback_is_loopback_by_default_and_requires_https_for_hosted_mode() {
        use std::ffi::OsStr;
        assert_eq!(
            native_callback_url(None, 1234).unwrap(),
            "http://127.0.0.1:1234/v1/mcp/oauth/callback"
        );
        let hosted = "https://refact.example.com/project/v1/mcp/oauth/callback";
        assert_eq!(
            native_callback_url(Some(OsStr::new(hosted)), 1234).unwrap(),
            hosted
        );
        for invalid in [
            "http://refact.example.com/v1/mcp/oauth/callback",
            "http://127.0.0.1:1234/v1/mcp/oauth/callback",
            "https://refact.example.com/v1/other",
            "https://refact.example.com/v1/mcp/oauth/callback?state=x",
            "https://refact.example.com/project/../v1/mcp/oauth/callback",
            "https://user@refact.example.com/v1/mcp/oauth/callback",
        ] {
            assert!(native_callback_url(Some(OsStr::new(invalid)), 1234).is_err());
        }
    }

    async fn body_text(response: Response<Body>) -> String {
        String::from_utf8(
            hyper::body::to_bytes(response.into_body())
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    async fn fake_gateway() -> (
        String,
        tokio_util::task::AbortOnDropHandle<Result<(), hyper::Error>>,
    ) {
        use axum::http::Uri;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let base_for = base.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let base = base_for.clone();
            async move {
                let (status, body) = match uri.path() {
                    "/.well-known/oauth-protected-resource/srv/mcp" => (200, format!(
                        r#"{{"resource":"{base}/srv/mcp","authorization_servers":["{base}"]}}"#
                    )),
                    "/.well-known/oauth-authorization-server" => (200, format!(
                        r#"{{"issuer":"{base}","authorization_endpoint":"https://idp.example/authorize","token_endpoint":"{base}/srv/token","registration_endpoint":"{base}/srv/register","code_challenge_methods_supported":["S256"],"scopes_supported":["mcp"],"authorization_response_iss_parameter_supported":true}}"#
                    )),
                    "/srv/register" => (201, r#"{"client_id":"cid-1"}"#.to_string()),
                    _ => (404, "{}".to_string()),
                };
                axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
        });
        let task = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service()),
        );
        (base, tokio_util::task::AbortOnDropHandle::new(task))
    }

    #[test]
    fn configured_and_standalone_redirects_do_not_open_worker_callbacks() {
        let hosted = "https://refact.example.com/project/v1/mcp/oauth/callback";
        let worker = Some(Extension(WorkerCallbacks::default()));
        let (url, callback) = callback_target(Some(hosted.into()), worker, 1197).unwrap();
        assert_eq!(url, hosted);
        assert!(callback.is_none());
        let (url, callback) = callback_target(None, None, 1197).unwrap();
        assert_eq!(url, "http://127.0.0.1:1197/v1/mcp/oauth/callback");
        assert!(callback.is_none());
    }

    #[tokio::test]
    async fn worker_redirect_only_accepts_its_own_get_callback_and_closes_with_the_flow() {
        let (base, _gateway) = fake_gateway().await;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let file = gcx.config_dir.join("mcp_http_test.yaml");
        let path = file.to_str().unwrap();
        std::fs::write(
            path,
            format!("url: {base}/srv/mcp\nauth_type: oauth2_pkce\n"),
        )
        .unwrap();
        let session: Box<dyn crate::integrations::sessions::IntegrationSession> = Box::new(
            crate::integrations::mcp::session_mcp::SessionMCP::detached(path),
        );
        gcx.integration_sessions
            .lock()
            .await
            .insert(path.into(), Arc::new(tokio::sync::Mutex::new(session)));
        event_state::admit_test_mcp_paths(&gcx, &[path]);
        let worker = WorkerCallbacks::default();
        let start = || async {
            let body = serde_json::json!({"config_path": path});
            let response = handle_v1_mcp_oauth_start(
                State(app.clone()),
                Some(Extension(worker.clone())),
                HeaderMap::new(),
                serde_json::to_vec(&body).unwrap().into(),
            )
            .await
            .unwrap();
            let credentials: serde_json::Value =
                serde_json::from_str(&body_text(response).await).unwrap();
            let auth = url::Url::parse(credentials["authorize_url"].as_str().unwrap()).unwrap();
            let params: HashMap<_, _> = auth.query_pairs().into_owned().collect();
            let redirect = url::Url::parse(&params["redirect_uri"]).unwrap();
            assert_eq!(redirect.scheme(), "http");
            assert_eq!(redirect.host_str(), Some("127.0.0.1"));
            assert_eq!(redirect.path(), "/v1/mcp/oauth/callback");
            assert_ne!(redirect.port().unwrap(), gcx.cmdline.http_port);
            (
                redirect,
                params["state"].clone(),
                credentials["session_id"].as_str().unwrap().to_string(),
            )
        };
        let (redirect, state, id) = start().await;
        let (other, other_state, other_id) = start().await;
        assert_ne!(redirect.port(), other.port());
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("{redirect}?state={state}&error=access_denied");
        for (request, expected) in [
            (client.get(redirect.join("/v1/ping").unwrap()), 404),
            (client.head(&url), 405),
            (client.post(&url), 405),
            (client.get(&url).header("host", "example.test"), 400),
            (
                client.get(format!(
                    "{redirect}?state={other_state}&error=access_denied"
                )),
                400,
            ),
        ] {
            assert_eq!(request.send().await.unwrap().status().as_u16(), expected);
        }
        assert_eq!(
            MCPOAuthSessionManager::find_session_id_by_state(&other_state).await,
            Some(other_id.clone())
        );
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert!(response.text().await.unwrap().contains("(access_denied)"));
        assert!(event_state::oauth_flow_path(&gcx, &id).is_none());
        let cancel = serde_json::json!({"session_id": other_id});
        handle_v1_mcp_oauth_cancel(
            State(app.clone()),
            HeaderMap::new(),
            serde_json::to_vec(&cancel).unwrap().into(),
        )
        .await
        .unwrap();
        let mut tasks = std::mem::take(&mut *worker.0.lock());
        assert_eq!(tasks.len(), 2);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(result) = tasks.join_next().await {
                result.unwrap();
            }
        })
        .await
        .expect("completed and cancelled callback sockets must both close");
        assert!(client.get(redirect).send().await.unwrap_err().is_connect());
        assert!(client.get(other).send().await.unwrap_err().is_connect());
    }

    #[tokio::test]
    async fn test_managed_callback_error_cancels_flow_without_reflection() {
        let (base, _gateway) = fake_gateway().await;
        let resolver: gateway_oauth::HeaderResolver =
            Arc::new(|_url: String| Box::pin(async { Ok(Some(std::collections::HashMap::new())) }));
        let (session_id, auth_url) = gateway_oauth::start_flow_with(
            "/tmp/managed-callback-error.yaml",
            "ident",
            &format!("{base}/srv/mcp"),
            &[],
            "https://refact.example.com/v1/mcp/oauth/callback",
            resolver,
        )
        .await
        .unwrap();
        let state = url::Url::parse(&auth_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .to_string();
        assert!(gateway_oauth::has_session(&session_id).await);

        let gcx = crate::global_context::tests::make_test_gcx().await;
        event_state::admit_test_mcp_paths(&gcx, &["/tmp/managed-callback-error.yaml"]);
        assert!(event_state::remember_oauth_flow(
            &gcx,
            &session_id,
            "/tmp/managed-callback-error.yaml",
            None,
        ));
        let response = callback_provider_error(&gcx, Some(&state), "<script>evil-code</script>")
            .await
            .unwrap();
        let body = body_text(response).await;
        assert!(body.contains("unknown_error"));
        assert!(!body.contains("evil-code") && !body.contains("script&gt;"));
        assert!(!gateway_oauth::has_session(&session_id).await);
        assert!(gateway_oauth::find_session_by_state(&state).await.is_none());
    }

    #[tokio::test]
    async fn managed_callback_and_operator_exchange_reject_wrong_issuer_without_reflection() {
        let (base, _gateway) = fake_gateway().await;
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("operator".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let path = "/tmp/managed-callback-issuer.yaml";
        let session: Box<dyn crate::integrations::sessions::IntegrationSession> = Box::new(
            crate::integrations::mcp::session_mcp::SessionMCP::detached(path),
        );
        gcx.integration_sessions
            .lock()
            .await
            .insert(path.into(), Arc::new(tokio::sync::Mutex::new(session)));
        event_state::admit_test_mcp_paths(&gcx, &[path]);

        let wrong = format!("{base}/private-issuer-marker");
        for browser_callback in [true, false] {
            let resolver: gateway_oauth::HeaderResolver =
                Arc::new(|_| Box::pin(async { Ok(Some(Default::default())) }));
            let (id, auth_url) = gateway_oauth::start_flow_with(
                path,
                "identity",
                &format!("{base}/srv/mcp"),
                &[],
                "https://refact.example.com/v1/mcp/oauth/callback",
                resolver,
            )
            .await
            .unwrap();
            let state = url::Url::parse(&auth_url)
                .unwrap()
                .query_pairs()
                .find(|(name, _)| name == "state")
                .unwrap()
                .1
                .into_owned();
            assert!(event_state::remember_oauth_flow(&gcx, &id, path, None));

            let response = if browser_callback {
                let query = McpOAuthCallbackQuery {
                    code: Some("private-code-marker".into()),
                    state: Some(state.clone()),
                    error: None,
                    iss: Some(wrong.clone()),
                };
                body_text(
                    handle_v1_mcp_oauth_callback(State(app.clone()), Query(query))
                        .await
                        .unwrap(),
                )
                .await
            } else {
                let mut headers = HeaderMap::new();
                headers.insert(header::AUTHORIZATION, "Bearer operator".parse().unwrap());
                let body =
                    serde_json::json!({"session_id":id, "code":"private-code-marker", "iss":wrong});
                let error = handle_v1_mcp_oauth_exchange(
                    State(app.clone()),
                    headers,
                    serde_json::to_vec(&body).unwrap().into(),
                )
                .await
                .unwrap_err();
                assert_eq!(error.status_code, StatusCode::BAD_REQUEST);
                error.message
            };
            assert!(response.contains(
                "OAuth authorization response issuer does not match the authorization server"
            ));
            assert!(!response.contains("private-issuer-marker"));
            assert!(!response.contains("private-code-marker"));
            assert!(!gateway_oauth::has_session(&id).await);
            assert!(gateway_oauth::find_session_by_state(&state).await.is_none());
            assert!(event_state::oauth_flow_path(&gcx, &id).is_none());
        }
    }

    #[tokio::test]
    async fn test_generic_callback_error_shows_only_known_codes() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let body = body_text(
            callback_provider_error(&gcx, Some("unknown-state"), "access_denied")
                .await
                .unwrap(),
        )
        .await;
        assert!(body.contains("(access_denied)"));
        let body = body_text(
            callback_provider_error(&gcx, None, "token=leaked-secret")
                .await
                .unwrap(),
        )
        .await;
        assert!(body.contains("(unknown_error)"));
        assert!(!body.contains("leaked-secret"));
        assert_eq!(sanitized_oauth_error_code("access_denied"), "access_denied");
        assert_eq!(sanitized_oauth_error_code("ACCESS_DENIED"), "unknown_error");
    }

    #[test]
    fn test_html_escape_script_tags() {
        let result = html_escape("<script>alert('xss')</script>");
        assert_eq!(
            result,
            "&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"
        );
        assert!(!result.contains('<'));
        assert!(!result.contains('>'));
        assert!(!result.contains('\''));
    }

    #[test]
    fn test_html_response_contains_csp_header() {
        let response = html_response("Title", "Heading", "#4ade80", "Message").unwrap();
        let csp = response.headers().get("Content-Security-Policy").unwrap();
        let csp_str = csp.to_str().unwrap();
        assert!(csp_str.contains("default-src 'none'"));
        assert!(csp_str.contains("style-src 'unsafe-inline'"));
    }

    #[test]
    fn test_config_path_traversal_rejected() {
        assert!(reject_path_traversal("../../etc/passwd").is_err());
        assert!(reject_path_traversal("/tmp/../etc/passwd").is_err());
        assert!(reject_path_traversal("foo/../bar").is_err());
        assert!(reject_path_traversal("/safe/path/config.yaml").is_ok());
        assert!(reject_path_traversal(
            "/home/user/.config/refact/integrations.d/mcp_http_myserver.yaml"
        )
        .is_ok());
    }

    #[tokio::test]
    async fn test_exchange_code_rejects_unknown_session_id() {
        use crate::integrations::mcp::mcp_auth::MCPOAuthSessionManager;
        let result =
            MCPOAuthSessionManager::exchange_code("unknown-session-id-12345", "some_code", None)
                .await;
        assert!(result.is_err(), "exchange with unknown session should fail");
        assert!(
            result.unwrap_err().contains("No pending OAuth session"),
            "should say session not found"
        );
    }
}
