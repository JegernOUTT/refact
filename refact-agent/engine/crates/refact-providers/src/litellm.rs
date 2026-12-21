use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use refact_core::llm_types::WireFormat;
use refact_core::model_caps::{resolve_model_caps, ModelCapabilities};
use refact_core::provider_types::{
    available_model_from_catalog_and_live, CredentialSpec, LiveModelFields,
};

use crate::config::resolve_env_var;
use crate::credential;
use crate::litellm_account::{self, validate_base_url, NativeSession};
pub use crate::litellm_account::{
    validate_mcp_server_name, LiteLLMAccountSnapshot, LiteLLMAccountSubject, LiteLLMBearer,
    LiteLLMBudgetKind, LiteLLMFailure, LiteLLMFeatureState, LiteLLMMaxBudget, LiteLLMMcpInventory,
    LiteLLMMcpServer, LiteLLMModelLimit, LiteLLMRemaining, LiteLLMSpend, LiteLLMSpendState,
    LiteLLMSubjectScope,
};
use crate::litellm_usage;
pub use crate::litellm_usage::{
    LiteLLMUsageApiKey, LiteLLMUsageDailyModel, LiteLLMUsageDay, LiteLLMUsageModel,
    LiteLLMUsageQuery, LiteLLMUsageReport, LiteLLMUsageScope, LiteLLMUsageTotals,
};
use crate::traits::{
    extra_headers_mapping_to_hash_map, merge_custom_models, parse_custom_models,
    parse_enabled_models, parse_extra_headers_value, set_model_enabled_impl, AvailableModel,
    CustomModelConfig, ModelPricing, ModelSource, ProviderRuntime, ProviderTrait,
};

const DEFAULT_ENDPOINT: &str = "http://localhost:4000";
const DISCOVERY_MODEL_PATHS: [&str; 2] = ["/v1/models", "/models"];
const DISCOVERY_INFO_PATHS: [&str; 2] = ["/v1/model/info", "/model/info"];
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_ENRICHMENT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DISCOVERY_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_DISCOVERED_CONTEXT_TOKENS: usize = 10_000_000;
const MAX_DISCOVERED_OUTPUT_TOKENS: usize = 1_000_000;
pub const MCP_OAUTH_CALLBACK_PATH: &str = "/v1/mcp/oauth/callback";

#[derive(Clone, Serialize, Deserialize)]
pub struct LiteLLMProvider {
    pub endpoint: String,
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialSpec>,
    pub enabled: bool,
    #[serde(default)]
    pub enabled_models: Vec<String>,
    #[serde(default)]
    pub disabled_models: Vec<String>,
    #[serde(default)]
    pub custom_models: HashMap<String, CustomModelConfig>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default)]
    pub supports_cache_control: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_callback_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_gateway_url: Option<String>,
}

impl std::fmt::Debug for LiteLLMProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut header_names = self.extra_headers.keys().collect::<Vec<_>>();
        header_names.sort();
        f.debug_struct("LiteLLMProvider")
            .field("endpoint", &validate_base_url(&self.endpoint).ok())
            .field("api_key_configured", &!self.api_key.is_empty())
            .field("credential_configured", &self.credential.is_some())
            .field("enabled", &self.enabled)
            .field("extra_header_names", &header_names)
            .field("supports_cache_control", &self.supports_cache_control)
            .field("mcp_gateway_url", &self.validated_mcp_base_url().ok())
            .field(
                "oauth_callback_url",
                &self
                    .oauth_callback_url
                    .as_deref()
                    .and_then(|raw| validate_mcp_oauth_callback_url(raw).ok()),
            )
            .finish_non_exhaustive()
    }
}

impl Default for LiteLLMProvider {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.to_string(),
            api_key: String::new(),
            credential: None,
            enabled: false,
            enabled_models: Vec::new(),
            disabled_models: Vec::new(),
            custom_models: HashMap::new(),
            extra_headers: HashMap::new(),
            supports_cache_control: false,
            oauth_callback_url: None,
            mcp_gateway_url: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct DeploymentMetadata {
    live: LiveModelFields,
    input_capacity: Option<usize>,
    total_context: Option<usize>,
    prompt_price_explicit: bool,
    generated_price_explicit: bool,
    routed_model: Option<String>,
    mode: Option<String>,
    routing_mode_missing: bool,
    base_model_conflict: bool,
    tokenizer_conflict: bool,
    reasoning_conflict: bool,
    routed_model_conflict: bool,
    mode_conflict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiteLLMStrictListing {
    pub aliases: Vec<LiteLLMStrictAlias>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiteLLMStrictAlias {
    pub id: String,
    pub evidence: LiteLLMStrictEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiteLLMStrictEvidence {
    Unverified,
    NonChat,
    VerifiedChat {
        wire_format: WireFormat,
        context_tokens: usize,
        output_tokens: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiteLLMStrictDiscoveryError {
    CredentialHelperUnsupported,
    InvalidApiKey,
    InvalidEndpoint,
    InvalidHeader,
    HeaderOverride,
    Transport,
    Timeout,
    HttpStatus(u16),
    BodyTooLarge,
    MalformedListing,
}

struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct UniqueKeys;
        impl<'de> serde::de::Visitor<'de> for UniqueKeys {
            type Value = StrictJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::from(value)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<StrictJson, E> {
                Ok(StrictJson(Value::Null))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<StrictJson, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(StrictJson(Value::Array(values)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<StrictJson, A::Error> {
                let mut entries = serde_json::Map::new();
                while let Some((key, StrictJson(value))) = map.next_entry::<String, StrictJson>()? {
                    if entries.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate JSON key"));
                    }
                }
                Ok(StrictJson(Value::Object(entries)))
            }
        }
        input.deserialize_any(UniqueKeys)
    }
}

enum DiscoveryBodyError {
    TooLarge,
    Read(reqwest::Error),
}

async fn read_discovery_body(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, DiscoveryBodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_DISCOVERY_BODY_BYTES as u64)
    {
        return Err(DiscoveryBodyError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(DiscoveryBodyError::Read)? {
        if body.len().saturating_add(chunk.len()) > MAX_DISCOVERY_BODY_BYTES {
            return Err(DiscoveryBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn strict_transport_error(error: reqwest::Error) -> LiteLLMStrictDiscoveryError {
    if error.is_timeout() {
        LiteLLMStrictDiscoveryError::Timeout
    } else {
        LiteLLMStrictDiscoveryError::Transport
    }
}

fn strict_discovery_client() -> Result<reqwest::Client, LiteLLMStrictDiscoveryError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| LiteLLMStrictDiscoveryError::Transport)
}

struct StrictDiscoveryScope<'a> {
    base: String,
    headers: reqwest::header::HeaderMap,
    secrets: Vec<&'a str>,
}

impl<'a> StrictDiscoveryScope<'a> {
    fn new(provider: &'a LiteLLMProvider) -> Result<Self, LiteLLMStrictDiscoveryError> {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, HOST};
        use LiteLLMStrictDiscoveryError::*;

        if provider.credential.is_some() {
            return Err(CredentialHelperUnsupported);
        }
        let key = provider.api_key.as_str();
        if key.is_empty()
            || key.starts_with('$')
            || key == "***"
            || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(InvalidApiKey);
        }
        let base = provider.validated_base_url().map_err(|_| InvalidEndpoint)?;
        let mut headers = HeaderMap::new();
        let mut bearer =
            HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| InvalidApiKey)?;
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);
        let mut secrets = vec![key];
        for (name, value) in &provider.extra_headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| InvalidHeader)?;
            if name == AUTHORIZATION
                || name == HOST
                || matches!(
                    name.as_str(),
                    "proxy-authorization"
                        | "forwarded"
                        | "x-forwarded-host"
                        | "x-original-host"
                        | "x-forwarded-user"
                        | "x-remote-user"
                        | "x-auth-request-user"
                        | "x-auth-request-email"
                        | "x-forwarded-access-token"
                        | "cookie"
                        | "api-key"
                        | "apikey"
                        | "x-api-key"
                        | "x-apikey"
                        | "x-auth-token"
                        | "x-access-token"
                        | "ocp-apim-subscription-key"
                )
                || name.as_str().starts_with("x-litellm")
                || name.as_str().contains("api-key")
                || name.as_str().contains("api_key")
            {
                return Err(HeaderOverride);
            }
            if matches!(
                name.as_str(),
                "connection" | "transfer-encoding" | "content-length" | "upgrade"
            ) {
                return Err(InvalidHeader);
            }
            let mut header = HeaderValue::from_str(value).map_err(|_| InvalidHeader)?;
            header.set_sensitive(true);
            if headers.insert(name, header).is_some() {
                return Err(InvalidHeader);
            }
            let value = value.trim();
            if !value.is_empty() {
                secrets.push(value);
            }
        }
        Ok(Self {
            base,
            headers,
            secrets,
        })
    }

    async fn rows(
        &self,
        client: &reqwest::Client,
        paths: [&str; 2],
        budget: Duration,
    ) -> Result<Vec<Value>, LiteLLMStrictDiscoveryError> {
        use LiteLLMStrictDiscoveryError::*;
        tokio::time::timeout(budget, async {
            match self.get_rows(client, paths[0]).await {
                Err(HttpStatus(404 | 405 | 501)) => self.get_rows(client, paths[1]).await,
                result => result,
            }
        })
        .await
        .map_err(|_| Timeout)?
    }

    async fn get_rows(
        &self,
        client: &reqwest::Client,
        path: &str,
    ) -> Result<Vec<Value>, LiteLLMStrictDiscoveryError> {
        use LiteLLMStrictDiscoveryError::*;
        let response = client
            .get(format!("{}{path}", self.base))
            .headers(self.headers.clone())
            .send()
            .await
            .map_err(strict_transport_error)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(HttpStatus(response.status().as_u16()));
        }
        let body = read_discovery_body(response)
            .await
            .map_err(|error| match error {
                DiscoveryBodyError::TooLarge => BodyTooLarge,
                DiscoveryBodyError::Read(error) => strict_transport_error(error),
            })?;
        strict_response_rows(&body)
    }

    fn list_aliases(
        &self,
        rows: Vec<Value>,
    ) -> Result<Vec<LiteLLMStrictAlias>, LiteLLMStrictDiscoveryError> {
        use LiteLLMStrictDiscoveryError::MalformedListing;
        let mut seen = HashSet::new();
        let mut aliases = Vec::new();
        for row in rows {
            let id = strict_agreement([&row], &["id", "model_name"], |value| {
                let value = value.as_str()?;
                (!value.is_empty() && value.trim() == value && !value.chars().any(char::is_control))
                    .then(|| value.to_owned())
            })
            .ok()
            .flatten()
            .ok_or(MalformedListing)?;
            if self.secrets.iter().any(|secret| id.contains(*secret)) {
                return Err(MalformedListing);
            }
            if seen.insert(id.clone()) {
                aliases.push(LiteLLMStrictAlias {
                    id,
                    evidence: LiteLLMStrictEvidence::Unverified,
                });
            }
        }
        aliases.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(aliases)
    }
}

fn strict_response_rows(body: &[u8]) -> Result<Vec<Value>, LiteLLMStrictDiscoveryError> {
    use LiteLLMStrictDiscoveryError::MalformedListing;
    match serde_json::from_slice::<StrictJson>(body)
        .map_err(|_| MalformedListing)?
        .0
    {
        Value::Array(rows) => Ok(rows),
        Value::Object(mut envelope)
            if envelope.get("error").is_none_or(Value::is_null)
                && envelope
                    .get("has_more")
                    .is_none_or(|value| value.as_bool() == Some(false))
                && envelope
                    .get("object")
                    .is_none_or(|value| value.as_str() == Some("list")) =>
        {
            match envelope.remove("data") {
                Some(Value::Array(rows)) => Ok(rows),
                _ => Err(MalformedListing),
            }
        }
        _ => Err(MalformedListing),
    }
}

fn strict_agreement<'a, T: PartialEq>(
    objects: impl IntoIterator<Item = &'a Value>,
    fields: &[&str],
    parse: impl Fn(&Value) -> Option<T>,
) -> Result<Option<T>, ()> {
    let mut agreed = None;
    for object in objects {
        for field in fields {
            if let Some(raw) = object.get(*field) {
                let next = parse(raw).ok_or(())?;
                if agreed.as_ref().is_some_and(|previous| *previous != next) {
                    return Err(());
                }
                agreed = Some(next);
            }
        }
    }
    Ok(agreed)
}

#[derive(PartialEq, Eq)]
struct StrictDeployment<'a> {
    mode: String,
    routed_model: Option<&'a str>,
    evidence: LiteLLMStrictEvidence,
}

fn strict_deployment(row: &Value) -> Option<StrictDeployment<'_>> {
    use LiteLLMStrictEvidence::{NonChat, VerifiedChat};

    let info = row.get("model_info");
    let params = row.get("litellm_params");
    for object in info.into_iter().chain(params) {
        object.as_object()?;
    }
    let mode = strict_agreement(
        [Some(row), info, params].into_iter().flatten(),
        &["mode", "api_mode"],
        |raw| {
            let value = raw.as_str()?.trim();
            (!value.is_empty()).then(|| value.to_ascii_lowercase())
        },
    )
    .ok()??;
    let routed_model = params.and_then(|object| object.get("model"));
    let routed_model = match routed_model {
        Some(raw) => Some(raw.as_str().filter(|value| !value.trim().is_empty())?),
        None => None,
    };
    let wire_format = match mode.as_str() {
        "chat" => WireFormat::OpenaiChatCompletions,
        "responses" => WireFormat::OpenaiResponses,
        mode if LiteLLMProvider::excluded_mode(Some(mode)) => {
            return Some(StrictDeployment {
                mode: mode.to_owned(),
                routed_model,
                evidence: NonChat,
            });
        }
        _ => return None,
    };
    let tokens = |names: &[&str], max: usize| {
        strict_agreement(std::iter::once(row).chain(info), names, |raw| {
            raw.as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .filter(|number| (1..=max).contains(number))
        })
        .ok()
    };
    let output_tokens = tokens(
        &["max_output_tokens", "max_completion_tokens"],
        MAX_DISCOVERED_OUTPUT_TOKENS,
    )??;
    let input = tokens(&["max_input_tokens"], MAX_DISCOVERED_CONTEXT_TOKENS)?;
    let total = tokens(
        &[
            "context_length",
            "max_context_length",
            "max_context_window",
            "max_model_len",
        ],
        MAX_DISCOVERED_CONTEXT_TOKENS,
    )?;
    let context_tokens = match (total, input) {
        (Some(total), input) if input.is_none_or(|input| input <= total) => total,
        (None, Some(input)) => input.checked_add(output_tokens)?,
        _ => return None,
    };
    if output_tokens >= context_tokens || context_tokens > MAX_DISCOVERED_CONTEXT_TOKENS {
        return None;
    }
    Some(StrictDeployment {
        mode,
        routed_model,
        evidence: VerifiedChat {
            wire_format,
            context_tokens,
            output_tokens,
        },
    })
}

