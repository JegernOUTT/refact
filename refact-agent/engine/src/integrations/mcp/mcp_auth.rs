use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AMutex;
use tracing::warn;
use uuid::Uuid;

#[cfg(test)]
use oauth2::{StandardTokenResponse, basic::BasicTokenType};
#[cfg(test)]
use rmcp::transport::auth::VendorExtraTokenFields;
use crate::integrations::sessions::IntegrationSession;

/// Managed LiteLLM gateway OAuth (credential-scoped broker flow). Declared here so the
/// module tree in `mcp/mod.rs` stays untouched.
#[path = "gateway_oauth.rs"]
pub mod gateway_oauth;

mod native_discovery;
mod native_protocol;

pub fn deserialize_string_list<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<String>, D::Error> {
    use serde::de::Deserialize;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ScopesValue {
        List(Vec<String>),
        Str(String),
    }
    let value = ScopesValue::deserialize(d)?;
    match value {
        ScopesValue::List(v) => Ok(v),
        ScopesValue::Str(s) => {
            if s.is_empty() {
                Ok(vec![])
            } else {
                Ok(s.split(|c: char| c == ',' || c == ' ')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    #[default]
    None,
    Bearer,
    #[serde(alias = "oauth2")]
    Oauth2ClientCredentials,
    Oauth2Pkce,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, PartialEq)]
pub struct MCPAuthSettings {
    #[serde(default)]
    pub auth_type: AuthType,
    #[serde(default)]
    pub bearer_token: String,
    #[serde(default)]
    pub oauth2_client_id: String,
    #[serde(default)]
    pub oauth2_client_secret: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub oauth2_client_metadata_url: String,
    #[serde(default)]
    pub oauth2_token_url: String,
    #[serde(default, deserialize_with = "deserialize_string_list")]
    pub oauth2_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_tokens: Option<MCPOAuthTokens>,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug, PartialEq)]
pub struct MCPOAuthTokens {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Native credentials are only usable for the original resource and issuer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata_url: Option<String>,
}

pub(crate) async fn load_private_tokens(
    host_root: &std::path::Path,
    config_path: &str,
) -> Result<Option<MCPOAuthTokens>, String> {
    let path = tokio::fs::canonicalize(config_path).await.map_err(|e| format!("Cannot resolve MCP configuration: {e}"))?;
    super::oauth_token_store::load(host_root, &path).await.map_err(|e| format!("Cannot read private MCP OAuth credentials: {e}"))
}

pub(crate) async fn save_private_tokens(
    host_root: &std::path::Path,
    config_path: &str,
    tokens: &MCPOAuthTokens,
) -> Result<(), String> {
    let path = tokio::fs::canonicalize(config_path).await.map_err(|e| format!("Cannot resolve MCP configuration: {e}"))?;
    super::oauth_token_store::save(host_root, &path, tokens).await.map_err(|e| format!("Cannot write private MCP OAuth credentials: {e}"))
}

pub(crate) async fn clear_private_tokens(
    host_root: &std::path::Path,
    config_path: &str,
) -> Result<(), String> {
    let path = tokio::fs::canonicalize(config_path).await.map_err(|e| format!("Cannot resolve MCP configuration: {e}"))?;
    super::oauth_token_store::clear(host_root, &path).await.map_err(|e| format!("Cannot clear private MCP OAuth credentials: {e}"))
}

#[cfg(test)]
pub async fn save_tokens_to_config(
    config_path: &str,
    tokens: &MCPOAuthTokens,
) -> Result<(), String> {
    let path = PathBuf::from(config_path);
    let existing = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("Failed to read config {}: {}", config_path, e))?;
    let mut mapping: serde_yaml::Mapping = serde_yaml::from_str(&existing)
        .map_err(|e| format!("Failed to parse config YAML {}: {}", config_path, e))?;
    let tokens_value =
        serde_yaml::to_value(tokens).map_err(|e| format!("serialize tokens: {}", e))?;
    mapping.insert(
        serde_yaml::Value::String("oauth_tokens".to_string()),
        tokens_value,
    );
    let yaml_str = serde_yaml::to_string(&serde_yaml::Value::Mapping(mapping))
        .map_err(|e| format!("serialize yaml: {}", e))?;
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &yaml_str)
        .await
        .map_err(|e| format!("write {:?}: {}", tmp, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
    }
    #[cfg(target_os = "windows")]
    if path.exists() {
        tokio::fs::remove_file(&path)
            .await
            .map_err(|e| format!("remove {:?}: {}", path, e))?;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| format!("rename {:?} -> {:?}: {}", tmp, path, e))?;
    Ok(())
}

pub async fn load_tokens_from_config(config_path: &str) -> Option<MCPOAuthTokens> {
    let content = tokio::fs::read_to_string(config_path).await.ok()?;
    let value: serde_yaml::Value = serde_yaml::from_str(&content).ok()?;
    let tokens_value = value.get("oauth_tokens")?;
    serde_yaml::from_value(tokens_value.clone()).ok()
}

pub async fn clear_tokens_from_config(config_path: &str) -> Result<(), String> {
    let path = PathBuf::from(config_path);
    let existing = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("Failed to read config {}: {}", config_path, e))?;
    let mut mapping: serde_yaml::Mapping = serde_yaml::from_str(&existing)
        .map_err(|e| format!("Failed to parse config YAML {}: {}", config_path, e))?;
    if mapping.remove(serde_yaml::Value::String("oauth_tokens".to_string())).is_none() {
        return Ok(());
    }
    let yaml_str = serde_yaml::to_string(&serde_yaml::Value::Mapping(mapping))
        .map_err(|e| format!("serialize yaml: {}", e))?;
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &yaml_str)
        .await
        .map_err(|e| format!("write {:?}: {}", tmp, e))?;
    #[cfg(target_os = "windows")]
    if path.exists() {
        tokio::fs::remove_file(&path)
            .await
            .map_err(|e| format!("remove {:?}: {}", path, e))?;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| format!("rename {:?} -> {:?}: {}", tmp, path, e))?;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WwwAuthenticateInfo {
    pub scheme: String,
    pub realm: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
    pub resource_metadata: Option<String>,
}

fn find_bearer_challenge(header_value: &str) -> Option<&str> {
    let lower = header_value.to_lowercase();
    let bytes = lower.as_bytes();
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find("bearer") {
        let abs = idx + pos;
        let end = abs + "bearer".len();
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return Some(&header_value[abs..]);
        }
        idx = end;
    }
    None
}

pub fn parse_www_authenticate(header_value: &str) -> Option<WwwAuthenticateInfo> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, params_str) = match trimmed.split_once(char::is_whitespace) {
        Some((s, rest)) => (s.to_string(), rest.trim()),
        None => (trimmed.to_string(), ""),
    };
    let mut info = WwwAuthenticateInfo {
        scheme,
        ..Default::default()
    };

    let mut rest = params_str;
    while !rest.is_empty() {
        let eq = match rest.find('=') {
            Some(i) => i,
            None => break,
        };
        let key = rest[..eq]
            .trim_matches(|c: char| c == ',' || c.is_whitespace())
            .to_lowercase();
        rest = rest[eq + 1..].trim_start();
        let value: String;
        if rest.starts_with('"') {
            let mut out = String::new();
            let mut chars = rest[1..].char_indices();
            let mut consumed = rest.len();
            let mut escaped = false;
            for (i, c) in &mut chars {
                if escaped {
                    out.push(c);
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    consumed = i + 2;
                    break;
                } else {
                    out.push(c);
                }
            }
            value = out;
            rest = rest
                .get(consumed..)
                .unwrap_or("")
                .trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = rest.get(end + 1..).unwrap_or("").trim_start();
        }
        match key.as_str() {
            "realm" => info.realm = Some(value),
            "scope" => info.scope = Some(value),
            "error" => info.error = Some(value),
            "error_description" => info.error_description = Some(value),
            "resource_metadata" => info.resource_metadata = Some(value),
            _ => {}
        }
    }
    Some(info)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MCPAuthProbeResult {
    pub needs_auth: bool,
    pub oauth_available: bool,
    #[serde(default)]
    pub suggested_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub www_authenticate: Option<WwwAuthenticateInfo>,
    /// HTTP status of the probe request, for callers that need to distinguish
    /// a healthy server from a reachable-but-broken endpoint (404/500/...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_error: Option<String>,
}

impl MCPAuthProbeResult {
    pub fn failure_message(&self) -> String {
        match self.discovery_error.as_deref() {
            Some(error) => format!(
                "Server requires authentication (HTTP 401/403); OAuth discovery failed: {error}"
            ),
            None => "Server requires authentication (HTTP 401/403); OAuth is not advertised — configure a bearer token".to_string(),
        }
    }
}

async fn raw_mcp_auth_probe(
    url: &str,
    headers: &HashMap<String, String>,
    auth: &MCPAuthSettings,
) -> Result<(reqwest::StatusCode, Option<WwwAuthenticateInfo>), String> {
    let mut effective_headers = headers.clone();
    if auth.auth_type == AuthType::Bearer && !auth.bearer_token.is_empty() {
        effective_headers.insert(
            "Authorization".to_string(),
            format!("Bearer {}", auth.bearer_token),
        );
    }
    let mut header_map = reqwest::header::HeaderMap::new();
    for (k, v) in &effective_headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            header_map.insert(name, value);
        }
    }
    header_map.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
    );
    header_map.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    let client = reqwest::Client::builder()
        .default_headers(header_map)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("build probe client: {}", e))?;

    let initialize_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "refact-auth-probe", "version": "0.1"}
        }
    });
    let response = client
        .post(url)
        .json(&initialize_body)
        .send()
        .await
        .map_err(|e| format!("probe request to {}: {}", url, e))?;

    let status = response.status();
    let mut challenge = response_challenge(response.headers());
    // A legacy SSE endpoint might only advertise its challenge on the GET.
    if status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        || (is_auth_challenge(status) && native_discovery::bearer_challenge(challenge.as_ref()).is_none())
    {
        drop(response);
        if let Ok(response) = client.get(url).header(reqwest::header::ACCEPT, "text/event-stream").send().await {
            if is_auth_challenge(response.status()) {
                return Ok((response.status(), response_challenge(response.headers()).or(challenge)));
            }
        }
    }
    Ok((status, challenge.take()))
}

fn is_auth_challenge(status: reqwest::StatusCode) -> bool {
    matches!(status, reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN)
}

fn response_challenge(headers: &reqwest::header::HeaderMap) -> Option<WwwAuthenticateInfo> {
    let values = headers.get_all(reqwest::header::WWW_AUTHENTICATE);
    let lines = || values.iter().filter_map(|value| value.to_str().ok());
    lines()
        .filter_map(find_bearer_challenge)
        .filter_map(parse_www_authenticate)
        .max_by_key(|challenge| (
            challenge.resource_metadata.is_some(),
            challenge.scope.is_some(),
        ))
        .or_else(|| lines().find_map(parse_www_authenticate))
}

pub async fn probe_mcp_auth(
    url: &str,
    headers: &HashMap<String, String>,
    auth: &MCPAuthSettings,
) -> Result<MCPAuthProbeResult, String> {
    let (status, www_authenticate) = raw_mcp_auth_probe(url, headers, auth).await?;
    let needs_auth = is_auth_challenge(status);
    let mut result = MCPAuthProbeResult {
        needs_auth,
        http_status: Some(status.as_u16()),
        www_authenticate,
        ..Default::default()
    };
    if needs_auth {
        let challenge = native_discovery::bearer_challenge(result.www_authenticate.as_ref());
        result.suggested_scopes = native_discovery::challenge_scopes(challenge);
        let metadata_url = challenge.and_then(|c| c.resource_metadata.as_deref());
        match tokio::time::timeout(Duration::from_secs(10), native_discovery::discover(url, metadata_url, None)).await {
            Ok(Ok(discovery)) => {
                result.oauth_available = true;
                if result.suggested_scopes.is_empty() {
                    result.suggested_scopes = discovery.suggested_scopes();
                }
            }
            Ok(Err(error)) => result.discovery_error = Some(error),
            Err(_) => result.discovery_error = Some("MCP OAuth discovery timed out".into()),
        }
    }
    Ok(result)
}

pub async fn ensure_oauth2_pkce_auth_type(config_path: &str) -> Result<bool, String> {
    let path = PathBuf::from(config_path);
    let existing = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("Failed to read config {}: {}", config_path, e))?;
    let mapping: serde_yaml::Mapping = serde_yaml::from_str(&existing)
        .map_err(|e| format!("Failed to parse config YAML {}: {}", config_path, e))?;
    let auth_type_key = serde_yaml::Value::String("auth_type".to_string());
    let current = mapping
        .get(&auth_type_key)
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    if current == "oauth2_pkce" {
        return Ok(false);
    }

    // Line-level edit to preserve comments (e.g. marketplace markers) and formatting.
    let mut lines: Vec<String> = existing.lines().map(|l| l.to_string()).collect();
    let mut replaced = false;
    for line in lines.iter_mut() {
        if line.starts_with("auth_type:") {
            *line = "auth_type: oauth2_pkce".to_string();
            replaced = true;
            break;
        }
    }
    if !replaced {
        lines.push("auth_type: oauth2_pkce".to_string());
    }
    let mut yaml_str = lines.join("\n");
    if existing.ends_with('\n') || !replaced {
        yaml_str.push('\n');
    }
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &yaml_str)
        .await
        .map_err(|e| format!("write {:?}: {}", tmp, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
    }
    #[cfg(target_os = "windows")]
    if path.exists() {
        tokio::fs::remove_file(&path)
            .await
            .map_err(|e| format!("remove {:?}: {}", path, e))?;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| format!("rename {:?} -> {:?}: {}", tmp, path, e))?;
    Ok(true)
}

struct TokenState {
    access_token: String,
    expires_at: Option<Instant>,
}

pub struct MCPTokenManager {
    settings: MCPAuthSettings,
    resource: Option<String>,
    token_cache: Arc<AMutex<Option<TokenState>>>,
}

impl MCPTokenManager {
    pub fn new(settings: MCPAuthSettings) -> Self {
        Self {
            settings,
            resource: None,
            token_cache: Arc::new(AMutex::new(None)),
        }
    }

    pub(crate) fn for_resource(settings: MCPAuthSettings, resource: &str) -> Self {
        Self { resource: Some(resource.to_string()), ..Self::new(settings) }
    }

    pub async fn get_token(&self) -> Result<String, String> {
        match self.settings.auth_type {
            AuthType::None => Err("No auth configured".to_string()),
            AuthType::Bearer => {
                if self.settings.bearer_token.is_empty() {
                    return Err("Bearer token is empty".to_string());
                }
                Ok(self.settings.bearer_token.clone())
            }
            AuthType::Oauth2ClientCredentials => self.get_oauth2_token().await,
            AuthType::Oauth2Pkce => {
                if let Some(tokens) = &self.settings.oauth_tokens {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64;
                    if tokens.expires_at > 0 && tokens.expires_at > now_ms + 30_000 {
                        return Ok(tokens.access_token.clone());
                    }
                }
                Err("OAuth2 PKCE token expired or not set; re-authentication required".to_string())
            }
        }
    }