fn strict_enrich(aliases: &mut [LiteLLMStrictAlias], rows: &[Value]) {
    let listed = aliases
        .iter()
        .map(|alias| alias.id.as_str())
        .collect::<HashSet<_>>();
    let mut deployments = HashMap::new();
    for row in rows {
        let name = row.get("model_name");
        let id = row.get("id");
        let public_name = name.or(id).and_then(Value::as_str);
        let other_listed = id
            .and_then(Value::as_str)
            .filter(|id| listed.contains(id.trim()));
        let ambiguous_name = other_listed.is_some_and(|other| public_name != Some(other));
        if let Some(other) = other_listed.filter(|_| ambiguous_name) {
            deployments.insert(other.trim(), None);
        }
        if let Some(name) = public_name.filter(|name| listed.contains(name.trim())) {
            let next = if ambiguous_name || name != name.trim() {
                None
            } else {
                strict_deployment(row)
            };
            deployments
                .entry(name.trim())
                .and_modify(|existing| {
                    if *existing != next {
                        *existing = None;
                    }
                })
                .or_insert(next);
        }
    }
    for alias in aliases {
        if let Some(Some(deployment)) = deployments.get(alias.id.as_str()) {
            alias.evidence = deployment.evidence;
        }
    }
}

struct DiscoveryAuth {
    provider_id: String,
    bearer: String,
    refreshed_after_rejection: bool,
}

impl LiteLLMProvider {
    fn base_url(&self) -> String {
        normalize_base_url(&self.endpoint)
    }

    fn bearer_from_static(&self) -> String {
        resolve_env_var(&self.api_key, "", "litellm api_key")
    }

    async fn discovery_auth(&self, provider_id: &str) -> Result<DiscoveryAuth, String> {
        match &self.credential {
            Some(spec) => Ok(DiscoveryAuth {
                provider_id: provider_id.to_string(),
                bearer: credential::resolve(provider_id, spec, false).await?,
                refreshed_after_rejection: false,
            }),
            None => Ok(DiscoveryAuth {
                provider_id: provider_id.to_string(),
                bearer: self.bearer_from_static(),
                refreshed_after_rejection: false,
            }),
        }
    }

    fn request(
        &self,
        http_client: &reqwest::Client,
        url: &str,
        bearer: &str,
    ) -> reqwest::RequestBuilder {
        let mut request = http_client.get(url).timeout(DISCOVERY_TIMEOUT);
        if !bearer.is_empty() {
            request = request.bearer_auth(bearer);
        }
        for (name, value) in &self.extra_headers {
            if self.credential.is_some() && litellm_account::conflicts_with_command_bearer(name) {
                continue;
            }
            request = request.header(name.as_str(), value.as_str());
        }
        request
    }