    async fn get_oauth2_token(&self) -> Result<String, String> {
        let mut cache = self.token_cache.lock().await;
        if let Some(state) = cache.as_ref().filter(|state| {
            state.expires_at.is_some_and(|expiry| expiry > Instant::now())
        }) {
            return Ok(state.access_token.clone());
        }

        if self.settings.oauth2_token_url.is_empty() {
            return Err("oauth2_token_url is empty".to_string());
        }
        if self.settings.oauth2_client_id.is_empty() {
            return Err("oauth2_client_id is empty".to_string());
        }

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {}", e))?;
        let mut params = vec![
            ("grant_type", "client_credentials".to_string()),
            ("client_id", self.settings.oauth2_client_id.clone()),
            ("client_secret", self.settings.oauth2_client_secret.clone()),
        ];
        if !self.settings.oauth2_scopes.is_empty() {
            params.push(("scope", self.settings.oauth2_scopes.join(" ")));
        }
        if let Some(resource) = &self.resource {
            params.push(("resource", resource.clone()));
        }

        let requested_at = Instant::now();
        let resp = client
            .post(&self.settings.oauth2_token_url)
            .form(&params)
            .send()
            .await
            .map_err(|e| format!("OAuth2 token request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "OAuth2 token endpoint returned HTTP {}",
                resp.status()
            ));
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse OAuth2 response: {}", e))?;

        let access_token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "OAuth2 response missing access_token".to_string())?
            .to_string();

        let expires_at = body
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .and_then(|secs| requested_at.checked_add(Duration::from_secs(secs)));

        *cache = Some(TokenState {
            access_token: access_token.clone(),
            expires_at,
        });

        Ok(access_token)
    }

    pub async fn apply_auth(&self, headers: &mut HashMap<String, String>) -> Result<(), String> {
        match self.settings.auth_type {
            AuthType::None => Ok(()),
            AuthType::Bearer | AuthType::Oauth2ClientCredentials | AuthType::Oauth2Pkce => {
                let token = self.get_token().await?;
                headers.insert("Authorization".to_string(), format!("Bearer {}", token));
                Ok(())
            }
        }
    }
}

#[cfg(test)]
fn reconstruct_token_response(
    tokens: &MCPOAuthTokens,
) -> Result<StandardTokenResponse<VendorExtraTokenFields, BasicTokenType>, String> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    let mut token_json = serde_json::json!({
        "access_token": tokens.access_token,
        "token_type": "Bearer",
    });
    if !tokens.refresh_token.is_empty() {
        token_json["refresh_token"] = serde_json::Value::String(tokens.refresh_token.clone());
    }
    if tokens.expires_at > 0 {
        let remaining_ms = tokens.expires_at - now_ms;
        let expires_in_secs = if remaining_ms <= 0 {
            0i64
        } else {
            (remaining_ms + 999) / 1000
        };
        token_json["expires_in"] = serde_json::Value::Number(expires_in_secs.into());
    }
    serde_json::from_value(token_json)
        .map_err(|e| format!("Failed to reconstruct token response: {}", e))
}

pub(crate) async fn validate_native_config(config_path: &str, resource: &str) -> Result<(), String> {
    if gateway_oauth::managed_identity(config_path).await?.is_some() {
        return Err("MCP configuration now belongs to a managed gateway; restart sign-in".into());
    }
    let config = tokio::fs::read_to_string(config_path).await.map_err(|_| "Could not read the MCP configuration".to_string())?;
    let config: serde_yaml::Value = serde_yaml::from_str(&config).map_err(|_| "Could not parse the MCP configuration".to_string())?;
    if config.get("url").and_then(|value| value.as_str()).map(str::trim) != Some(resource) {
        return Err("MCP configuration no longer points at this OAuth resource; restart sign-in".into());
    }
    Ok(())
}

pub(crate) struct NativeOAuthTokenProvider {
    config_path: String,
    host_root: PathBuf,
    resource: String,
    tokens: AMutex<MCPOAuthTokens>,
}

impl NativeOAuthTokenProvider {
    pub(crate) async fn restore(mcp_url: &str, config_path: &str, host_root: &std::path::Path, tokens: MCPOAuthTokens) -> Result<Self, String> {
        if tokens.bound_url.as_deref() != Some(mcp_url) {
            return Err("Stored OAuth credentials are not bound to the configured MCP resource; re-authentication required".into());
        }
        validate_native_config(config_path, mcp_url).await?;
        Self::discover_bound(mcp_url, &tokens).await?;
        let _lifecycle = super::integr_mcp_common::mcp_lifecycle_lock(config_path).await;
        validate_native_config(config_path, mcp_url).await?;
        match load_private_tokens(host_root, config_path).await? {
            Some(current) if current == tokens => {},
            None if load_tokens_from_config(config_path).await.as_ref() == Some(&tokens) => {
                save_private_tokens(host_root, config_path, &tokens).await?;
                clear_tokens_from_config(config_path).await?;
            }
            _ => return Err("MCP credentials changed during restore; re-authentication required".into()),
        }
        Ok(Self { config_path: config_path.to_string(), host_root: host_root.to_path_buf(), resource: mcp_url.to_string(), tokens: AMutex::new(tokens) })
    }

    async fn discover_bound(resource: &str, tokens: &MCPOAuthTokens) -> Result<native_discovery::Discovery, String> {
        let issuer = tokens.bound_issuer.as_deref().filter(|issuer| !issuer.is_empty())
            .ok_or("Stored OAuth credentials have no issuer binding; re-authentication required")?;
        tokio::time::timeout(
            Duration::from_secs(10),
            native_discovery::discover(resource, tokens.resource_metadata_url.as_deref(), Some(issuer)),
        ).await.map_err(|_| "MCP OAuth discovery timed out".to_string())?
    }

    pub(crate) async fn get_token(&self) -> Result<String, String> {
        let mut tokens = self.tokens.lock().await;
        if is_token_expired(&tokens) {
            self.refresh(&mut tokens).await?;
        }
        Ok(tokens.access_token.clone())
    }

    async fn refresh(&self, tokens: &mut MCPOAuthTokens) -> Result<(), String> {
        if tokens.refresh_token.is_empty() {
            return Err("No refresh token; re-authentication required".into());
        }
        validate_native_config(&self.config_path, &self.resource).await?;
        if load_private_tokens(&self.host_root, &self.config_path).await?.as_ref() != Some(&*tokens) {
            return Err("Stored OAuth credentials changed; re-authentication required".into());
        }
        let discovery = Self::discover_bound(&self.resource, tokens).await?;
        let credentials = native_protocol::ClientCredentials {
            client_id: tokens.client_id.clone(),
            client_secret: tokens.client_secret.clone(),
        };
        let response = native_protocol::token_request(
            &discovery,
            &credentials,
            vec![("grant_type", "refresh_token"), ("refresh_token", &tokens.refresh_token)],
            "MCP OAuth refresh",
        ).await?;
        let _lifecycle = super::integr_mcp_common::mcp_lifecycle_lock(&self.config_path).await;
        validate_native_config(&self.config_path, &self.resource).await?;
        if load_private_tokens(&self.host_root, &self.config_path).await?.as_ref() != Some(&*tokens) {
            return Err("Stored OAuth credentials changed; re-authentication required".into());
        }
        let refreshed = native_tokens_from_response(tokens.clone(), response);
        save_private_tokens(&self.host_root, &self.config_path, &refreshed).await?;
        *tokens = refreshed;
        Ok(())
    }
}

const REFRESH_BEFORE_EXPIRY_MS: i64 = 5 * 60 * 1000;
const REFRESH_RETRY_BASE_SECS: u64 = 60;
const REFRESH_RETRY_MAX_SECS: u64 = REFRESH_BEFORE_EXPIRY_MS as u64 / 1000;

pub(crate) fn is_permanent_oauth_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
        "invalid_token",
        "revoked",
    ]
    .iter()
    .any(|code| lower.contains(code))
}

pub(crate) fn needs_refresh_at(expires_at_ms: i64, now_ms: i64) -> bool {
    if expires_at_ms <= 0 {
        return false;
    }
    expires_at_ms - now_ms < REFRESH_BEFORE_EXPIRY_MS
}

pub(crate) fn is_token_expired(tokens: &MCPOAuthTokens) -> bool {
    if tokens.expires_at <= 0 {
        return false;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    tokens.expires_at <= now_ms
}

pub fn needs_refresh(tokens: &MCPOAuthTokens) -> bool {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    needs_refresh_at(tokens.expires_at, now_ms)
}

fn native_tokens_from_response(mut tokens: MCPOAuthTokens, response: native_protocol::TokenResponse) -> MCPOAuthTokens {
    tokens.access_token = response.access_token;
    if let Some(refresh) = response.refresh_token.filter(|value| !value.is_empty()) {
        tokens.refresh_token = refresh;
    }
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    tokens.expires_at = response.expires_in.map(|secs| {
        now_ms.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000))
    }).unwrap_or_default();
    if let Some(scope) = response.scope.filter(|scope| !scope.trim().is_empty()) {
        tokens.scopes = scope.split_whitespace().map(str::to_string).collect();
    }
    tokens
}

pub(super) async fn mcp_oauth_refresh_task(
    session_arc: Arc<AMutex<Box<dyn IntegrationSession>>>,
    config_path: String,
    epoch: u64,
    auth_manager: Arc<NativeOAuthTokenProvider>,
) {
    use super::session_mcp::{MCPAuthStatus, SessionMCP};

    let is_current = |mcp: &SessionMCP| {
        mcp.accepts_status_epoch(epoch)
            && mcp.auth_manager.as_ref().is_some_and(|current| Arc::ptr_eq(current, &auth_manager))
    };
    let mut delay = REFRESH_RETRY_BASE_SECS;
    loop {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        let mut tokens = auth_manager.tokens.lock().await;
        if !needs_refresh(&tokens) {
            continue;
        }
        let observation = {
            let mut session = session_arc.lock().await;
            let Some(mcp) = session.as_any_mut().downcast_mut::<SessionMCP>().filter(|mcp| is_current(mcp)) else {
                return;
            };
            if matches!(mcp.auth_status, MCPAuthStatus::NeedsLogin | MCPAuthStatus::NeedsReauth) {
                continue;
            }
            let observation = mcp.auth_status_observation();
            mcp.set_refresh_auth_status(epoch, observation, MCPAuthStatus::Refreshing)
        };
        let Some(observation) = observation else { continue; };
        let result = auth_manager.refresh(&mut tokens).await;
        let mut session = session_arc.lock().await;
        let Some(mcp) = session.as_any_mut().downcast_mut::<SessionMCP>().filter(|mcp| is_current(mcp)) else {
            return;
        };
        if mcp.auth_status_observation() != observation {
            continue;
        }
        let status = match result {
            Ok(()) => {
                delay = REFRESH_RETRY_BASE_SECS;
                mcp.publish_refreshed_oauth(&tokens);
                MCPAuthStatus::Authenticated
            }
            Err(error) => {
                warn!("MCP OAuth refresh failed for {}: {}", config_path, error);
                delay = (delay * 2).min(REFRESH_RETRY_MAX_SECS);
                if is_permanent_oauth_error(&error) || error.contains("re-authentication required") {
                    MCPAuthStatus::NeedsReauth
                } else if !is_token_expired(&tokens) {
                    MCPAuthStatus::Authenticated
                } else {
                    MCPAuthStatus::Error(error)
                }
            }
        };
        mcp.set_refresh_auth_status(epoch, observation, status);
    }
}

struct PendingOAuthSession {
    discovery: native_discovery::Discovery,
    credentials: native_protocol::ClientCredentials,
    pkce_verifier: String,
    redirect_uri: String,
    config_path: String,
    mcp_url: String,
    created_at: SystemTime,
    state_param: String,
    scopes: Vec<String>,
}

static PENDING_SESSIONS: OnceLock<AMutex<HashMap<String, PendingOAuthSession>>> = OnceLock::new();
static STATE_INDEX: OnceLock<AMutex<HashMap<String, String>>> = OnceLock::new();
const PENDING_OAUTH_TTL: Duration = Duration::from_secs(600);

fn pending_sessions() -> &'static AMutex<HashMap<String, PendingOAuthSession>> {
    PENDING_SESSIONS.get_or_init(|| AMutex::new(HashMap::new()))
}

fn state_index() -> &'static AMutex<HashMap<String, String>> {
    STATE_INDEX.get_or_init(|| AMutex::new(HashMap::new()))
}

fn validate_callback_issuer(issuer: Option<&str>, expected: &str, required: bool) -> Result<(), String> {
    match issuer {
        Some(issuer) if issuer != expected => Err("OAuth authorization response issuer does not match the authorization server".into()),
        None if required => Err("OAuth authorization response is missing its issuer".into()),
        _ => Ok(()),
    }
}

pub struct MCPOAuthSessionManager;

impl MCPOAuthSessionManager {
    pub(crate) async fn start_oauth_flow(
        mcp_url: &str,
        config_path: &str,
        auth: &MCPAuthSettings,
        headers: &HashMap<String, String>,
        request_scopes: &[String],
        probe: Option<&MCPAuthProbeResult>,
        redirect_uri: &str,
    ) -> Result<(String, String), String> {
        Self::cleanup_expired_sessions().await;
        let cached_challenge = native_discovery::bearer_challenge(probe.and_then(|p| p.www_authenticate.as_ref()));
        let new_challenge = if cached_challenge.is_none() {
            let (status, challenge) = raw_mcp_auth_probe(mcp_url, headers, auth).await?;
            if is_auth_challenge(status) { challenge } else { None }
        } else {
            None
        };
        let challenge = native_discovery::bearer_challenge(new_challenge.as_ref()).or(cached_challenge);
        let previous = auth.oauth_tokens.as_ref().filter(|tokens| tokens.bound_url.as_deref() == Some(mcp_url));
        let metadata_url = challenge.and_then(|c| c.resource_metadata.as_deref())
            .or_else(|| previous.and_then(|t| t.resource_metadata_url.as_deref()));
        let discovery = tokio::time::timeout(Duration::from_secs(10), native_discovery::discover(mcp_url, metadata_url, None))
            .await.map_err(|_| "MCP OAuth discovery timed out".to_string())??;
        let previous = previous.filter(|tokens| tokens.bound_issuer.as_deref() == Some(discovery.issuer.as_str()));
        let mut scopes = native_discovery::challenge_scopes(challenge);
        if scopes.is_empty() {
            scopes = if !request_scopes.is_empty() {
                request_scopes.to_vec()
            } else if !auth.oauth2_scopes.is_empty() {
                auth.oauth2_scopes.clone()
            } else {
                discovery.suggested_scopes()
            };
        }
        if let Some(tokens) = previous {
            for scope in &tokens.scopes {
                if !scopes.contains(scope) {
                    scopes.push(scope.clone());
                }
            }
        }

        let credentials = if !auth.oauth2_client_id.is_empty() {
            native_protocol::ClientCredentials {
                client_id: auth.oauth2_client_id.clone(),
                client_secret: (!auth.oauth2_client_secret.is_empty()).then(|| auth.oauth2_client_secret.clone()),
            }
        } else if !auth.oauth2_client_metadata_url.is_empty() && discovery.supports("client_id_metadata_document_supported") {
            native_protocol::ClientCredentials {
                client_id: native_discovery::https_client_metadata_url(&auth.oauth2_client_metadata_url)?.to_string(),
                client_secret: None,
            }
        } else {
            native_protocol::register(&discovery, redirect_uri, &scopes).await?
        };
        let (auth_url, state_param, pkce_verifier) = native_protocol::authorization_url(
            &discovery, &credentials.client_id, redirect_uri, &scopes,
        )?;
        let session_id = Uuid::new_v4().to_string();
        pending_sessions().lock().await.insert(session_id.clone(), PendingOAuthSession {
            discovery,
            credentials,
            pkce_verifier,
            redirect_uri: redirect_uri.to_string(),
            config_path: config_path.to_string(),
            mcp_url: mcp_url.to_string(),
            created_at: SystemTime::now(),
            state_param: state_param.clone(),
            scopes,
        });
        state_index().lock().await.insert(state_param, session_id.clone());
        Ok((session_id, auth_url))
    }