    async fn get_json_with_refresh(
        &self,
        http_client: &reqwest::Client,
        url: &str,
        auth: &mut DiscoveryAuth,
    ) -> Result<Value, String> {
        let mut response = self
            .request(http_client, url, &auth.bearer)
            .send()
            .await
            .map_err(|_| "request failed".to_string())?;
        if matches!(response.status().as_u16(), 401 | 403) && !auth.refreshed_after_rejection {
            if let Some(spec) = &self.credential {
                auth.bearer =
                    credential::refresh_after_rejection(&auth.provider_id, spec, &auth.bearer)
                        .await?;
                auth.refreshed_after_rejection = true;
                response = self
                    .request(http_client, url, &auth.bearer)
                    .send()
                    .await
                    .map_err(|_| "retry failed".to_string())?;
            }
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let body = read_discovery_body(response)
            .await
            .map_err(|error| match error {
                DiscoveryBodyError::TooLarge => "response body is too large".to_string(),
                DiscoveryBodyError::Read(_) => "failed to read response".to_string(),
            })?;
        let mut value: Value =
            serde_json::from_slice(&body).map_err(|_| "invalid JSON response".to_string())?;
        Self::redact_json_strings(&mut value, &auth.bearer);
        Ok(value)
    }

    fn redact_json_strings(value: &mut Value, secret: &str) {
        if secret.is_empty() {
            return;
        }
        match value {
            Value::String(text) => {
                if text.contains(secret) {
                    *text = text.replace(secret, "[REDACTED]");
                }
            }
            Value::Array(values) => {
                for value in values {
                    Self::redact_json_strings(value, secret);
                }
            }
            Value::Object(values) => {
                for value in values.values_mut() {
                    Self::redact_json_strings(value, secret);
                }
            }
            _ => {}
        }
    }

    async fn discover_with_fallback(
        &self,
        http_client: &reqwest::Client,
        paths: &[&str],
        auth: &mut DiscoveryAuth,
        require_rows_shape: bool,
    ) -> Option<Value> {
        for path in paths {
            let url = format!("{}{}", self.base_url(), path);
            if let Ok(value) = self.get_json_with_refresh(http_client, &url, auth).await {
                if !require_rows_shape || Self::has_rows_shape(&value) {
                    return Some(value);
                }
            }
        }
        None
    }

    fn metadata_object<'a>(row: &'a Value) -> &'a Value {
        row.get("model_info")
            .filter(|v| v.is_object())
            .unwrap_or(row)
    }

    fn number(value: Option<&Value>) -> Option<f64> {
        value.and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
    }

    fn non_negative_number(value: Option<&Value>) -> Option<f64> {
        Self::number(value).filter(|number| {
            number.is_finite() && *number >= 0.0 && (*number * 1_000_000.0).is_finite()
        })
    }

    fn safe_tokenizer(value: String) -> Option<String> {
        let lower = value.to_ascii_lowercase();
        let secret_shaped = lower.contains("key=")
            || lower.contains("token=")
            || lower.contains("authorization: bearer")
            || lower.contains("bearer ")
            || lower.starts_with("sk-")
            || lower.starts_with("sk_")
            || (value.starts_with("eyJ") && value.matches('.').count() == 2);
        (!secret_shaped).then_some(value)
    }

    fn routing_mode(row: &Value) -> (Option<String>, bool) {
        let info = row.get("model_info").filter(|value| value.is_object());
        let params = row.get("litellm_params").filter(|value| value.is_object());
        let mut values = Vec::new();
        for object in info.into_iter().chain(std::iter::once(row)).chain(params) {
            for name in ["mode", "api_mode"] {
                if let Some(value) = Self::string_field(object, &[name]) {
                    let normalized = value.to_ascii_lowercase();
                    if !values.contains(&normalized) {
                        values.push(normalized);
                    }
                }
            }
        }
        (values.first().cloned(), values.len() > 1)
    }

    fn usize_field(object: &Value, names: &[&str]) -> Option<usize> {
        names.iter().find_map(|name| {
            Self::number(object.get(*name)).and_then(|n| {
                if n.is_finite() && n > 0.0 {
                    Some(n as usize)
                } else {
                    None
                }
            })
        })
    }

    fn bool_field(object: &Value, names: &[&str]) -> Option<bool> {
        names.iter().find_map(|name| {
            object.get(*name).and_then(|v| {
                v.as_bool().or_else(|| match v.as_str() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                })
            })
        })
    }

    fn string_field(object: &Value, names: &[&str]) -> Option<String> {
        names.iter().find_map(|name| {
            object
                .get(*name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    }

    fn string_field_allow_empty(object: &Value, names: &[&str]) -> Option<String> {
        names.iter().find_map(|name| {
            object
                .get(*name)
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_string)
        })
    }

    fn supported_parameters_array(row: &Value) -> Option<&Vec<Value>> {
        let info = Self::metadata_object(row);
        row.get("supported_parameters")
            .and_then(Value::as_array)
            .or_else(|| row.get("supported_openai_params").and_then(Value::as_array))
            .or_else(|| info.get("supported_parameters").and_then(Value::as_array))
            .or_else(|| {
                info.get("supported_openai_params")
                    .and_then(Value::as_array)
            })
    }

    fn supported_parameters(row: &Value) -> HashSet<&str> {
        Self::supported_parameters_array(row)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    fn parse_pricing(info: &Value) -> Option<ModelPricing> {
        let prompt = Self::non_negative_number(
            info.get("input_cost_per_token")
                .or_else(|| info.get("prompt_cost_per_token")),
        );
        let generated = Self::non_negative_number(
            info.get("output_cost_per_token")
                .or_else(|| info.get("completion_cost_per_token")),
        );
        let cache_read = Self::non_negative_number(
            info.get("cache_read_input_token_cost")
                .or_else(|| info.get("cache_read_cost_per_token")),
        );
        let cache_creation = Self::non_negative_number(
            info.get("cache_creation_input_token_cost")
                .or_else(|| info.get("cache_creation_cost_per_token")),
        );
        if prompt.is_none()
            && generated.is_none()
            && cache_read.is_none()
            && cache_creation.is_none()
        {
            return None;
        }
        Some(ModelPricing {
            prompt: prompt.unwrap_or(0.0) * 1_000_000.0,
            generated: generated.unwrap_or(0.0) * 1_000_000.0,
            cache_read: cache_read.map(|value| value * 1_000_000.0),
            cache_creation: cache_creation.map(|value| value * 1_000_000.0),
            ..Default::default()
        })
    }

    fn string_list_field(object: &Value, names: &[&str]) -> Option<Vec<String>> {
        names.iter().find_map(|name| {
            object.get(*name).and_then(Value::as_array).map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect()
            })
        })
    }

    fn f32_field(object: &Value, names: &[&str]) -> Option<f32> {
        names
            .iter()
            .find_map(|name| Self::number(object.get(*name)))
            .filter(|value| value.is_finite())
            .map(|value| value as f32)
    }

    fn is_sonnet_five(row: &Value, info: &Value) -> bool {
        let routed_model = row
            .get("litellm_params")
            .and_then(|params| Self::string_field(params, &["model"]));
        [
            Self::string_field(row, &["id"]),
            Self::string_field(row, &["model_name"]),
            Self::string_field(row, &["model"]),
            routed_model,
            Self::string_field(info, &["base_model"]),
            Self::string_field(info, &["model"]),
        ]
        .into_iter()
        .flatten()
        .any(|model| model.to_ascii_lowercase().contains("sonnet-5"))
    }

    fn parse_reasoning(
        row: &Value,
        info: &Value,
        parameters: &HashSet<&str>,
    ) -> Option<Vec<String>> {
        if Self::bool_field(row, &["supports_reasoning"]) == Some(false) {
            return Some(Vec::new());
        }
        let explicit = Self::string_list_field(
            row,
            &["reasoning_effort_options", "supported_reasoning_efforts"],
        )
        .or_else(|| {
            Self::string_list_field(
                info,
                &["reasoning_effort_options", "supported_reasoning_efforts"],
            )
        });
        if explicit.is_some() {
            return explicit;
        }
        let supports_reasoning = Self::bool_field(row, &["supports_reasoning"])
            .or_else(|| Self::bool_field(info, &["supports_reasoning"]));
        if supports_reasoning == Some(false) {
            return Some(Vec::new());
        }
        if supports_reasoning != Some(true)
            && !parameters.contains("reasoning_effort")
            && !Self::is_sonnet_five(row, info)
        {
            return None;
        }
        let mut efforts = Vec::new();
        let mut has_explicit_effort_capability = false;
        for (name, supported) in [
            ("none", "supports_none_reasoning_effort"),
            ("minimal", "supports_minimal_reasoning_effort"),
            ("low", "supports_low_reasoning_effort"),
            ("medium", "supports_medium_reasoning_effort"),
            ("high", "supports_high_reasoning_effort"),
            ("xhigh", "supports_xhigh_reasoning_effort"),
            ("max", "supports_max_reasoning_effort"),
        ] {
            if let Some(is_supported) =
                Self::bool_field(row, &[supported]).or_else(|| Self::bool_field(info, &[supported]))
            {
                has_explicit_effort_capability = true;
                if is_supported {
                    efforts.push(name.to_string());
                }
            }
        }
        if efforts.is_empty() && !has_explicit_effort_capability {
            if Self::is_sonnet_five(row, info) {
                efforts.extend(["high".to_string(), "xhigh".to_string()]);
            } else {
                efforts.extend(["low".to_string(), "medium".to_string(), "high".to_string()]);
            }
        }
        Some(efforts)
    }

    fn parse_metadata(row: &Value) -> DeploymentMetadata {
        let info = Self::metadata_object(row);
        let parameters = Self::supported_parameters(row);
        let supported_parameters = Self::supported_parameters_array(row).map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
        let has_parameters = supported_parameters.is_some();
        let modalities = info
            .get("input_modalities")
            .or_else(|| info.get("modalities"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<HashSet<_>>()
            });
        let routed_model = row
            .get("litellm_params")
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let supports_tools = Self::bool_field(
            info,
            &[
                "supports_function_calling",
                "supports_tools",
                "supports_tool_choice",
            ],
        )
        .or_else(|| {
            has_parameters.then(|| {
                parameters
                    .iter()
                    .any(|parameter| matches!(*parameter, "tools" | "functions" | "tool_choice"))
            })
        });
        let has_input = |flag, kind| {
            Self::bool_field(info, &[flag]).or_else(|| {
                modalities.as_ref().map(|values| {
                    values
                        .iter()
                        .any(|value| refact_core::models_dev::modality_matches(value, kind))
                })
            })
        };
        let max_output_tokens = Self::usize_field(
            info,
            &["max_output_tokens", "max_tokens", "max_completion_tokens"],
        );
        let input_capacity = Self::usize_field(info, &["max_input_tokens"]);
        let total_context = Self::usize_field(
            info,
            &[
                "context_length",
                "max_context_length",
                "max_context_window",
                "max_model_len",
            ],
        );
        let (mode, mode_conflict) = Self::routing_mode(row);
        let routing_mode_missing = mode.is_none();
        let reasoning_opted_out = Self::bool_field(row, &["supports_reasoning"])
            .or_else(|| Self::bool_field(info, &["supports_reasoning"]))
            == Some(false);
        let supports_thinking =
            Self::bool_field(row, &["supports_thinking", "supports_thinking_budget"]).or_else(
                || Self::bool_field(info, &["supports_thinking", "supports_thinking_budget"]),
            );
        let supports_adaptive_thinking = Self::bool_field(
            row,
            &[
                "supports_adaptive_thinking",
                "supports_adaptive_thinking_budget",
            ],
        )
        .or_else(|| {
            Self::bool_field(
                info,
                &[
                    "supports_adaptive_thinking",
                    "supports_adaptive_thinking_budget",
                ],
            )
        });
        let max_thinking_tokens =
            Self::usize_field(row, &["max_thinking_tokens", "max_thinking_budget"]).or_else(|| {
                Self::usize_field(info, &["max_thinking_tokens", "max_thinking_budget"])
            });
        let live = LiveModelFields {
            display_name: Self::string_field(info, &["display_name", "model_name"]),
            n_ctx: None,
            max_output_tokens,
            supports_tools,
            supports_parallel_tools: Self::bool_field(
                info,
                &[
                    "supports_parallel_function_calling",
                    "supports_parallel_tools",
                ],
            )
            .or_else(|| has_parameters.then(|| parameters.contains("parallel_tool_calls"))),
            supports_strict_tools: Self::bool_field(
                info,
                &[
                    "supports_response_schema",
                    "supports_strict_tools",
                    "supports_json_schema",
                ],
            )
            .or_else(|| {
                has_parameters.then(|| {
                    parameters
                        .iter()
                        .any(|parameter| matches!(*parameter, "response_format" | "json_schema"))
                })
            }),
            supports_vision: has_input("supports_vision", "image"),
            supports_audio: has_input("supports_audio_input", "audio"),
            supports_video: has_input("supports_video_input", "video"),
            supports_pdf: has_input("supports_pdf_input", "pdf"),
            supports_clicks: Self::bool_field(
                info,
                &["supports_computer_use", "supports_clicks", "supports_click"],
            ),
            reasoning_effort_options: Self::parse_reasoning(row, info, &parameters),
            supports_thinking_budget: if reasoning_opted_out {
                Some(false)
            } else {
                supports_thinking.or_else(|| max_thinking_tokens.map(|_| true))
            },
            supports_adaptive_thinking_budget: if reasoning_opted_out {
                Some(false)
            } else {
                supports_adaptive_thinking
            },
            max_thinking_tokens,
            supports_cache_control: Self::bool_field(
                row,
                &[
                    "supports_prompt_caching",
                    "supports_cache_control",
                    "supports_caching",
                ],
            )
            .or_else(|| {
                Self::bool_field(
                    info,
                    &[
                        "supports_prompt_caching",
                        "supports_cache_control",
                        "supports_caching",
                    ],
                )
            }),
            tokenizer: Self::string_field_allow_empty(info, &["tokenizer"])
                .and_then(Self::safe_tokenizer),
            pricing: Self::parse_pricing(info),
            supports_temperature: Self::bool_field(info, &["supports_temperature"])
                .or_else(|| has_parameters.then(|| parameters.contains("temperature"))),
            default_temperature: Self::f32_field(info, &["default_temperature"]),
            default_max_tokens: Self::usize_field(
                info,
                &["default_max_tokens", "default_max_completion_tokens"],
            ),
            supports_web_search: Self::bool_field(
                info,
                &["supports_web_search", "supports_web_search_preview"],
            )
            .or_else(|| has_parameters.then(|| parameters.contains("web_search_options"))),
            supports_max_completion_tokens: Self::bool_field(
                info,
                &["supports_max_completion_tokens"],
            )
            .or_else(|| has_parameters.then(|| parameters.contains("max_completion_tokens"))),
            supported_parameters,
            wire_format_override: None,
            endpoint_override: None,
            base_model: Self::string_field(info, &["base_model", "model"])
                .or_else(|| routed_model.clone()),
            upstream_provider: Self::string_field(
                info,
                &["litellm_provider", "custom_llm_provider", "provider"],
            )
            .or_else(|| {
                row.get("litellm_params").and_then(|params| {
                    Self::string_field(params, &["custom_llm_provider", "litellm_provider"])
                })
            })
            .or_else(|| Self::string_field(row, &["litellm_provider", "provider"])),
            api_mode: mode.clone(),
            ..Default::default()
        };
        DeploymentMetadata {
            live,
            input_capacity,
            total_context,
            prompt_price_explicit: Self::non_negative_number(
                info.get("input_cost_per_token")
                    .or_else(|| info.get("prompt_cost_per_token")),
            )
            .is_some(),
            generated_price_explicit: Self::non_negative_number(
                info.get("output_cost_per_token")
                    .or_else(|| info.get("completion_cost_per_token")),
            )
            .is_some(),
            routed_model,
            mode,
            routing_mode_missing,
            mode_conflict,
            ..Default::default()
        }
    }

    fn merge_metadata(existing: &mut DeploymentMetadata, next: DeploymentMetadata) {
        fn min_some<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, None) => a,
                (None, b) => b,
            }
        }
        fn conservative_bool(a: Option<bool>, b: Option<bool>) -> Option<bool> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a && b),
                (Some(a), None) => Some(a),
                (None, b) => b,
            }
        }
        fn max_optional(a: Option<f64>, b: Option<f64>) -> Option<f64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, None) => a,
                (None, b) => b,
            }
        }
        fn merge_equal<T: PartialEq>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) if a == b => Some(a),
                (Some(_), Some(_)) => None,
                (a, None) => a,
                (None, b) => b,
            }
        }
        macro_rules! merge_bool {
            ($field:ident) => {
                existing.live.$field = conservative_bool(existing.live.$field, next.live.$field)
            };
        }
        macro_rules! merge_min {
            ($field:ident) => {
                existing.live.$field = min_some(existing.live.$field, next.live.$field)
            };
        }
        existing.input_capacity = min_some(existing.input_capacity, next.input_capacity);
        existing.total_context = min_some(existing.total_context, next.total_context);
        existing.prompt_price_explicit |= next.prompt_price_explicit;
        existing.generated_price_explicit |= next.generated_price_explicit;
        merge_min!(max_output_tokens);
        merge_min!(max_thinking_tokens);
        merge_min!(default_max_tokens);
        merge_bool!(supports_tools);
        merge_bool!(supports_parallel_tools);
        merge_bool!(supports_strict_tools);
        merge_bool!(supports_vision);
        merge_bool!(supports_audio);
        merge_bool!(supports_video);
        merge_bool!(supports_pdf);
        merge_bool!(supports_clicks);
        merge_bool!(supports_thinking_budget);
        merge_bool!(supports_adaptive_thinking_budget);
        merge_bool!(supports_cache_control);
        merge_bool!(supports_temperature);
        merge_bool!(supports_web_search);
        merge_bool!(supports_max_completion_tokens);
        match (&mut existing.live.pricing, next.live.pricing) {
            (Some(old), Some(new)) => {
                old.prompt = old.prompt.max(new.prompt);
                old.generated = old.generated.max(new.generated);
                old.cache_read = max_optional(old.cache_read, new.cache_read);
                old.cache_creation = max_optional(old.cache_creation, new.cache_creation);
            }
            (None, pricing) => existing.live.pricing = pricing,
            _ => {}
        }
        if existing.live.base_model.is_some()
            && next.live.base_model.is_some()
            && existing.live.base_model != next.live.base_model
        {
            existing.base_model_conflict = true;
        }
        existing.live.base_model = if existing.base_model_conflict {
            None
        } else {
            merge_equal(existing.live.base_model.take(), next.live.base_model)
        };
        if existing.live.tokenizer.is_some()
            && next.live.tokenizer.is_some()
            && existing.live.tokenizer != next.live.tokenizer
        {
            existing.tokenizer_conflict = true;
        }
        existing.live.tokenizer = if existing.tokenizer_conflict {
            None
        } else {
            merge_equal(existing.live.tokenizer.take(), next.live.tokenizer)
        };
        if let (Some(old), Some(new)) = (
            existing.live.reasoning_effort_options.as_ref(),
            next.live.reasoning_effort_options.as_ref(),
        ) {
            if !old.iter().any(|effort| new.contains(effort)) {
                existing.reasoning_conflict = true;
            }
        }
        existing.live.reasoning_effort_options = if existing.reasoning_conflict {
            None
        } else {
            match (
                existing.live.reasoning_effort_options.take(),
                next.live.reasoning_effort_options,
            ) {
                (Some(mut old), Some(new)) => {
                    old.retain(|effort| new.contains(effort));
                    Some(old)
                }
                (old, None) => old,
                (None, new) => new,
            }
        };
        existing.live.supported_parameters = match (
            existing.live.supported_parameters.take(),
            next.live.supported_parameters,
        ) {
            (Some(mut old), Some(new)) => {
                old.retain(|parameter| new.contains(parameter));
                Some(old)
            }
            (old, None) => old,
            (None, new) => new,
        };
        existing.live.display_name =
            merge_equal(existing.live.display_name.take(), next.live.display_name);
        existing.live.default_temperature = merge_equal(
            existing.live.default_temperature.take(),
            next.live.default_temperature,
        );
        existing.live.upstream_provider = merge_equal(
            existing.live.upstream_provider.take(),
            next.live.upstream_provider,
        );
        existing.live.api_mode = merge_equal(existing.live.api_mode.take(), next.live.api_mode);
        if existing.routed_model.is_some()
            && next.routed_model.is_some()
            && existing.routed_model != next.routed_model
        {
            existing.routed_model_conflict = true;
        }
        existing.routed_model = if existing.routed_model_conflict {
            None
        } else {
            merge_equal(existing.routed_model.take(), next.routed_model)
        };
        if existing.mode.is_some()
            && next.mode.is_some()
            && !existing
                .mode
                .as_ref()
                .unwrap()
                .eq_ignore_ascii_case(next.mode.as_ref().unwrap())
        {
            existing.mode_conflict = true;
        }
        let existing_responses = existing
            .mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("responses"));
        let next_responses = next
            .mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("responses"));
        if (existing.routing_mode_missing && next_responses)
            || (next.routing_mode_missing && existing_responses)
        {
            existing.mode_conflict = true;
        }
        existing.mode_conflict |= next.mode_conflict;
        existing.routing_mode_missing |= next.routing_mode_missing;
        existing.mode = if existing.mode_conflict {
            None
        } else {
            existing.mode.take().or(next.mode)
        };
    }

    fn rows(value: &Value) -> &[Value] {
        value
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| value.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn has_rows_shape(value: &Value) -> bool {
        value.is_array() || value.get("data").is_some_and(Value::is_array)
    }

    fn public_aliases(models: &Value) -> Vec<String> {
        let mut seen = HashSet::new();
        Self::rows(models)
            .iter()
            .filter_map(|row| {
                let id = row
                    .get("id")
                    .or_else(|| row.get("model_name"))?
                    .as_str()?
                    .trim();
                (!id.is_empty() && seen.insert(id.to_string())).then(|| id.to_string())
            })
            .collect()
    }

    fn info_by_public_alias(
        info: Option<&Value>,
        aliases: &HashSet<&str>,
    ) -> HashMap<String, DeploymentMetadata> {
        let mut result = HashMap::new();
        for row in info.into_iter().flat_map(Self::rows) {
            let Some(alias) = row
                .get("model_name")
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| aliases.contains(*s))
            else {
                continue;
            };
            let metadata = Self::parse_metadata(row);
            result
                .entry(alias.to_string())
                .and_modify(|old| Self::merge_metadata(old, metadata.clone()))
                .or_insert(metadata);
        }
        result
    }

    fn excluded_mode(mode: Option<&str>) -> bool {
        matches!(
            mode.map(|s| s.to_ascii_lowercase()).as_deref(),
            Some(
                "embedding"
                    | "embeddings"
                    | "rerank"
                    | "image_generation"
                    | "image"
                    | "audio"
                    | "speech"
                    | "transcription"
                    | "completion"
                    | "text_completion"
                    | "audio_speech"
                    | "audio_transcription"
            )
        )
    }

    fn clearly_non_chat_id(id: &str) -> bool {
        let normalized = id
            .to_ascii_lowercase()
            .replace('/', "-")
            .replace('_', "-")
            .replace('.', "-");
        normalized.split('-').any(|part| {
            matches!(
                part,
                "embedding"
                    | "embeddings"
                    | "embed"
                    | "rerank"
                    | "reranker"
                    | "image"
                    | "audio"
                    | "speech"
                    | "transcription"
                    | "tts"
            )
        })
    }

    fn available_from_discovery(
        &self,
        models_json: &Value,
        info_json: Option<&Value>,
        model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        let aliases = Self::public_aliases(models_json);
        let alias_set = aliases.iter().map(String::as_str).collect::<HashSet<_>>();
        let metadata = Self::info_by_public_alias(info_json, &alias_set);
        let configured_enabled = self
            .enabled_models
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let disabled = self
            .disabled_models
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let mut models = Vec::new();
        for id in aliases {
            let meta = metadata.get(&id).cloned().unwrap_or_else(|| {
                let mut meta = DeploymentMetadata::default();
                if id.to_ascii_lowercase().contains("sonnet-5") {
                    meta.live.reasoning_effort_options =
                        Some(vec!["high".to_string(), "xhigh".to_string()]);
                }
                meta
            });
            if meta.mode_conflict
                || meta.routed_model_conflict
                || Self::excluded_mode(meta.mode.as_deref())
                || (meta.mode.is_none() && Self::clearly_non_chat_id(&id))
            {
                continue;
            }
            let tokenizer_conflict = meta.tokenizer_conflict;
            let reasoning_conflict = meta.reasoning_conflict;
            let prompt_price_explicit = meta.prompt_price_explicit;
            let generated_price_explicit = meta.generated_price_explicit;
            let resolved = meta
                .routed_model
                .as_deref()
                .and_then(|model| resolve_model_caps(model_caps, model))
                .or_else(|| {
                    meta.live
                        .base_model
                        .as_deref()
                        .and_then(|model| resolve_model_caps(model_caps, model))
                })
                .or_else(|| resolve_model_caps(model_caps, &id));
            let mut live = meta.live;
            if let (Some(live_pricing), Some(catalog_pricing)) = (
                live.pricing.as_mut(),
                resolved
                    .as_ref()
                    .and_then(|resolved| resolved.caps.pricing.as_ref()),
            ) {
                if !prompt_price_explicit {
                    live_pricing.prompt = catalog_pricing.prompt;
                }
                if !generated_price_explicit {
                    live_pricing.generated = catalog_pricing.generated;
                }
                if live_pricing.cache_read.is_none() {
                    live_pricing.cache_read = catalog_pricing.cache_read;
                }
                if live_pricing.cache_creation.is_none() {
                    live_pricing.cache_creation = catalog_pricing.cache_creation;
                }
            }
            live.n_ctx = match (
                meta.total_context,
                meta.input_capacity,
                live.max_output_tokens,
            ) {
                (Some(total), _, _) => Some(total.min(MAX_DISCOVERED_CONTEXT_TOKENS)),
                (None, Some(input), Some(output)) => Some(
                    input
                        .saturating_add(output)
                        .min(MAX_DISCOVERED_CONTEXT_TOKENS),
                ),
                (None, Some(input), None) if resolved.is_none() => {
                    Some(input.min(MAX_DISCOVERED_CONTEXT_TOKENS))
                }
                _ => None,
            };
            live.max_output_tokens = live.max_output_tokens.map(|value| {
                value
                    .min(MAX_DISCOVERED_OUTPUT_TOKENS)
                    .min(live.n_ctx.unwrap_or(usize::MAX))
            });
            if meta
                .mode
                .as_deref()
                .is_some_and(|mode| mode.eq_ignore_ascii_case("responses"))
                || live
                    .api_mode
                    .as_deref()
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("responses"))
            {
                live.wire_format_override = Some(WireFormat::OpenaiResponses);
                live.endpoint_override = Some(format!("{}/v1/responses", self.base_url()));
            }
            let is_enabled = !disabled.contains(id.as_str());
            let mut model = available_model_from_catalog_and_live(
                &id,
                resolved.as_ref().map(|resolved| &resolved.caps),
                &live,
                is_enabled,
                32_768,
            );
            if tokenizer_conflict {
                model.tokenizer = None;
                model.live_fields.tokenizer = Some(String::new());
            }
            if reasoning_conflict {
                model.reasoning_effort_options = None;
                model.live_fields.reasoning_effort_options = Some(Vec::new());
            }
            models.push(model);
        }
        merge_custom_models(&mut models, &self.custom_models, &configured_enabled);
        models.sort_by(|a, b| a.id.cmp(&b.id));
        models
    }
}