    pub(crate) async fn exchange_code(
        session_id: &str,
        code: &str,
        issuer: Option<&str>,
    ) -> Result<(MCPOAuthTokens, String), String> {
        let flow = {
            let mut sessions = pending_sessions().lock().await;
            let pending = sessions.get(session_id).ok_or("No pending OAuth session")?;
            if pending.created_at.elapsed().map_or(true, |age| age >= PENDING_OAUTH_TTL) {
                return Err("OAuth session expired; start sign-in again".into());
            }
            validate_callback_issuer(issuer, &pending.discovery.issuer, pending.discovery.supports("authorization_response_iss_parameter_supported"))?;
            sessions.remove(session_id).expect("pending session checked while holding the lock")
        };
        state_index().lock().await.remove(&flow.state_param);
        validate_native_config(&flow.config_path, &flow.mcp_url).await?;
        let response = native_protocol::token_request(
            &flow.discovery,
            &flow.credentials,
            vec![("grant_type", "authorization_code"), ("code", code), ("redirect_uri", &flow.redirect_uri), ("code_verifier", &flow.pkce_verifier)],
            "MCP OAuth token exchange",
        ).await?;
        let tokens = MCPOAuthTokens {
            client_id: flow.credentials.client_id,
            client_secret: flow.credentials.client_secret,
            scopes: flow.scopes,
            bound_url: Some(flow.mcp_url),
            bound_issuer: Some(flow.discovery.issuer),
            resource_metadata_url: flow.discovery.resource_metadata_url,
            ..Default::default()
        };
        let tokens = native_tokens_from_response(tokens, response);
        Ok((tokens, flow.config_path))
    }

    pub async fn find_session_id_by_state(state: &str) -> Option<String> {
        state_index().lock().await.get(state).cloned()
    }

    pub async fn cleanup_expired_sessions() {
        let mut removed_states: Vec<String> = Vec::new();
        {
            let mut sessions = pending_sessions().lock().await;
            sessions.retain(|id, session| {
                let keep = session
                    .created_at
                    .elapsed()
                    .map(|age| age < PENDING_OAUTH_TTL)
                    .unwrap_or(false);
                if !keep {
                    warn!("MCPOAuthSessionManager: removing expired session {}", id);
                    removed_states.push(session.state_param.clone());
                }
                keep
            });
        }
        let mut si = state_index().lock().await;
        for state in removed_states {
            si.remove(&state);
        }
    }

    pub async fn cancel_oauth_flow(session_id: &str) -> bool {
        let removed = pending_sessions().lock().await.remove(session_id);
        if let Some(session) = removed {
            if !session.state_param.is_empty() {
                state_index().lock().await.remove(&session.state_param);
            }
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;
    use std::io::Write;

    fn pending_fixture(state: String, created_at: SystemTime) -> PendingOAuthSession {
        let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
        metadata.additional_fields.insert("authorization_response_iss_parameter_supported".to_string(), true.into());
        PendingOAuthSession {
            discovery: native_discovery::Discovery {
                resource: url::Url::parse("http://127.0.0.1:1/mcp").unwrap(),
                issuer: "https://idp.example.com".to_string(),
                metadata,
                resource_metadata_url: None,
                resource_scopes: vec![],
            },
            credentials: native_protocol::ClientCredentials { client_id: "test-client".to_string(), client_secret: None },
            pkce_verifier: "unused".to_string(),
            redirect_uri: "http://127.0.0.1:8000/v1/mcp/oauth/callback".to_string(),
            config_path: "/tmp/test.yaml".to_string(),
            mcp_url: "http://127.0.0.1:1/mcp".to_string(),
            created_at,
            state_param: state,
            scopes: vec![],
        }
    }

    #[test]
    fn test_auth_settings_default() {
        let s: MCPAuthSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.auth_type, AuthType::None);
        assert!(s.bearer_token.is_empty());
    }

    #[test]
    fn test_auth_type_oauth2_pkce_deserialized() {
        let json = serde_json::json!({"auth_type": "oauth2_pkce"});
        let settings: MCPAuthSettings = serde_json::from_value(json).unwrap();
        assert_eq!(settings.auth_type, AuthType::Oauth2Pkce);
    }

    #[test]
    fn test_mcp_oauth_tokens_serialization_roundtrip_json() {
        let tokens = MCPOAuthTokens {
            access_token: "access_abc".to_string(),
            refresh_token: "refresh_xyz".to_string(),
            expires_at: 1700000000000,
            client_id: "client_123".to_string(),
            client_secret: Some("secret_456".to_string()),
            scopes: vec!["read".to_string(), "write".to_string()],
            bound_url: Some("https://mcp.example.com/mcp".to_string()),
            bound_issuer: Some("https://idp.example.com".to_string()),
            resource_metadata_url: Some("https://mcp.example.com/authorization/metadata".to_string()),
        };
        let json = serde_json::to_value(&tokens).unwrap();
        let roundtrip: MCPOAuthTokens = serde_json::from_value(json).unwrap();
        assert_eq!(tokens, roundtrip);
    }

    #[tokio::test]
    async fn test_token_persistence_merge_with_existing_config() {
        let mut tmp = NamedTempFile::new().unwrap();
        let existing_yaml = "url: https://example.com/mcp\nauth_type: oauth2_pkce\n";
        tmp.write_all(existing_yaml.as_bytes()).unwrap();
        let path = tmp.path().to_str().unwrap().to_string();

        let tokens = MCPOAuthTokens {
            access_token: "my_access_token".to_string(),
            refresh_token: "my_refresh_token".to_string(),
            expires_at: 1700000000000,
            client_id: "my_client".to_string(),
            client_secret: None,
            scopes: vec!["mcp".to_string()],
            ..Default::default()
        };

        save_tokens_to_config(&path, &tokens).await.unwrap();

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(
            content.contains("url: https://example.com/mcp"),
            "original fields preserved"
        );
        assert!(
            content.contains("auth_type: oauth2_pkce"),
            "original fields preserved"
        );
        assert!(content.contains("oauth_tokens"), "oauth_tokens key added");
        assert!(content.contains("my_access_token"), "access token present");

        let loaded = load_tokens_from_config(&path).await.unwrap();
        assert_eq!(loaded.access_token, tokens.access_token);
        assert_eq!(loaded.refresh_token, tokens.refresh_token);
        assert_eq!(loaded.expires_at, tokens.expires_at);
        assert_eq!(loaded.client_id, tokens.client_id);
    }

    #[tokio::test]
    async fn test_token_persistence_overwrites_existing_tokens() {
        let mut tmp = NamedTempFile::new().unwrap();
        let existing_yaml = "url: https://example.com/mcp\noauth_tokens:\n  access_token: old_token\n  refresh_token: old_refresh\n  expires_at: 0\n  client_id: old_client\n";
        tmp.write_all(existing_yaml.as_bytes()).unwrap();
        let path = tmp.path().to_str().unwrap().to_string();

        let new_tokens = MCPOAuthTokens {
            access_token: "new_access_token".to_string(),
            refresh_token: "new_refresh_token".to_string(),
            expires_at: 1800000000000,
            client_id: "new_client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };

        save_tokens_to_config(&path, &new_tokens).await.unwrap();

        let loaded = load_tokens_from_config(&path).await.unwrap();
        assert_eq!(loaded.access_token, "new_access_token");
        assert_eq!(loaded.client_id, "new_client");
    }

    #[tokio::test]
    async fn test_pending_session_expiry_cleanup() {
        let old_id = format!("test-stale-{}", Uuid::new_v4());
        let fresh_id = format!("test-fresh-{}", Uuid::new_v4());

        {
            let mut sessions = pending_sessions().lock().await;
            sessions.insert(
                old_id.clone(),
                pending_fixture(String::new(), SystemTime::now() - Duration::from_secs(700)),
            );
        }

        {
            let mut sessions = pending_sessions().lock().await;
            sessions.insert(
                fresh_id.clone(),
                pending_fixture(String::new(), SystemTime::now()),
            );
        }

        MCPOAuthSessionManager::cleanup_expired_sessions().await;

        {
            let sessions = pending_sessions().lock().await;
            assert!(
                !sessions.contains_key(&old_id),
                "stale session should be removed"
            );
            assert!(
                sessions.contains_key(&fresh_id),
                "fresh session should remain"
            );
        }

        pending_sessions().lock().await.remove(&fresh_id);
    }

    #[tokio::test]
    async fn test_bearer_token_injection() {
        let settings = MCPAuthSettings {
            auth_type: AuthType::Bearer,
            bearer_token: "my-secret-token".to_string(),
            ..Default::default()
        };
        let manager = MCPTokenManager::new(settings);
        let mut headers = HashMap::new();
        manager.apply_auth(&mut headers).await.unwrap();
        assert_eq!(
            headers.get("Authorization").unwrap(),
            "Bearer my-secret-token"
        );
    }

    #[tokio::test]
    async fn test_none_auth_does_not_inject_headers() {
        let settings = MCPAuthSettings {
            auth_type: AuthType::None,
            ..Default::default()
        };
        let manager = MCPTokenManager::new(settings);
        let mut headers = HashMap::new();
        let result = manager.apply_auth(&mut headers).await;
        assert!(result.is_ok());
        assert!(headers.is_empty());
    }

    #[tokio::test]
    async fn test_bearer_empty_token_returns_error() {
        let settings = MCPAuthSettings {
            auth_type: AuthType::Bearer,
            bearer_token: "".to_string(),
            ..Default::default()
        };
        let manager = MCPTokenManager::new(settings);
        let mut headers = HashMap::new();
        let result = manager.apply_auth(&mut headers).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Bearer token is empty"));
    }

    #[tokio::test]
    async fn test_oauth2_client_credentials_missing_token_url_returns_error() {
        let settings = MCPAuthSettings {
            auth_type: AuthType::Oauth2ClientCredentials,
            oauth2_client_id: "client123".to_string(),
            oauth2_token_url: "".to_string(),
            ..Default::default()
        };
        let manager = MCPTokenManager::new(settings);
        let mut headers = HashMap::new();
        let result = manager.apply_auth(&mut headers).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("oauth2_token_url is empty"));
    }

    #[tokio::test]
    async fn test_oauth2_client_credentials_missing_client_id_returns_error() {
        let settings = MCPAuthSettings {
            auth_type: AuthType::Oauth2ClientCredentials,
            oauth2_client_id: "".to_string(),
            oauth2_token_url: "https://example.com/token".to_string(),
            ..Default::default()
        };
        let manager = MCPTokenManager::new(settings);
        let mut headers = HashMap::new();
        let result = manager.apply_auth(&mut headers).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("oauth2_client_id is empty"));
    }