impl LiteLLMProvider {
    pub async fn discover_models_strict(
        &self,
    ) -> Result<LiteLLMStrictListing, LiteLLMStrictDiscoveryError> {
        let scope = StrictDiscoveryScope::new(self)?;
        let client = strict_discovery_client()?;
        let rows = scope
            .rows(&client, DISCOVERY_MODEL_PATHS, DISCOVERY_TIMEOUT)
            .await?;
        let mut aliases = scope.list_aliases(rows)?;
        if !aliases.is_empty() {
            if let Ok(rows) = scope
                .rows(&client, DISCOVERY_INFO_PATHS, METADATA_ENRICHMENT_TIMEOUT)
                .await
            {
                strict_enrich(&mut aliases, &rows);
            }
        }
        Ok(LiteLLMStrictListing {
            aliases,
        })
    }

    pub fn validated_base_url(&self) -> Result<String, LiteLLMFailure> {
        validate_base_url(&self.endpoint)
    }

    pub fn validated_mcp_base_url(&self) -> Result<String, LiteLLMFailure> {
        match explicit_callback_url(self.mcp_gateway_url.as_deref()) {
            Some(raw) => validate_mcp_gateway_url(raw),
            None => self.validated_base_url(),
        }
    }

    pub fn validated_callback_override(&self) -> Result<Option<String>, LiteLLMFailure> {
        explicit_callback_url(self.oauth_callback_url.as_deref())
            .map(validate_mcp_oauth_callback_url)
            .transpose()
    }

    pub fn validated_callback_url(&self, http_port: u16) -> Result<String, LiteLLMFailure> {
        Ok(self
            .validated_callback_override()?
            .unwrap_or_else(|| format!("http://127.0.0.1:{http_port}{MCP_OAUTH_CALLBACK_PATH}")))
    }

    pub async fn resolve_bearer(&self, instance_id: &str) -> Result<LiteLLMBearer, LiteLLMFailure> {
        let bearer = match &self.credential {
            Some(spec) => credential::resolve(instance_id, spec, false)
                .await
                .map_err(|_| {
                    LiteLLMFailure::new(
                        LiteLLMFeatureState::AuthRequired,
                        "Credential command failed",
                    )
                })?,
            None => self.bearer_from_static(),
        };
        if bearer.trim().is_empty() {
            return Err(LiteLLMFailure::new(
                LiteLLMFeatureState::NotConfigured,
                "LiteLLM API key is not configured",
            ));
        }
        Ok(LiteLLMBearer::new(bearer))
    }

    pub async fn identity_fingerprint(&self, instance_id: &str) -> Result<String, LiteLLMFailure> {
        let bearer = self.resolve_bearer(instance_id).await?;
        self.fingerprint_for_bearer(instance_id, &bearer)
    }

    fn fingerprint_for_bearer(
        &self,
        instance_id: &str,
        bearer: &LiteLLMBearer,
    ) -> Result<String, LiteLLMFailure> {
        use sha2::{Digest, Sha256};
        let base = self.validated_base_url()?;
        let mut hasher = Sha256::new();
        for part in [instance_id, base.as_str(), bearer.expose()] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        let mcp_base = self.validated_mcp_base_url()?;
        if mcp_base != base {
            for part in ["mcp_gateway_url", mcp_base.as_str()] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        let mut headers = self.extra_headers.iter().collect::<Vec<_>>();
        headers.sort();
        for (name, value) in headers {
            for part in [name, value] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        if let Some(callback) = explicit_callback_url(self.oauth_callback_url.as_deref()) {
            for part in ["oauth_callback_url", callback] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        Ok(hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }

    pub fn mcp_endpoint(&self, server_name: &str) -> Result<String, LiteLLMFailure> {
        validate_mcp_server_name(server_name)?;
        Ok(format!(
            "{}/{server_name}/mcp",
            self.validated_mcp_base_url()?
        ))
    }

    async fn native_session(&self, instance_id: &str) -> Result<NativeSession, LiteLLMFailure> {
        let base = self.validated_base_url()?;
        let bearer = self.resolve_bearer(instance_id).await?;
        Ok(NativeSession::new(
            base,
            bearer,
            instance_id,
            self.credential.clone(),
            self.extra_headers.clone(),
        ))
    }

    pub async fn fetch_account(&self, instance_id: &str) -> LiteLLMAccountSnapshot {
        self.fetch_account_with_identity(instance_id).await.0
    }

    pub async fn fetch_account_with_identity(
        &self,
        instance_id: &str,
    ) -> (LiteLLMAccountSnapshot, Option<String>) {
        match self.native_session(instance_id).await {
            Ok(mut session) => {
                let snapshot = litellm_account::fetch_account(&mut session).await;
                let identity = self
                    .fingerprint_for_bearer(instance_id, &session.bearer)
                    .ok();
                (snapshot, identity)
            }
            Err(failure) => (LiteLLMAccountSnapshot::failed(failure), None),
        }
    }

    pub async fn fetch_usage(
        &self,
        instance_id: &str,
        query: &LiteLLMUsageQuery,
    ) -> LiteLLMUsageReport {
        self.fetch_usage_with_identity(instance_id, query).await.0
    }

    pub async fn fetch_usage_with_identity(
        &self,
        instance_id: &str,
        query: &LiteLLMUsageQuery,
    ) -> (LiteLLMUsageReport, Option<String>) {
        match self.native_session(instance_id).await {
            Ok(mut session) => {
                let report = litellm_usage::fetch_usage(&mut session, query).await;
                let identity = self
                    .fingerprint_for_bearer(instance_id, &session.bearer)
                    .ok();
                (report, identity)
            }
            Err(failure) => (LiteLLMUsageReport::failed(query, failure), None),
        }
    }

    pub async fn fetch_mcp_inventory(&self, instance_id: &str) -> LiteLLMMcpInventory {
        match self.native_session(instance_id).await {
            Ok(mut session) => litellm_account::fetch_mcp_inventory(&mut session).await,
            Err(failure) => LiteLLMMcpInventory::failed(failure),
        }
    }

    pub async fn fetch_mcp_status(
        &self,
        instance_id: &str,
        server_ids: &[String],
    ) -> litellm_account::LiteLLMMcpStatusSnapshot {
        match self.native_session(instance_id).await {
            Ok(mut session) => litellm_account::fetch_mcp_status(&mut session, server_ids).await,
            Err(failure) => litellm_account::LiteLLMMcpStatusSnapshot::failed(failure),
        }
    }
}

fn explicit_callback_url(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn validate_mcp_gateway_url(raw: &str) -> Result<String, LiteLLMFailure> {
    let invalid = || {
        LiteLLMFailure::new(
        LiteLLMFeatureState::NotConfigured,
        "MCP Gateway URL must be HTTPS (HTTP only for loopback), without credentials, query, fragment, encoded characters or unsafe path segments",
    )
    };
    let raw = raw.trim().trim_end_matches('/');
    if raw
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '%' | '\\' | '?' | '#'))
    {
        return Err(invalid());
    }
    let parsed = url::Url::parse(raw).map_err(|_| invalid())?;
    let loopback = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(invalid()),
    };
    if (parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.cannot_be_a_base()
    {
        return Err(invalid());
    }
    let authority_and_path = raw.split_once("://").ok_or_else(invalid)?.1;
    let raw_path = authority_and_path
        .find('/')
        .map(|at| &authority_and_path[at..])
        .unwrap_or("");
    if !raw_path.is_empty()
        && (parsed.path() != raw_path
            || !raw_path[1..].split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
            }))
    {
        return Err(invalid());
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

pub fn validate_mcp_oauth_callback_url(raw: &str) -> Result<String, LiteLLMFailure> {
    let invalid = || {
        LiteLLMFailure::new(
            LiteLLMFeatureState::NotConfigured,
            "OAuth callback URL must be HTTPS (HTTP only for loopback) without credentials, query, fragment or encoded characters, and its path must end with /v1/mcp/oauth/callback",
        )
    };
    let raw = raw.trim();
    if raw
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '%' | '\\' | '?' | '#'))
    {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.cannot_be_a_base()
    {
        return Err(invalid());
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(invalid()),
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(invalid());
    }
    let after_scheme = raw.split_once("://").ok_or_else(invalid)?.1;
    let raw_path = &after_scheme[after_scheme.find('/').ok_or_else(invalid)?..];
    if url.path() != raw_path || !raw_path.ends_with(MCP_OAUTH_CALLBACK_PATH) {
        return Err(invalid());
    }
    let safe_segments = raw_path[1..].split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    });
    if !safe_segments {
        return Err(invalid());
    }
    Ok(url.to_string())
}

pub(crate) fn normalize_base_url(endpoint: &str) -> String {
    let mut value = endpoint.trim().trim_end_matches('/').to_string();
    for suffix in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/completions",
        "/v1/embeddings",
        "/v1/models",
        "/models",
        "/v1",
    ] {
        if value.ends_with(suffix) {
            value.truncate(value.len() - suffix.len());
            break;
        }
    }
    value.trim_end_matches('/').to_string()
}

#[async_trait]
impl ProviderTrait for LiteLLMProvider {
    fn name(&self) -> &str {
        "litellm"
    }
    /// The listing enables a proxy model unless it is disabled, even when a custom entry
    /// overrides its capabilities, and a model only a custom entry defines when it is
    /// enabled (`merge_custom_models`). Without the proxy's list, every model the listing
    /// enables is selected under either reading of a custom entry.
    fn model_selected(&self, model_id: &str) -> bool {
        let enabled = self.enabled_models.iter().any(|entry| entry == model_id);
        let disabled = self.disabled_models.iter().any(|entry| entry == model_id);
        !disabled || (self.custom_models.contains_key(model_id) && enabled)
    }
    fn display_name(&self) -> &str {
        "LiteLLM"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn ProviderTrait> {
        Box::new(self.clone())
    }
    fn default_wire_format(&self) -> WireFormat {
        WireFormat::OpenaiChatCompletions
    }
    fn model_filter_regex(&self) -> Option<&'static str> {
        None
    }