    #[test]
    fn test_reconstruct_token_response_expired_has_zero_expires_in() {
        use oauth2::TokenResponse;
        let tokens = MCPOAuthTokens {
            access_token: "access_expired".to_string(),
            refresh_token: "refresh_xyz".to_string(),
            expires_at: 1_000_000,
            client_id: "client_id_1".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        let response = reconstruct_token_response(&tokens).unwrap();
        assert_eq!(response.access_token().secret(), "access_expired");
        let expires_in = response
            .expires_in()
            .expect("expires_in should be present for expired token");
        assert_eq!(expires_in.as_secs(), 0);
    }

    #[test]
    fn test_reconstruct_token_response_no_refresh() {
        use oauth2::TokenResponse;
        let tokens = MCPOAuthTokens {
            access_token: "access_only".to_string(),
            refresh_token: "".to_string(),
            expires_at: 0,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        let response = reconstruct_token_response(&tokens).unwrap();
        assert_eq!(response.access_token().secret(), "access_only");
        assert!(response.refresh_token().is_none());
    }

    #[tokio::test]
    async fn test_persisted_tokens_loadable_for_reconstruction() {
        use std::io::Write;
        use oauth2::TokenResponse;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        let yaml = "auth_type: oauth2_pkce\n";
        tmp.write_all(yaml.as_bytes()).unwrap();
        let path = tmp.path().to_str().unwrap().to_string();

        let tokens = MCPOAuthTokens {
            access_token: "test_access".to_string(),
            refresh_token: "test_refresh".to_string(),
            expires_at: (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64)
                + 3_600_000,
            client_id: "client_123".to_string(),
            client_secret: None,
            scopes: vec!["mcp".to_string()],
            ..Default::default()
        };
        save_tokens_to_config(&path, &tokens).await.unwrap();

        let loaded = load_tokens_from_config(&path).await.unwrap();
        assert_eq!(loaded.access_token, "test_access");

        let response = reconstruct_token_response(&loaded).unwrap();
        assert_eq!(response.access_token().secret(), "test_access");
    }

    #[test]
    fn test_permanent_oauth_errors_detected() {
        for message in [
            "Server returned Invalid_Grant",
            "OAuth error: invalid_client",
            "unauthorized_client rejected",
        ] {
            assert!(is_permanent_oauth_error(message));
        }
    }

    #[test]
    fn test_transient_oauth_errors_not_permanent() {
        for message in [
            "connection reset by peer",
            "request timed out",
            "HTTP 503 Service Unavailable",
        ] {
            assert!(!is_permanent_oauth_error(message));
        }
    }

    #[test]
    fn test_revoked_and_invalid_token_are_permanent() {
        for message in [
            "the refresh token has been revoked",
            "OAuth error: invalid_token",
        ] {
            assert!(is_permanent_oauth_error(message));
        }
    }

    #[test]
    fn test_is_token_expired() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let mut tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            expires_at: 0,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        assert!(!is_token_expired(&tokens), "no expiry never expires");

        tokens.expires_at = now_ms + 60_000;
        assert!(!is_token_expired(&tokens));

        tokens.expires_at = now_ms - 1;
        assert!(is_token_expired(&tokens));
    }

    #[test]
    fn test_needs_refresh_no_expiry() {
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            expires_at: 0,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        assert!(
            !needs_refresh(&tokens),
            "No expiry (0) should not trigger refresh"
        );
    }

    #[test]
    fn test_needs_refresh_expires_soon() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            expires_at: now_ms + 2 * 60 * 1000,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        assert!(
            needs_refresh(&tokens),
            "Expiry in 2 minutes should trigger refresh"
        );
    }