    fn provider_schema(&self) -> &'static str {
        r#"
fields:
  enabled:
    f_type: boolean
    f_desc: "Enable this LiteLLM provider and expose its enabled models in global model selectors"
    f_label: "Enable Provider"
    f_default: false
  endpoint:
    f_type: string_long
    f_desc: "LiteLLM Proxy base URL. Models and deployment metadata are discovered dynamically from the proxy."
    f_placeholder: "http://localhost:4000"
    f_label: "Endpoint"
    f_default: "http://localhost:4000"
  api_key:
    f_type: string_long
    f_desc: "LiteLLM Proxy API key (literal value or $ENV_VAR)"
    f_label: "API Key"
  credential:
    f_type: string_long
    f_object: true
    f_desc: "Optional command-backed bearer credential. Clear API Key before enabling it. The output is never stored or logged."
    f_label: "Credential Command"
    f_placeholder: "type: command\ncommand: credential-helper\nargs: [token]"
    f_confirmation: true
    f_extra: true
  extra_headers:
    f_type: string_long
    f_desc: "Advanced JSON/YAML object of additional HTTP headers. Values are redacted when read back."
    f_label: "Extra Headers"
    f_extra: true
  supports_cache_control:
    f_type: boolean
    f_desc: "Allow cache-control fields for models routed through this proxy"
    f_label: "Enable Cache Control"
    f_default: false
    f_extra: true
  oauth_callback_url:
    f_type: string_long
    f_desc: "Optional externally reachable URL of this engine's MCP OAuth callback, used for sign-in to managed LiteLLM MCP servers. You must configure an ingress/reverse-proxy route that forwards it to this engine's /v1/mcp/oauth/callback. Must be HTTPS (HTTP only for loopback) and end with /v1/mcp/oauth/callback; a path prefix is allowed. Leave empty to use http://127.0.0.1:<port>/v1/mcp/oauth/callback on the same machine or through a port-forward. Daemon-managed workers use a temporary callback-only port. Changing it requires reconfirming managed MCP connections."
    f_label: "MCP OAuth Callback URL"
    f_placeholder: "https://refact.example.com/v1/mcp/oauth/callback"
    f_extra: true
  mcp_gateway_url:
    f_type: string_long
    f_desc: "Optional canonical gateway base URL for managed MCP and OAuth traffic only. Leave empty to use Endpoint. Set this when the gateway advertises a different public MCP host; only configure a trusted gateway because your provider API key is sent there. Must use HTTPS (HTTP only for loopback); an ingress path prefix is allowed. Changing it requires reconfirming managed MCP connections. Model, usage and inventory API traffic continues to use Endpoint."
    f_label: "MCP Gateway URL"
    f_placeholder: "https://gateway.example.com"
    f_extra: true
    f_confirmation: true
description: |
  LiteLLM Proxy with dynamic discovery of public model aliases and safe model metadata.
available:
  on_your_laptop_possible: true
  when_isolated_possible: true
"#
    }

    fn provider_settings_apply(&mut self, yaml: serde_yaml::Value) -> Result<(), String> {
        let mut endpoint = self.endpoint.clone();
        let mut api_key = self.api_key.clone();
        let mut credential_spec = self.credential.clone();
        let mut enabled = self.enabled;
        let mut supports_cache_control = self.supports_cache_control;
        let mut extra_headers = self.extra_headers.clone();
        let mut enabled_models = self.enabled_models.clone();
        let mut disabled_models = self.disabled_models.clone();
        let mut custom_models = self.custom_models.clone();
        let mut oauth_callback_url = self.oauth_callback_url.clone();
        let mut mcp_gateway_url = self.mcp_gateway_url.clone();
        if let Some(value) = yaml.get("api_key").and_then(|v| v.as_str()) {
            if value != "***" {
                api_key = value.to_string();
            }
        }
        if let Some(value) = yaml.get("credential") {
            credential_spec = if value.is_null() {
                None
            } else {
                let spec: CredentialSpec = serde_yaml::from_value(value.clone())
                    .map_err(|_| "invalid credential configuration".to_string())?;
                spec.validate()?;
                Some(spec)
            };
        }
        if !api_key.trim().is_empty() && credential_spec.is_some() {
            return Err("api_key and credential are mutually exclusive".to_string());
        }
        if let Some(value) = yaml.get("endpoint").and_then(|v| v.as_str()) {
            let normalized = normalize_base_url(value);
            if normalized.is_empty() {
                return Err("endpoint must not be empty".to_string());
            }
            endpoint = normalized;
        }
        if let Some(value) = yaml.get("enabled").and_then(|v| v.as_bool()) {
            enabled = value;
        }
        if let Some(value) = yaml.get("supports_cache_control").and_then(|v| v.as_bool()) {
            supports_cache_control = value;
        }
        if let Some(value) = yaml.get("extra_headers") {
            let parsed = parse_extra_headers_value(value)?;
            extra_headers = extra_headers_mapping_to_hash_map(Some(&extra_headers), &parsed);
        }
        parse_enabled_models(&yaml, &mut enabled_models);
        if let Some(values) = yaml
            .get("disabled_models")
            .and_then(|value| value.as_sequence())
        {
            disabled_models = values
                .iter()
                .filter_map(|value| value.as_str())
                .map(str::to_string)
                .collect();
        }
        parse_custom_models(&yaml, &mut custom_models);
        if let Some(value) = yaml.get("oauth_callback_url") {
            oauth_callback_url = if value.is_null() {
                None
            } else {
                let raw = value
                    .as_str()
                    .ok_or_else(|| "oauth_callback_url must be a string".to_string())?;
                match explicit_callback_url(Some(raw)) {
                    Some(raw) => Some(
                        validate_mcp_oauth_callback_url(raw).map_err(|failure| failure.message)?,
                    ),
                    None => None,
                }
            };
        }

        if let Some(value) = yaml.get("mcp_gateway_url") {
            mcp_gateway_url = if value.is_null() {
                None
            } else {
                let raw = value
                    .as_str()
                    .ok_or_else(|| "mcp_gateway_url must be a string".to_string())?;
                explicit_callback_url(Some(raw))
                    .map(validate_mcp_gateway_url)
                    .transpose()
                    .map_err(|failure| failure.message)?
            };
        }

        self.endpoint = endpoint;
        self.api_key = api_key;
        self.credential = credential_spec;
        self.enabled = enabled;
        self.supports_cache_control = supports_cache_control;
        self.extra_headers = extra_headers;
        self.enabled_models = enabled_models;
        self.disabled_models = disabled_models;
        self.custom_models = custom_models;
        self.oauth_callback_url = oauth_callback_url;
        self.mcp_gateway_url = mcp_gateway_url;
        Ok(())
    }

    fn provider_settings_as_json(&self) -> Value {
        let headers = self
            .extra_headers
            .keys()
            .map(|key| (key.clone(), "***".to_string()))
            .collect::<HashMap<_, _>>();
        json!({
            "endpoint": self.endpoint, "api_key": if self.api_key.is_empty() { "" } else { "***" },
            "credential": self.credential, "enabled": self.enabled,
            "enabled_models": self.enabled_models, "disabled_models": self.disabled_models,
            "custom_models": self.custom_models,
            "extra_headers": headers, "supports_cache_control": self.supports_cache_control,
            "oauth_callback_url": self.oauth_callback_url.as_deref().unwrap_or(""),
            "mcp_gateway_url": self.mcp_gateway_url.as_deref().unwrap_or("")
        })
    }

    fn build_runtime(&self) -> Result<ProviderRuntime, String> {
        if !self.api_key.trim().is_empty() && self.credential.is_some() {
            return Err("api_key and credential are mutually exclusive".into());
        }
        if let Some(spec) = &self.credential {
            spec.validate()?;
        }
        let base = self.base_url();
        Ok(ProviderRuntime {
            name: self.name().into(),
            display_name: self.display_name().into(),
            enabled: self.enabled && !base.is_empty(),
            readonly: false,
            wire_format: self.default_wire_format(),
            chat_endpoint: format!("{base}/v1/chat/completions"),

            api_key: self.bearer_from_static(),
            auth_token: String::new(),
            tokenizer_api_key: String::new(),
            extra_headers: self.extra_headers.clone(),
            supports_cache_control: self.supports_cache_control,
            chat_models: Vec::new(),
        })
    }

    fn credential(&self) -> Option<&CredentialSpec> {
        self.credential.as_ref()
    }
    fn has_credentials(&self) -> bool {
        !self.endpoint.trim().is_empty()
    }
    fn model_source(&self) -> ModelSource {
        ModelSource::Api
    }
    fn enabled_models(&self) -> &[String] {
        &self.enabled_models
    }
    fn disabled_models(&self) -> &[String] {
        &self.disabled_models
    }
    fn custom_models(&self) -> &HashMap<String, CustomModelConfig> {
        &self.custom_models
    }
    fn set_model_enabled(&mut self, model_id: &str, enabled: bool) {
        set_model_enabled_impl(&mut self.enabled_models, model_id, enabled);
        if enabled {
            self.disabled_models.retain(|disabled| disabled != model_id);
        } else if !self
            .disabled_models
            .iter()
            .any(|disabled| disabled == model_id)
        {
            self.disabled_models.push(model_id.to_string());
        }
    }
    fn add_custom_model(&mut self, model_id: String, config: CustomModelConfig) {
        self.custom_models.insert(model_id, config);
    }
    fn remove_custom_model(&mut self, model_id: &str) -> bool {
        self.custom_models.remove(model_id).is_some()
    }
    fn custom_model_pricing(&self, model_id: &str) -> Option<ModelPricing> {
        self.custom_models
            .get(model_id)
            .and_then(|c| c.pricing.clone())
    }

    async fn fetch_available_models(
        &self,
        http_client: &reqwest::Client,
        model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        self.fetch_available_models_for_instance(self.name(), http_client, model_caps)
            .await
    }

    async fn fetch_available_models_for_instance(
        &self,
        instance_id: &str,
        http_client: &reqwest::Client,
        model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        let mut auth = match self.discovery_auth(instance_id).await {
            Ok(value) => value,
            Err(_) => return self.get_custom_models_only(),
        };
        let Some(models) = self
            .discover_with_fallback(http_client, &DISCOVERY_MODEL_PATHS, &mut auth, true)
            .await
        else {
            return self.get_custom_models_only();
        };
        let info = tokio::time::timeout(
            METADATA_ENRICHMENT_TIMEOUT,
            self.discover_with_fallback(http_client, &DISCOVERY_INFO_PATHS, &mut auth, true),
        )
        .await
        .ok()
        .flatten();
        self.available_from_discovery(&models, info.as_ref(), model_caps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use LiteLLMStrictDiscoveryError as StrictError;
    use LiteLLMStrictEvidence::{NonChat, Unverified, VerifiedChat};

    const STRICT_FIXTURE_KEY: &str = "sk-fixture-proxy-bearer";

    #[test]
    fn model_selection_agrees_with_the_discovery_listing() {
        let tuned = CustomModelConfig {
            n_ctx: Some(4096),
            ..Default::default()
        };
        let provider = LiteLLMProvider {
            enabled: true,
            enabled_models: vec!["custom-only".into()],
            disabled_models: vec!["proxy-off".into()],
            custom_models: HashMap::from([
                ("proxy-tuned".into(), tuned.clone()),
                ("custom-only".into(), tuned),
            ]),
            ..Default::default()
        };
        let listing = serde_json::json!({
            "data": [{"id": "proxy-on"}, {"id": "proxy-tuned"}, {"id": "proxy-off"}],
        });
        let models = provider.available_from_discovery(&listing, None, &HashMap::new());
        assert_eq!(models.len(), 4);
        for model in &models {
            assert_eq!(
                provider.model_selected(&model.id),
                model.enabled,
                "{}",
                model.id
            );
        }
    }

    #[test]
    fn model_selection_never_refuses_what_either_listing_enables() {
        let tuned = CustomModelConfig {
            n_ctx: Some(4096),
            ..Default::default()
        };
        let mut provider = LiteLLMProvider {
            enabled: true,
            enabled_models: vec!["custom-only".into()],
            disabled_models: vec!["proxy-off".into()],
            custom_models: HashMap::from([
                ("proxy-tuned".into(), tuned.clone()),
                ("custom-only".into(), tuned.clone()),
                ("custom-unselected".into(), tuned),
            ]),
            ..Default::default()
        };
        let proxy = serde_json::json!({
            "data": [{"id": "proxy-on"}, {"id": "proxy-tuned"}, {"id": "proxy-off"}],
        });
        let listings = |provider: &LiteLLMProvider| {
            // Discovery answers with the proxy's list, or fails and lists custom models alone.
            let mut listed = provider.available_from_discovery(&proxy, None, &HashMap::new());
            listed.extend(provider.get_custom_models_only());
            listed
        };
        for model in listings(&provider) {
            if model.enabled {
                assert!(
                    provider.model_selected(&model.id),
                    "{} is listed but refused",
                    model.id
                );
            }
        }
        // A custom entry that no selection entry names is never listed as enabled, so no
        // turn is resolved for it.
        assert!(listings(&provider)
            .iter()
            .filter(|model| model.id == "custom-unselected")
            .all(|model| !model.enabled));
        // Deselecting a listed model always leaves an entry that refuses it.
        for id in ["proxy-on", "proxy-tuned", "custom-only"] {
            provider.set_model_enabled(id, false);
            assert!(!provider.model_selected(id), "{id} stayed selected");
            assert!(
                listings(&provider)
                    .iter()
                    .filter(|model| model.id == id)
                    .all(|model| !model.enabled),
                "{id}"
            );
        }
    }

    fn strict_fixture_provider(address: std::net::SocketAddr) -> LiteLLMProvider {
        LiteLLMProvider {
            endpoint: format!("http://{address}/prefix/v1/chat/completions"),
            api_key: STRICT_FIXTURE_KEY.into(),
            ..Default::default()
        }
    }

    async fn strict_read_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut received = Vec::new();
        let mut buffer = [0; 1024];
        while !received.ends_with(b"\r\n\r\n") {
            let len = socket.read(&mut buffer).await.unwrap();
            assert!(len > 0 && received.len() + len <= 8192);
            received.extend_from_slice(&buffer[..len]);
        }
        String::from_utf8(received).unwrap()
    }

    async fn strict_script(
        provider: &LiteLLMProvider,
        listener: &tokio::net::TcpListener,
        replies: &[(&str, &str, &str)],
    ) -> Result<LiteLLMStrictListing, StrictError> {
        use tokio::io::AsyncWriteExt;
        let server = async {
            for (path, status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = strict_read_request(&mut socket).await;
                assert!(request.starts_with(&format!("GET /prefix{path} HTTP/1.1\r\n")));
                let authorization = request
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    .map(|(_, value)| value.trim())
                    .collect::<Vec<_>>();
                let expected = format!("Bearer {}", provider.api_key);
                assert_eq!(authorization, [expected.as_str()]);
                for (name, value) in &provider.extra_headers {
                    assert!(request.lines().any(|line| line
                        .split_once(':')
                        .is_some_and(|(actual_name, actual_value)| actual_name
                            .eq_ignore_ascii_case(name)
                            && actual_value.trim() == value.as_str())));
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(server, provider.discover_models_strict()).1
        })
        .await
        .expect("strict discovery did not complete using the expected fixture requests")
    }

    #[tokio::test]
    async fn strict_distinguishes_proven_empty_from_malformed_listing() {
        use tokio::net::TcpListener;
        for (body, valid) in [
            (r#"{"object":"list","data":[]}"#, true),
            (r#"[]"#, true),
            (r#"{"data":[null]}"#, false),
            (r#"{"data":[{"id":"live"},{"id":"   "}]}"#, false),
            (r#"{"data":[{"id":"live","model_name":"other"}]}"#, false),
            (r#"{"data":[{"id":"other","id":"live"}]}"#, false),
            (r#"{"data":[{}],"data":[]}"#, false),
            (
                r#"{"data":[],"error":{"message":"credential rejected"}}"#,
                false,
            ),
            (r#"{"data":[],"has_more":true}"#, false),
            (r#"{"object":"list"}"#, false),
            (r#"{"data":{}}"#, false),
            (r#"{"data":["#, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut provider = strict_fixture_provider(listener.local_addr().unwrap());
            provider
                .custom_models
                .insert("custom-only".into(), CustomModelConfig::default());
            let result =
                strict_script(&provider, &listener, &[("/v1/models", "200 OK", body)]).await;
            if valid {
                assert!(result.unwrap().aliases.is_empty());
            } else {
                assert_eq!(result, Err(StrictError::MalformedListing), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn strict_separates_list_authority_from_complete_matching_metadata() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = strict_fixture_provider(listener.local_addr().unwrap());
        provider
            .custom_models
            .insert("custom-only".into(), CustomModelConfig::default());
        provider.disabled_models.push("chat-alias".into());
        let body = json!({"data": [
            {"id":"text-embedding-3-small"}, {"id":"chat-alias"}, {"id":"chat-alias"},
            {"id":"responses-alias"}, {"id":"listed-only", "mode":"chat", "context_length":4096, "max_output_tokens":256},
            {"id":"explicit-non-chat"}, {"id":"conflicting"}, {"id":"partial"}, {"id":"odd-mode"},
            {"id":"route-conflict"}
        ]}).to_string();
        let info = json!({"data": [
            {"model_name":"not-listed", "mode":"chat", "context_length":4096, "max_output_tokens":256},
            {"model_name":"chat-alias", "litellm_params":{"model":"openai/some-upstream"},
              "model_info":{"mode":"chat", "context_length":4096, "max_output_tokens":256}},
            {"model_name":"responses-alias", "litellm_params":{"api_mode":"responses"},
              "model_info":{"max_input_tokens":8192, "max_completion_tokens":512}},
            {"model_name":"explicit-non-chat", "model_info":{"mode":"embedding"}},
            {"model_name":"conflicting", "mode":"chat", "context_length":4096, "max_output_tokens":256},
            {"model_name":"conflicting", "mode":"chat", "context_length":4096, "max_output_tokens":128},
            {"model_name":"partial", "mode":"chat", "context_length":4096},
            {"model_name":"partial", "mode":"chat", "max_output_tokens":256},
            {"model_name":"odd-mode", "mode":"future_mode", "context_length":4096, "max_output_tokens":256},
            {"model_name":"route-conflict", "litellm_params":{"model":"upstream/a"},
              "model_info":{"mode":"chat", "context_length":4096, "max_output_tokens":256}},
            {"model_name":"route-conflict", "litellm_params":{"model":"upstream/b"},
              "model_info":{"mode":"chat", "context_length":4096, "max_output_tokens":256}}
        ]}).to_string();
        let listing = strict_script(
            &provider,
            &listener,
            &[
                ("/v1/models", "200 OK", &body),
                ("/v1/model/info", "200 OK", &info),
            ],
        )
        .await
        .unwrap();
        let actual = listing
            .aliases
            .iter()
            .map(|alias| (alias.id.as_str(), alias.evidence))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [
                (
                    "chat-alias",
                    VerifiedChat {
                        wire_format: WireFormat::OpenaiChatCompletions,
                        context_tokens: 4096,
                        output_tokens: 256
                    }
                ),
                ("conflicting", Unverified),
                ("explicit-non-chat", NonChat),
                ("listed-only", Unverified),
                ("odd-mode", Unverified),
                ("partial", Unverified),
                (
                    "responses-alias",
                    VerifiedChat {
                        wire_format: WireFormat::OpenaiResponses,
                        context_tokens: 8704,
                        output_tokens: 512
                    }
                ),
                ("route-conflict", Unverified),
                ("text-embedding-3-small", Unverified),
            ]
        );
    }

    #[test]
    fn strict_rejects_incomplete_conflicting_or_out_of_range_route_proofs() {
        for patch in [
            json!({"model_info":{"mode":"responses"}}),
            json!({"litellm_params":{"api_mode":"embedding"}}),
            json!({"litellm_params":{"api_mode":null}}),
            json!({"max_context_length":8192}),
            json!({"max_input_tokens":8192}),
            json!({"max_output_tokens":0}),
            json!({"max_output_tokens":1.5}),
            json!({"max_output_tokens":"256"}),
            json!({"max_output_tokens":4096}),
            json!({"context_length":MAX_DISCOVERED_CONTEXT_TOKENS + 1}),
            json!({"max_output_tokens":MAX_DISCOVERED_OUTPUT_TOKENS + 1}),
            json!({"mode":null}),
        ] {
            let mut row = json!({"mode":"chat", "context_length":4096, "max_output_tokens":256});
            row.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert!(strict_deployment(&row).is_none(), "{row}");
        }
        assert!(strict_deployment(&json!({
            "mode":"chat", "context_length":4096, "litellm_params":{"max_tokens":256}
        }))
        .is_none());
    }

    #[tokio::test]
    async fn strict_preflight_refuses_env_helpers_and_auth_or_host_overrides() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = strict_fixture_provider(listener.local_addr().unwrap());
        for key in ["", "  ", "$PATH", "***", "bad\r\nkey"] {
            let candidate = LiteLLMProvider {
                api_key: key.into(),
                ..provider.clone()
            };
            assert_eq!(
                candidate.discover_models_strict().await,
                Err(StrictError::InvalidApiKey)
            );
        }
        let candidate = LiteLLMProvider {
            credential: Some(
                serde_yaml::from_str("type: command\ncommand: never-called-fixture-helper")
                    .unwrap(),
            ),
            ..provider.clone()
        };
        assert_eq!(
            candidate.discover_models_strict().await,
            Err(StrictError::CredentialHelperUnsupported)
        );
        for header in [
            "aUtHoRiZaTiOn",
            "HOST",
            "Proxy-Authorization",
            "Cookie",
            "X-Api-Key",
            "X-LiteLLM-API-Key",
            "X-Forwarded-Host",
        ] {
            let candidate = LiteLLMProvider {
                extra_headers: HashMap::from([(header.into(), "opaque-override".into())]),
                ..provider.clone()
            };
            assert_eq!(
                candidate.discover_models_strict().await,
                Err(StrictError::HeaderOverride)
            );
        }
        let candidate = LiteLLMProvider {
            endpoint: format!("{}?auth=endpoint-secret", provider.endpoint),
            ..provider
        };
        assert_eq!(
            candidate.discover_models_strict().await,
            Err(StrictError::InvalidEndpoint)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn strict_fallback_is_fixed_and_unsupported_only() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = strict_fixture_provider(listener.local_addr().unwrap());
        provider
            .extra_headers
            .insert("X-Gateway-Region".into(), "owned-fixture-region".into());
        let listing = strict_script(
            &provider,
            &listener,
            &[
                ("/v1/models", "404 Not Found", ""),
                ("/models", "200 OK", r#"[{"id":"fallback"}]"#),
                ("/v1/model/info", "405 Method Not Allowed", ""),
                (
                    "/model/info",
                    "200 OK",
                    r#"{"data":[{"model_name":"fallback","mode":"embedding"}]}"#,
                ),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            listing.aliases,
            [LiteLLMStrictAlias {
                id: "fallback".into(),
                evidence: NonChat
            }]
        );
        let unauthorized = strict_script(
            &provider,
            &listener,
            &[("/v1/models", "401 Unauthorized", STRICT_FIXTURE_KEY)],
        )
        .await;
        assert_eq!(unauthorized, Err(StrictError::HttpStatus(401)));
        assert!(!format!("{unauthorized:?}").contains(STRICT_FIXTURE_KEY));
        for body in [
            r#"{"data":"malformed"}"#,
            r#"{"data":[{"model_name":"listed","mode":"embedding","mode":"chat","context_length":4096,"max_output_tokens":256}]}"#,
        ] {
            let result = strict_script(
                &provider,
                &listener,
                &[
                    ("/v1/models", "200 OK", r#"[{"id":"listed"}]"#),
                    ("/v1/model/info", "200 OK", body),
                ],
            )
            .await
            .unwrap();
            assert_eq!(
                result.aliases,
                [LiteLLMStrictAlias {
                    id: "listed".into(),
                    evidence: Unverified
                }]
            );
        }
    }

    #[tokio::test]
    async fn strict_refuses_reflected_bearer_or_extra_header_aliases() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = strict_fixture_provider(listener.local_addr().unwrap());
        let header_value = "scope-value-fixture";
        provider
            .extra_headers
            .insert("X-Gateway-Region".into(), header_value.into());
        for secret in [STRICT_FIXTURE_KEY, header_value] {
            let body =
                json!({"data":[{"id":"valid"},{"id":format!("alias-{secret}")}]}).to_string();
            let result =
                strict_script(&provider, &listener, &[("/v1/models", "200 OK", &body)]).await;
            assert_eq!(result, Err(StrictError::MalformedListing));
            assert!(!format!("{result:?}").contains(secret));
        }
    }

    #[tokio::test]
    async fn strict_bounds_declared_and_streamed_bodies() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        for chunked in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider = strict_fixture_provider(listener.local_addr().unwrap());
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = strict_read_request(&mut socket).await;
                let size = MAX_DISCOVERY_BODY_BYTES + 1;
                if chunked {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{size:X}\r\n"
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.write_all(&vec![b' '; size]).await.unwrap();
                    let _ = socket.write_all(b"\r\n0\r\n\r\n").await;
                } else {
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n");
                    socket.write_all(head.as_bytes()).await.unwrap();
                }
            };
            let result = tokio::time::timeout(Duration::from_secs(4), async {
                tokio::join!(server, provider.discover_models_strict()).1
            })
            .await
            .unwrap();
            assert_eq!(result, Err(StrictError::BodyTooLarge));
        }
    }

    #[tokio::test]
    async fn strict_does_not_follow_same_or_cross_origin_redirects() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = strict_fixture_provider(origin.local_addr().unwrap());
        for location in [
            "/reflected-destination".to_owned(),
            format!(
                "http://{}/reflected-destination",
                target.local_addr().unwrap()
            ),
        ] {
            let server = async {
                let (mut socket, _) = origin.accept().await.unwrap();
                let _ = strict_read_request(&mut socket).await;
                let response = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            };
            let result = tokio::time::timeout(Duration::from_secs(4), async {
                tokio::join!(server, provider.discover_models_strict()).1
            })
            .await
            .unwrap();
            assert_eq!(result, Err(StrictError::HttpStatus(302)));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(30), origin.accept())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), target.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn strict_timeout_covers_the_body_after_unsupported_fallback() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = strict_fixture_provider(listener.local_addr().unwrap());
        let scope = StrictDiscoveryScope::new(&provider).unwrap();
        let client = strict_discovery_client().unwrap();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(strict_read_request(&mut socket)
                .await
                .starts_with("GET /prefix/v1/models "));
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            drop(socket);
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(strict_read_request(&mut socket)
                .await
                .starts_with("GET /prefix/models "));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n[")
                .await
                .unwrap();
            socket
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(
                server,
                scope.rows(&client, DISCOVERY_MODEL_PATHS, Duration::from_millis(500))
            )
        })
        .await
        .unwrap();
        assert_eq!(result, Err(StrictError::Timeout));
    }

    #[test]
    fn schema_and_config_validate_and_redact() {
        let mut provider = LiteLLMProvider::default();
        assert!(provider
            .provider_schema()
            .contains("f_label: \"Enable Provider\""));
        assert!(provider.provider_schema().contains("f_confirmation: true"));
        assert!(provider
            .provider_schema()
            .contains("discovered dynamically"));
        provider
            .provider_settings_apply(
                serde_yaml::from_str("api_key: secret\nextra_headers:\n  X-Token: hidden\n")
                    .unwrap(),
            )
            .unwrap();
        let settings = provider.provider_settings_as_json();
        assert_eq!(settings["api_key"], "***");
        assert_eq!(settings["extra_headers"]["X-Token"], "***");
        let error = provider
            .provider_settings_apply(
                serde_yaml::from_str("credential:\n  type: command\n  command: helper\n").unwrap(),
            )
            .unwrap_err();
        assert!(error.contains("mutually exclusive"));
    }

    #[test]
    fn oauth_callback_defaults_to_local_and_accepts_explicit_remote_urls() {
        let mut provider = LiteLLMProvider::default();
        assert!(provider.provider_schema().contains("oauth_callback_url:"));
        assert!(provider.provider_schema().contains("port-forward"));
        assert_eq!(
            provider.validated_callback_url(8001).unwrap(),
            "http://127.0.0.1:8001/v1/mcp/oauth/callback"
        );
        assert_eq!(
            provider.provider_settings_as_json()["oauth_callback_url"],
            ""
        );

        for (input, expected) in [
            (
                "https://refact.example.com/v1/mcp/oauth/callback",
                "https://refact.example.com/v1/mcp/oauth/callback",
            ),
            (
                " https://Refact.Example.com:8443/engine-1/v1/mcp/oauth/callback ",
                "https://refact.example.com:8443/engine-1/v1/mcp/oauth/callback",
            ),
            (
                "http://localhost:9000/v1/mcp/oauth/callback",
                "http://localhost:9000/v1/mcp/oauth/callback",
            ),
            (
                "http://[::1]:9000/v1/mcp/oauth/callback",
                "http://[::1]:9000/v1/mcp/oauth/callback",
            ),
        ] {
            provider
                .provider_settings_apply(
                    serde_yaml::from_str(&format!("oauth_callback_url: \"{input}\"\n")).unwrap(),
                )
                .unwrap();
            assert_eq!(provider.oauth_callback_url.as_deref(), Some(expected));
            assert_eq!(
                provider.validated_callback_override().unwrap().as_deref(),
                Some(expected)
            );
            assert_eq!(provider.validated_callback_url(8001).unwrap(), expected);
            assert_eq!(
                provider.provider_settings_as_json()["oauth_callback_url"],
                expected
            );
        }

        provider
            .provider_settings_apply(serde_yaml::from_str("oauth_callback_url: \"  \"\n").unwrap())
            .unwrap();
        assert!(provider.oauth_callback_url.is_none());
        provider.oauth_callback_url = Some("https://a.example/v1/mcp/oauth/callback".into());
        provider
            .provider_settings_apply(serde_yaml::from_str("oauth_callback_url: null\n").unwrap())
            .unwrap();
        assert!(provider.oauth_callback_url.is_none());
        provider.oauth_callback_url = Some("   ".into());
        assert_eq!(provider.validated_callback_override().unwrap(), None);
        assert_eq!(
            provider.validated_callback_url(7).unwrap(),
            "http://127.0.0.1:7/v1/mcp/oauth/callback"
        );
    }

    #[tokio::test]
    async fn mcp_gateway_override_is_explicit_and_identity_bound_without_changing_api() {
        let mut provider = LiteLLMProvider {
            endpoint: "https://api.example/proxy".into(),
            api_key: "test-key".into(),
            ..Default::default()
        };
        let identity = provider.identity_fingerprint("work").await.unwrap();
        assert_eq!(
            provider.mcp_endpoint("Fibery").unwrap(),
            "https://api.example/proxy/Fibery/mcp"
        );
        assert!(serde_json::to_value(&provider)
            .unwrap()
            .get("mcp_gateway_url")
            .is_none());
        assert_eq!(provider.provider_settings_as_json()["mcp_gateway_url"], "");
        assert!(provider.provider_schema().contains("MCP Gateway URL"));
        provider
            .provider_settings_apply(
                serde_yaml::from_str("mcp_gateway_url: 'https://api.example/proxy/'").unwrap(),
            )
            .unwrap();
        assert_eq!(
            provider.identity_fingerprint("work").await.unwrap(),
            identity
        );
        provider
            .provider_settings_apply(
                serde_yaml::from_str("mcp_gateway_url: ' https://ui.example/proxy/v1/ '").unwrap(),
            )
            .unwrap();
        assert_eq!(
            provider.validated_base_url().unwrap(),
            "https://api.example/proxy"
        );
        assert_eq!(
            provider.mcp_endpoint("Fibery").unwrap(),
            "https://ui.example/proxy/v1/Fibery/mcp"
        );
        assert_eq!(
            provider.provider_settings_as_json()["mcp_gateway_url"],
            "https://ui.example/proxy/v1"
        );
        assert_ne!(
            provider.identity_fingerprint("work").await.unwrap(),
            identity
        );
        let roundtrip: LiteLLMProvider =
            serde_json::from_value(serde_json::to_value(&provider).unwrap()).unwrap();
        assert_eq!(roundtrip.mcp_gateway_url, provider.mcp_gateway_url);
        for clear in ["mcp_gateway_url: null", "mcp_gateway_url: '  '"] {
            provider
                .provider_settings_apply(serde_yaml::from_str(clear).unwrap())
                .unwrap();
            assert_eq!(provider.mcp_gateway_url, None);
            assert_eq!(
                provider.identity_fingerprint("work").await.unwrap(),
                identity
            );
            provider.mcp_gateway_url = Some("https://ui.example".into());
        }
    }

    #[test]
    fn mcp_gateway_rejects_unsafe_overrides_atomically_and_at_use() {
        for bad in [
            "http://gateway.example",
            "http://localhost.evil.example",
            "https://user:secret@example.com",
            "https://example.com?q=secret",
            "https://example.com#secret",
            "https://example.com/%2e%2e",
            "https://example.com/a/../b",
            "https://example.com/a//b",
            "https://example.com/a\\b",
            "file:///tmp/mcp",
        ] {
            let mut provider = LiteLLMProvider::default();
            assert!(
                provider
                    .provider_settings_apply(
                        serde_yaml::to_value(
                            json!({"endpoint":"https://changed.example", "mcp_gateway_url":bad})
                        )
                        .unwrap()
                    )
                    .is_err(),
                "{bad}"
            );
            assert_eq!(provider.endpoint, DEFAULT_ENDPOINT);
            assert_eq!(provider.mcp_gateway_url, None);
            provider.mcp_gateway_url = Some(bad.into());
            assert!(provider.mcp_endpoint("Fibery").is_err(), "{bad}");
            assert!(!format!("{provider:?}").contains("secret"));
        }
        for good in [
            "http://localhost:4000",
            "http://127.0.0.1:4000/proxy",
            "http://[::1]:4000",
            "https://gateway.example/proxy",
        ] {
            assert_eq!(validate_mcp_gateway_url(good).unwrap(), good);
        }
    }

    #[test]
    fn oauth_callback_rejects_unsafe_urls_at_save_and_initiation() {
        for bad in [
            "http://refact.example.com/v1/mcp/oauth/callback",
            "http://10.0.0.5/v1/mcp/oauth/callback",
            "http://127.0.0.1.evil.example/v1/mcp/oauth/callback",
            "ftp://refact.example.com/v1/mcp/oauth/callback",
            "https://user:pass@refact.example.com/v1/mcp/oauth/callback",
            "https://user@refact.example.com/v1/mcp/oauth/callback",
            "https://refact.example.com/v1/mcp/oauth/callback?x=1",
            "https://refact.example.com/v1/mcp/oauth/callback?",
            "https://refact.example.com/v1/mcp/oauth/callback#frag",
            "https://refact.example.com/v1/mcp/oauth/callback/",
            "https://refact.example.com/v1/mcp/oauth/callbackx",
            "https://refact.example.com/other",
            "https://refact.example.com",
            "https://refact.example.com/x/../v1/mcp/oauth/callback",
            "https://refact.example.com/./v1/mcp/oauth/callback",
            "https://refact.example.com//v1/mcp/oauth/callback",
            "https://refact.example.com/a%2Fb/v1/mcp/oauth/callback",
            "https://refact.example.com/v1/mcp/oauth/%63allback",
            "https://refact.example.com/a\\b/v1/mcp/oauth/callback",
            "https://refact.example.com/a b/v1/mcp/oauth/callback",
            "https://refact.example.com/..;/v1/mcp/oauth/callback",
            "not a url",
        ] {
            let mut provider = LiteLLMProvider {
                oauth_callback_url: Some("https://keep.example/v1/mcp/oauth/callback".into()),
                ..Default::default()
            };
            let yaml = serde_yaml::Mapping::from_iter([(
                serde_yaml::Value::from("oauth_callback_url"),
                serde_yaml::Value::from(bad),
            )]);
            assert!(
                provider
                    .provider_settings_apply(serde_yaml::Value::Mapping(yaml))
                    .is_err(),
                "save accepted {bad}"
            );
            assert_eq!(
                provider.oauth_callback_url.as_deref(),
                Some("https://keep.example/v1/mcp/oauth/callback")
            );
            provider.oauth_callback_url = Some(bad.to_string());
            let failure = provider.validated_callback_url(8001).unwrap_err();
            assert_eq!(failure.state, LiteLLMFeatureState::NotConfigured);
            assert!(!failure.message.contains(bad));
        }
        let mut provider = LiteLLMProvider::default();
        assert!(provider
            .provider_settings_apply(serde_yaml::from_str("oauth_callback_url: [1]\n").unwrap())
            .is_err());
    }

    #[test]
    fn oauth_callback_debug_is_url_safe() {
        let provider = LiteLLMProvider {
            oauth_callback_url: Some("https://user:secret@x.example/v1/mcp/oauth/callback".into()),
            ..Default::default()
        };
        let debug = format!("{provider:?}");
        assert!(!debug.contains("secret"));
        let provider = LiteLLMProvider {
            oauth_callback_url: Some("https://x.example/v1/mcp/oauth/callback".into()),
            ..Default::default()
        };
        assert!(format!("{provider:?}").contains("https://x.example/v1/mcp/oauth/callback"));
    }

    #[tokio::test]
    async fn oauth_callback_change_invalidates_identity_fingerprint() {
        let mut provider = LiteLLMProvider {
            api_key: "sk-test".into(),
            ..Default::default()
        };
        let local = provider.identity_fingerprint("litellm").await.unwrap();
        provider.oauth_callback_url = Some("  ".into());
        assert_eq!(
            provider.identity_fingerprint("litellm").await.unwrap(),
            local
        );
        provider.oauth_callback_url = Some("https://a.example/v1/mcp/oauth/callback".into());
        let remote_a = provider.identity_fingerprint("litellm").await.unwrap();
        provider.oauth_callback_url = Some("https://b.example/v1/mcp/oauth/callback".into());
        let remote_b = provider.identity_fingerprint("litellm").await.unwrap();
        assert_ne!(local, remote_a);
        assert_ne!(remote_a, remote_b);
    }

    #[test]
    fn endpoint_normalization_and_runtime_paths() {
        let mut provider = LiteLLMProvider::default();
        provider
            .provider_settings_apply(
                serde_yaml::from_str("endpoint: http://host:4000/v1/chat/completions\n").unwrap(),
            )
            .unwrap();
        assert_eq!(provider.endpoint, "http://host:4000");
        let runtime = provider.build_runtime().unwrap();
        assert_eq!(
            runtime.chat_endpoint,
            "http://host:4000/v1/chat/completions"
        );
    }

    #[test]
    fn filters_info_to_public_aliases_and_deduplicates_deployments() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data": [{"id":"public"}, {"id":"public"}]});
        let info = json!({"data": [
            {"model_name":"public", "model_info":{"max_input_tokens":8192}},
            {"model_name":"public", "model_info":{"max_input_tokens":4096}},
            {"model_name":"private", "model_info":{"max_input_tokens":999999}}
        ]});
        let result = provider.available_from_discovery(&models, Some(&info), &HashMap::new());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "public");
        assert_eq!(result[0].n_ctx, 4096);
    }

    #[test]
    fn merged_deployments_keep_only_supported_inputs_and_respect_explicit_denials() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data": [{"id":"model"}]});
        let info = json!({"data":[
            {"model_name":"model", "model_info":{"input_modalities":["image", "audio/wav", "video", "pdf"], "supports_vision":false}},
            {"model_name":"model", "model_info":{"supports_video_input":false, "supports_audio_input":true}}
        ]});
        let mut result = provider.available_from_discovery(&models, Some(&info), &HashMap::new());
        let model = result.pop().unwrap();
        assert!(model.supports_multimodality && model.supports_pdf && model.supports_audio);
        assert!(!model.supports_video && !model.supports_vision);
    }

    #[test]
    fn maps_metadata_pricing_capabilities_and_modes() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data":[{"id":"response-model"},{"id":"embedding-model"}]});
        let info = json!({"data":[
            {"model_name":"response-model", "model_info":{
                "mode":"responses", "max_input_tokens":100000, "max_output_tokens":12000,
                "input_cost_per_token":"0.000002", "output_cost_per_token":0.000006,
                "supports_function_calling":true, "supports_parallel_function_calling":true,
                "supports_response_schema":true, "supports_vision":true,
                "supports_prompt_caching":true,
                "supported_openai_params":["tools","parallel_tool_calls","response_format","reasoning_effort"],
                "supports_low_reasoning_effort":true, "supports_high_reasoning_effort":true,
                "supports_xhigh_reasoning_effort":true,
                "base_model":"openai/gpt-5", "tokenizer":"cl100k_base"
            }},
            {"model_name":"embedding-model", "model_info":{"mode":"embedding"}}
        ]});
        let result = provider.available_from_discovery(&models, Some(&info), &HashMap::new());
        assert_eq!(result.len(), 1);
        let model = &result[0];
        assert_eq!(model.n_ctx, 112000);
        assert_eq!(model.max_output_tokens, Some(12000));
        assert_eq!(model.pricing.as_ref().unwrap().prompt, 2.0);
        assert_eq!(model.pricing.as_ref().unwrap().generated, 6.0);
        assert!(
            model.supports_tools && model.supports_parallel_tools && model.supports_strict_tools
        );
        assert!(model.supports_multimodality && model.supports_cache_control);
        assert_eq!(
            model.reasoning_effort_options.as_deref(),
            Some(&["low".to_string(), "high".to_string(), "xhigh".to_string()][..])
        );
        assert_eq!(
            model.wire_format_override,
            Some(WireFormat::OpenaiResponses)
        );
        assert_eq!(
            model.endpoint_override.as_deref(),
            Some("http://localhost:4000/v1/responses")
        );
    }

    #[test]
    fn discovers_row_level_reasoning_efforts_exactly() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data":[{"id":"reasoning-model"}]});
        let info = json!({"data":[{
            "model_name":"reasoning-model",
            "supported_reasoning_efforts":["high","xhigh"],
            "supports_prompt_caching":true,
            "model_info":{
                "mode":"chat",
                "supported_reasoning_efforts":["low","medium"],
                "supports_prompt_caching":false
            }
        }]});

        let model = provider
            .available_from_discovery(&models, Some(&info), &HashMap::new())
            .pop()
            .unwrap();

        assert_eq!(
            model.reasoning_effort_options.as_deref(),
            Some(&["high".to_string(), "xhigh".to_string()][..])
        );
        assert!(model.supports_cache_control);
    }

    #[test]
    fn row_level_reasoning_opt_out_overrides_nested_reasoning_capabilities() {
        let provider = LiteLLMProvider::default();
        let model = provider
            .available_from_discovery(
                &json!({"data":[{"id":"reasoning-model"}]}),
                Some(&json!({"data":[{
                    "model_name":"reasoning-model",
                    "supports_reasoning":false,
                    "model_info":{
                        "supports_reasoning":true,
                        "supported_reasoning_efforts":["low","high"],
                        "supports_thinking":true,
                        "supports_adaptive_thinking":true,
                        "max_thinking_tokens":4096
                    }
                }]})),
                &HashMap::new(),
            )
            .pop()
            .unwrap();

        assert_eq!(model.reasoning_effort_options.as_deref(), Some(&[][..]));
        assert_eq!(model.live_fields.supports_thinking_budget, Some(false));
        assert_eq!(
            model.live_fields.supports_adaptive_thinking_budget,
            Some(false)
        );
    }

    #[test]
    fn canonical_supported_parameters_skip_invalid_candidates_consistently() {
        let metadata = LiteLLMProvider::parse_metadata(&json!({
            "model_name":"reasoning-model",
            "supported_parameters":null,
            "supported_openai_params":["reasoning_effort"],
            "model_info":{
                "supported_parameters":["tools"],
                "supported_openai_params":["temperature"]
            }
        }));

        assert_eq!(
            metadata.live.supported_parameters.as_deref(),
            Some(&["reasoning_effort".to_string()][..])
        );
        assert_eq!(
            metadata.live.reasoning_effort_options.as_deref(),
            Some(&["low".to_string(), "medium".to_string(), "high".to_string()][..])
        );
        assert_eq!(metadata.live.supports_tools, Some(false));

        let metadata = LiteLLMProvider::parse_metadata(&json!({
            "supported_parameters":"invalid",
            "supported_openai_params":null,
            "model_info":{
                "supported_parameters":"invalid",
                "supported_openai_params":["tools"]
            }
        }));
        assert_eq!(
            metadata.live.supported_parameters.as_deref(),
            Some(&["tools".to_string()][..])
        );
        assert_eq!(metadata.live.supports_tools, Some(true));
    }

    #[test]
    fn canonical_supported_parameters_prefer_row_and_generic_arrays() {
        let metadata = LiteLLMProvider::parse_metadata(&json!({
            "supported_parameters":["tools"],
            "supported_openai_params":["reasoning_effort"],
            "model_info":{
                "supported_parameters":["temperature"],
                "supported_openai_params":["max_completion_tokens"]
            }
        }));

        assert_eq!(
            metadata.live.supported_parameters.as_deref(),
            Some(&["tools".to_string()][..])
        );
        assert_eq!(metadata.live.supports_tools, Some(true));
        assert!(metadata.live.reasoning_effort_options.is_none());
    }

    #[test]
    fn sonnet_five_respects_explicit_reasoning_data_and_row_false() {
        for (row, expected) in [
            (
                json!({"model_name":"sonnet-5-alias","reasoning_effort_options":[]}),
                Vec::<String>::new(),
            ),
            (
                json!({"model_name":"sonnet-5-alias","supported_reasoning_efforts":["medium"]}),
                vec!["medium".to_string()],
            ),
            (
                json!({
                    "model_name":"sonnet-5-alias",
                    "supports_reasoning":false,
                    "model_info":{"supports_reasoning":true}
                }),
                Vec::<String>::new(),
            ),
            (
                json!({
                    "model_name":"sonnet-5-alias",
                    "supports_high_reasoning_effort":false,
                    "model_info":{"supports_high_reasoning_effort":true}
                }),
                Vec::<String>::new(),
            ),
        ] {
            assert_eq!(
                LiteLLMProvider::parse_metadata(&row)
                    .live
                    .reasoning_effort_options,
                Some(expected)
            );
        }
    }

    #[test]
    fn missing_info_keeps_unknown_public_model_available_and_merges_custom() {
        let mut provider = LiteLLMProvider::default();
        provider.custom_models.insert(
            "custom".into(),
            CustomModelConfig {
                n_ctx: Some(2048),
                ..Default::default()
            },
        );
        let result = provider.available_from_discovery(
            &json!({"data":[{"id":"unknown"}]}),
            None,
            &HashMap::new(),
        );
        assert_eq!(
            result.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["custom", "unknown"]
        );
        assert!(
            !result
                .iter()
                .find(|m| m.id == "unknown")
                .unwrap()
                .supports_tools
        );
        assert!(result.iter().find(|m| m.id == "unknown").unwrap().enabled);

        provider.set_model_enabled("unknown", false);
        let result = provider.available_from_discovery(
            &json!({"data":[{"id":"unknown"}]}),
            None,
            &HashMap::new(),
        );
        assert!(!result.iter().find(|m| m.id == "unknown").unwrap().enabled);
        assert_eq!(
            provider.provider_settings_as_json()["disabled_models"],
            json!(["unknown"])
        );
    }

    #[test]
    fn catalog_fields_survive_missing_live_fields_and_input_capacity_alone() {
        let provider = LiteLLMProvider::default();
        let caps = HashMap::from([(
            "openai/base".to_string(),
            ModelCapabilities {
                n_ctx: 128_000,
                max_output_tokens: 16_000,
                supports_tools: true,
                tokenizer: "openai".to_string(),
                ..Default::default()
            },
        )]);
        let models = json!({"data":[{"id":"alias"}]});
        let info = json!({"data":[{"model_name":"alias","litellm_params":{"model":"openai/base"},"model_info":{"max_input_tokens":64_000}}]});

        let model = provider
            .available_from_discovery(&models, Some(&info), &caps)
            .pop()
            .unwrap();

        assert_eq!(model.n_ctx, 128_000);
        assert_eq!(model.max_output_tokens, Some(16_000));
        assert!(model.supports_tools);
        assert_eq!(model.tokenizer.as_deref(), Some("openai"));
    }

    #[test]
    fn explicit_false_live_fields_override_catalog_true() {
        let provider = LiteLLMProvider::default();
        let caps = HashMap::from([(
            "base".to_string(),
            ModelCapabilities {
                n_ctx: 32_000,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_tools: true,
                supports_vision: true,
                supports_temperature: true,
                supports_cache_control: true,
                ..Default::default()
            },
        )]);
        let info = json!({"data":[{"model_name":"alias","model_info":{
            "base_model":"base", "supports_function_calling":false,
            "supports_parallel_function_calling":false, "supports_response_schema":false,
            "supports_vision":false, "supports_temperature":false,
            "supports_prompt_caching":false
        }}]});
        let model = provider
            .available_from_discovery(&json!({"data":[{"id":"alias"}]}), Some(&info), &caps)
            .pop()
            .unwrap();

        assert!(!model.supports_tools);
        assert!(!model.supports_parallel_tools);
        assert!(!model.supports_strict_tools);
        assert!(!model.supports_multimodality);
        assert!(!model.supports_temperature);
        assert!(!model.supports_cache_control);
    }

    #[test]
    fn conflicting_deployment_routing_is_excluded_and_metadata_is_cleared() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data":[{"id":"mode-conflict"},{"id":"route-conflict"},{"id":"metadata-conflict"}]});
        let info = json!({"data":[
            {"model_name":"mode-conflict","model_info":{"mode":"chat"}},
            {"model_name":"mode-conflict","model_info":{"mode":"embedding"}},
            {"model_name":"route-conflict","litellm_params":{"model":"a"},"model_info":{"mode":"chat"}},
            {"model_name":"route-conflict","litellm_params":{"model":"b"},"model_info":{"mode":"chat"}},
            {"model_name":"metadata-conflict","model_info":{"base_model":"a","tokenizer":"tok-a","reasoning_effort_options":["low"]}},
            {"model_name":"metadata-conflict","model_info":{"base_model":"b","tokenizer":"tok-b","reasoning_effort_options":["high"]}}
        ]});

        let result = provider.available_from_discovery(&models, Some(&info), &HashMap::new());

        assert_eq!(result.len(), 1);
        let model = &result[0];
        assert_eq!(model.id, "metadata-conflict");
        assert!(model.base_model.is_none());
        assert!(model.tokenizer.is_none());
        assert!(model.reasoning_effort_options.is_none());
    }

    #[test]
    fn extracts_real_litellm_names_into_typed_live_fields() {
        let provider = LiteLLMProvider::default();
        let info = json!({"data":[{"model_name":"real","litellm_params":{
            "model":"anthropic/claude", "custom_llm_provider":"anthropic"
        },"model_info":{
            "mode":"responses", "max_input_tokens":1000, "max_output_tokens":200,
            "cache_read_input_token_cost":0.000001, "cache_creation_input_token_cost":0.000002,
            "supports_computer_use":true, "supports_reasoning":true,
            "supported_reasoning_efforts":["low","high"], "supports_thinking":true,
            "supports_adaptive_thinking":true, "max_thinking_tokens":4096,
            "default_temperature":0.2, "default_max_tokens":123,
            "supports_web_search":true,
            "supported_openai_params":["tools","temperature","max_completion_tokens"]
        }}]});
        let model = provider
            .available_from_discovery(
                &json!({"data":[{"id":"real"}]}),
                Some(&info),
                &HashMap::new(),
            )
            .pop()
            .unwrap();

        assert_eq!(model.n_ctx, 1200);
        assert!(model.supports_clicks && model.supports_tools);
        assert!(model.supports_thinking_budget && model.supports_adaptive_thinking_budget);
        assert_eq!(model.max_thinking_tokens, Some(4096));
        assert_eq!(model.default_temperature, Some(0.2));
        assert_eq!(model.default_max_tokens, Some(123));
        assert!(model.supports_web_search && model.supports_max_completion_tokens);
        assert_eq!(model.upstream_provider.as_deref(), Some("anthropic"));
        assert_eq!(model.api_mode.as_deref(), Some("responses"));
        assert_eq!(
            model.wire_format_override,
            Some(WireFormat::OpenaiResponses)
        );
        assert_eq!(
            model.supported_parameters.as_deref(),
            Some(
                &[
                    "tools".to_string(),
                    "temperature".to_string(),
                    "max_completion_tokens".to_string()
                ][..]
            )
        );
    }

    #[test]
    fn tokenizer_validation_accepts_identifiers_and_rejects_secret_shapes() {
        for tokenizer in ["tiktoken", "my-tokenizer", "cl100k_base"] {
            assert_eq!(
                LiteLLMProvider::parse_metadata(&json!({"model_info":{"tokenizer":tokenizer}}))
                    .live
                    .tokenizer
                    .as_deref(),
                Some(tokenizer)
            );
        }
        for tokenizer in ["token=secret", "provider?key=secret", "Bearer abc123"] {
            assert!(LiteLLMProvider::parse_metadata(
                &json!({"model_info":{"tokenizer":tokenizer}})
            )
            .live
            .tokenizer
            .is_none());
        }
    }

    #[test]
    fn pricing_rejects_invalid_components_and_allows_catalog_fallback() {
        let provider = LiteLLMProvider::default();
        let caps = HashMap::from([(
            "base".to_string(),
            ModelCapabilities {
                pricing: Some(ModelPricing {
                    prompt: 3.0,
                    generated: 7.0,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )]);
        let info = json!({"data":[{"model_name":"alias","model_info":{
            "base_model":"base", "input_cost_per_token":null,
            "output_cost_per_token":"invalid", "cache_read_input_token_cost":-1,
            "cache_creation_input_token_cost":"NaN"
        }}]});
        let model = provider
            .available_from_discovery(&json!({"data":[{"id":"alias"}]}), Some(&info), &caps)
            .pop()
            .unwrap();
        let pricing = model.pricing.unwrap();
        assert_eq!(pricing.prompt, 3.0);
        assert_eq!(pricing.generated, 7.0);
        assert!(pricing.cache_read.is_none() && pricing.cache_creation.is_none());
    }

    #[test]
    fn routing_modes_are_collected_from_all_locations_and_ambiguity_is_excluded() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data":[
            {"id":"params-response"}, {"id":"internal-conflict"},
            {"id":"api-conflict"}, {"id":"response-plus-missing"}
        ]});
        let info = json!({"data":[
            {"model_name":"params-response","litellm_params":{"api_mode":"responses"}},
            {"model_name":"internal-conflict","mode":"chat","model_info":{"api_mode":"responses"}},
            {"model_name":"api-conflict","model_info":{"api_mode":"chat"}},
            {"model_name":"api-conflict","litellm_params":{"api_mode":"responses"}},
            {"model_name":"response-plus-missing","model_info":{"mode":"responses"}},
            {"model_name":"response-plus-missing","model_info":{"max_input_tokens":1000}}
        ]});
        let result = provider.available_from_discovery(&models, Some(&info), &HashMap::new());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "params-response");
        assert_eq!(
            result[0].wire_format_override,
            Some(WireFormat::OpenaiResponses)
        );
    }

    #[test]
    fn missing_metadata_filters_obvious_non_chat_names_but_keeps_unknown_chat_candidates() {
        let provider = LiteLLMProvider::default();
        let models = json!({"data":[
            {"id":"text-embedding-3-small"}, {"id":"rerank-v3"},
            {"id":"image_generation"}, {"id":"audio/tts-1"}, {"id":"company-model-v2"}
        ]});
        let result = provider.available_from_discovery(&models, None, &HashMap::new());
        assert_eq!(
            result
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["company-model-v2"]
        );
    }

    #[test]
    fn explicit_total_context_wins_and_clamps_output() {
        let provider = LiteLLMProvider::default();
        let info = json!({"data":[{"model_name":"alias","model_info":{
            "context_length":8000, "max_input_tokens":10000, "max_output_tokens":9000
        }}]});
        let model = provider
            .available_from_discovery(
                &json!({"data":[{"id":"alias"}]}),
                Some(&info),
                &HashMap::new(),
            )
            .pop()
            .unwrap();
        assert_eq!(model.n_ctx, 8000);
        assert_eq!(model.max_output_tokens, Some(8000));
    }

    #[test]
    fn conflict_clearing_preserves_explicit_empty_live_provenance() {
        let provider = LiteLLMProvider::default();
        let caps = HashMap::from([(
            "alias".to_string(),
            ModelCapabilities {
                tokenizer: "catalog-tokenizer".into(),
                reasoning_effort_options: Some(vec!["medium".into()]),
                ..Default::default()
            },
        )]);
        let info = json!({"data":[
            {"model_name":"alias","model_info":{"tokenizer":"one","reasoning_effort_options":["low"]}},
            {"model_name":"alias","model_info":{"tokenizer":"two","reasoning_effort_options":["high"]}}
        ]});
        let model = provider
            .available_from_discovery(&json!({"data":[{"id":"alias"}]}), Some(&info), &caps)
            .pop()
            .unwrap();
        assert!(model.tokenizer.is_none() && model.reasoning_effort_options.is_none());
        assert_eq!(model.live_fields.tokenizer.as_deref(), Some(""));
        assert_eq!(
            model.live_fields.reasoning_effort_options.as_deref(),
            Some(&[][..])
        );
    }

    #[test]
    fn settings_apply_is_transactional_and_uses_explicit_opt_outs() {
        let mut provider = LiteLLMProvider::default();
        provider.endpoint = "http://original".into();
        provider.enabled = false;
        let error = provider
            .provider_settings_apply(
                serde_yaml::from_str(
                    "endpoint: http://changed\nenabled: true\nextra_headers: []\n",
                )
                .unwrap(),
            )
            .unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(provider.endpoint, "http://original");
        assert!(!provider.enabled);

        provider
            .provider_settings_apply(serde_yaml::from_str("enabled_models: [allowed]\n").unwrap())
            .unwrap();
        let models = provider.available_from_discovery(
            &json!({"data":[{"id":"allowed"},{"id":"other"}]}),
            None,
            &HashMap::new(),
        );
        assert!(
            models
                .iter()
                .find(|model| model.id == "allowed")
                .unwrap()
                .enabled
        );
        assert!(
            models
                .iter()
                .find(|model| model.id == "other")
                .unwrap()
                .enabled
        );

        provider.set_model_enabled("other", false);
        let disabled_models = provider.available_from_discovery(
            &json!({"data":[{"id":"allowed"},{"id":"other"}]}),
            None,
            &HashMap::new(),
        );
        assert!(
            disabled_models
                .iter()
                .find(|model| model.id == "allowed")
                .unwrap()
                .enabled
        );
        assert!(
            !disabled_models
                .iter()
                .find(|model| model.id == "other")
                .unwrap()
                .enabled
        );
        assert_eq!(provider.disabled_models, vec!["other".to_string()]);
    }

    #[test]
    fn discovery_redacts_reflected_bearer_from_exposed_metadata() {
        let secret = "sk-reflected-live-secret";
        let mut value = json!({
            "data": [{
                "model_name": "alias",
                "model_info": {
                    "display_name": format!("model {secret}"),
                    "tokenizer": secret,
                    "mode": "chat"
                }
            }]
        });
        LiteLLMProvider::redact_json_strings(&mut value, secret);

        let provider = LiteLLMProvider::default();
        let models = provider.available_from_discovery(
            &json!({"data":[{"id":"alias"}]}),
            Some(&value),
            &HashMap::new(),
        );
        let serialized = serde_json::to_string(&models).unwrap();
        assert!(!serialized.contains(secret));
    }

    #[tokio::test]
    async fn model_discovery_falls_back_after_malformed_success_shape() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                ("/v1/models", "200 OK", r#"{"object":"list"}"#),
                ("/models", "200 OK", r#"[{"id":"fallback-chat"}]"#),
                ("/v1/model/info", "404 Not Found", "{}"),
                ("/model/info", "404 Not Found", "{}"),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let size = socket.read(&mut request).await.unwrap();
                assert!(
                    String::from_utf8_lossy(&request[..size]).starts_with(&format!("GET {path} "))
                );
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let provider = LiteLLMProvider {
            endpoint: format!("http://{address}"),
            ..Default::default()
        };
        let models = provider
            .fetch_available_models(&reqwest::Client::new(), &HashMap::new())
            .await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "fallback-chat");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_rejects_oversized_response_before_json_parsing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 1024];
            socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_DISCOVERY_BODY_BYTES + 1
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider = LiteLLMProvider::default();
        let mut auth = provider.discovery_auth("oversized-test").await.unwrap();
        let error = provider
            .get_json_with_refresh(
                &reqwest::Client::new(),
                &format!("http://{address}/models"),
                &mut auth,
            )
            .await
            .unwrap_err();
        assert!(error.contains("too large"));
        server.await.unwrap();
    }

    #[cfg(unix)]
    fn incrementing_credential(counter: &std::path::Path) -> CredentialSpec {
        CredentialSpec::Command {
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!(
                    "n=$(cat '{}' 2>/dev/null || echo 0); n=$((n+1)); printf %s $n > '{}'; printf %s $n",
                    counter.display(),
                    counter.display()
                ),
            ],
            timeout_ms: 5_000,
            refresh_interval_ms: 300_000,
            cwd: None,
            env_passthrough: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_sends_only_the_command_bearer_and_non_auth_headers() {
        use crate::litellm_account::test_server::command_provider;
        let mut provider =
            command_provider("http://127.0.0.1:1".into(), "printf %s eyJ0.e30.discovery");
        provider.extra_headers = HashMap::from([
            ("AUTHORIZATION".into(), "Bearer ignored".into()),
            ("x-litellm-api-key".into(), "ignored".into()),
            ("x-forwarded-user".into(), "ignored".into()),
            ("x-tenant".into(), "test-tenant".into()),
        ]);
        let auth = provider
            .discovery_auth("command-discovery-headers")
            .await
            .unwrap();
        let client = reqwest::Client::new();
        let request = provider
            .request(&client, "http://127.0.0.1:1/v1/models", &auth.bearer)
            .build()
            .unwrap();
        let headers = request.headers();
        assert_eq!(
            headers
                .get_all(reqwest::header::AUTHORIZATION)
                .iter()
                .count(),
            1
        );
        assert_eq!(
            headers[reqwest::header::AUTHORIZATION],
            "Bearer eyJ0.e30.discovery"
        );
        assert_eq!(headers["x-tenant"], "test-tenant");
        assert!(!headers.contains_key("x-litellm-api-key"));
        assert!(!headers.contains_key("x-forwarded-user"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_credentials_are_isolated_by_provider_instance() {
        let temp = tempfile::tempdir().unwrap();
        let counter = temp.path().join("count");
        let provider = LiteLLMProvider {
            credential: Some(incrementing_credential(&counter)),
            ..Default::default()
        };
        let first_id = format!("litellm_first_{}", uuid::Uuid::new_v4());
        let second_id = format!("litellm_second_{}", uuid::Uuid::new_v4());

        assert_eq!(
            provider.discovery_auth(&first_id).await.unwrap().bearer,
            "1"
        );
        assert_eq!(
            provider.discovery_auth(&second_id).await.unwrap().bearer,
            "2"
        );

        credential::invalidate(&first_id);
        credential::invalidate(&second_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_refreshes_command_credential_only_once_across_fallbacks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (expected_path, expected_token, status, body) in [
                ("/v1/models", "1", "401 Unauthorized", "{}"),
                (
                    "/v1/models",
                    "2",
                    "200 OK",
                    r#"{"object":"list","data":[{"id":"chat-model"}]}"#,
                ),
                ("/v1/model/info", "2", "401 Unauthorized", "{}"),
                ("/model/info", "2", "401 Unauthorized", "{}"),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 8_192];
                let size = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]);
                assert!(request.starts_with(&format!("GET {expected_path} ")));
                assert!(request
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {expected_token}")));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let counter = temp.path().join("count");
        let provider_id = format!("litellm_refresh_{}", uuid::Uuid::new_v4());
        let provider = LiteLLMProvider {
            endpoint: format!("http://{address}"),
            credential: Some(incrementing_credential(&counter)),
            ..Default::default()
        };

        let models = provider
            .fetch_available_models_for_instance(
                &provider_id,
                &reqwest::Client::new(),
                &HashMap::new(),
            )
            .await;

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "chat-model");
        assert_eq!(tokio::fs::read_to_string(&counter).await.unwrap(), "2");
        server.await.unwrap();
        credential::invalidate(&provider_id);
    }
}