    #[test]
    fn test_needs_refresh_expires_later() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            expires_at: now_ms + 60 * 60 * 1000,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        assert!(
            !needs_refresh(&tokens),
            "Expiry in 1 hour should not trigger refresh"
        );
    }

    #[test]
    fn test_needs_refresh_already_expired() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            expires_at: now_ms - 1000,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        assert!(
            needs_refresh(&tokens),
            "Already expired token should trigger refresh"
        );
    }

    #[test]
    fn test_refresh_response_preserves_binding_and_omitted_refresh_token() {
        let refreshed = native_tokens_from_response(
            MCPOAuthTokens {
                client_id: "client".to_string(),
                client_secret: Some("secret".to_string()),
                refresh_token: "old_refresh".to_string(),
                bound_url: Some("https://mcp.example.com/mcp".to_string()),
                bound_issuer: Some("https://idp.example.com".to_string()),
                ..Default::default()
            },
            native_protocol::TokenResponse { access_token: "new-access".to_string(), refresh_token: None, expires_in: Some(30), scope: None },
        );
        assert_eq!(refreshed.bound_url.as_deref(), Some("https://mcp.example.com/mcp"));
        assert_eq!(refreshed.bound_issuer.as_deref(), Some("https://idp.example.com"));
        assert_eq!(refreshed.client_secret.as_deref(), Some("secret"));
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.refresh_token, "old_refresh");
        assert!(!is_token_expired(&refreshed));
    }

    #[test]
    fn test_unknown_auth_type_fails_deserialization() {
        let json = serde_json::json!({"auth_type": "digest"});
        let result: Result<MCPAuthSettings, _> = serde_json::from_value(json);
        assert!(
            result.is_err(),
            "Unknown auth_type string should fail deserialization"
        );
    }

    #[test]
    fn test_callback_issuer_requires_exact_identity_when_present() {
        let issuer = "https://idp.example.com/tenant";
        assert!(validate_callback_issuer(Some(issuer), issuer, true).is_ok());
        assert!(validate_callback_issuer(None, issuer, false).is_ok());
        assert!(validate_callback_issuer(None, issuer, true).is_err());
        assert!(validate_callback_issuer(Some("https://idp.example.com/other"), issuer, false).is_err());
        assert!(validate_callback_issuer(Some("https://idp.example.com/tenant/"), issuer, true).is_err());
    }

    #[tokio::test]
    async fn test_find_session_by_state_o1() {
        let session_id = format!("test-state-o1-{}", Uuid::new_v4());
        let state_val = format!("test-state-{}", Uuid::new_v4());

        state_index()
            .lock()
            .await
            .insert(state_val.clone(), session_id.clone());

        let found = MCPOAuthSessionManager::find_session_id_by_state(&state_val).await;
        assert_eq!(found, Some(session_id.clone()));

        let not_found =
            MCPOAuthSessionManager::find_session_id_by_state("nonexistent_state_xyz_unique").await;
        assert!(not_found.is_none());

        state_index().lock().await.remove(&state_val);
    }

    #[tokio::test]
    async fn test_cleanup_called_on_start() {
        let stale_id = format!("test-cleanup-stale-{}", Uuid::new_v4());
        let stale_state = format!("test-state-stale-{}", Uuid::new_v4());

        {
            let mut sessions = pending_sessions().lock().await;
            sessions.insert(
                stale_id.clone(),
                pending_fixture(stale_state.clone(), SystemTime::now() - Duration::from_secs(700)),
            );
        }
        state_index()
            .lock()
            .await
            .insert(stale_state.clone(), stale_id.clone());

        MCPOAuthSessionManager::cleanup_expired_sessions().await;

        assert!(
            !pending_sessions().lock().await.contains_key(&stale_id),
            "stale session should be removed by cleanup"
        );
        assert!(
            !state_index().lock().await.contains_key(&stale_state),
            "stale state should be removed from state_index by cleanup"
        );
    }

    #[tokio::test]
    async fn test_save_tokens_fails_on_invalid_yaml() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"{{{{invalid yaml").unwrap();
        let path = tmp.path().to_str().unwrap().to_string();
        let original_content = std::fs::read_to_string(&path).unwrap();

        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            ..Default::default()
        };
        let result = save_tokens_to_config(&path, &tokens).await;
        assert!(result.is_err(), "Should fail on invalid YAML");

        let after_content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            original_content, after_content,
            "File should be unchanged on error"
        );
    }

    #[test]
    fn test_reconstruct_near_expiry_produces_expires_in() {
        use oauth2::TokenResponse;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: String::new(),
            expires_at: now_ms + 500,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        let response = reconstruct_token_response(&tokens).unwrap();
        let expires_in = response
            .expires_in()
            .expect("expires_in should be present for near-expiry token");
        assert_eq!(
            expires_in.as_secs(),
            1,
            "500ms remaining should ceil to 1 second"
        );
    }

    #[test]
    fn test_reconstruct_no_expiry_omits_expires_in() {
        use oauth2::TokenResponse;
        let tokens = MCPOAuthTokens {
            access_token: "tok".to_string(),
            refresh_token: String::new(),
            expires_at: 0,
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            ..Default::default()
        };
        let response = reconstruct_token_response(&tokens).unwrap();
        assert!(
            response.expires_in().is_none(),
            "non-expiring token (expires_at=0) should omit expires_in"
        );
    }

    #[tokio::test]
    async fn test_cancel_removes_session() {
        let session_id = format!("test-cancel-{}", Uuid::new_v4());
        let state_val = format!("test-cancel-state-{}", Uuid::new_v4());

        pending_sessions().lock().await.insert(
            session_id.clone(),
            pending_fixture(state_val.clone(), SystemTime::now()),
        );
        state_index()
            .lock()
            .await
            .insert(state_val.clone(), session_id.clone());

        let removed = MCPOAuthSessionManager::cancel_oauth_flow(&session_id).await;
        assert!(removed, "cancel should return true for existing session");

        assert!(
            !pending_sessions().lock().await.contains_key(&session_id),
            "session should be removed after cancel"
        );
        assert!(
            !state_index().lock().await.contains_key(&state_val),
            "state index should be cleaned up after cancel"
        );

        let double_cancel = MCPOAuthSessionManager::cancel_oauth_flow(&session_id).await;
        assert!(
            !double_cancel,
            "cancel of already-removed session should return false"
        );
    }

    #[tokio::test]
    async fn test_issuer_rejection_keeps_session_before_token_exchange() {
        let session_id = format!("test-exchange-fail-{}", Uuid::new_v4());
        let state_val = format!("test-efk-state-{}", Uuid::new_v4());

        pending_sessions().lock().await.insert(
            session_id.clone(),
            pending_fixture(state_val.clone(), SystemTime::now()),
        );
        state_index()
            .lock()
            .await
            .insert(state_val.clone(), session_id.clone());

        let result = MCPOAuthSessionManager::exchange_code(&session_id, "fake_code", Some("https://different-idp.example.com")).await;
        assert!(
            result.unwrap_err().contains("issuer does not match"),
            "the mismatched issuer must be rejected before reading config or exchanging code"
        );

        assert!(
            pending_sessions().lock().await.contains_key(&session_id),
            "session should remain after failed exchange (for retry)"
        );

        MCPOAuthSessionManager::cancel_oauth_flow(&session_id).await;
    }

    #[test]
    fn test_parse_www_authenticate_bearer_with_params() {
        let info = parse_www_authenticate(
            r#"Bearer realm="mcp", error="insufficient_scope", scope="read write", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
        )
        .unwrap();
        assert_eq!(info.scheme, "Bearer");
        assert_eq!(info.realm.as_deref(), Some("mcp"));
        assert_eq!(info.error.as_deref(), Some("insufficient_scope"));
        assert_eq!(info.scope.as_deref(), Some("read write"));
        assert_eq!(
            info.resource_metadata.as_deref(),
            Some("https://mcp.example.com/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn test_parse_www_authenticate_escaped_quotes_and_garbage() {
        let info = parse_www_authenticate(r#"Bearer realm="a \"b\" c""#).unwrap();
        assert_eq!(info.realm.as_deref(), Some(r#"a "b" c"#));

        assert!(parse_www_authenticate("").is_none());
        assert!(parse_www_authenticate("   ").is_none());

        let basic = parse_www_authenticate(r#"Basic realm="host""#).unwrap();
        assert_eq!(basic.scheme, "Basic");
        assert_eq!(basic.realm.as_deref(), Some("host"));
    }

    #[tokio::test]
    async fn test_ensure_oauth2_pkce_auth_type_upgrades_and_preserves() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "url: https://mcp.example.com/mcp\nauth_type: none\nbearer_token: \"\"\ninit_timeout: '60'"
        )
        .unwrap();
        let path = file.path().to_string_lossy().to_string();

        let changed = ensure_oauth2_pkce_auth_type(&path).await.unwrap();
        assert!(changed, "should report a change from none to oauth2_pkce");

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            value.get("auth_type").and_then(|v| v.as_str()),
            Some("oauth2_pkce")
        );
        assert_eq!(
            value.get("url").and_then(|v| v.as_str()),
            Some("https://mcp.example.com/mcp"),
            "other fields must be preserved"
        );
        assert_eq!(
            value.get("init_timeout").and_then(|v| v.as_str()),
            Some("60")
        );

        let changed_again = ensure_oauth2_pkce_auth_type(&path).await.unwrap();
        assert!(!changed_again, "already oauth2_pkce; no rewrite");
    }

    async fn spawn_probe_server(
        status: axum::http::StatusCode,
        www_authenticate: &'static [&'static str],
        with_discovery: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::{get, post};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{}", addr);
        let base_for_meta = base.clone();

        let mcp = post(move || async move {
            let mut headers = axum::http::HeaderMap::new();
            for w in www_authenticate {
                headers.append("WWW-Authenticate", axum::http::HeaderValue::from_static(w));
            }
            (status, headers, "{}")
        });
        let mut app = axum::Router::new().route("/mcp", mcp);
        if with_discovery {
            app = app.route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let base = base_for_meta.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{}/authorize", base),
                            "token_endpoint": format!("{}/token", base),
                            "scopes_supported": ["mcp.read", "mcp.write"],
                            "response_types_supported": ["code"],
                            "code_challenge_methods_supported": ["S256"]
                        }))
                    }
                }),
            );
        }

        listener.set_nonblocking(true).unwrap();
        let handle = tokio::spawn(async move {
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        (format!("{}/mcp", base), handle)
    }

    #[tokio::test]
    async fn test_legacy_get_challenge_uses_advertised_metadata_and_scopes() {
        use axum::{http::{HeaderMap, HeaderValue, StatusCode}, routing::get, Json, Router};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mcp_url = format!("{base}/events");
        let metadata_url = format!("{base}/custom-metadata?tenant=example");
        let challenge = HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{metadata_url}\", scope=\"events.read\""
        )).unwrap();
        let resource = serde_json::json!({"resource": mcp_url, "authorization_servers": [base], "scopes_supported": ["unused.resource.scope"]});
        let authorization = serde_json::json!({
            "issuer": base, "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"), "scopes_supported": ["unused.issuer.scope"],
        });
        let app = Router::new()
            .route("/events", get(move || {
                let challenge = challenge.clone();
                async move {
                    let mut headers = HeaderMap::new();
                    headers.insert("WWW-Authenticate", challenge);
                    (StatusCode::UNAUTHORIZED, headers)
                }
            }))
            .route("/custom-metadata", get(move || {
                let resource = resource.clone();
                async move { Json(resource) }
            }))
            .route("/.well-known/oauth-authorization-server", get(move || {
                let authorization = authorization.clone();
                async move { Json(authorization) }
            }));
        let task = tokio::spawn(axum::Server::from_tcp(listener).unwrap().serve(app.into_make_service()));
        let probe = probe_mcp_auth(&mcp_url, &HashMap::new(), &MCPAuthSettings::default()).await.unwrap();
        task.abort();
        assert!(probe.needs_auth && probe.oauth_available);
        assert_eq!(probe.suggested_scopes, ["events.read"]);
        assert_eq!(probe.www_authenticate.unwrap().resource_metadata.as_deref(), Some(metadata_url.as_str()));
    }

    #[tokio::test]
    async fn test_probe_mcp_auth_200_no_auth_needed() {
        let (url, handle) = spawn_probe_server(axum::http::StatusCode::OK, &[], false).await;
        let result = probe_mcp_auth(&url, &HashMap::new(), &MCPAuthSettings::default())
            .await
            .unwrap();
        assert!(!result.needs_auth);
        assert!(!result.oauth_available);
        handle.abort();
    }

    #[tokio::test]
    async fn test_probe_mcp_auth_401_without_discovery() {
        let (url, handle) = spawn_probe_server(
            axum::http::StatusCode::UNAUTHORIZED,
            &[r#"Bearer realm="mcp", scope="tools.read""#],
            false,
        )
        .await;
        let result = probe_mcp_auth(&url, &HashMap::new(), &MCPAuthSettings::default())
            .await
            .unwrap();
        assert!(result.needs_auth);
        assert!(!result.oauth_available);
        assert_eq!(result.suggested_scopes, vec!["tools.read".to_string()]);
        let www = result.www_authenticate.unwrap();
        assert_eq!(www.scheme, "Bearer");
        assert_eq!(www.scope.as_deref(), Some("tools.read"));
        handle.abort();
    }

    #[tokio::test]
    async fn test_probe_mcp_auth_401_with_discovery() {
        let (url, handle) =
            spawn_probe_server(axum::http::StatusCode::UNAUTHORIZED, &["Bearer"], true).await;
        let result = probe_mcp_auth(&url, &HashMap::new(), &MCPAuthSettings::default())
            .await
            .unwrap();
        assert!(result.needs_auth);
        assert!(
            result.oauth_available,
            "discovery metadata served; oauth should be available"
        );
        assert_eq!(
            result.suggested_scopes,
            vec!["mcp.read".to_string(), "mcp.write".to_string()]
        );
        handle.abort();
    }

    #[tokio::test]
    async fn test_probe_mcp_auth_forbidden_counts_as_needs_auth() {
        let (url, handle) = spawn_probe_server(
            axum::http::StatusCode::FORBIDDEN,
            &[r#"Bearer error="insufficient_scope", scope="a b""#],
            false,
        )
        .await;
        let result = probe_mcp_auth(&url, &HashMap::new(), &MCPAuthSettings::default())
            .await
            .unwrap();
        assert!(result.needs_auth);
        assert_eq!(
            result.suggested_scopes,
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(result
            .www_authenticate
            .as_ref()
            .map(|w| w.error.as_deref() == Some("insufficient_scope"))
            .unwrap_or(false));
        handle.abort();
    }

    #[test]
    fn test_find_bearer_challenge_multi_scheme() {
        let multi = r#"Basic realm="host", Bearer scope="mcp.read", error="invalid_token""#;
        let bearer = find_bearer_challenge(multi).unwrap();
        assert!(bearer.starts_with("Bearer"));
        let info = parse_www_authenticate(bearer).unwrap();
        assert_eq!(info.scheme, "Bearer");
        assert_eq!(info.scope.as_deref(), Some("mcp.read"));
        assert_eq!(info.error.as_deref(), Some("invalid_token"));

        assert!(find_bearer_challenge(r#"Basic realm="host""#).is_none());
        assert!(
            find_bearer_challenge("bearer scope=x").is_some(),
            "case-insensitive"
        );
        assert!(
            find_bearer_challenge("Bearerlike realm=x").is_none(),
            "no match inside longer token"
        );
    }

    #[tokio::test]
    async fn test_probe_mcp_auth_multiple_www_authenticate_headers() {
        let (url, handle) = spawn_probe_server(
            axum::http::StatusCode::UNAUTHORIZED,
            &[r#"Basic realm="host""#, r#"Bearer scope="multi.scope""#],
            false,
        )
        .await;
        let result = probe_mcp_auth(&url, &HashMap::new(), &MCPAuthSettings::default())
            .await
            .unwrap();
        assert!(result.needs_auth);
        let www = result.www_authenticate.unwrap();
        assert_eq!(www.scheme, "Bearer", "Bearer challenge must win over Basic");
        assert_eq!(result.suggested_scopes, vec!["multi.scope".to_string()]);
        handle.abort();
    }

    #[tokio::test]
    async fn test_ensure_oauth2_pkce_auth_type_appends_when_missing() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "# header comment\nurl: https://mcp.example.com/mcp").unwrap();
        let path = file.path().to_string_lossy().to_string();

        let changed = ensure_oauth2_pkce_auth_type(&path).await.unwrap();
        assert!(changed);

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(content.contains("# header comment"));
        assert!(content.contains("auth_type: oauth2_pkce"));
        let value: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            value.get("auth_type").and_then(|v| v.as_str()),
            Some("oauth2_pkce")
        );
    }
}
