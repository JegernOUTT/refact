use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Response, StatusCode};
use hyper::Body;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::app_state::AppState;
use crate::buddy::drafts::{draft_kind_str, DraftTarget, DraftValidationError};
use crate::buddy::types::DraftKind;
use crate::caps::model_caps::get_model_caps;
use crate::custom_error::ScratchError;
use crate::global_context::GlobalContext;

fn json_response(
    status: StatusCode,
    body: &impl Serialize,
) -> Result<Response<Body>, ScratchError> {
    let json = serde_json::to_string(body).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("JSON serialization failed: {}", e),
        )
    })?;
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(json))
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response build failed: {}", e),
            )
        })
}

pub(crate) async fn invalidate_caps(gcx: Arc<GlobalContext>) {
    gcx.client_state_refresh.caps_changed();
    crate::event_bus::metadata::changed(&gcx);
}

pub(crate) fn invalidate_provider_caps(gcx: &GlobalContext) {
    gcx.client_state_refresh.provider_caps_changed();
    crate::event_bus::metadata::changed(gcx);
}
use crate::providers::config::ProviderDefaults;
use refact_core::provider_types::{ProjectModelDefaults, project_model_defaults_path};
use crate::providers::config_store;
use refact_providers::identity::{provider_identity_from_yaml, validate_provider_instance_id};
use crate::providers::instance::ProviderInstance;
use crate::providers::{create_provider, delete_provider_config, PROVIDER_NAMES};
use crate::providers::traits::{
    AvailableModel, CustomModelConfig, ModelSource, ProviderModel, ProviderRuntime, ProviderTrait,
    extra_headers_mapping_to_hash_map, parse_extra_headers_value,
};
use super::openrouter::OpenRouterProvider;
use super::google_gemini::GoogleGeminiProvider;
use super::claude_code::ClaudeCodeProvider;
use super::openai_codex::{OpenAICodexProvider, UsageRequestError};
use super::opencode::OpenCodeProvider;
use crate::providers::quota::{
    ProviderQuotaCache, ProviderQuotaFact, ProviderQuotaFactValue, ProviderQuotaIdentity,
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaWindow,
};
use crate::providers::google_antigravity::{
    GoogleAntigravityProvider, GoogleAntigravityQuotaRequestError,
};
use crate::providers::xai_oauth::XAIOAuthProvider;
use crate::providers::zhipu::ZhipuProvider;

const PROVIDER_AVAILABLE_MODELS_TIMEOUT: Duration = Duration::from_secs(20);

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

#[derive(Clone)]
pub(crate) struct HttpProviderIdentity {
    pub(crate) instance_id: String,
    pub(crate) base_provider: String,
    display_name: String,
}

fn validate_instance_id_for_http(instance_id: &str) -> Result<(), ScratchError> {
    validate_provider_instance_id(instance_id)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))
}

fn yaml_string_field(
    value: &serde_yaml::Value,
    key: &str,
    allow_empty: bool,
) -> Result<Option<String>, ScratchError> {
    let Some(field) = value.get(key) else {
        return Ok(None);
    };
    let Some(text) = field.as_str() else {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider field '{key}' must be a string"),
        ));
    };
    let text = text.trim();
    if text.is_empty() {
        if allow_empty {
            return Ok(None);
        }
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider field '{key}' cannot be empty"),
        ));
    }
    Ok(Some(text.to_string()))
}

fn ensure_settings_mapping(
    settings: serde_yaml::Value,
) -> Result<serde_yaml::Mapping, ScratchError> {
    match settings {
        serde_yaml::Value::Mapping(map) => Ok(map),
        _ => Err(ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Provider settings must be a YAML mapping".to_string(),
        )),
    }
}

fn provider_display_name(base_provider: &str) -> Result<String, ScratchError> {
    create_provider(base_provider)
        .map(|provider| provider.display_name().to_string())
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::BAD_REQUEST,
                format!("Unknown base provider '{base_provider}'"),
            )
        })
}

pub(crate) fn oauth_supported_for_base(base_provider: &str) -> bool {
    matches!(
        base_provider,
        "claude_code" | "openai_codex" | "github_copilot" | "xai_oauth" | "google_antigravity"
    )
}

fn openrouter_base_provider_supported(base_provider: &str) -> bool {
    base_provider == "openrouter"
}

fn health_base_provider_supported(base_provider: &str) -> bool {
    matches!(base_provider, "openrouter" | "google_gemini")
}

fn usage_base_provider_supported(base_provider: &str) -> bool {
    matches!(
        base_provider,
        "claude_code" | "openai_codex" | "opencode" | "google_antigravity" | "xai_oauth"
    )
}

fn supports_structured_command_credentials(base_provider: &str) -> bool {
    matches!(base_provider, "custom" | "litellm")
}

fn provider_identity_from_existing_config(
    instance_id: &str,
    settings: &serde_yaml::Value,
) -> Result<HttpProviderIdentity, ScratchError> {
    let identity = provider_identity_from_yaml(instance_id, settings)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
    let display_name = identity
        .display_name
        .unwrap_or(provider_display_name(&identity.base_provider)?);
    Ok(HttpProviderIdentity {
        instance_id: identity.instance_id,
        base_provider: identity.base_provider,
        display_name,
    })
}

async fn resolve_config_identity(
    config_dir: &std::path::Path,
    instance_id: &str,
) -> Result<HttpProviderIdentity, ScratchError> {
    validate_instance_id_for_http(instance_id)?;
    if let Some(existing_settings) =
        read_existing_provider_settings(config_dir, instance_id).await?
    {
        return provider_identity_from_existing_config(instance_id, &existing_settings);
    }
    if create_provider(instance_id).is_none() {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("Provider '{}' not found or not configured", instance_id),
        ));
    }
    Ok(HttpProviderIdentity {
        instance_id: instance_id.to_string(),
        base_provider: instance_id.to_string(),
        display_name: provider_display_name(instance_id)?,
    })
}

pub(crate) async fn resolve_provider_identity(
    gcx: &Arc<GlobalContext>,
    instance_id: &str,
) -> Result<HttpProviderIdentity, ScratchError> {
    validate_instance_id_for_http(instance_id)?;
    let (config_dir, registry_identity) = {
        let registry = gcx.providers.read().await;
        let registry_identity = registry
            .get(instance_id)
            .map(|provider| HttpProviderIdentity {
                instance_id: provider.name().to_string(),
                base_provider: provider.base_provider_name().to_string(),
                display_name: provider.display_name().to_string(),
            });
        (gcx.config_dir.clone(), registry_identity)
    };
    if let Some(identity) = registry_identity {
        return Ok(identity);
    }
    resolve_config_identity(&config_dir, instance_id).await
}

fn downcast_provider<'a, T: 'static>(
    provider: &'a dyn ProviderTrait,
    type_name: &str,
) -> Result<&'a T, ScratchError> {
    provider.as_any().downcast_ref::<T>().ok_or_else(|| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to resolve {type_name} provider type"),
        )
    })
}

async fn resolve_provider_for_base(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
    expected_base: &str,
) -> Result<(Box<dyn ProviderTrait>, reqwest::Client), ScratchError> {
    let identity = resolve_provider_identity(gcx, provider_name).await?;
    if identity.base_provider != expected_base {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "Provider '{}' uses base_provider '{}' and does not support this route",
                provider_name, identity.base_provider
            ),
        ));
    }
    let (provider, http_client) = {
        let registry = gcx.providers.read().await;
        (
            registry
                .get(provider_name)
                .map(|provider| provider.clone_box()),
            gcx.http_client.clone(),
        )
    };
    let provider = if let Some(provider) = provider {
        provider
    } else {
        let config_dir = gcx.config_dir.clone();
        if provider_file_exists(&config_dir, provider_name) {
            let settings = read_existing_provider_settings(&config_dir, provider_name)
                .await?
                .ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::NOT_FOUND,
                        format!("Provider '{}' not found", provider_name),
                    )
                })?;
            provider_from_yaml(provider_name, settings)?
        } else {
            create_provider(expected_base).ok_or_else(|| {
                ScratchError::new(
                    StatusCode::NOT_FOUND,
                    format!("Provider '{}' not found", provider_name),
                )
            })?
        }
    };
    Ok((provider, http_client))
}

async fn identity_for_model_management(
    config_dir: &std::path::Path,
    provider_name: &str,
) -> Result<HttpProviderIdentity, ScratchError> {
    validate_instance_id_for_http(provider_name)?;
    if let Some(existing_settings) =
        read_existing_provider_settings(config_dir, provider_name).await?
    {
        return provider_identity_from_existing_config(provider_name, &existing_settings);
    }
    if create_provider(provider_name).is_none() {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("Provider '{}' not found or not configured", provider_name),
        ));
    }
    Ok(HttpProviderIdentity {
        instance_id: provider_name.to_string(),
        base_provider: provider_name.to_string(),
        display_name: provider_display_name(provider_name)?,
    })
}

pub(crate) async fn ensure_provider_for_model_management(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<(), ScratchError> {
    let (config_dir, already_registered) = {
        let registry = gcx.providers.read().await;
        (
            gcx.config_dir.clone(),
            registry.get(provider_name).is_some(),
        )
    };
    if already_registered {
        return Ok(());
    }
    if provider_file_exists(&config_dir, provider_name) {
        reload_provider_from_disk(gcx, provider_name, &config_dir).await
    } else {
        let identity = identity_for_model_management(&config_dir, provider_name).await?;
        let provider = create_provider(&identity.base_provider).ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found or not configured", provider_name),
            )
        })?;
        let provider: Box<dyn ProviderTrait> = if identity.instance_id == identity.base_provider {
            provider
        } else {
            Box::new(ProviderInstance::new(
                identity.instance_id,
                identity.base_provider,
                identity.display_name,
                provider,
            ))
        };
        let mut registry = gcx.providers.write().await;
        registry.add(provider);
        Ok(())
    }
}

fn settings_with_identity(provider: &dyn ProviderTrait) -> serde_json::Value {
    let mut settings = provider.provider_settings_as_json();
    if matches!(provider.base_provider_name(), "claude_code" | "anthropic") {
        mask_claude_secrets(&mut settings);
    }
    if let serde_json::Value::Object(map) = &mut settings {
        map.insert(
            "base_provider".to_string(),
            serde_json::Value::String(provider.base_provider_name().to_string()),
        );
        map.insert(
            "display_name".to_string(),
            serde_json::Value::String(provider.display_name().to_string()),
        );
    }
    settings
}

fn mask_claude_secrets(value: &mut Value) {
    if let Value::Object(map) = value {
        for (key, value) in map {
            if refact_providers::CLAUDE_SECRET_FIELDS.contains(&key.as_str()) {
                if value.as_str().is_some_and(|text| !text.is_empty()) {
                    *value = json!("***");
                }
            } else {
                mask_claude_secrets(value);
            }
        }
    }
}

fn validate_claude_http_settings(
    base_provider: &str,
    settings: &serde_yaml::Value,
) -> Result<(), ScratchError> {
    if matches!(base_provider, "claude_code" | "anthropic") {
        // Never echo serde's invalid value: it may itself contain a credential.
        serde_yaml::from_value::<refact_core::claude_backend::ClaudeTransportConfig>(
            settings.clone(),
        )
        .map_err(|_| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid Claude backend, authentication type, or transport settings".to_string(),
            )
        })?;
    }
    if let Some(headers) = settings.get("extra_headers") {
        let headers = parse_extra_headers_value(headers).map_err(|_| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid extra headers".to_string(),
            )
        })?;
        if headers.keys().any(|key| {
            key.as_str()
                .is_some_and(|name| name.to_ascii_lowercase().starts_with("x-refact-internal-"))
        }) {
            return Err(ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Reserved internal transport headers cannot be configured".to_string(),
            ));
        }
    }
    Ok(())
}

async fn ensure_claude_subscription(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
) -> Result<(), ScratchError> {
    let (provider, _) = resolve_provider_for_base(gcx, provider_name, "claude_code").await?;
    let claude = downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")?;
    if !claude.is_subscription() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "OAuth, subscription usage and resets are unsupported for the selected Claude backend"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn provider_list_item(provider: &dyn ProviderTrait) -> ProviderListItem {
    let (enabled, readonly) = match provider.build_runtime() {
        Ok(runtime) => (runtime.enabled, provider.is_readonly()),
        Err(_) => (false, provider.is_readonly()),
    };
    let has_creds = provider.has_credentials();
    let model_count = provider.selected_model_count();
    use refact_runtime_api::event_bus::metadata_payloads::ProviderReadinessState;
    let status = if has_creds && model_count > 0 && enabled {
        ProviderReadinessState::Active
    } else if has_creds {
        ProviderReadinessState::Configured
    } else {
        ProviderReadinessState::NotConfigured
    };
    ProviderListItem {
        name: provider.name().to_string(),
        base_provider: provider.base_provider_name().to_string(),
        display_name: provider.display_name().to_string(),
        enabled,
        readonly,
        has_credentials: has_creds,
        status,
        model_count,
    }
}

fn provider_file_path(config_dir: &std::path::Path, instance_id: &str) -> std::path::PathBuf {
    config_store::provider_config_path(config_dir, instance_id)
}

fn provider_file_exists(config_dir: &std::path::Path, instance_id: &str) -> bool {
    provider_file_path(config_dir, instance_id).exists()
}

async fn read_existing_provider_settings(
    config_dir: &std::path::Path,
    instance_id: &str,
) -> Result<Option<serde_yaml::Value>, ScratchError> {
    let config_path = provider_file_path(config_dir, instance_id);
    if !provider_file_exists(config_dir, instance_id) {
        return Ok(None);
    }
    let content = tokio::fs::read_to_string(&config_path).await.map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {e}"),
        )
    })?;
    let value = serde_yaml::from_str(&content).map_err(|e| {
        ScratchError::new(
            StatusCode::CONFLICT,
            format!("Existing config is invalid YAML: {e}. Fix manually or delete the file."),
        )
    })?;
    Ok(Some(value))
}

fn provider_config_store_error(error: String) -> ScratchError {
    let status = if error.contains("invalid YAML") || error.contains("root is not a YAML mapping") {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    ScratchError::new(status, error)
}

fn resolve_provider_update_identity_from_existing(
    instance_id: &str,
    registry_identity: Option<HttpProviderIdentity>,
    settings: &serde_yaml::Value,
    existing_settings: Option<&serde_yaml::Value>,
) -> Result<HttpProviderIdentity, ScratchError> {
    validate_instance_id_for_http(instance_id)?;
    let request_base = yaml_string_field(settings, "base_provider", false)?;
    let request_display = yaml_string_field(settings, "display_name", true)?;
    let disk_identity = existing_settings
        .as_ref()
        .and_then(|value| provider_identity_from_yaml(instance_id, value).ok());
    let disk_display = existing_settings.as_ref().and_then(|value| {
        yaml_string_field(value, "display_name", true)
            .ok()
            .flatten()
    });

    let base_provider = if let Some(existing) = registry_identity.as_ref() {
        if let Some(request_base) = request_base.as_ref() {
            if request_base != &existing.base_provider {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Provider instance '{}' already uses base_provider '{}'",
                        instance_id, existing.base_provider
                    ),
                ));
            }
        }
        existing.base_provider.clone()
    } else if let Some(identity) = disk_identity.as_ref() {
        if let Some(request_base) = request_base.as_ref() {
            if request_base != &identity.base_provider {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Provider instance '{}' already uses base_provider '{}'",
                        instance_id, identity.base_provider
                    ),
                ));
            }
        }
        identity.base_provider.clone()
    } else if let Some(request_base) = request_base {
        request_base
    } else if create_provider(instance_id).is_some() {
        instance_id.to_string()
    } else {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "Provider instance '{}' must include base_provider",
                instance_id
            ),
        ));
    };

    if create_provider(&base_provider).is_none() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Unknown base provider '{base_provider}'"),
        ));
    }

    let display_name = request_display
        .or_else(|| registry_identity.map(|identity| identity.display_name))
        .or(disk_display)
        .or_else(|| disk_identity.and_then(|identity| identity.display_name))
        .unwrap_or(provider_display_name(&base_provider)?);

    Ok(HttpProviderIdentity {
        instance_id: instance_id.to_string(),
        base_provider,
        display_name,
    })
}

fn settings_with_forced_identity(
    settings: serde_yaml::Value,
    identity: &HttpProviderIdentity,
) -> Result<serde_yaml::Value, ScratchError> {
    let mut map = ensure_settings_mapping(settings)?;
    map.insert(
        serde_yaml::Value::String("base_provider".to_string()),
        serde_yaml::Value::String(identity.base_provider.clone()),
    );
    map.insert(
        serde_yaml::Value::String("display_name".to_string()),
        serde_yaml::Value::String(identity.display_name.clone()),
    );
    Ok(serde_yaml::Value::Mapping(map))
}

fn provider_from_yaml(
    instance_id: &str,
    mut yaml: serde_yaml::Value,
) -> Result<Box<dyn ProviderTrait>, ScratchError> {
    config_store::strip_legacy_litellm_fields(instance_id, &mut yaml);
    let identity = provider_identity_from_yaml(instance_id, &yaml)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
    let mut provider = create_provider(&identity.base_provider).ok_or_else(|| {
        ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Unknown base provider '{}'", identity.base_provider),
        )
    })?;
    provider.provider_settings_apply(yaml).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            if matches!(identity.base_provider.as_str(), "claude_code" | "anthropic") {
                e
            } else {
                format!("Failed to apply settings: {e}")
            },
        )
    })?;
    if identity.wrap_instance {
        provider = match identity.display_name {
            Some(display_name) => Box::new(ProviderInstance::new(
                identity.instance_id,
                identity.base_provider,
                display_name,
                provider,
            )),
            None => Box::new(ProviderInstance::from_inner(identity.instance_id, provider)),
        };
    }
    Ok(provider)
}

#[derive(Serialize)]
pub(crate) struct ProviderListItem {
    pub(crate) name: String,
    pub(crate) base_provider: String,
    display_name: String,
    pub(crate) enabled: bool,
    readonly: bool,
    pub(crate) has_credentials: bool,
    pub(crate) status: refact_runtime_api::event_bus::metadata_payloads::ProviderReadinessState,
    model_count: usize,
}

#[derive(Serialize)]
struct ProviderListResponse {
    providers: Vec<ProviderListItem>,
}

pub async fn handle_v1_providers_list(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let response = ProviderListResponse {
        providers: providers_list(app.gcx.clone()).await,
    };
    json_response(StatusCode::OK, &response)
}

pub(crate) async fn providers_list(gcx: Arc<GlobalContext>) -> Vec<ProviderListItem> {
    provider_list_from_registry(&*gcx.providers.read().await)
}

pub(crate) fn provider_list_from_registry(
    registry: &crate::providers::ProviderRegistry,
) -> Vec<ProviderListItem> {
    let mut providers = Vec::new();
    let mut seen = HashSet::new();
    for (_, provider) in registry.iter() {
        seen.insert(provider.name().to_string());
        if !provider.is_hidden_from_list() {
            providers.push(provider_list_item(provider));
        }
    }
    for name in PROVIDER_NAMES {
        if seen.contains(*name) {
            continue;
        }
        if let Some(default_provider) = create_provider(name) {
            if default_provider.is_hidden_from_list() {
                continue;
            }
            seen.insert((*name).to_string());
            providers.push(provider_list_item(default_provider.as_ref()));
        }
    }
    providers.sort_by(|a, b| a.name.cmp(&b.name));
    providers
}

#[derive(Deserialize)]
pub struct ProviderPathParams {
    name: String,
}

#[derive(Deserialize, Default)]
pub struct ProviderQuotaQuery {
    #[serde(default)]
    refresh: bool,
}

#[derive(Serialize)]
struct ProviderQuotaResponse {
    quota: ProviderQuotaSnapshot,
}

#[derive(Serialize)]
struct ProviderQuotasResponse {
    quotas: Vec<ProviderQuotaSnapshot>,
    truncated: bool,
}

#[derive(Deserialize)]
pub struct ProviderModelPathParams {
    name: String,
    model_id: String,
}

#[derive(Serialize)]
pub struct OpenRouterModelEndpointsResponse {
    pub provider_variants: Vec<crate::providers::traits::ProviderVariant>,
    pub available_providers: Vec<String>,
}

#[derive(Serialize)]
struct LegacyProviderRuntimeOutput {
    #[serde(flatten)]
    runtime: ProviderRuntime,
    #[serde(flatten)]
    legacy: refact_caps_core::legacy_output::LegacyProviderOutput,
}

#[derive(Serialize)]
pub(crate) struct ProviderDetailResponse {
    name: String,
    revision: Option<u64>,
    base_provider: String,
    display_name: String,
    enabled: bool,
    readonly: bool,
    has_credentials: bool,
    selected_models_count: usize,
    status: &'static str,
    settings: serde_json::Value,
    runtime: Option<LegacyProviderRuntimeOutput>,
}

pub async fn handle_v1_provider_get(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let is_claude_code = {
        let registry = gcx.providers.read().await;
        registry.get(&params.name).is_some_and(|provider| {
            provider.base_provider_name() == "claude_code"
                && provider
                    .as_any()
                    .downcast_ref::<ClaudeCodeProvider>()
                    .is_some_and(ClaudeCodeProvider::supports_oauth)
        })
    };
    if is_claude_code {
        if let Err(error) = crate::providers::oauth_refresh::refresh_claude_code_instance_if_needed(
            &gcx,
            &params.name,
        )
        .await
        {
            tracing::warn!("Claude Code provider refresh before settings load failed: {error}");
        }
    }
    let response = provider_detail(gcx, &params.name).await?;
    json_response(StatusCode::OK, &response)
}

/// Provider settings with each provider's own secret masking; no token refresh.
pub(crate) async fn provider_detail(
    gcx: Arc<GlobalContext>,
    name: &str,
) -> Result<ProviderDetailResponse, ScratchError> {
    validate_instance_id_for_http(name)?;
    let (registry_provider, config_dir, revision) = {
        let registry = gcx.providers.read().await;
        (
            registry.get(name).map(|provider| provider.clone_box()),
            gcx.config_dir.clone(),
            registry.instance_revisions().get(name).copied(),
        )
    };
    let provider: Box<dyn ProviderTrait> = if let Some(provider) = registry_provider {
        provider
    } else if let Some(settings) = read_existing_provider_settings(&config_dir, name).await? {
        provider_from_yaml(name, settings)?
    } else if let Some(provider) = create_provider(name) {
        provider
    } else {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("Provider '{}' not found", name),
        ));
    };

    let runtime = provider.build_runtime().ok();
    let has_creds = provider.has_credentials();
    let selected_count = provider.selected_model_count();
    let enabled = runtime.as_ref().map(|r| r.enabled).unwrap_or(false);
    let status = if has_creds && selected_count > 0 && enabled {
        "active"
    } else if has_creds {
        "configured"
    } else {
        "not_configured"
    };
    let response = ProviderDetailResponse {
        revision,
        name: provider.name().to_string(),
        base_provider: provider.base_provider_name().to_string(),
        display_name: provider.display_name().to_string(),
        enabled,
        readonly: provider.is_readonly(),
        has_credentials: has_creds,
        selected_models_count: selected_count,
        status,
        settings: settings_with_identity(provider.as_ref()),
        runtime: runtime.map(|r| LegacyProviderRuntimeOutput {
            runtime: r.redacted(),
            legacy: Default::default(),
        }),
    };
    Ok(response)
}

#[derive(Serialize)]
struct ProviderSchemaResponse {
    name: String,
    schema: String,
}

pub async fn handle_v1_provider_schema(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let schema = {
        let registry = gcx.providers.read().await;

        if let Some(provider) = registry.get(&params.name) {
            provider.provider_schema().to_string()
        } else if let Some(default_provider) = create_provider(&params.name) {
            default_provider.provider_schema().to_string()
        } else {
            return Err(ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found", params.name),
            ));
        }
    };

    let response = ProviderSchemaResponse {
        name: params.name,
        schema,
    };

    json_response(StatusCode::OK, &response)
}

pub async fn handle_v1_provider_update(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let settings: serde_yaml::Value =
        if let Ok(json_val) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
            serde_yaml::to_value(json_val).map_err(|e| {
                ScratchError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("Failed to convert JSON to YAML: {}", e),
                )
            })?
        } else {
            serde_yaml::from_slice(&body_bytes).map_err(|e| {
                ScratchError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "Invalid JSON/YAML at line {}",
                        e.location().map_or(0, |location| location.line())
                    ),
                )
            })?
        };
    update_provider_settings(gcx.clone(), &params.name, settings).await?;
    let provider = provider_detail(gcx, &params.name).await.ok();
    json_response(
        StatusCode::OK,
        &json!({"success": true, "provider": provider}),
    )
}

/// The update path of `POST /v1/providers/:name`: merge, validate, write, reload and invalidate.
pub(crate) async fn update_provider_settings(
    gcx: Arc<GlobalContext>,
    name: &str,
    settings: serde_yaml::Value,
) -> Result<(), ScratchError> {
    validate_instance_id_for_http(name)?;
    let (config_dir, registry_identity, registry_model_config) = {
        let registry = gcx.providers.read().await;
        let registry_provider = registry.get(name);
        let registry_identity = if let Some(provider) = registry_provider {
            if provider.is_readonly() {
                return Err(ScratchError::new(
                    StatusCode::FORBIDDEN,
                    format!("Provider '{}' is readonly", name),
                ));
            }
            Some(HttpProviderIdentity {
                instance_id: provider.name().to_string(),
                base_provider: provider.base_provider_name().to_string(),
                display_name: provider.display_name().to_string(),
            })
        } else {
            None
        };
        let registry_model_config =
            registry_provider.map(ProviderModelConfigSnapshot::from_provider);
        (
            gcx.config_dir.clone(),
            registry_identity,
            registry_model_config,
        )
    };

    let settings = strip_derived_fields(settings);
    let model_config_fields = ProviderModelConfigFields::from_settings(&settings);
    let identity_cell = std::sync::Arc::new(std::sync::Mutex::new(None));
    let identity_out = identity_cell.clone();
    let config_dir_for_update = config_dir.clone();
    let params_name = name.to_string();
    config_store::update_provider_config_with(
        &config_dir_for_update,
        name,
        provider_config_store_error,
        move |existing_settings| {
            let identity = resolve_provider_update_identity_from_existing(
                &params_name,
                registry_identity,
                &settings,
                existing_settings.as_ref(),
            )?;
            let settings = settings_with_forced_identity(settings, &identity)?;
            let had_existing = existing_settings.is_some();
            let mut existing = existing_settings
                .unwrap_or_else(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
            let mut settings = settings;
            if identity.base_provider == "claude_code" {
                let old_backend = existing
                    .get("backend")
                    .and_then(serde_yaml::Value::as_str)
                    .unwrap_or("oauth");
                let backend = settings
                    .get("backend")
                    .and_then(serde_yaml::Value::as_str)
                    .unwrap_or(old_backend)
                    .to_string();
                let auth = existing
                    .get("auth_type")
                    .and_then(serde_yaml::Value::as_str)
                    .unwrap_or("api_key");
                if backend != old_backend
                    && settings.get("auth_type").is_none()
                    && ((backend == "custom" && auth == "oauth")
                        || (backend == "anthropic" && !matches!(auth, "api_key" | "oauth")))
                {
                    settings.as_mapping_mut().expect("settings mapping").insert(
                        serde_yaml::Value::String("auth_type".into()),
                        serde_yaml::Value::String("api_key".into()),
                    );
                }
                if backend == "anthropic"
                    && settings
                        .get("auth_type")
                        .and_then(serde_yaml::Value::as_str)
                        == Some("oauth")
                    && settings.get("base_url").is_none()
                {
                    if let Some(map) = existing.as_mapping_mut() {
                        map.remove(serde_yaml::Value::String("base_url".into()));
                    }
                }
            }
            let merged_settings = if had_existing
                || supports_structured_command_credentials(&identity.base_provider)
            {
                merge_yaml_preserving_secrets_for_provider(
                    &identity.base_provider,
                    existing,
                    settings,
                )
                .map_err(|e| {
                    ScratchError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        if matches!(identity.base_provider.as_str(), "claude_code" | "anthropic") {
                            "Invalid Claude provider settings".to_string()
                        } else {
                            e
                        },
                    )
                })?
            } else {
                strip_masked_secrets(settings)
            };
            let mut merged_settings = settings_with_forced_identity(merged_settings, &identity)?;
            if let Some(snapshot) = registry_model_config.as_ref() {
                merged_settings = apply_model_config_snapshot_for_omitted_fields(
                    merged_settings,
                    snapshot,
                    model_config_fields,
                )?;
            }
            validate_claude_http_settings(&identity.base_provider, &merged_settings)?;
            provider_from_yaml(&identity.instance_id, merged_settings.clone()).map_err(
                |error| {
                    ScratchError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("Invalid provider settings: {}", error.message),
                    )
                },
            )?;
            *identity_cell.lock().expect("identity lock poisoned") = Some(identity);
            Ok(merged_settings)
        },
    )
    .await?;
    let identity = identity_out
        .lock()
        .expect("identity lock poisoned")
        .clone()
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Provider identity was not resolved".to_string(),
            )
        })?;

    reload_provider_from_disk(gcx.clone(), &identity.instance_id, &config_dir).await?;
    refact_providers::credential::invalidate(&identity.instance_id);
    super::litellm_http::invalidate(&gcx, &identity.instance_id);
    if identity.base_provider == "litellm" {
        super::litellm_mcp::on_provider_saved(gcx.clone(), &identity.instance_id).await;
    }

    invalidate_provider_caps(&gcx);
    Ok(())
}

pub async fn handle_v1_provider_delete(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;

    let registered_base_provider = {
        let registry = gcx.providers.read().await;
        if let Some(provider) = registry.get(&params.name) {
            if provider.is_readonly() {
                return Err(ScratchError::new(
                    StatusCode::FORBIDDEN,
                    format!("Provider '{}' is readonly", params.name),
                ));
            }
            Some(provider.base_provider_name().to_string())
        } else {
            None
        }
    };
    let config_dir = gcx.config_dir.clone();
    let base_provider = if let Some(base_provider) = registered_base_provider {
        base_provider
    } else if create_provider(&params.name).is_some() {
        params.name.clone()
    } else {
        if !provider_file_exists(&config_dir, &params.name) {
            return Err(ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found", params.name),
            ));
        }
        resolve_config_identity(&config_dir, &params.name)
            .await?
            .base_provider
    };

    let _claude_code_refresh_guard = if base_provider == "claude_code" {
        Some(
            ClaudeCodeProvider::lock_refresh_guard()
                .await
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        )
    } else {
        None
    };
    let _openai_codex_refresh_guard = if base_provider == "openai_codex" {
        Some(
            OpenAICodexProvider::lock_refresh_guard()
                .await
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        )
    } else {
        None
    };
    let _claude_code_oauth_file_guard = if base_provider == "claude_code" {
        Some(
            config_store::lock_provider_oauth_file(&config_dir, &params.name)
                .await
                .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?,
        )
    } else {
        None
    };

    {
        let _deleting = {
            let registry = gcx.providers.read().await;
            let mut cache = gcx.quota_cache.lock().await;
            let guard = cache.begin_delete(&params.name);
            crate::event_bus::providers::publish_quota(&gcx, &registry, &cache, true);
            guard
        };
        delete_provider_config(&config_dir, &params.name)
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let mut registry = gcx.providers.write().await;
        registry.remove(&params.name);
    }
    refact_providers::credential::invalidate(&params.name);
    super::litellm_http::invalidate(&gcx, &params.name);
    if base_provider == "litellm" {
        super::litellm_mcp::on_provider_deleted(gcx.clone(), &params.name).await;
    }

    invalidate_provider_caps(&gcx);

    json_response(StatusCode::OK, &json!({"success": true}))
}

#[derive(Serialize)]
struct ProviderModelsResponse {
    models: Vec<crate::providers::traits::ProviderModel>,
}

pub async fn handle_v1_provider_models(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let registry = gcx.providers.read().await;

    let provider: Box<dyn crate::providers::traits::ProviderTrait> =
        if let Some(p) = registry.get(&params.name) {
            p.clone_box()
        } else if let Some(p) = create_provider(&params.name) {
            p
        } else {
            return Err(ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found", params.name),
            ));
        };

    let runtime = provider
        .build_runtime()
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let models = runtime.chat_models;

    let response = ProviderModelsResponse {
        models,
    };

    json_response(StatusCode::OK, &response)
}

pub async fn handle_v1_defaults_get(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let config_dir = gcx.config_dir.clone();
    let defaults = ProviderDefaults::load(&config_dir)
        .await
        .map_err(|e| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, e))?;

    json_response(StatusCode::OK, &defaults)
}

#[derive(Deserialize)]
struct DefaultsUpdateRequest {
    #[serde(default)]
    draft_id: Option<String>,
    #[serde(flatten)]
    defaults: ProviderDefaults,
}

fn defaults_draft_validation_error(err: DraftValidationError) -> ScratchError {
    match err {
        DraftValidationError::NotFound => {
            ScratchError::new(StatusCode::NOT_FOUND, "draft_not_found".to_string())
        }
        DraftValidationError::KindMismatch {
            expected,
            actual,
        } => ScratchError::new(
            StatusCode::CONFLICT,
            format!(
                "draft_kind_mismatch: expected {}, got {}",
                draft_kind_str(&expected),
                draft_kind_str(&actual)
            ),
        ),
        DraftValidationError::TargetMismatch {
            expected,
            actual,
        } => ScratchError::new(
            StatusCode::CONFLICT,
            format!(
                "draft_target_mismatch: expected {}, got {}",
                expected, actual
            ),
        ),
        DraftValidationError::Parse(err) => ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("draft_parse_failed: {}", err),
        ),
    }
}

fn validate_defaults_draft_shape(content: &str) -> Result<(), ScratchError> {
    let value: Value = serde_json::from_str(content).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("draft_parse_failed: {}", e),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "draft_parse_failed: defaults draft must be a JSON object".to_string(),
        )
    })?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "chat"
                | "chat_model_2"
                | "task_planner_agent_model"
                | "chat_light"
                | "chat_thinking"
                | "chat_buddy"
                | "completion_model"
                | "embedding_model"
        ) {
            return Err(ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("draft_parse_failed: unsupported defaults key {}", key),
            ));
        }
    }
    serde_json::from_value::<ProviderDefaults>(value).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("draft_parse_failed: {}", e),
        )
    })?;
    Ok(())
}

async fn validate_defaults_draft(
    gcx: Arc<GlobalContext>,
    draft_id: &str,
) -> Result<(), ScratchError> {
    let buddy_arc = gcx.buddy.clone();
    let lock = buddy_arc.lock().await;
    let svc = lock.as_ref().ok_or_else(|| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "buddy not initialized".to_string(),
        )
    })?;
    let content = svc
        .draft_store
        .get_validated(draft_id, DraftKind::DefaultsModel, DraftTarget::Any)
        .map_err(defaults_draft_validation_error)?
        .yaml_or_json
        .clone();
    drop(lock);
    validate_defaults_draft_shape(&content)
}

async fn consume_defaults_draft(
    gcx: Arc<GlobalContext>,
    draft_id: &str,
) -> Result<(), ScratchError> {
    let buddy_arc = gcx.buddy.clone();
    let mut lock = buddy_arc.lock().await;
    let svc = lock.as_mut().ok_or_else(|| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "buddy not initialized".to_string(),
        )
    })?;
    svc.consume_validated_draft(draft_id, DraftKind::DefaultsModel, DraftTarget::Any)
        .map(|_| ())
        .map_err(defaults_draft_validation_error)
}

pub async fn handle_v1_defaults_update(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: DefaultsUpdateRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    if let Some(draft_id) = req.draft_id.as_deref() {
        validate_defaults_draft(gcx.clone(), draft_id).await?;
    }

    let config_dir = app.paths.config_dir.clone();
    req.defaults
        .save(&config_dir)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    if let Some(draft_id) = req.draft_id.as_deref() {
        consume_defaults_draft(gcx.clone(), draft_id).await?;
    }

    invalidate_caps(gcx).await;

    json_response(StatusCode::OK, &json!({"success": true}))
}

async fn project_defaults_root(gcx: Arc<GlobalContext>) -> Option<std::path::PathBuf> {
    crate::files_correction::get_project_dirs(gcx)
        .await
        .into_iter()
        .next()
}

pub async fn handle_v1_project_defaults_get(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let Some(root) = project_defaults_root(gcx).await else {
        return json_response(
            StatusCode::OK,
            &json!({
                "project_available": false,
                "project_root": Value::Null,
                "path": Value::Null,
                "defaults": ProjectModelDefaults::default(),
            }),
        );
    };

    let defaults = ProjectModelDefaults::load(&root)
        .await
        .map_err(|e| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, e))?;

    json_response(
        StatusCode::OK,
        &json!({
            "project_available": true,
            "project_root": root.to_string_lossy(),
            "path": project_model_defaults_path(&root).to_string_lossy(),
            "defaults": defaults,
        }),
    )
}

pub async fn handle_v1_project_defaults_update(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let defaults: ProjectModelDefaults = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    let Some(root) = project_defaults_root(gcx.clone()).await else {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "no project directory is open, cannot save project model defaults".to_string(),
        ));
    };

    defaults
        .save(&root)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    invalidate_caps(gcx).await;

    json_response(StatusCode::OK, &json!({"success": true}))
}

// /v1/models endpoint - returns models grouped by type for frontend compatibility
#[derive(Deserialize)]
pub struct ModelsQueryParams {
    #[serde(rename = "provider-name")]
    provider_name: String,
}

#[derive(Serialize)]
struct SimplifiedModel {
    name: String,
    enabled: bool,
    removable: bool,
    user_configured: bool,
}

#[cfg(test)]
mod legacy_output_tests {
    use super::*;

    #[test]
    fn model_listing_keeps_legacy_client_required_array_and_null_shapes() {
        let response = ModelsResponse {
            chat_models: vec![],
            legacy: Default::default(),
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"chat_models":[], "completion_models":[], "embedding_model":null})
        );
    }

    #[test]
    fn defaults_save_ignores_obsolete_keys_but_rejects_unknown_and_invalid_chat_keys() {
        assert!(validate_defaults_draft_shape(
            r#"{"completion_model":{},"embedding_model":[],"chat":{"model":"openai/gpt-4o"}}"#
        )
        .is_ok());
        assert!(validate_defaults_draft_shape(r#"{"unknown":{}}"#).is_err());
        assert!(validate_defaults_draft_shape(r#"{"chat":"invalid"}"#).is_err());
    }
}

#[derive(Serialize)]
struct ModelsResponse {
    chat_models: Vec<SimplifiedModel>,
    #[serde(flatten)]
    legacy: refact_caps_core::legacy_output::LegacyModelsOutput,
}

impl From<&ProviderModel> for SimplifiedModel {
    fn from(model: &ProviderModel) -> Self {
        SimplifiedModel {
            name: model.id.clone(),
            enabled: model.enabled,
            removable: model.removable,
            user_configured: model.user_configured,
        }
    }
}

pub(crate) fn models_projection(registry: &crate::providers::ProviderRegistry) -> impl Serialize {
    let mut result = std::collections::BTreeMap::new();
    for item in provider_list_from_registry(registry) {
        let fallback;
        let provider = if let Some(provider) = registry.get(&item.name) {
            provider
        } else {
            fallback = create_provider(&item.name);
            let Some(provider) = fallback.as_deref() else {
                continue;
            };
            provider
        };
        if let Ok(runtime) = provider.build_runtime() {
            result.insert(
                item.name,
                ModelsResponse {
                    chat_models: runtime
                        .chat_models
                        .iter()
                        .map(SimplifiedModel::from)
                        .collect(),
                    legacy: Default::default(),
                },
            );
        }
    }
    result
}

pub async fn handle_v1_models(
    State(app): State<AppState>,
    Query(params): Query<ModelsQueryParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.provider_name)?;
    let registry = gcx.providers.read().await;

    let provider: Box<dyn crate::providers::traits::ProviderTrait> =
        if let Some(p) = registry.get(&params.provider_name) {
            p.clone_box()
        } else if let Some(p) = create_provider(&params.provider_name) {
            p
        } else {
            return Err(ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found", params.provider_name),
            ));
        };

    let runtime = provider
        .build_runtime()
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let response = ModelsResponse {
        chat_models: runtime
            .chat_models
            .iter()
            .map(SimplifiedModel::from)
            .collect(),
        legacy: Default::default(),
    };

    json_response(StatusCode::OK, &response)
}

// ============================================================================
// Available Models Management Endpoints
// ============================================================================

#[derive(Serialize)]
pub struct AvailableModelsResponse {
    pub(crate) models: Vec<AvailableModel>,
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Serialize)]
pub struct OpenRouterHealthResponse {
    ok: bool,
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<crate::providers::openrouter::OpenRouterHealthInfo>,
}

#[derive(Serialize)]
pub struct GoogleGeminiHealthResponse {
    ok: bool,
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<crate::providers::google_gemini::GoogleGeminiHealthInfo>,
}

/// GET /v1/providers/{name}/available-models
/// Fetches all available models for a provider from model_caps or API
pub async fn handle_v1_provider_available_models(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let response = provider_available_models(app.gcx.clone(), &params.name).await?;
    json_response(StatusCode::OK, &response)
}

pub(crate) async fn provider_available_models(
    gcx: Arc<GlobalContext>,
    name: &str,
) -> Result<AvailableModelsResponse, ScratchError> {
    validate_instance_id_for_http(name)?;
    let (provider, http_client) = {
        let registry = gcx.providers.read().await;
        let http_client = gcx.http_client.clone();

        let provider: Box<dyn crate::providers::traits::ProviderTrait> =
            if let Some(p) = registry.get(name) {
                p.clone_box()
            } else if let Some(p) = create_provider(name) {
                p
            } else {
                return Err(ScratchError::new(
                    StatusCode::NOT_FOUND,
                    format!("Provider '{}' not found", name),
                ));
            };

        (provider, http_client)
    };

    if let Some(opencode) = provider.as_any().downcast_ref::<OpenCodeProvider>() {
        let (models, error) = match opencode.fetch_catalog(&http_client).await {
            Ok(catalog) => {
                let missing: Vec<_> = provider
                    .enabled_models()
                    .iter()
                    .filter(|id| !catalog.models.iter().any(|model| model.id == **id))
                    .map(String::as_str)
                    .collect();
                let mut warnings = Vec::new();
                if !missing.is_empty() {
                    warnings.push(format!(
                        "Selected models unavailable in the OpenCode catalog: {}.",
                        missing.join(", ")
                    ));
                }
                if !catalog.unavailable.is_empty() {
                    warnings.push(format!(
                        "OpenCode returned incomplete or unsupported metadata for: {}.",
                        catalog.unavailable.join(", ")
                    ));
                }
                (
                    catalog.models,
                    (!warnings.is_empty()).then(|| warnings.join(" ")),
                )
            }
            Err(error) => (Vec::new(), Some(error)),
        };
        return Ok(AvailableModelsResponse {
            models,
            source: "api".into(),
            error,
        });
    }
    let source = provider.model_source();
    let (model_caps, caps_error) = match get_model_caps(gcx.clone(), false).await {
        Ok(caps) => (caps, None),
        Err(e) => {
            tracing::warn!("Failed to fetch model_caps for provider '{}': {}", name, e);
            (
                HashMap::new(),
                Some(format!(
                    "Failed to fetch model capabilities: {}. Model limits may be inaccurate.",
                    e
                )),
            )
        }
    };
    let models = match tokio::time::timeout(
        PROVIDER_AVAILABLE_MODELS_TIMEOUT,
        provider.fetch_available_models(&http_client, &model_caps),
    )
    .await
    {
        Ok(models) => models,
        Err(_) => {
            tracing::warn!(
                "Timed out fetching available models for provider '{}'; using model_caps fallback",
                name
            );
            provider.get_available_models_from_caps(&model_caps)
        }
    };
    let error = caps_error;

    let source_str = match source {
        ModelSource::ModelCaps => "model_caps",
        ModelSource::Api => "api",
        ModelSource::Local => "local",
        ModelSource::Manual => "manual",
    };

    Ok(AvailableModelsResponse {
        models,
        source: source_str.to_string(),
        error,
    })
}

#[derive(Deserialize)]
pub struct ModelToggleRequest {
    pub model_id: String,
    pub enabled: bool,
}

#[derive(Deserialize)]
pub struct ModelProviderRequest {
    pub model_id: String,
    #[serde(default)]
    pub selected_provider: Option<String>,
}

/// POST /v1/providers/{name}/models/toggle
/// Enable or disable a model for a provider
/// Body: { "model_id": "claude-3-5-sonnet", "enabled": true }
pub async fn handle_v1_provider_model_toggle(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let request: ModelToggleRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    // Validate model_id
    if request.model_id.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Model ID cannot be empty".to_string(),
        ));
    }
    if request.model_id.len() > 256 {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Model ID too long (max 256 characters)".to_string(),
        ));
    }

    update_model_enabled_state(gcx, &params.name, &request.model_id, request.enabled).await
}

/// POST /v1/providers/{name}/models/provider
/// Set preferred upstream provider for a model (OpenRouter)
/// Body: { "model_id": "openai/gpt-4.1", "selected_provider": "openai" }
pub async fn handle_v1_provider_model_provider_update(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let request: ModelProviderRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    if request.model_id.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Model ID cannot be empty".to_string(),
        ));
    }

    if let Some(ref provider) = request.selected_provider {
        if provider.len() > 128 {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Selected provider is too long (max 128 characters)".to_string(),
            ));
        }
    }

    update_model_selected_provider_state(
        gcx,
        &params.name,
        &request.model_id,
        request.selected_provider,
    )
    .await
}

/// GET /v1/providers/:name/models/:model_id/endpoints
pub async fn handle_v1_openrouter_model_endpoints(
    State(app): State<AppState>,
    Path(params): Path<ProviderModelPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let (provider, http_client) =
        resolve_provider_for_base(&gcx, &params.name, "openrouter").await?;
    let openrouter = downcast_provider::<OpenRouterProvider>(provider.as_ref(), "OpenRouter")?;

    let (provider_variants, available_providers) = openrouter
        .fetch_model_endpoints(&http_client, &params.model_id)
        .await
        .map_err(|e| ScratchError::new(StatusCode::BAD_GATEWAY, e))?;

    json_response(
        StatusCode::OK,
        &OpenRouterModelEndpointsResponse {
            provider_variants,
            available_providers,
        },
    )
}

async fn openrouter_account_info_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Response<Body>, ScratchError> {
    let (provider, http_client) =
        resolve_provider_for_base(&gcx, provider_name, "openrouter").await?;
    let openrouter = downcast_provider::<OpenRouterProvider>(provider.as_ref(), "OpenRouter")?;

    let account_info = openrouter
        .fetch_account_info(&http_client)
        .await
        .map_err(|e| ScratchError::new(StatusCode::BAD_GATEWAY, e))?;

    json_response(StatusCode::OK, &json!({"data": account_info}))
}

/// GET /v1/openrouter/account-info
pub async fn handle_v1_openrouter_account_info(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    openrouter_account_info_response(gcx, "openrouter").await
}

pub async fn handle_v1_provider_account_info(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let identity = resolve_provider_identity(&gcx, &params.name).await?;
    if !openrouter_base_provider_supported(&identity.base_provider) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support account-info", params.name),
        ));
    }
    openrouter_account_info_response(gcx, &params.name).await
}

async fn openrouter_health_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Response<Body>, ScratchError> {
    json_response(
        StatusCode::OK,
        &openrouter_health(gcx, provider_name).await?,
    )
}

async fn openrouter_health(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<OpenRouterHealthResponse, ScratchError> {
    let (provider, http_client) =
        resolve_provider_for_base(&gcx, provider_name, "openrouter").await?;
    let openrouter = downcast_provider::<OpenRouterProvider>(provider.as_ref(), "OpenRouter")?;

    Ok(match openrouter.check_api_key_health(&http_client).await {
        Ok(info) => OpenRouterHealthResponse {
            ok: true,
            message: None,
            data: Some(info),
        },
        Err(e) => OpenRouterHealthResponse {
            ok: false,
            message: Some(e),
            data: None,
        },
    })
}

async fn google_gemini_health_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Response<Body>, ScratchError> {
    json_response(
        StatusCode::OK,
        &google_gemini_health(gcx, provider_name).await?,
    )
}

async fn google_gemini_health(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<GoogleGeminiHealthResponse, ScratchError> {
    let (provider, http_client) =
        resolve_provider_for_base(&gcx, provider_name, "google_gemini").await?;
    let gemini = downcast_provider::<GoogleGeminiProvider>(provider.as_ref(), "Google Gemini")?;

    Ok(match gemini.check_api_key_health(&http_client).await {
        Ok(info) => GoogleGeminiHealthResponse {
            ok: true,
            message: None,
            data: Some(info),
        },
        Err(e) => GoogleGeminiHealthResponse {
            ok: false,
            message: Some(e),
            data: None,
        },
    })
}

/// Health of a provider whose base supports it (OpenRouter, Google Gemini); `None` otherwise.
pub(crate) async fn provider_health(
    gcx: Arc<GlobalContext>,
    name: &str,
) -> Result<Option<Value>, ScratchError> {
    let identity = resolve_provider_identity(&gcx, name).await?;
    let value = match identity.base_provider.as_str() {
        "openrouter" => serde_json::to_value(openrouter_health(gcx, name).await?),
        "google_gemini" => serde_json::to_value(google_gemini_health(gcx, name).await?),
        _ => return Ok(None),
    };
    value
        .map(Some)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// GET /v1/openrouter/health
pub async fn handle_v1_openrouter_health(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    openrouter_health_response(gcx, "openrouter").await
}

/// GET /v1/google-gemini/health
pub async fn handle_v1_google_gemini_health(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    google_gemini_health_response(gcx, "google_gemini").await
}

pub async fn handle_v1_provider_health(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let identity = resolve_provider_identity(&gcx, &params.name).await?;
    if !health_base_provider_supported(&identity.base_provider) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support health", params.name),
        ));
    }
    match identity.base_provider.as_str() {
        "openrouter" => openrouter_health_response(gcx, &params.name).await,
        "google_gemini" => google_gemini_health_response(gcx, &params.name).await,
        _ => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support health", params.name),
        )),
    }
}

async fn update_model_enabled_state(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    model_id: &str,
    enabled: bool,
) -> Result<Response<Body>, ScratchError> {
    set_provider_model_enabled(gcx, provider_name, model_id, enabled).await?;
    json_response(
        StatusCode::OK,
        &json!({"success": true, "model_id": model_id, "enabled": enabled}),
    )
}

/// Enables or disables one model of a provider, persists it (rolling back in memory on failure),
/// reloads the provider and invalidates caps.
pub(crate) async fn set_provider_model_enabled(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    model_id: &str,
    enabled: bool,
) -> Result<(), ScratchError> {
    ensure_provider_for_model_management(gcx.clone(), provider_name).await?;
    // Capture previous state for rollback
    let (config_dir, previous_enabled_models, previous_disabled_models) = {
        let mut registry = gcx.providers.write().await;

        let mut provider = registry
            .get_mut_for_model_selection(provider_name)
            .ok_or_else(|| {
                ScratchError::new(
                    StatusCode::NOT_FOUND,
                    format!("Provider '{}' not found or not configured", provider_name),
                )
            })?;

        if provider.is_readonly() {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                format!("Provider '{}' is readonly", provider_name),
            ));
        }

        // Capture previous state for rollback
        let previous_enabled = provider.enabled_models().to_vec();
        let previous_disabled = provider.disabled_models().to_vec();

        provider.set_model_enabled(model_id, enabled);
        (gcx.config_dir.clone(), previous_enabled, previous_disabled)
    };

    // Try to save updated config
    if let Err(e) = patch_provider_model_config(gcx.clone(), &config_dir, provider_name).await {
        // Rollback in-memory state on persistence failure
        let mut registry = gcx.providers.write().await;
        if let Some(mut provider) = registry.get_mut_for_model_selection(provider_name) {
            for model in provider.enabled_models().to_vec() {
                provider.set_model_enabled(&model, false);
            }
            for model in provider.disabled_models().to_vec() {
                provider.set_model_enabled(&model, true);
            }
            for model in &previous_enabled_models {
                provider.set_model_enabled(model, true);
            }
            for model in &previous_disabled_models {
                provider.set_model_enabled(model, false);
            }
        }
        return Err(e);
    }

    reload_provider_from_disk(gcx.clone(), provider_name, &config_dir).await?;

    invalidate_provider_caps(&gcx);
    Ok(())
}

async fn update_model_selected_provider_state(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    model_id: &str,
    selected_provider: Option<String>,
) -> Result<Response<Body>, ScratchError> {
    ensure_provider_for_model_management(gcx.clone(), provider_name).await?;
    let (config_dir, previous_selected_provider) = {
        let mut registry = gcx.providers.write().await;

        let mut provider = registry.get_mut(provider_name).ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found or not configured", provider_name),
            )
        })?;

        if provider.is_readonly() {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                format!("Provider '{}' is readonly", provider_name),
            ));
        }

        let prev = provider.selected_providers().get(model_id).cloned();
        provider.set_selected_provider(model_id, selected_provider.clone());
        (gcx.config_dir.clone(), prev)
    };

    if let Err(e) = patch_provider_model_config(gcx.clone(), &config_dir, provider_name).await {
        let mut registry = gcx.providers.write().await;
        if let Some(mut provider) = registry.get_mut(provider_name) {
            provider.set_selected_provider(model_id, previous_selected_provider);
        }
        return Err(e);
    }

    reload_provider_from_disk(gcx.clone(), provider_name, &config_dir).await?;

    invalidate_provider_caps(&gcx);

    json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "model_id": model_id,
            "selected_provider": selected_provider
        }),
    )
}

#[derive(Deserialize)]
pub struct AddCustomModelRequest {
    id: String,
    #[serde(flatten)]
    config: CustomModelConfig,
}

/// POST /v1/providers/{name}/custom-models
/// Add a custom model to a provider
pub async fn handle_v1_provider_add_custom_model(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let request: AddCustomModelRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    // Validate model_id
    if request.id.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Model ID cannot be empty".to_string(),
        ));
    }

    add_provider_custom_model(gcx, &params.name, &request.id, request.config).await?;
    json_response(
        StatusCode::OK,
        &json!({"success": true, "model_id": request.id}),
    )
}

/// Adds or replaces a custom model of a provider with rollback on persistence failure;
/// returns the previous config when one was replaced.
pub(crate) async fn add_provider_custom_model(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    model_id: &str,
    config: CustomModelConfig,
) -> Result<Option<CustomModelConfig>, ScratchError> {
    ensure_provider_for_model_management(gcx.clone(), provider_name).await?;
    let (config_dir, previous_config) = {
        let mut registry = gcx.providers.write().await;

        let mut provider = registry.get_mut(provider_name).ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found or not configured", provider_name),
            )
        })?;

        if provider.is_readonly() {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                format!("Provider '{}' is readonly", provider_name),
            ));
        }

        let previous_config = provider.custom_models().get(model_id).cloned();
        provider.add_custom_model(model_id.to_string(), config.clone());
        (gcx.config_dir.clone(), previous_config)
    };

    if let Err(e) = patch_provider_model_config(gcx.clone(), &config_dir, provider_name).await {
        let mut registry = gcx.providers.write().await;
        if let Some(mut provider) = registry.get_mut(provider_name) {
            if let Some(previous) = previous_config.clone() {
                provider.add_custom_model(model_id.to_string(), previous);
            } else {
                provider.remove_custom_model(model_id);
            }
        }
        return Err(e);
    }

    reload_provider_from_disk(gcx.clone(), provider_name, &config_dir).await?;

    invalidate_provider_caps(&gcx);
    Ok(previous_config)
}

#[derive(Deserialize)]
pub struct RemoveCustomModelRequest {
    pub model_id: String,
}

/// POST /v1/providers/{name}/custom-models/remove
/// Remove a custom model from a provider (preferred over DELETE with body)
/// Body: { "model_id": "my-custom-model" }
pub async fn handle_v1_provider_remove_custom_model_post(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    handle_v1_provider_remove_custom_model_impl(gcx, &params.name, body_bytes).await
}

/// DELETE /v1/providers/{name}/custom-models
/// Remove a custom model from a provider (kept for backward compatibility)
/// Note: Some proxies may strip DELETE request bodies. Prefer POST /custom-models/remove.
/// Body: { "model_id": "my-custom-model" }
pub async fn handle_v1_provider_remove_custom_model(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    handle_v1_provider_remove_custom_model_impl(gcx, &params.name, body_bytes).await
}

async fn handle_v1_provider_remove_custom_model_impl(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    validate_instance_id_for_http(provider_name)?;
    let request: RemoveCustomModelRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    if request.model_id.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Model ID cannot be empty".to_string(),
        ));
    }
    remove_provider_custom_model(gcx, provider_name, &request.model_id).await?;
    json_response(
        StatusCode::OK,
        &json!({"success": true, "model_id": request.model_id}),
    )
}

/// Removes a custom model of a provider with rollback on persistence failure.
pub(crate) async fn remove_provider_custom_model(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    model_id: &str,
) -> Result<(), ScratchError> {
    let (config_dir, previous_custom_models, previous_enabled_models, previous_disabled_models) = {
        let mut registry = gcx.providers.write().await;

        let mut provider = registry.get_mut(provider_name).ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found or not configured", provider_name),
            )
        })?;

        if provider.is_readonly() {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                format!("Provider '{}' is readonly", provider_name),
            ));
        }

        let previous = provider.custom_models().clone();
        let previous_enabled = provider.enabled_models().to_vec();
        let previous_disabled = provider.disabled_models().to_vec();

        if !provider.remove_custom_model(model_id) {
            return Err(ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Custom model '{}' not found", model_id),
            ));
        }
        provider.set_model_enabled(model_id, false);

        (
            gcx.config_dir.clone(),
            previous,
            previous_enabled,
            previous_disabled,
        )
    };

    // Try to save updated config, rollback on failure
    if let Err(e) = patch_provider_model_config(gcx.clone(), &config_dir, provider_name).await {
        // Rollback in-memory state
        let mut registry = gcx.providers.write().await;
        if let Some(mut provider) = registry.get_mut(provider_name) {
            if let Some(config) = previous_custom_models.get(model_id) {
                provider.add_custom_model(model_id.to_string(), config.clone());
            }
            for model in provider.enabled_models().to_vec() {
                provider.set_model_enabled(&model, false);
            }
            for model in provider.disabled_models().to_vec() {
                provider.set_model_enabled(&model, true);
            }
            for model in &previous_enabled_models {
                provider.set_model_enabled(model, true);
            }
            for model in &previous_disabled_models {
                provider.set_model_enabled(model, false);
            }
        }
        return Err(e);
    }

    reload_provider_from_disk(gcx.clone(), provider_name, &config_dir).await?;

    invalidate_provider_caps(&gcx);
    Ok(())
}

/// Merge new settings with existing config, preserving secret fields when value is "***"
const DERIVED_SETTINGS_KEYS: &[&str] = &[
    "auth_status",
    "auth_source",
    "oauth_connected",
    "cli_refresh_managed",
    "api_key_ready",
    "claude_cli_path",
    "readonly",
    "mcp_servers",
];

fn strip_derived_fields(value: serde_yaml::Value) -> serde_yaml::Value {
    if let serde_yaml::Value::Mapping(mut map) = value {
        for key in DERIVED_SETTINGS_KEYS {
            map.remove(serde_yaml::Value::String(key.to_string()));
        }
        serde_yaml::Value::Mapping(map)
    } else {
        value
    }
}

#[allow(dead_code)]
async fn merge_provider_settings_preserving_secrets(
    config_dir: &std::path::Path,
    instance_id: &str,
    base_provider: &str,
    new_settings: serde_yaml::Value,
) -> Result<serde_yaml::Value, ScratchError> {
    let config_path = provider_file_path(config_dir, instance_id);

    if !provider_file_exists(config_dir, instance_id) {
        if supports_structured_command_credentials(base_provider) {
            return merge_yaml_preserving_secrets_for_provider(
                base_provider,
                serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
                new_settings,
            )
            .map_err(|e| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, e));
        }
        return Ok(strip_masked_secrets(new_settings));
    }

    let content = tokio::fs::read_to_string(&config_path).await.map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {}", e),
        )
    })?;

    let existing: serde_yaml::Value = serde_yaml::from_str(&content).map_err(|e| {
        ScratchError::new(
            StatusCode::CONFLICT,
            format!(
                "Existing config is invalid YAML: {}. Fix manually or delete the file.",
                e
            ),
        )
    })?;

    merge_yaml_preserving_secrets_for_provider(base_provider, existing, new_settings)
        .map_err(|e| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, e))
}

fn merge_yaml_preserving_secrets_for_provider(
    provider_name: &str,
    existing: serde_yaml::Value,
    new: serde_yaml::Value,
) -> Result<serde_yaml::Value, String> {
    use serde_yaml::Value;

    match (existing, new) {
        (Value::Mapping(mut existing_map), Value::Mapping(new_map)) => {
            for (key, new_value) in new_map {
                let replace_extra_headers = supports_structured_command_credentials(provider_name)
                    && key.as_str() == Some("extra_headers");
                let replace_credential = supports_structured_command_credentials(provider_name)
                    && key.as_str() == Some("credential");
                let existing_value = existing_map.remove(&key);
                let merged_value = if replace_extra_headers {
                    merge_structured_extra_headers_replace(existing_value.as_ref(), &new_value)?
                } else if replace_credential {
                    strip_masked_secrets(new_value)
                } else if let Some(existing_value) = existing_value {
                    merge_yaml_preserving_secrets_for_provider(
                        provider_name,
                        existing_value,
                        new_value,
                    )?
                } else {
                    strip_masked_secrets(new_value)
                };
                existing_map.insert(key, merged_value);
            }
            Ok(Value::Mapping(existing_map))
        }
        (existing, Value::String(s)) if s == "***" => Ok(existing),
        (_, new) => Ok(strip_masked_secrets(new)),
    }
}

fn merge_structured_extra_headers_replace(
    existing: Option<&serde_yaml::Value>,
    incoming: &serde_yaml::Value,
) -> Result<serde_yaml::Value, String> {
    use serde_yaml::{Mapping, Value};

    let incoming_map = parse_extra_headers_value(incoming)?;
    let existing_headers = match existing {
        Some(value) => extra_headers_mapping_to_hash_map(None, &parse_extra_headers_value(value)?),
        None => HashMap::new(),
    };
    let merged_headers = extra_headers_mapping_to_hash_map(Some(&existing_headers), &incoming_map);
    let mut out = Mapping::new();

    for (key, value) in merged_headers {
        out.insert(Value::String(key), Value::String(value));
    }

    Ok(Value::Mapping(out))
}

/// Remove "***" values from a YAML tree (for new configs without existing values)
fn strip_masked_secrets(value: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::Value;

    match value {
        Value::String(s) if s == "***" => Value::String(String::new()),
        Value::Mapping(map) => {
            let filtered: serde_yaml::Mapping = map
                .into_iter()
                .map(|(k, v)| (k, strip_masked_secrets(v)))
                .collect();
            Value::Mapping(filtered)
        }
        Value::Sequence(seq) => {
            Value::Sequence(seq.into_iter().map(strip_masked_secrets).collect())
        }
        other => other,
    }
}

fn identity_from_provider(provider: &dyn ProviderTrait) -> HttpProviderIdentity {
    HttpProviderIdentity {
        instance_id: provider.name().to_string(),
        base_provider: provider.base_provider_name().to_string(),
        display_name: provider.display_name().to_string(),
    }
}

fn ensure_yaml_identity_fields(
    yaml_map: &mut serde_yaml::Mapping,
    identity: &HttpProviderIdentity,
) {
    yaml_map.insert(
        yaml_key("base_provider"),
        serde_yaml::Value::String(identity.base_provider.clone()),
    );
    yaml_map.insert(
        yaml_key("display_name"),
        serde_yaml::Value::String(identity.display_name.clone()),
    );
}

#[derive(Clone, Copy, Default)]
struct ProviderModelConfigFields {
    enabled_models: bool,
    disabled_models: bool,
    custom_models: bool,
    selected_providers: bool,
}

impl ProviderModelConfigFields {
    fn from_settings(settings: &serde_yaml::Value) -> Self {
        let Some(map) = settings.as_mapping() else {
            return Self::default();
        };
        Self {
            enabled_models: yaml_map_contains_key(map, "enabled_models"),
            disabled_models: yaml_map_contains_key(map, "disabled_models"),
            custom_models: yaml_map_contains_key(map, "custom_models"),
            selected_providers: yaml_map_contains_key(map, "selected_providers"),
        }
    }
}

struct ProviderModelConfigSnapshot {
    enabled_models: Vec<String>,
    disabled_models: Vec<String>,
    custom_models: HashMap<String, CustomModelConfig>,
    selected_providers: HashMap<String, String>,
}

impl ProviderModelConfigSnapshot {
    fn from_provider(provider: &dyn ProviderTrait) -> Self {
        Self {
            enabled_models: provider.enabled_models().to_vec(),
            disabled_models: provider.disabled_models().to_vec(),
            custom_models: provider.custom_models().clone(),
            selected_providers: provider.selected_providers().clone(),
        }
    }
}

fn yaml_key(key: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(key.to_string())
}

fn yaml_map_contains_key(map: &serde_yaml::Mapping, key: &str) -> bool {
    map.contains_key(&yaml_key(key))
}

fn insert_yaml_value<T: Serialize>(
    yaml_map: &mut serde_yaml::Mapping,
    key: &str,
    value: &T,
) -> Result<(), ScratchError> {
    yaml_map.insert(
        yaml_key(key),
        serde_yaml::to_value(value).map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to serialize {key}: {e}"),
            )
        })?,
    );
    Ok(())
}

fn apply_model_config_snapshot_for_omitted_fields(
    yaml: serde_yaml::Value,
    snapshot: &ProviderModelConfigSnapshot,
    present_fields: ProviderModelConfigFields,
) -> Result<serde_yaml::Value, ScratchError> {
    let mut yaml_map = yaml.as_mapping().cloned().ok_or_else(|| {
        ScratchError::new(
            StatusCode::CONFLICT,
            "Config file root is not a YAML mapping. Cannot safely reload.".to_string(),
        )
    })?;

    if !present_fields.enabled_models
        && (!snapshot.enabled_models.is_empty()
            || yaml_map_contains_key(&yaml_map, "enabled_models"))
    {
        insert_yaml_value(&mut yaml_map, "enabled_models", &snapshot.enabled_models)?;
    }
    if !present_fields.disabled_models {
        if snapshot.disabled_models.is_empty() {
            yaml_map.remove(yaml_key("disabled_models"));
        } else {
            insert_yaml_value(&mut yaml_map, "disabled_models", &snapshot.disabled_models)?;
        }
    }
    if !present_fields.custom_models
        && (!snapshot.custom_models.is_empty() || yaml_map_contains_key(&yaml_map, "custom_models"))
    {
        insert_yaml_value(&mut yaml_map, "custom_models", &snapshot.custom_models)?;
    }
    if !present_fields.selected_providers {
        if snapshot.selected_providers.is_empty() {
            yaml_map.remove(yaml_key("selected_providers"));
        } else {
            insert_yaml_value(
                &mut yaml_map,
                "selected_providers",
                &snapshot.selected_providers,
            )?;
        }
    }

    Ok(serde_yaml::Value::Mapping(yaml_map))
}

/// Helper function to patch provider config - only updates enabled_models/disabled_models and custom_models
/// while preserving secrets and other fields.
///
/// SAFETY: This function will NOT write if the existing config is invalid YAML,
/// to prevent destroying secrets and other settings.
async fn patch_provider_model_config(
    gcx: Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
) -> Result<(), ScratchError> {
    validate_instance_id_for_http(provider_name)?;
    let (identity, model_config) = {
        let registry = gcx.providers.read().await;
        let provider = registry.get(provider_name).ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                format!("Provider '{}' not found", provider_name),
            )
        })?;
        (
            identity_from_provider(provider),
            ProviderModelConfigSnapshot::from_provider(provider),
        )
    };

    config_store::update_provider_config_with(
        config_dir,
        provider_name,
        provider_config_store_error,
        |existing| {
            let mut yaml_map = match existing {
                Some(value) => value.as_mapping().cloned().ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "Config file root is not a YAML mapping. Cannot safely patch.".to_string(),
                    )
                })?,
                None => serde_yaml::Mapping::new(),
            };

            ensure_yaml_identity_fields(&mut yaml_map, &identity);

            insert_yaml_value(
                &mut yaml_map,
                "enabled_models",
                &model_config.enabled_models,
            )?;
            if !model_config.enabled_models.is_empty() {
                yaml_map.insert(yaml_key("enabled"), serde_yaml::Value::Bool(true));
            }
            if !model_config.disabled_models.is_empty() {
                insert_yaml_value(
                    &mut yaml_map,
                    "disabled_models",
                    &model_config.disabled_models,
                )?;
            } else {
                yaml_map.remove(yaml_key("disabled_models"));
            }
            insert_yaml_value(&mut yaml_map, "custom_models", &model_config.custom_models)?;
            if model_config.selected_providers.is_empty() {
                yaml_map.remove(yaml_key("selected_providers"));
            } else {
                insert_yaml_value(
                    &mut yaml_map,
                    "selected_providers",
                    &model_config.selected_providers,
                )?;
            }

            Ok(serde_yaml::Value::Mapping(yaml_map))
        },
    )
    .await?;

    Ok(())
}

async fn reload_provider_from_disk(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    config_dir: &std::path::Path,
) -> Result<(), ScratchError> {
    validate_instance_id_for_http(provider_name)?;
    if !provider_file_exists(config_dir, provider_name) {
        return Ok(());
    }
    config_store::migrate_legacy_litellm_config(config_dir, provider_name)
        .await
        .map_err(|_| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Provider configuration migration failed".to_string(),
            )
        })?;

    let file_guard = config_store::lock_provider_config_observation(config_dir, provider_name)
        .await
        .map_err(provider_config_store_error)?;
    let Some((yaml, observed)) =
        config_store::read_provider_config_observation(config_dir, provider_name, &file_guard)
            .await
            .map_err(provider_config_store_error)?
    else {
        return Ok(());
    };
    let provider = provider_from_yaml(provider_name, yaml)?;
    {
        let mut registry = gcx.providers.write().await;
        registry.add(provider);
        registry.record_disk_digest(provider_name, observed);
    }
    drop(file_guard);
    let registry = gcx.providers.read().await;
    let mut cache = gcx.quota_cache.lock().await;
    if cache.forget_observations(provider_name) {
        crate::event_bus::providers::publish_quota(&gcx, &registry, &cache, true);
    }

    Ok(())
}

fn ensure_oauth_identity_for_instance_sync(
    config_dir: &std::path::Path,
    provider_name: &str,
    base_provider: &str,
    yaml_map: &mut serde_yaml::Mapping,
) -> Result<HttpProviderIdentity, ScratchError> {
    let identity = match provider_identity_from_yaml(
        provider_name,
        &serde_yaml::Value::Mapping(yaml_map.clone()),
    ) {
        Ok(identity) => HttpProviderIdentity {
            display_name: identity
                .display_name
                .clone()
                .unwrap_or(provider_display_name(&identity.base_provider)?),
            instance_id: identity.instance_id,
            base_provider: identity.base_provider,
        },
        Err(_) if !provider_file_exists(config_dir, provider_name) => HttpProviderIdentity {
            instance_id: provider_name.to_string(),
            base_provider: base_provider.to_string(),
            display_name: provider_display_name(base_provider)?,
        },
        Err(e) => return Err(ScratchError::new(StatusCode::BAD_REQUEST, e)),
    };
    if identity.base_provider != base_provider {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "OAuth not supported for provider '{}' with base_provider '{}'",
                provider_name, identity.base_provider
            ),
        ));
    }
    ensure_yaml_identity_fields(yaml_map, &identity);
    Ok(identity)
}

#[derive(Deserialize, Default)]
struct GitHubCopilotOAuthStartRequest {
    #[serde(default, alias = "enterpriseUrl")]
    enterprise_url: Option<String>,
    #[serde(default, alias = "deploymentType")]
    deployment_type: Option<String>,
}

pub(crate) async fn oauth_base_provider_for_instance(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
) -> Result<String, ScratchError> {
    let identity = resolve_provider_identity(gcx, provider_name).await?;
    if !oauth_supported_for_base(&identity.base_provider) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("OAuth not supported for provider '{}'", provider_name),
        ));
    }
    let (provider, _) =
        resolve_provider_for_base(gcx, provider_name, &identity.base_provider).await?;
    if provider.is_readonly() {
        return Err(ScratchError::new(
            StatusCode::FORBIDDEN,
            "Provider is readonly".into(),
        ));
    }
    Ok(identity.base_provider)
}

fn authorize_oauth_operator(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    use crate::http::routers::v1::work;
    if headers.contains_key("x-refact-observation") {
        return Err(ScratchError::new(
            StatusCode::FORBIDDEN,
            "OAuth operator authorization required".into(),
        ));
    }
    work::authorize(app, headers).map_err(|_| {
        ScratchError::new(
            StatusCode::UNAUTHORIZED,
            "OAuth operator authorization required".into(),
        )
    })
}

async fn start_provider_device_login(
    gcx: Arc<GlobalContext>,
    provider: String,
    base_provider: String,
    replace_callback: Option<String>,
) -> Result<Response<Body>, ScratchError> {
    use crate::event_bus::provider_state::OAuthPhase;
    use refact_providers::oauth_device::{DeviceFailure, DeviceLogin, DeviceProvider};

    let device_provider = match base_provider.as_str() {
        "openai_codex" => DeviceProvider::Codex,
        "xai_oauth" => DeviceProvider::Xai,
        _ => return Err(ScratchError::new(StatusCode::BAD_REQUEST, "Device sign-in is not supported for this provider".into())),
    };
    let revision = gcx.providers.read().await.instance_revisions().get(&provider).copied();
    let login = DeviceLogin::start(device_provider)
        .await
        .map_err(|error| ScratchError::new(StatusCode::BAD_GATEWAY, error))?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let response = json!({
        "mode": "device",
        "session_id": session_id,
        "authorize_url": login.verification_url,
        "verification_uri": login.verification_url,
        "user_code": login.user_code,
    });
    let response_provider = provider.clone();
    let attempt_id = gcx.provider_oauth_attempts.start(
        &gcx,
        provider.clone(),
        session_id,
        async move {
            login.complete().await.map_err(|failure| match failure {
                DeviceFailure::Expired => OAuthPhase::Expired,
                DeviceFailure::Failed => OAuthPhase::Failed,
            })
        },
        move |gcx, tokens| async move {
            if gcx.providers.read().await.instance_revisions().get(&provider).copied() != revision {
                return false;
            }
            let Ok(value) = serde_yaml::to_value(tokens) else { return false; };
            save_provider_oauth_tokens(&gcx, &gcx.config_dir, &provider, &base_provider, &value).await.is_ok()
        },
    ).await.map_err(|error| ScratchError::new(StatusCode::CONFLICT, error.into()))?;
    if let Some(previous) = replace_callback {
        match device_provider {
            DeviceProvider::Codex => crate::providers::openai_codex_oauth::cancel_pending_callback(&previous, &response_provider).await,
            DeviceProvider::Xai => crate::providers::xai_oauth_flow::cancel_pending_callback(&previous, &response_provider).await,
        }
    }
    let mut response = response;
    response["attempt_id"] = json!(attempt_id);
    json_response(StatusCode::OK, &response)
}

pub async fn handle_v1_provider_oauth_start(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_oauth_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let base_provider = oauth_base_provider_for_instance(&gcx, &params.name).await?;
    if matches!(base_provider.as_str(), "openai_codex" | "xai_oauth") && !body_bytes.is_empty() {
        #[derive(Deserialize)]
        struct StartRequest { mode: Option<String>, replace_callback: Option<String> }
        let request: StartRequest = serde_json::from_slice(&body_bytes)
            .map_err(|_| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid OAuth start request".into()))?;
        if request.mode.as_deref() == Some("device") {
            return start_provider_device_login(gcx, params.name, base_provider, request.replace_callback).await;
        }
    }
    match base_provider.as_str() {
        "claude_code" => {
            let (provider, _) =
                resolve_provider_for_base(&gcx, &params.name, "claude_code").await?;
            let claude = downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")?;
            if claude.oauth_mode().is_none() {
                use crate::event_bus::provider_state::OAuthPhase;
                let transport = claude.resolved_transport();
                let mut result =
                    super::native_auth::start(&params.name, &transport, gcx.shutdown_flag.clone())
                        .await
                        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
                let session = result["session_id"].as_str().unwrap_or_default().to_owned();
                let Some(mut completed) =
                    super::native_auth::completion(&params.name, &transport, &session).await
                else {
                    return Err(ScratchError::new(
                        StatusCode::CONFLICT,
                        "Native sign-in was replaced".into(),
                    ));
                };
                let attempt = gcx
                    .provider_oauth_attempts
                    .start(
                        &gcx,
                        params.name.clone(),
                        session.clone(),
                        async move {
                            loop {
                                if let Some(ok) = *completed.borrow_and_update() {
                                    return if ok { Ok(()) } else { Err(OAuthPhase::Failed) };
                                }
                                if completed.changed().await.is_err() {
                                    return Err(OAuthPhase::Failed);
                                }
                            }
                        },
                        |gcx, ()| async move {
                            invalidate_caps(gcx).await;
                            true
                        },
                    )
                    .await;
                let attempt = match attempt {
                    Ok(id) => id,
                    Err(error) => {
                        let _ = super::native_auth::cancel(&params.name, Some(&session)).await;
                        return Err(ScratchError::new(StatusCode::CONFLICT, error.into()));
                    }
                };
                result["attempt_id"] = json!(attempt);
                return json_response(StatusCode::OK, &result);
            }
            let mode = claude.oauth_mode().unwrap();
            let (callback_listener, callback_port) =
                crate::providers::claude_code_oauth::bind_callback_listener()
                    .await
                    .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
            let (session_id, authorize_url) =
                crate::providers::claude_code_oauth::start_oauth_session(
                    mode,
                    callback_port,
                    params.name.clone(),
                )
                .await;

            let http_client = gcx.http_client.clone();
            let gcx_for_save = gcx.clone();
            let listener_handle = crate::providers::claude_code_oauth::start_callback_listener(
                callback_listener,
                http_client,
                move |tokens, provider_instance_id| {
                    let gcx_for_save = gcx_for_save.clone();
                    async move {
                        let config_dir = gcx_for_save.config_dir.clone();
                        let tokens_value = serde_yaml::to_value(&tokens)
                            .map_err(|e| format!("Failed to serialize tokens: {}", e))?;
                        save_provider_oauth_tokens(
                            &gcx_for_save,
                            &config_dir,
                            &provider_instance_id,
                            "claude_code",
                            &tokens_value,
                        )
                        .await
                        .map_err(|e| format!("{:?}", e))?;
                        tracing::info!(
                            "Claude Code: OAuth tokens saved successfully from callback listener"
                        );
                        Ok(())
                    }
                },
            )
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
            crate::providers::claude_code_oauth::attach_callback_listener(&session_id, listener_handle.abort_handle()).await;
            tokio::spawn(async move {
                let _ = listener_handle.await;
            });

            json_response(
                StatusCode::OK,
                &json!({
                    "session_id": session_id,
                    "authorize_url": authorize_url,
                    "mode": "callback",
                }),
            )
        }
        "openai_codex" => {
            let (session_id, authorize_url, listener) =
                crate::providers::openai_codex_oauth::start_oauth_session(params.name.clone())
                    .await
                    .map_err(|e| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, e))?;

            let listener_handle = crate::providers::openai_codex_oauth::start_callback_listener(
                listener,
                gcx.http_client.clone(),
            );
            crate::providers::openai_codex_oauth::attach_callback_listener(&session_id, listener_handle.abort_handle()).await;
            let gcx_clone = gcx.clone();
            tokio::spawn(async move {
                if let Some((tokens, provider_instance_id)) = listener_handle.await.ok().flatten() {
                    let config_dir = gcx_clone.config_dir.clone();
                    if let Ok(tokens_value) = serde_yaml::to_value(&tokens) {
                        if let Err(e) = save_provider_oauth_tokens(
                            &gcx_clone,
                            &config_dir,
                            &provider_instance_id,
                            "openai_codex",
                            &tokens_value,
                        )
                        .await
                        {
                            tracing::warn!("OpenAI Codex: failed to save OAuth tokens from callback listener: {:?}", e);
                        } else {
                            tracing::info!("OpenAI Codex: OAuth tokens saved successfully from callback listener");
                        }
                    }
                }
            });

            json_response(
                StatusCode::OK,
                &json!({
                    "session_id": session_id,
                    "authorize_url": authorize_url,
                }),
            )
        }
        "xai_oauth" => {
            let (session_id, authorize_url, listener) =
                crate::providers::xai_oauth_flow::start_oauth_session(params.name.clone())
                    .await
                    .map_err(|e| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, e))?;

            let listener_handle = crate::providers::xai_oauth_flow::start_callback_listener(
                listener,
                gcx.http_client.clone(),
            );
            crate::providers::xai_oauth_flow::attach_callback_listener(&session_id, listener_handle.abort_handle()).await;
            let gcx_clone = gcx.clone();
            tokio::spawn(async move {
                if let Some((tokens, provider_instance_id)) = listener_handle.await.ok().flatten() {
                    let config_dir = gcx_clone.config_dir.clone();
                    if let Ok(tokens_value) = serde_yaml::to_value(&tokens) {
                        if let Err(e) = save_provider_oauth_tokens(
                            &gcx_clone,
                            &config_dir,
                            &provider_instance_id,
                            "xai_oauth",
                            &tokens_value,
                        )
                        .await
                        {
                            tracing::warn!(
                                "xAI Grok: failed to save OAuth tokens from callback listener: {:?}",
                                e
                            );
                        } else {
                            tracing::info!(
                                "xAI Grok: OAuth tokens saved successfully from callback listener"
                            );
                        }
                    }
                }
            });

            json_response(
                StatusCode::OK,
                &json!({
                    "session_id": session_id,
                    "authorize_url": authorize_url,
                }),
            )
        }
        "google_antigravity" => {
            let (session_id, authorize_url, listener) =
                crate::providers::google_antigravity_oauth::start_oauth_session(
                    params.name.clone(),
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, e))?;

            let listener_handle =
                crate::providers::google_antigravity_oauth::start_callback_listener(
                    listener,
                    gcx.http_client.clone(),
                );
            crate::providers::google_antigravity_oauth::attach_callback_listener(&session_id, listener_handle.abort_handle()).await;
            let gcx_clone = gcx.clone();
            tokio::spawn(async move {
                if let Some((tokens, provider_instance_id)) = listener_handle.await.ok().flatten() {
                    let config_dir = gcx_clone.config_dir.clone();
                    if let Ok(tokens_value) = serde_yaml::to_value(&tokens) {
                        if let Err(e) = save_provider_oauth_tokens(
                            &gcx_clone,
                            &config_dir,
                            &provider_instance_id,
                            "google_antigravity",
                            &tokens_value,
                        )
                        .await
                        {
                            tracing::warn!(
                                "Google Antigravity: failed to save OAuth tokens from callback listener: {:?}",
                                e
                            );
                        } else {
                            tracing::info!(
                                "Google Antigravity: OAuth tokens saved successfully from callback listener"
                            );
                        }
                    }
                }
            });

            json_response(
                StatusCode::OK,
                &json!({
                    "session_id": session_id,
                    "authorize_url": authorize_url,
                }),
            )
        }
        "github_copilot" => {
            let request = if body_bytes.is_empty() {
                GitHubCopilotOAuthStartRequest::default()
            } else {
                serde_json::from_slice::<GitHubCopilotOAuthStartRequest>(&body_bytes).map_err(
                    |e| {
                        ScratchError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            format!("Invalid JSON: {e}"),
                        )
                    },
                )?
            };
            if request
                .deployment_type
                .as_deref()
                .is_some_and(|value| value == "enterprise")
                && request
                    .enterprise_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
            {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    "GitHub Enterprise login requires enterprise_url".to_string(),
                ));
            }
            use crate::event_bus::provider_state::OAuthPhase;
            use crate::providers::github_copilot_oauth::{poll_oauth_session, DevicePollOutcome};
            let revision = gcx
                .providers
                .read()
                .await
                .instance_revisions()
                .get(&params.name)
                .copied();
            let http_client = gcx.http_client.clone();
            let start = crate::providers::github_copilot_oauth::start_oauth_session(
                &http_client,
                request.enterprise_url.as_deref(),
            )
            .await
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
            let session = start.session_id.clone();
            let mut interval = start.poll_interval;
            let provider = params.name;
            let attempt_id = gcx
                .provider_oauth_attempts
                .start(
                    &gcx,
                    provider.clone(),
                    session.clone(),
                    async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(interval.max(1)))
                                .await;
                            match poll_oauth_session(&http_client, &session).await {
                                Ok(DevicePollOutcome::Success(tokens)) => return Ok(tokens),
                                Ok(
                                    DevicePollOutcome::AuthorizationPending {
                                        poll_interval,
                                    }
                                    | DevicePollOutcome::SlowDown {
                                        poll_interval,
                                    },
                                ) => interval = poll_interval,
                                Ok(DevicePollOutcome::ExpiredToken {
                                    ..
                                }) => return Err(OAuthPhase::Expired),
                                _ => return Err(OAuthPhase::Failed),
                            }
                        }
                    },
                    move |gcx, tokens| async move {
                        if gcx
                            .providers
                            .read()
                            .await
                            .instance_revisions()
                            .get(&provider)
                            .copied()
                            != revision
                        {
                            return false;
                        }
                        let Ok(value) = serde_yaml::to_value(tokens) else {
                            return false;
                        };
                        save_provider_oauth_tokens(
                            &gcx,
                            &gcx.config_dir,
                            &provider,
                            "github_copilot",
                            &value,
                        )
                        .await
                        .is_ok()
                    },
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e.into()))?;
            let mut result = serde_json::to_value(start).map_err(|_| {
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to serialize OAuth start".into(),
                )
            })?;
            result["attempt_id"] = json!(attempt_id);
            json_response(StatusCode::OK, &result)
        }
        _ => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("OAuth not supported for provider '{}'", params.name),
        )),
    }
}

#[derive(Deserialize)]
pub struct OAuthExchangeRequest {
    pub session_id: String,
    #[serde(default)]
    pub code: String,
    pub callback_url: Option<String>,
}

pub async fn handle_v1_provider_oauth_exchange(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_oauth_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    let request: OAuthExchangeRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;

    validate_instance_id_for_http(&params.name)?;
    let base_provider = oauth_base_provider_for_instance(&gcx, &params.name).await?;
    let http_client = gcx.http_client.clone();
    let config_dir = gcx.config_dir.clone();
    if request.callback_url.is_some() {
        crate::http::oauth_transport::require_secure_exchange(&headers)?;
        if !request.code.is_empty() {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Supply a callback URL or a code, not both".into(),
            ));
        }
        if !matches!(
            base_provider.as_str(),
            "claude_code" | "openai_codex" | "xai_oauth" | "google_antigravity"
        ) {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "This provider does not use an OAuth callback".into(),
            ));
        }
    }

    match base_provider.as_str() {
        "claude_code" => {
            let (provider, _) =
                resolve_provider_for_base(&gcx, &params.name, "claude_code").await?;
            let claude = downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")?;
            let Some(mode) = claude.oauth_mode() else {
                if !request.code.is_empty() || request.callback_url.is_some() {
                    return Err(ScratchError::new(
                        StatusCode::BAD_REQUEST,
                        "Native sign-in does not accept an OAuth callback or code".into(),
                    ));
                }
                let result = super::native_auth::poll(
                    &params.name,
                    &claude.resolved_transport(),
                    &request.session_id,
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
                return json_response(StatusCode::OK, &result);
            };
            let (tokens, session_provider_name) = if let Some(callback_url) = &request.callback_url {
                crate::providers::claude_code_oauth::exchange_callback_url(
                    &http_client, &request.session_id, callback_url, &params.name, &mode,
                )
                .await
                .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Could not complete this OAuth callback. Check the URL or start sign-in again.".into()))?
            } else {
                crate::providers::claude_code_oauth::exchange_code(
                    &http_client, &request.session_id, &request.code,
                        &params.name,
                        &mode,
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?
            };
            if session_provider_name != params.name {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "OAuth session belongs to provider '{}'",
                        session_provider_name
                    ),
                ));
            }

            save_provider_oauth_tokens(
                &gcx,
                &config_dir,
                &session_provider_name,
                "claude_code",
                &serde_yaml::to_value(&tokens).map_err(|e| {
                    ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to serialize tokens: {}", e),
                    )
                })?,
            )
            .await?;
        }
        "openai_codex" => {
            let (tokens, session_provider_name) = if let Some(callback_url) = &request.callback_url {
                crate::providers::openai_codex_oauth::exchange_callback_url(
                    &http_client, &request.session_id, callback_url, &params.name,
                )
                .await
                .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Could not complete this OAuth callback. Check the URL or start sign-in again.".into()))?
            } else {
                crate::providers::openai_codex_oauth::exchange_code_for_session(
                    &http_client, &request.session_id, &request.code,
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?
            };
            if session_provider_name != params.name {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "OAuth session belongs to provider '{}'",
                        session_provider_name
                    ),
                ));
            }

            save_provider_oauth_tokens(
                &gcx,
                &config_dir,
                &session_provider_name,
                "openai_codex",
                &serde_yaml::to_value(&tokens).map_err(|e| {
                    ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to serialize tokens: {}", e),
                    )
                })?,
            )
            .await?;
        }
        "xai_oauth" => {
            let (tokens, session_provider_name) = if let Some(callback_url) = &request.callback_url {
                crate::providers::xai_oauth_flow::exchange_callback_url(
                    &http_client, &request.session_id, callback_url, &params.name,
                )
                .await
                .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Could not complete this OAuth callback. Check the URL or start sign-in again.".into()))?
            } else {
                crate::providers::xai_oauth_flow::exchange_code_for_session(
                    &http_client, &request.session_id, &request.code,
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?
            };
            if session_provider_name != params.name {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "OAuth session belongs to provider '{}'",
                        session_provider_name
                    ),
                ));
            }

            save_provider_oauth_tokens(
                &gcx,
                &config_dir,
                &session_provider_name,
                "xai_oauth",
                &serde_yaml::to_value(&tokens).map_err(|e| {
                    ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to serialize tokens: {}", e),
                    )
                })?,
            )
            .await?;
        }
        "google_antigravity" => {
            let (tokens, session_provider_name) = if let Some(callback_url) = &request.callback_url {
                crate::providers::google_antigravity_oauth::exchange_callback_url(
                    &http_client, &request.session_id, callback_url, &params.name,
                )
                .await
                .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Could not complete this OAuth callback. Check the URL or start sign-in again.".into()))?
            } else {
                crate::providers::google_antigravity_oauth::exchange_code_for_session(
                    &http_client, &request.session_id, &request.code,
                )
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?
            };
            if session_provider_name != params.name {
                return Err(ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "OAuth session belongs to provider '{}'",
                        session_provider_name
                    ),
                ));
            }

            save_provider_oauth_tokens(
                &gcx,
                &config_dir,
                &session_provider_name,
                "google_antigravity",
                &serde_yaml::to_value(&tokens).map_err(|e| {
                    ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to serialize tokens: {}", e),
                    )
                })?,
            )
            .await?;
        }
        "github_copilot" => {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "GitHub device sign-in progresses through the active OAuth attempt".into(),
            ));
        }
        _ => {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                format!("OAuth not supported for provider '{}'", params.name),
            ));
        }
    }

    json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "auth_status": "OK (OAuth login)",
        }),
    )
}

pub async fn handle_v1_provider_oauth_logout(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_oauth_operator(&app, &headers)?;
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let base_provider = oauth_base_provider_for_instance(&gcx, &params.name).await?;
    let request: Value = if body_bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Invalid logout JSON".into()))?
    };
    if let Some(session_id) = request.get("session_id").and_then(Value::as_str) {
        gcx.provider_oauth_attempts
            .cancel(&gcx, &params.name, Some(session_id))
            .await;
        if base_provider == "claude_code" {
            super::native_auth::cancel(&params.name, Some(session_id))
                .await
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
        }
        return json_response(StatusCode::OK, &json!({"success":true}));
    }
    gcx.provider_oauth_attempts
        .cancel(&gcx, &params.name, None)
        .await;
    if !provider_sign_out(&gcx, &params.name, &base_provider).await? {
        return json_response(StatusCode::OK, &json!({"success":true}));
    }
    json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "auth_status": "No credentials found",
        }),
    )
}

/// Whether the provider as saved on disk holds credentials; `None` when it has no file.
pub(crate) async fn provider_file_has_credentials(
    gcx: &Arc<GlobalContext>,
    name: &str,
) -> Result<Option<bool>, ScratchError> {
    validate_instance_id_for_http(name)?;
    match read_existing_provider_settings(&gcx.config_dir, name).await? {
        Some(settings) => Ok(Some(provider_from_yaml(name, settings)?.has_credentials())),
        None => Ok(None),
    }
}

/// Signs a provider out by clearing its stored OAuth tokens (no pending GUI sign-in involved).
/// False when a Claude cloud backend had no tokens to clear and only its sign-in was cancelled.
pub(crate) async fn provider_sign_out(
    gcx: &Arc<GlobalContext>,
    name: &str,
    base_provider: &str,
) -> Result<bool, ScratchError> {
    let config_dir = gcx.config_dir.clone();

    match base_provider {
        "claude_code" => {
            let (provider, _) = resolve_provider_for_base(gcx, name, "claude_code").await?;
            let claude = downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")?;
            let Some(mode) = claude.oauth_mode() else {
                if !matches!(
                    claude.resolved_transport().backend,
                    refact_core::claude_backend::ClaudeBackend::Bedrock
                        | refact_core::claude_backend::ClaudeBackend::Vertex
                        | refact_core::claude_backend::ClaudeBackend::Foundry
                ) {
                    return Err(ScratchError::new(
                        StatusCode::BAD_REQUEST,
                        "Sign-in unsupported for selected Claude backend".into(),
                    ));
                }
                super::native_auth::cancel(name, None)
                    .await
                    .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
                return Ok(false);
            };
            let empty = serde_yaml::to_value(crate::providers::claude_code_oauth::OAuthTokens {
                oauth_mode: Some(mode),
                ..Default::default()
            })
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            save_provider_oauth_tokens(gcx, &config_dir, name, "claude_code", &empty).await?;
        }
        "openai_codex" => {
            let empty =
                serde_yaml::to_value(&crate::providers::openai_codex_oauth::OAuthTokens::default())
                    .map_err(|e| {
                        ScratchError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Failed to serialize: {}", e),
                        )
                    })?;
            save_provider_oauth_tokens(gcx, &config_dir, name, "openai_codex", &empty).await?;
        }
        "xai_oauth" => {
            let empty =
                serde_yaml::to_value(&crate::providers::xai_oauth_flow::OAuthTokens::default())
                    .map_err(|e| {
                        ScratchError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Failed to serialize: {}", e),
                        )
                    })?;
            save_provider_oauth_tokens(gcx, &config_dir, name, "xai_oauth", &empty).await?;
        }
        "google_antigravity" => {
            let empty = serde_yaml::to_value(
                &crate::providers::google_antigravity_oauth::OAuthTokens::default(),
            )
            .map_err(|e| {
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to serialize: {}", e),
                )
            })?;
            save_provider_oauth_tokens(gcx, &config_dir, name, "google_antigravity", &empty)
                .await?;
        }
        "github_copilot" => {
            let empty = serde_yaml::to_value(
                &crate::providers::github_copilot_oauth::OAuthTokens::default(),
            )
            .map_err(|e| {
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to serialize: {}", e),
                )
            })?;
            save_provider_oauth_tokens(gcx, &config_dir, name, "github_copilot", &empty).await?;
        }
        _ => {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                format!("OAuth not supported for provider '{}'", name),
            ));
        }
    }
    Ok(true)
}

#[derive(Deserialize)]
pub struct OAuthCallbackParams {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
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
        .header("Content-Type", "text/html; charset=utf-8")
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

async fn handle_openai_codex_oauth_callback_impl(
    gcx: Arc<GlobalContext>,
    query: OAuthCallbackParams,
    expected_provider_name: Option<String>,
) -> Result<Response<Body>, ScratchError> {
    if let Some(err) = &query.error {
        let desc = query
            .error_description
            .as_deref()
            .unwrap_or("Unknown error");
        tracing::warn!("OpenAI OAuth error: {} — {}", err, desc);
        return html_response(
            "Authentication Failed",
            "✗ Authentication Failed",
            "#ef4444",
            &format!("{}: {}", err, desc),
        );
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

    let session_id = match &query.state {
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

    let http_client = gcx.http_client.clone();
    let config_dir = gcx.config_dir.clone();

    let (tokens, provider_instance_id) =
        match crate::providers::openai_codex_oauth::exchange_code_for_session(
            &http_client,
            &session_id,
            &code,
        )
        .await
        {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!("OpenAI OAuth exchange failed: {}", e);
                return html_response(
                    "Authentication Failed",
                    "✗ Authentication Failed",
                    "#ef4444",
                    &format!("Token exchange failed: {}", e),
                );
            }
        };

    if let Some(expected_provider_name) = expected_provider_name {
        if provider_instance_id != expected_provider_name {
            return html_response(
                "Authentication Failed",
                "✗ Authentication Failed",
                "#ef4444",
                &format!(
                    "OAuth session belongs to provider '{}'. Please restart login.",
                    provider_instance_id
                ),
            );
        }
    }

    if let Err(e) = save_provider_oauth_tokens(
        &gcx,
        &config_dir,
        &provider_instance_id,
        "openai_codex",
        &serde_yaml::to_value(&tokens).map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to serialize tokens: {}", e),
            )
        })?,
    )
    .await
    {
        tracing::warn!("Failed to save OAuth tokens: {:?}", e);
        return html_response(
            "Authentication Failed",
            "✗ Authentication Failed",
            "#ef4444",
            "Tokens received but failed to save. Please try again.",
        );
    }

    html_response(
        "Authentication Successful",
        "✓ Authentication Successful",
        "#4ade80",
        "You can close this window and return to the application.",
    )
}

pub async fn handle_v1_provider_oauth_callback(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    Query(query): Query<OAuthCallbackParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let base_provider = oauth_base_provider_for_instance(&gcx, &params.name).await?;
    if base_provider != "openai_codex" {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "OAuth callback not supported for provider '{}'",
                params.name
            ),
        ));
    }
    handle_openai_codex_oauth_callback_impl(gcx, query, Some(params.name)).await
}

pub async fn handle_openai_codex_auth_callback(
    State(app): State<AppState>,
    Query(query): Query<OAuthCallbackParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    handle_openai_codex_oauth_callback_impl(gcx, query, None).await
}

async fn claude_code_usage_value(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Value, ScratchError> {
    let result = fetch_claude_code_usage_with_refresh(gcx, provider_name, None, None).await;

    match result {
        Ok(usage) => Ok(json!({"data": usage})),
        Err(e) => Ok(json!({"error": e})),
    }
}

async fn fetch_claude_code_usage_with_refresh(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    captured: Option<Box<dyn ProviderTrait>>,
    expected_epoch: Option<u64>,
) -> Result<crate::providers::claude_code::ClaudeCodeUsage, String> {
    use crate::providers::claude_code::ClaudeCodeUsageRequestError;

    let (provider, http_client) = match captured {
        Some(provider) => (provider, gcx.http_client.clone()),
        None => resolve_provider_for_base(&gcx, provider_name, "claude_code")
            .await
            .map_err(|error| error.message)?,
    };
    let mut request_provider =
        downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")
            .map_err(|error| error.message)?
            .clone();

    if !request_provider.is_subscription() {
        return Err(
            "Subscription usage is unsupported for the selected Claude backend".to_string(),
        );
    }
    let mut refresh_attempted = false;
    let access_token = match request_provider.resolve_auth() {
        Ok(access_token) => access_token,
        Err(_) if !request_provider.oauth_tokens.refresh_token.is_empty() => {
            refresh_attempted = true;
            let rejected_access_token = request_provider.oauth_tokens.access_token.clone();
            request_provider = crate::providers::oauth_refresh::force_refresh_claude_code_for_retry_checked(
                &gcx,
                &http_client,
                provider_name,
                &rejected_access_token,
                Some(request_provider.oauth_tokens.expires_at),
                None,
                expected_epoch,
            )
            .await?
            .ok_or_else(|| {
                "Claude Code usage access token is expired and refresh returned no access token. Log in again in Claude Code provider settings."
                    .to_string()
            })?;
            request_provider.resolve_auth()?
        }
        Err(error) => return Err(error),
    };

    match request_provider
        .fetch_usage_once(&http_client, &access_token)
        .await
    {
        Ok(usage) => Ok(usage),
        Err(ClaudeCodeUsageRequestError::Status(status, _body))
            if ClaudeCodeProvider::should_force_refresh_for_status(
                status,
                &request_provider.oauth_tokens.refresh_token,
                refresh_attempted,
            ) =>
        {
            let retry_provider = crate::providers::oauth_refresh::force_refresh_claude_code_for_retry_checked(
                &gcx,
                &http_client,
                provider_name,
                &access_token,
                Some(request_provider.oauth_tokens.expires_at),
                Some(status),
                expected_epoch,
            )
            .await?
            .ok_or_else(|| {
                "Claude Code usage API rejected the access token and refresh returned no access token. Log in again in Claude Code provider settings."
                    .to_string()
            })?;
            let retry_access_token = retry_provider.resolve_auth()?;
            retry_provider
                .fetch_usage_once(&http_client, &retry_access_token)
                .await
                .map_err(ClaudeCodeProvider::usage_request_error_to_string)
        }
        Err(error) => Err(ClaudeCodeProvider::usage_request_error_to_string(error)),
    }
}

async fn with_claude_code_access_token<T, F, Fut>(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    operation: F,
) -> Result<T, String>
where
    F: Fn(reqwest::Client, String) -> Fut,
    Fut: std::future::Future<
        Output = Result<T, crate::providers::claude_code::ClaudeCodeUsageRequestError>,
    >,
{
    use crate::providers::claude_code::ClaudeCodeUsageRequestError;

    let (provider, http_client) = resolve_provider_for_base(&gcx, provider_name, "claude_code")
        .await
        .map_err(|error| error.message)?;
    let mut request_provider =
        downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")
            .map_err(|error| error.message)?
            .clone();

    if !request_provider.is_subscription() {
        return Err(
            "Subscription resets are unsupported for the selected Claude backend".to_string(),
        );
    }
    let mut refresh_attempted = false;
    let access_token = match request_provider.resolve_auth() {
        Ok(access_token) => access_token,
        Err(_) if !request_provider.oauth_tokens.refresh_token.is_empty() => {
            refresh_attempted = true;
            let rejected_access_token = request_provider.oauth_tokens.access_token.clone();
            request_provider = crate::providers::oauth_refresh::force_refresh_claude_code_for_retry(
                &gcx,
                &http_client,
                provider_name,
                &rejected_access_token,
                Some(request_provider.oauth_tokens.expires_at),
                None,
            )
            .await?
            .ok_or_else(|| {
                "Claude Code access token is expired and refresh returned no access token. Log in again in Claude Code provider settings."
                    .to_string()
            })?;
            request_provider.resolve_auth()?
        }
        Err(error) => return Err(error),
    };

    match operation(http_client.clone(), access_token.clone()).await {
        Ok(value) => Ok(value),
        Err(ClaudeCodeUsageRequestError::Status(status, _body))
            if ClaudeCodeProvider::should_force_refresh_for_status(
                status,
                &request_provider.oauth_tokens.refresh_token,
                refresh_attempted,
            ) =>
        {
            let retry_provider = crate::providers::oauth_refresh::force_refresh_claude_code_for_retry(
                &gcx,
                &http_client,
                provider_name,
                &access_token,
                Some(request_provider.oauth_tokens.expires_at),
                Some(status),
            )
            .await?
            .ok_or_else(|| {
                "Anthropic rejected the Claude Code access token and refresh returned no access token. Log in again in Claude Code provider settings."
                    .to_string()
            })?;
            let retry_access_token = retry_provider.resolve_auth()?;
            operation(http_client, retry_access_token)
                .await
                .map_err(ClaudeCodeProvider::reset_request_error_to_string)
        }
        Err(error) => Err(ClaudeCodeProvider::reset_request_error_to_string(error)),
    }
}

async fn claude_code_reset_status_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Response<Body>, ScratchError> {
    let result = with_claude_code_access_token(gcx, provider_name, |client, token| async move {
        ClaudeCodeProvider::fetch_reset_status_once(&client, &token).await
    })
    .await;

    match result {
        Ok(status) => json_response(StatusCode::OK, &json!({"data": status})),
        Err(e) => json_response(StatusCode::OK, &json!({"error": e})),
    }
}

async fn claude_code_reset_claim_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    request: crate::providers::claude_code::ClaudeCodeResetRequest,
) -> Result<Response<Body>, ScratchError> {
    let result = with_claude_code_access_token(gcx, provider_name, |client, token| {
        let request = request.clone();
        async move { ClaudeCodeProvider::claim_reset_once(&client, &token, &request).await }
    })
    .await;

    match result {
        Ok(claim) => json_response(StatusCode::OK, &json!({"data": claim})),
        Err(e) => json_response(StatusCode::OK, &json!({"error": e})),
    }
}

pub async fn handle_v1_provider_usage_resets(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let identity = resolve_provider_identity(&gcx, &params.name).await?;
    if identity.base_provider != "claude_code" {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support usage resets", params.name),
        ));
    }
    claude_code_reset_status_response(gcx, &params.name).await
}

async fn openai_codex_usage_value(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Value, ScratchError> {
    let result = fetch_openai_codex_usage_with_refresh(gcx, provider_name).await;

    match result {
        Ok(usage) => Ok(json!({"data": usage})),
        Err(e) => Ok(json!({"error": e})),
    }
}

async fn opencode_usage_value(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Value, ScratchError> {
    let (provider, http_client) =
        resolve_provider_for_base(&gcx, provider_name, "opencode").await?;
    let opencode = downcast_provider::<OpenCodeProvider>(provider.as_ref(), "OpenCode")?;

    if opencode.effective_usage_endpoint().is_none() {
        return Ok(json!({"data": null}));
    }

    match opencode.fetch_usage(&http_client).await {
        Ok(usage) => Ok(json!({"data": usage})),
        Err(e) => Ok(json!({"error": e})),
    }
}

async fn google_antigravity_usage_value(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Value, ScratchError> {
    let result = fetch_google_antigravity_usage_with_refresh(gcx, provider_name, None, None).await;
    match result {
        Ok(usage) => Ok(json!({"data": usage})),
        Err(error) => Ok(json!({"error": error})),
    }
}

async fn fetch_google_antigravity_usage_with_refresh(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    captured: Option<Box<dyn ProviderTrait>>,
    expected_epoch: Option<u64>,
) -> Result<crate::providers::google_antigravity::GoogleAntigravityQuotaSummary, String> {
    let (provider, http_client) = match captured {
        Some(provider) => (provider, gcx.http_client.clone()),
        None => resolve_provider_for_base(&gcx, provider_name, "google_antigravity")
            .await
            .map_err(|error| error.message)?,
    };
    let request_provider =
        downcast_provider::<GoogleAntigravityProvider>(provider.as_ref(), "Google Antigravity")
            .map_err(|error| error.message)?
            .clone();
    match request_provider
        .fetch_quota_summary_once(&http_client, &request_provider.oauth_tokens.access_token)
        .await
    {
        Ok(usage) => Ok(usage),
        Err(GoogleAntigravityQuotaRequestError::Status(status, _))
            if matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) && request_provider.oauth_tokens.has_refresh_token() =>
        {
            let refreshed = crate::providers::oauth_refresh::refresh_antigravity_quota_tokens(
                &gcx,
                provider_name,
                expected_epoch,
                &request_provider.oauth_tokens,
            )
            .await?;
            let mut retry_provider = request_provider;
            retry_provider.oauth_tokens = refreshed;
            retry_provider
                .fetch_quota_summary(&http_client)
                .await
                .map_err(GoogleAntigravityProvider::quota_request_error_to_string)
        }
        Err(error) => Err(GoogleAntigravityProvider::quota_request_error_to_string(
            error,
        )),
    }
}

async fn xai_oauth_usage_value(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<Value, ScratchError> {
    let (provider, _) = resolve_provider_for_base(&gcx, provider_name, "xai_oauth").await?;
    let xai = downcast_provider::<XAIOAuthProvider>(provider.as_ref(), "xAI OAuth")?;
    match xai.fetch_usage().await {
        Ok(usage) => Ok(json!({"data": usage})),
        Err(error) => Ok(json!({"error": error})),
    }
}

fn quota_window_from_value(name: &str, value: &Value) -> ProviderQuotaWindow {
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(Value::as_f64))
            .filter(|value| value.is_finite())
    };
    let string = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str).map(str::to_string))
    };
    let limit = number(&["limit"]);
    let remaining = number(&["remaining"]);
    let used = number(&["used"]);
    let used_percent = number(&["used_percent", "percent_used"])
        .map(|percent| percent.clamp(0.0, 100.0))
        .or_else(|| match (limit, remaining) {
            (Some(limit), Some(remaining)) if limit > 0.0 => {
                Some((100.0 * (1.0 - remaining / limit)).clamp(0.0, 100.0))
            }
            _ => None,
        })
        .or_else(|| match (limit, used) {
            (Some(limit), Some(used)) if limit > 0.0 && used >= 0.0 => {
                Some((100.0 * used / limit).clamp(0.0, 100.0))
            }
            _ => None,
        });
    ProviderQuotaWindow {
        id: name.to_string(),
        label: name.replace('_', " "),
        used_percent,
        limit,
        used,
        remaining,
        reset_at: string(&["reset_at", "resets_at", "reset"]),
        reset_after_seconds: value.get("reset_after_seconds").and_then(Value::as_u64),
        window_seconds: ["window_seconds", "limit_window_seconds"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_u64)),
        status: string(&["status"]),
        unit: string(&["unit"]),
    }
}

fn quota_fact(name: &str, value: Option<&Value>) -> Option<ProviderQuotaFact> {
    let value = match value? {
        Value::String(value) => ProviderQuotaFactValue::String(value.clone()),
        Value::Number(value) => ProviderQuotaFactValue::Number(value.clone()),
        Value::Bool(value) => ProviderQuotaFactValue::Boolean(*value),
        Value::Null => ProviderQuotaFactValue::Null,
        Value::Array(_) | Value::Object(_) => return None,
    };
    Some(ProviderQuotaFact {
        id: name.to_string(),
        label: name.replace('_', " "),
        value,
        unit: None,
    })
}

fn quota_currency_fact(name: &str, value: Option<&Value>) -> Option<ProviderQuotaFact> {
    let number = value?.as_f64().filter(|value| value.is_finite())?;
    Some(ProviderQuotaFact {
        id: name.to_string(),
        label: name.replace('_', " "),
        value: ProviderQuotaFactValue::Number(serde_json::Number::from_f64(number)?),
        unit: Some("USD".to_string()),
    })
}

fn append_codex_quota_windows(windows: &mut Vec<ProviderQuotaWindow>, prefix: &str, limit: &Value) {
    let status = if limit.get("limit_reached").and_then(Value::as_bool) == Some(true) {
        Some("Limit reached")
    } else if limit.get("allowed").and_then(Value::as_bool) == Some(false) {
        Some("Blocked")
    } else if limit.get("allowed").and_then(Value::as_bool) == Some(true) {
        Some("Available")
    } else {
        None
    };
    let before = windows.len();
    for (suffix, key) in [
        ("primary", "primary_window"),
        ("secondary", "secondary_window"),
    ] {
        if let Some(value) = limit.get(key).filter(|value| value.is_object()) {
            let mut meter = quota_window_from_value(&format!("{prefix}_{suffix}"), value);
            meter.status = status.map(str::to_owned);
            windows.push(meter);
        }
    }
    if let Some(status) = status.filter(|_| windows.len() == before) {
        let mut meter = quota_window_from_value(&format!("{prefix}_state"), &Value::Null);
        meter.status = Some(status.into());
        windows.push(meter);
    }
}

fn quota_snapshot_from_details(
    provider: &str,
    base_provider: &str,
    source: ProviderQuotaSource,
    details: Value,
) -> ProviderQuotaSnapshot {
    let mut windows = Vec::new();
    let mut facts = Vec::new();
    let available = match source {
        ProviderQuotaSource::XaiOauth => details
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        _ => true,
    };
    let plan = details
        .get("plan_type")
        .or_else(|| details.get("plan"))
        .and_then(Value::as_str)
        .map(str::to_string);
    match source {
        ProviderQuotaSource::ClaudeCode => {
            for key in [
                "five_hour",
                "seven_day",
                "seven_day_sonnet",
                "seven_day_opus",
                "seven_day_oauth_apps",
                "seven_day_cowork",
                "seven_day_omelette",
            ] {
                if let Some(value) = details.get(key).filter(|value| value.is_object()) {
                    let mut window = quota_window_from_value(key, value);
                    window.window_seconds = Some(if key == "five_hour" { 18_000 } else { 604_800 });
                    windows.push(window);
                }
            }
            if let Some(scoped) = details.get("scoped_windows").and_then(Value::as_array) {
                for item in scoped {
                    if let Some(window) = item.get("window") {
                        let name = item
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("scoped");
                        let identity = item.get("model_id").and_then(Value::as_str).unwrap_or(name);
                        let mut meter =
                            quota_window_from_value(&format!("scoped_{identity}"), window);
                        meter.label = format!("{name} {identity}");
                        meter.window_seconds = Some(604_800);
                        if item.get("is_active").and_then(Value::as_bool) == Some(false) {
                            meter.status = Some("Inactive".into());
                        }
                        windows.push(meter);
                    }
                }
            }
            if let Some(rows) = details
                .pointer("/raw_extra/seven_day_breakdown/rows")
                .and_then(Value::as_array)
            {
                for (key, id, label) in [
                    (
                        "claude_code",
                        "claude_weekly_code",
                        "Weekly limit used by Claude Code",
                    ),
                    ("chat", "claude_weekly_chat", "Weekly limit used by chats"),
                    (
                        "cowork",
                        "claude_weekly_cowork",
                        "Weekly limit used by Cowork",
                    ),
                    (
                        "other",
                        "claude_weekly_other",
                        "Weekly limit used by other surfaces",
                    ),
                ] {
                    let percent = rows
                        .iter()
                        .find(|row| row["key"].as_str() == Some(key))
                        .and_then(|row| row["percent_of_limit"].as_f64())
                        .filter(|value| (0.0..=100.0).contains(value));
                    if let Some(mut fact) =
                        percent.and_then(|value| quota_fact(id, Some(&json!(value))))
                    {
                        fact.label = label.into();
                        fact.unit = Some("%".into());
                        facts.push(fact);
                    }
                }
            }
            if let Some(extra) = details.get("extra_usage").filter(|value| value.is_object()) {
                let currency = extra
                    .get("currency")
                    .and_then(Value::as_str)
                    .and_then(super::quota::quota_unit);
                for id in ["used_credits", "monthly_limit"] {
                    if let Some(mut fact) = quota_fact(id, extra.get(id)) {
                        fact.unit = currency.clone();
                        facts.push(fact);
                    }
                }
                facts.extend(
                    [
                        quota_fact("extra_usage_enabled", extra.get("is_enabled")),
                        quota_fact("extra_usage_utilization", extra.get("utilization")).map(
                            |mut fact| {
                                fact.unit = Some("%".into());
                                fact
                            },
                        ),
                        extra
                            .get("disabled_reason")
                            .and_then(Value::as_str)
                            .and_then(|reason| {
                                let label = match reason {
                                    "admin_disabled" => "Disabled by an administrator",
                                    "not_enabled" => "Not enabled",
                                    _ => "Provider reported a restriction",
                                };
                                quota_fact("extra_usage_disabled_reason", Some(&json!(label)))
                            }),
                        quota_fact("currency", extra.get("currency")),
                    ]
                    .into_iter()
                    .flatten(),
                );
            }
        }
        ProviderQuotaSource::OpenaiCodex => {
            for (prefix, rate_limit) in [
                ("rate_limit", details.get("rate_limit")),
                ("code_review", details.get("code_review_rate_limit")),
            ] {
                if let Some(rate_limit) = rate_limit.filter(|value| value.is_object()) {
                    append_codex_quota_windows(&mut windows, prefix, rate_limit);
                }
            }
            if let Some(additional) = details
                .get("additional_rate_limits")
                .and_then(Value::as_array)
            {
                for (index, item) in additional.iter().enumerate() {
                    let name = ["metered_feature", "limit_name"]
                        .into_iter()
                        .find_map(|key| item.get(key).and_then(Value::as_str));
                    if let Some(rate_limit) =
                        item.get("rate_limit").filter(|value| value.is_object())
                    {
                        let prefix = name.map_or_else(
                            || format!("additional_{index}"),
                            |name| format!("additional_{name}"),
                        );
                        append_codex_quota_windows(&mut windows, &prefix, rate_limit);
                    }
                }
            }
            if let Some(kind) = details
                .get("rate_limit_reached_type")
                .and_then(Value::as_str)
            {
                let reason = match kind {
                    "weekly" => "Weekly allowance",
                    "primary" | "five_hour" => "Primary allowance",
                    "secondary" => "Secondary allowance",
                    "credits" => "Credit allowance",
                    _ => "Provider-reported restriction",
                };
                facts.extend(quota_fact("rate_limit_reason", Some(&json!(reason))));
            }
            if let Some(credits) = details.get("credits") {
                facts.extend(
                    [
                        quota_fact("credit_balance", credits.get("balance")),
                        quota_fact("credits_unlimited", credits.get("unlimited")),
                        quota_fact("has_credits", credits.get("has_credits")),
                        quota_fact("credits_granted", credits.get("granted")),
                        quota_fact("credits_used", credits.get("used")),
                        quota_fact("credits_reset_at", credits.get("reset_at")),
                        quota_fact(
                            "overage_limit_reached",
                            credits.get("overage_limit_reached"),
                        ),
                    ]
                    .into_iter()
                    .flatten(),
                );
            }
            if let Some(control) = details.get("spend_control") {
                facts.extend(
                    [
                        quota_fact("spend_control_limit", control.get("individual_limit")),
                        quota_fact("spend_control_reached", control.get("reached")),
                    ]
                    .into_iter()
                    .flatten(),
                );
            }
            if let Some(reset_credits) = details.get("rate_limit_reset_credits") {
                facts.extend(
                    [quota_fact(
                        "reset_credits_available",
                        reset_credits.get("available_count"),
                    )]
                    .into_iter()
                    .flatten(),
                );
            }
        }
        ProviderQuotaSource::OpenRouter => {
            let window = quota_window_from_value(
                "credits",
                &json!({
                    "limit": details.get("limit"),
                    "used": details.get("usage"),
                    "remaining": details.get("limit_remaining"),
                    "unit": "USD",
                }),
            );
            if window.limit.is_some() || window.used.is_some() || window.remaining.is_some() {
                windows.push(window);
            }
            for (id, unit) in [
                ("free_model_daily_requests", "requests"),
                ("effective_budget", "USD"),
            ] {
                if let Some(value) = details.get(id).filter(|value| value.is_object()) {
                    let mut window = quota_window_from_value(id, value);
                    window.unit = Some(unit.into());
                    if window.limit.is_some() || window.used.is_some() || window.remaining.is_some()
                    {
                        windows.push(window);
                    }
                }
            }
            for id in [
                "usage_daily",
                "usage_weekly",
                "usage_monthly",
                "byok_usage",
                "byok_usage_daily",
                "byok_usage_weekly",
                "byok_usage_monthly",
            ] {
                facts.extend(quota_currency_fact(id, details.get(id)));
            }
            for id in ["limit_reset", "is_free_tier", "include_byok_in_limit"] {
                facts.extend(quota_fact(
                    id,
                    details.get(id).filter(|value| !value.is_null()),
                ));
            }
            facts.extend(quota_fact(
                "effective_budget_scope",
                details
                    .pointer("/effective_budget/scope")
                    .filter(|value| !value.is_null()),
            ));
            facts.extend(quota_fact(
                "effective_budget_reset",
                details
                    .pointer("/effective_budget/reset_interval")
                    .filter(|value| !value.is_null()),
            ));
            facts.extend(quota_fact(
                "effective_budget_includes_byok",
                details
                    .pointer("/effective_budget/include_byok")
                    .filter(|value| !value.is_null()),
            ));
        }
        ProviderQuotaSource::Opencode => {
            for key in ["rolling", "weekly", "monthly"] {
                if let Some(value) = details.get(key).filter(|value| value.is_object()) {
                    windows.push(quota_window_from_value(key, value));
                }
            }
            facts.extend(
                [quota_fact("balance", details.get("balance"))]
                    .into_iter()
                    .flatten(),
            );
        }
        ProviderQuotaSource::GoogleAntigravity => {
            if let Some(groups) = details.get("groups").and_then(Value::as_array) {
                for (group_index, group) in groups.iter().enumerate() {
                    let group_name = group
                        .get("display_name")
                        .and_then(Value::as_str)
                        .unwrap_or("quota");
                    if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
                        for (bucket_index, bucket) in buckets.iter().enumerate() {
                            let name = bucket
                                .get("display_name")
                                .and_then(Value::as_str)
                                .unwrap_or(group_name);
                            let remaining_fraction = bucket
                                .get("remaining_fraction")
                                .and_then(Value::as_f64)
                                .filter(|value| value.is_finite());
                            let bucket_id = bucket
                                .get("bucket_id")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty());
                            let (id, period) = match bucket_id {
                                Some("3p-weekly") if group_name == "Claude and GPT models" => {
                                    ("antigravity_third_party_weekly".into(), Some(604_800))
                                }
                                Some("3p-5h") if group_name == "Claude and GPT models" => {
                                    ("antigravity_third_party_five_hour".into(), Some(18_000))
                                }
                                Some(id) => (format!("bucket_{group_name}_{id}"), None),
                                None => (format!("bucket_{group_index}_{bucket_index}"), None),
                            };
                            let mut window = quota_window_from_value(&id, bucket);
                            window.window_seconds = period;
                            window.label = format!("{name} {group_name}");
                            window.used_percent = remaining_fraction
                                .map(|value| 100.0 * (1.0 - value.clamp(0.0, 1.0)));
                            windows.push(window);
                        }
                    }
                }
            }
        }
        ProviderQuotaSource::XaiOauth => {
            if let Some(values) = details.get("windows").and_then(Value::as_array) {
                for (index, value) in values.iter().enumerate() {
                    let name = value
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("window_{index}"));
                    let mut window = quota_window_from_value(&name, value);
                    window.unit = super::quota::quota_unit(&name);
                    if let Some(duration) = window
                        .reset_at
                        .as_deref()
                        .and_then(|value| humantime::parse_duration(value).ok())
                    {
                        window.reset_at = None;
                        window.reset_after_seconds = Some(duration.as_secs());
                    }
                    windows.push(window);
                }
            }
        }
        ProviderQuotaSource::Litellm => {
            facts.extend(
                [
                    quota_currency_fact("spend", details.get("spend")),
                    quota_currency_fact("max_budget", details.get("max_budget")),
                    quota_currency_fact("remaining", details.get("remaining")),
                ]
                .into_iter()
                .flatten(),
            );
        }
        ProviderQuotaSource::Zhipu => {
            if let Some(meters) = details.as_array() {
                for meter in meters {
                    if let Some(id) = meter.get("id").and_then(Value::as_str) {
                        let mut window = quota_window_from_value(id, meter);
                        if id == "zhipu_monthly_mcp" {
                            window.unit = Some("requests".into());
                        }
                        windows.push(window);
                    }
                }
            }
        }
        ProviderQuotaSource::Unavailable => {}
    }
    ProviderQuotaSnapshot {
        provider_name: provider.to_string(),
        base_provider: base_provider.to_string(),
        source,
        available: available
            && (!windows.is_empty()
                || facts
                    .iter()
                    .any(|fact| fact.value != ProviderQuotaFactValue::Null)),
        error: None,
        plan,
        windows,
        facts,
        fetched_at: ProviderQuotaCache::now_iso_timestamp(),
        stale: false,
        litellm: None,
    }
}

pub(crate) fn project_xai_quota(
    provider_name: &str,
    observed_at_ms: i64,
    details: crate::providers::xai_oauth::XAIOAuthUsage,
) -> Option<ProviderQuotaSnapshot> {
    let observed_at = chrono::DateTime::from_timestamp_millis(observed_at_ms)?;
    let mut snapshot = quota_snapshot_from_details(
        provider_name,
        "xai_oauth",
        ProviderQuotaSource::XaiOauth,
        quota_details_json(details).ok()?,
    );
    snapshot.fetched_at = observed_at.to_rfc3339();
    Some(snapshot)
}

fn quota_auth_revision(provider: &dyn ProviderTrait) -> Option<Vec<u8>> {
    use crate::providers::litellm::LiteLLMProvider;
    use refact_core::provider_types::resolve_env_var;

    let provider = provider.as_any();
    if let Some(provider) = provider.downcast_ref::<ClaudeCodeProvider>() {
        serde_json::to_vec(&(provider.is_subscription(), &provider.oauth_tokens)).ok()
    } else if let Some(provider) = provider.downcast_ref::<OpenAICodexProvider>() {
        serde_json::to_vec(&provider.oauth_tokens).ok()
    } else if let Some(provider) = provider.downcast_ref::<GoogleAntigravityProvider>() {
        serde_json::to_vec(&provider.oauth_tokens).ok()
    } else if let Some(provider) = provider.downcast_ref::<XAIOAuthProvider>() {
        serde_json::to_vec(&provider.oauth_tokens).ok()
    } else if let Some(provider) = provider.downcast_ref::<OpenRouterProvider>() {
        serde_json::to_vec(&resolve_env_var(
            &provider.api_key,
            "",
            "openrouter api_key",
        ))
        .ok()
    } else if let Some(provider) = provider.downcast_ref::<OpenCodeProvider>() {
        serde_json::to_vec(&(
            resolve_env_var(&provider.api_key, "", "opencode api_key"),
            provider.effective_usage_endpoint(),
        ))
        .ok()
    } else if let Some(provider) = provider.downcast_ref::<ZhipuProvider>() {
        serde_json::to_vec(&(
            provider.quota_endpoint(),
            resolve_env_var(&provider.api_key, "", "zhipu api_key"),
        ))
        .ok()
    } else if let Some(provider) = provider.downcast_ref::<LiteLLMProvider>() {
        let headers: std::collections::BTreeMap<_, _> = provider.extra_headers.iter().collect();
        serde_json::to_vec(&(
            &provider.endpoint,
            &provider.api_key,
            &provider.credential,
            headers,
        ))
        .ok()
    } else {
        Some(Vec::new())
    }
}

struct QuotaProviderFile {
    revision: Option<[u8; 32]>,
    provider: Option<Box<dyn ProviderTrait>>,
    canonical: bool,
    codex_session: Option<String>,
}

async fn read_quota_provider_file(
    gcx: &GlobalContext,
    provider_name: &str,
) -> Option<QuotaProviderFile> {
    let path = provider_file_path(&gcx.config_dir, provider_name);
    let (content, canonical) = match tokio::fs::read(&path).await {
        Ok(content) => (content, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Startup also accepts .yml. Observe it for registered providers but
            // don't use it to broaden HTTP's fallback provider resolution.
            match tokio::fs::read(path.with_extension("yml")).await {
                Ok(content) => (content, false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Some(QuotaProviderFile {
                        revision: None,
                        provider: None,
                        canonical: true,
                        codex_session: None,
                    });
                }
                Err(_) => return None,
            }
        }
        Err(_) => return None,
    };
    let yaml: serde_yaml::Value = serde_yaml::from_slice(&content).ok()?;
    let codex_session = yaml
        .get("session_id")
        .and_then(serde_yaml::Value::as_str)
        .filter(|session| !session.is_empty())
        .map(str::to_string);
    Some(QuotaProviderFile {
        revision: Some(Sha256::digest(&content).into()),
        provider: Some(provider_from_yaml(provider_name, yaml).ok()?),
        canonical,
        codex_session,
    })
}

fn quota_identity(
    registered: Option<&dyn ProviderTrait>,
    file: &QuotaProviderFile,
    base_provider: &str,
) -> Option<ProviderQuotaIdentity> {
    static PRIVATE_SALT: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
    let mut hash = Sha256::new();
    hash.update(PRIVATE_SALT.get_or_init(uuid::Uuid::new_v4).as_bytes());
    hash.update([u8::from(registered.is_some()), u8::from(file.canonical)]);
    hash.update(base_provider.as_bytes());
    hash.update([0]);
    if let Some(file_revision) = file.revision {
        hash.update([1]);
        hash.update(file_revision);
    } else {
        hash.update([0]);
    }
    let on_disk = file.provider.as_deref();
    if let Some(provider) = registered.or(on_disk) {
        if provider.base_provider_name() != base_provider {
            return None;
        }
        let auth = quota_auth_revision(provider)?;
        // An atomic config write can precede the live registry swap. Never label
        // the old live credentials with a revision from that new file.
        if let Some(on_disk) = on_disk {
            if on_disk.base_provider_name() != base_provider
                || quota_auth_revision(on_disk)? != auth
            {
                return None;
            }
        }
        if let Some(codex) =
            registered.and_then(|p| p.as_any().downcast_ref::<OpenAICodexProvider>())
        {
            if file
                .codex_session
                .as_ref()
                .is_some_and(|persisted| persisted != &codex.session_id)
            {
                return None;
            }
            hash.update(Sha256::digest(codex.session_id.as_bytes()));
        }
        hash.update(auth);
    }
    Some(ProviderQuotaIdentity(hash.finalize().into()))
}

async fn fetch_provider_quota(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    base_provider: &str,
    provider: Box<dyn ProviderTrait>,
    refresh: bool,
    epoch: Option<u64>,
) -> ProviderQuotaSnapshot {
    if base_provider == "litellm" {
        return match super::litellm_http::account(&gcx, provider_name, refresh).await {
            Ok(details) => super::litellm_http::quota(provider_name, details),
            Err(error) => ProviderQuotaSnapshot::error(
                provider_name,
                base_provider,
                ProviderQuotaSource::Litellm,
                error.message,
            ),
        };
    }
    let client = &gcx.http_client;
    let (source, result) = match base_provider {
        "claude_code" => (
            ProviderQuotaSource::ClaudeCode,
            fetch_claude_code_usage_with_refresh(gcx.clone(), provider_name, Some(provider), epoch)
                .await
                .and_then(quota_details_json),
        ),
        "openai_codex" => (
            ProviderQuotaSource::OpenaiCodex,
            match downcast_provider::<OpenAICodexProvider>(provider.as_ref(), "OpenAI Codex") {
                Ok(provider) => match epoch {
                    Some(epoch) => fetch_openai_codex_usage_for_account(
                        gcx.clone(),
                        provider_name,
                        provider.clone(),
                        client.clone(),
                        epoch,
                    )
                    .await
                    .and_then(quota_details_json),
                    None => provider
                        .fetch_usage(client)
                        .await
                        .and_then(quota_details_json),
                },
                Err(error) => Err(error.message),
            },
        ),
        "openrouter" => (
            ProviderQuotaSource::OpenRouter,
            match downcast_provider::<OpenRouterProvider>(provider.as_ref(), "OpenRouter") {
                Ok(provider) => provider
                    .fetch_quota_info(client)
                    .await
                    .and_then(quota_details_json),
                Err(error) => Err(error.message),
            },
        ),
        "google_antigravity" => (
            ProviderQuotaSource::GoogleAntigravity,
            fetch_google_antigravity_usage_with_refresh(
                gcx.clone(),
                provider_name,
                Some(provider),
                epoch,
            )
            .await
            .and_then(quota_details_json),
        ),
        "opencode" => (
            ProviderQuotaSource::Opencode,
            match downcast_provider::<OpenCodeProvider>(provider.as_ref(), "OpenCode") {
                Ok(provider) if provider.effective_usage_endpoint().is_none() => {
                    return ProviderQuotaSnapshot::unavailable(provider_name, base_provider);
                }
                Ok(provider) => provider
                    .fetch_usage(client)
                    .await
                    .and_then(quota_details_json),
                Err(error) => Err(error.message),
            },
        ),
        "xai_oauth" => {
            let mut snapshot = ProviderQuotaSnapshot::unavailable(provider_name, base_provider);
            snapshot.source = ProviderQuotaSource::XaiOauth;
            if let Ok(provider) =
                downcast_provider::<XAIOAuthProvider>(provider.as_ref(), "xAI OAuth")
            {
                if let Some((observed_at, usage)) = provider.captured_quota() {
                    if let Some(observed) = project_xai_quota(provider_name, observed_at, usage) {
                        return observed;
                    }
                }
            }
            return snapshot;
        }
        "zhipu" => (
            ProviderQuotaSource::Zhipu,
            match downcast_provider::<ZhipuProvider>(provider.as_ref(), "Zhipu") {
                Ok(provider) if provider.quota_endpoint().is_none() => {
                    return ProviderQuotaSnapshot::unavailable(provider_name, base_provider)
                }
                Ok(provider) => provider
                    .fetch_quota(client)
                    .await
                    .and_then(quota_details_json),
                Err(error) => Err(error.message),
            },
        ),
        _ => return ProviderQuotaSnapshot::unavailable(provider_name, base_provider),
    };
    match result {
        Ok(details) => quota_snapshot_from_details(provider_name, base_provider, source, details),
        Err(error) => ProviderQuotaSnapshot::error(provider_name, base_provider, source, error),
    }
}

fn quota_details_json(value: impl Serialize) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

pub(crate) async fn provider_quota_cached(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    base_provider: &str,
    refresh: bool,
) -> ProviderQuotaSnapshot {
    let observe = || async {
        let registry = gcx.providers.read().await;
        (
            registry.auth_epoch(provider_name),
            registry.get(provider_name).and_then(quota_auth_revision),
        )
    };
    let oauth = matches!(
        base_provider,
        "claude_code" | "openai_codex" | "google_antigravity"
    );
    let before = if oauth { observe().await } else { (None, None) };
    let probe = |refresh| {
        let context = &gcx;
        provider_quota_with_fetch(
            context,
            provider_name,
            base_provider,
            refresh,
            move |provider, epoch| {
                fetch_provider_quota(
                    context.clone(),
                    provider_name,
                    base_provider,
                    provider,
                    refresh,
                    epoch,
                )
            },
        )
    };
    let snapshot = probe(refresh).await;
    if oauth && !snapshot.available && snapshot.error.is_none() && before.0.is_some() {
        let after = observe().await;
        if before.0 == after.0 && before.1 != after.1 {
            return probe(true).await;
        }
    }
    snapshot
}

async fn provider_quota_with_fetch<F, Fut>(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
    base_provider: &str,
    refresh: bool,
    fetch: F,
) -> ProviderQuotaSnapshot
where
    F: FnOnce(Box<dyn ProviderTrait>, Option<u64>) -> Fut,
    Fut: std::future::Future<Output = ProviderQuotaSnapshot>,
{
    let unavailable = || ProviderQuotaSnapshot::unavailable(provider_name, base_provider);
    if validate_provider_instance_id(provider_name).is_err() {
        return unavailable();
    }
    let Some(generation) = gcx
        .quota_cache
        .lock()
        .await
        .request_generation(provider_name)
    else {
        return unavailable();
    };
    let (identity, provider, epoch) = {
        let Ok(_file_guard) =
            config_store::lock_provider_config_observation(&gcx.config_dir, provider_name).await
        else {
            return unavailable();
        };
        let Some(mut file) = read_quota_provider_file(gcx, provider_name).await else {
            return unavailable();
        };
        let registry = gcx.providers.read().await;
        let registered = registry.get(provider_name);
        let Some(identity) = quota_identity(registered, &file, base_provider) else {
            return unavailable();
        };
        let provider = registered.map(|p| p.clone_box()).or_else(|| {
            if file.canonical {
                file.provider.take()
            } else {
                None
            }
        });
        let provider = match provider {
            Some(provider) => provider,
            None if provider_name == base_provider => match create_provider(base_provider) {
                Some(provider) => provider,
                None => return unavailable(),
            },
            None => return unavailable(),
        };
        if base_provider == "claude_code"
            && !provider
                .as_any()
                .downcast_ref::<ClaudeCodeProvider>()
                .is_some_and(|provider| provider.is_subscription())
        {
            return unavailable();
        }
        let cache = gcx.quota_cache.lock().await;
        if !cache.request_is_current(provider_name, &generation) {
            return unavailable();
        }
        // LiteLLM retains its own resolved credential identity/cache checks.
        if !refresh && !matches!(base_provider, "litellm" | "xai_oauth") {
            if let Some(snapshot) = cache.get_fresh(
                provider_name,
                &identity,
                ProviderQuotaCache::now_timestamp(),
            ) {
                return snapshot;
            }
        }
        (identity, provider, registry.auth_epoch(provider_name))
    };

    let Some(_flight) = gcx
        .quota_cache
        .lock()
        .await
        .start_flight(provider_name, &identity)
    else {
        let cache = gcx.quota_cache.lock().await;
        return cache
            .get_stale(provider_name, &identity)
            .unwrap_or_else(unavailable);
    };
    let snapshot = match tokio::time::timeout(Duration::from_secs(20), fetch(provider, epoch)).await
    {
        Ok(snapshot) => snapshot,
        Err(_) => ProviderQuotaSnapshot::error(
            provider_name,
            base_provider,
            ProviderQuotaSource::Unavailable,
            "Quota probe timed out",
        ),
    };
    let Ok(_file_guard) =
        config_store::lock_provider_config_observation(&gcx.config_dir, provider_name).await
    else {
        return unavailable();
    };
    let Some(file) = read_quota_provider_file(gcx, provider_name).await else {
        return unavailable();
    };
    // Keep the registry read guard through publication; auth writers replace or
    // mutate that entry under its write guard. No provider lock spans the fetch.
    let registry = gcx.providers.read().await;
    let mut cache = gcx.quota_cache.lock().await;
    if !cache.request_is_current(provider_name, &generation)
        || quota_identity(registry.get(provider_name), &file, base_provider).as_ref()
            != Some(&identity)
    {
        return unavailable();
    }
    let fallback = stale_quota_fallback(&snapshot, cache.get_stale(provider_name, &identity));
    if fallback.is_none()
        && base_provider != "xai_oauth"
        && (base_provider != "litellm" || snapshot.available)
    {
        cache.insert(provider_name.to_string(), identity, snapshot.clone());
    }
    let snapshot = fallback.unwrap_or(snapshot);
    if base_provider != "xai_oauth"
        && registry
            .get(provider_name)
            .is_some_and(|provider| !provider.is_hidden_from_list())
    {
        let reset = cache.record_observation(
            &snapshot,
            registry.instance_revisions().get(provider_name).copied(),
        );
        crate::event_bus::providers::publish_quota(gcx, &registry, &cache, reset);
    }
    snapshot
}

#[cfg(test)]
pub(crate) async fn seed_provider_quota(gcx: &Arc<GlobalContext>, snapshot: ProviderQuotaSnapshot) {
    let file = read_quota_provider_file(gcx, &snapshot.provider_name)
        .await
        .unwrap();
    let registry = gcx.providers.read().await;
    let identity = quota_identity(
        registry.get(&snapshot.provider_name),
        &file,
        &snapshot.base_provider,
    )
    .unwrap();
    gcx.quota_cache
        .lock()
        .await
        .insert(snapshot.provider_name.clone(), identity, snapshot);
}

fn stale_quota_fallback(
    fetched: &ProviderQuotaSnapshot,
    prior: Option<ProviderQuotaSnapshot>,
) -> Option<ProviderQuotaSnapshot> {
    let error = fetched.error.as_ref()?;
    let mut prior = prior?;
    if !prior.available || prior.source == ProviderQuotaSource::Unavailable {
        return None;
    }
    prior.error = Some(error.clone());
    prior.stale = true;
    Some(prior)
}

pub async fn handle_v1_provider_quota(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    Query(query): Query<ProviderQuotaQuery>,
) -> Result<Response<Body>, ScratchError> {
    validate_instance_id_for_http(&params.name)?;
    let identity = resolve_provider_identity(&app.gcx, &params.name).await?;
    let snapshot = provider_quota_cached(
        app.gcx.clone(),
        &identity.instance_id,
        &identity.base_provider,
        query.refresh,
    )
    .await;
    json_response(
        StatusCode::OK,
        &ProviderQuotaResponse {
            quota: snapshot,
        },
    )
}

pub async fn handle_v1_provider_quotas(
    State(app): State<AppState>,
    Query(query): Query<ProviderQuotaQuery>,
) -> Result<Response<Body>, ScratchError> {
    let snapshots = provider_quotas(app.gcx.clone(), query.refresh).await?;
    json_response(
        StatusCode::OK,
        &ProviderQuotasResponse {
            quotas: snapshots,
            truncated: false,
        },
    )
}

/// Quota snapshots of every listed provider, eight at a time.
pub(crate) async fn provider_quotas(
    gcx: Arc<GlobalContext>,
    refresh: bool,
) -> Result<Vec<ProviderQuotaSnapshot>, ScratchError> {
    let providers = {
        let registry = gcx.providers.read().await;
        let mut providers = registry
            .iter()
            .filter(|(_, provider)| !provider.is_hidden_from_list())
            .map(|(name, provider)| (name.to_string(), provider.base_provider_name().to_string()))
            .collect::<Vec<_>>();
        providers.sort_by(|a, b| a.0.cmp(&b.0));
        providers
    };
    let mut snapshots = vec![None; providers.len()];
    let mut tasks = tokio::task::JoinSet::new();
    let mut next = 0;
    while next < providers.len() || !tasks.is_empty() {
        while next < providers.len() && tasks.len() < 8 {
            let (name, base_provider) = providers[next].clone();
            let gcx = gcx.clone();
            let index = next;
            tasks.spawn(async move {
                (
                    index,
                    provider_quota_cached(gcx, &name, &base_provider, refresh).await,
                )
            });
            next += 1;
        }
        if let Some(result) = tasks.join_next().await {
            let (index, snapshot) = result.map_err(|error| {
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Quota fetch task failed: {error}"),
                )
            })?;
            snapshots[index] = Some(snapshot);
        }
    }
    Ok(snapshots.into_iter().flatten().collect())
}

async fn openai_codex_redeem_response(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    redeem_request_id: &str,
) -> Result<Response<Body>, ScratchError> {
    let result =
        redeem_openai_codex_reset_credit_with_refresh(gcx, provider_name, redeem_request_id).await;

    match result {
        Ok(redeem) => json_response(StatusCode::OK, &json!({"data": redeem})),
        Err(e) => json_response(StatusCode::OK, &json!({"error": e})),
    }
}

pub async fn handle_v1_provider_usage(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    Query(query): Query<super::litellm_http::UsageQuery>,
) -> Result<Response<Body>, ScratchError> {
    let value = provider_usage(app.gcx.clone(), &params.name, query).await?;
    json_response(StatusCode::OK, &value)
}

/// `{"data": ...}` or `{"error": ...}` of a provider's subscription usage.
pub(crate) async fn provider_usage(
    gcx: Arc<GlobalContext>,
    name: &str,
    query: super::litellm_http::UsageQuery,
) -> Result<Value, ScratchError> {
    validate_instance_id_for_http(name)?;
    let identity = resolve_provider_identity(&gcx, name).await?;
    if identity.base_provider == "litellm" {
        let data = super::litellm_http::usage(&gcx, name, query).await?;
        return Ok(json!({"data": data}));
    }
    if !usage_base_provider_supported(&identity.base_provider) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support usage", name),
        ));
    }
    match identity.base_provider.as_str() {
        "claude_code" => claude_code_usage_value(gcx, name).await,
        "openai_codex" => openai_codex_usage_value(gcx, name).await,
        "opencode" => opencode_usage_value(gcx, name).await,
        "google_antigravity" => google_antigravity_usage_value(gcx, name).await,
        "xai_oauth" => xai_oauth_usage_value(gcx, name).await,
        _ => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("Provider '{}' does not support usage", name),
        )),
    }
}

#[derive(serde::Deserialize, Default)]
struct ResetRedeemRequest {
    #[serde(default)]
    redeem_request_id: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    grant_id: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

pub async fn handle_v1_provider_usage_redeem(
    State(app): State<AppState>,
    Path(params): Path<ProviderPathParams>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_instance_id_for_http(&params.name)?;
    let request: ResetRedeemRequest = if body_bytes.is_empty() {
        ResetRedeemRequest::default()
    } else {
        serde_json::from_slice(&body_bytes).map_err(|e| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Invalid JSON: {}", e),
            )
        })?
    };
    let identity = resolve_provider_identity(&gcx, &params.name).await?;
    match identity.base_provider.as_str() {
        "openai_codex" => {
            let redeem_request_id = request
                .redeem_request_id
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            openai_codex_redeem_response(gcx, &params.name, &redeem_request_id).await
        }
        "claude_code" => {
            ensure_claude_subscription(&gcx, &params.name).await?;
            let reset_request = crate::providers::claude_code::ClaudeCodeResetRequest::parse(
                request.program.as_deref().unwrap_or_default(),
                request.grant_id.as_deref(),
                request.request_id.as_deref(),
            )
            .map_err(|error| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, error))?;
            claude_code_reset_claim_response(gcx, &params.name, reset_request).await
        }
        _ => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "Provider '{}' does not support rate-limit reset redemption",
                params.name
            ),
        )),
    }
}

async fn current_openai_codex_provider(
    gcx: &Arc<GlobalContext>,
    provider_name: &str,
) -> Result<(OpenAICodexProvider, reqwest::Client, u64), String> {
    ensure_provider_for_model_management(gcx.clone(), provider_name)
        .await
        .map_err(|error| error.message)?;
    let registry = gcx.providers.read().await;
    let provider = registry
        .get(provider_name)
        .ok_or_else(|| format!("OpenAI Codex provider '{provider_name}' is not available"))?;
    let epoch = registry
        .auth_epoch(provider_name)
        .ok_or_else(|| format!("OpenAI Codex provider '{provider_name}' is not available"))?;
    if provider.base_provider_name() != "openai_codex" {
        return Err(format!(
            "Provider '{}' is not an OpenAI Codex instance",
            provider_name
        ));
    }
    let Some(codex) = provider.as_any().downcast_ref::<OpenAICodexProvider>() else {
        return Err("Failed to resolve OpenAI Codex provider type".to_string());
    };
    Ok((codex.clone(), gcx.http_client.clone(), epoch))
}

async fn force_refresh_openai_codex_usage_for_retry(
    gcx: Arc<GlobalContext>,
    http_client: &reqwest::Client,
    provider_name: &str,
    rejected_access_token: &str,
    rejected_status: Option<reqwest::StatusCode>,
    epoch: u64,
) -> Result<Option<OpenAICodexProvider>, String> {
    if crate::providers::oauth_refresh::refresh_codex_for_dispatch(
        &gcx,
        http_client,
        provider_name,
        rejected_status,
        rejected_access_token,
        Some(epoch),
        || async { Ok(()) },
    )
    .await?
    .is_none()
    {
        return Ok(None);
    }
    let registry = gcx.providers.read().await;
    if registry.auth_epoch(provider_name) != Some(epoch) {
        return Err("OpenAI Codex credential identity changed; retry the request".into());
    }
    Ok(registry
        .get(provider_name)
        .and_then(|provider| provider.as_any().downcast_ref::<OpenAICodexProvider>())
        .cloned())
}

async fn fetch_openai_codex_usage_with_refresh(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
) -> Result<crate::providers::openai_codex::OpenAICodexUsage, String> {
    let (request_provider, http_client, epoch) =
        current_openai_codex_provider(&gcx, provider_name).await?;
    fetch_openai_codex_usage_for_account(gcx, provider_name, request_provider, http_client, epoch)
        .await
}

async fn fetch_openai_codex_usage_for_account(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    mut request_provider: OpenAICodexProvider,
    http_client: reqwest::Client,
    epoch: u64,
) -> Result<crate::providers::openai_codex::OpenAICodexUsage, String> {
    if !request_provider.oauth_tokens.has_refresh_token() {
        return request_provider.fetch_usage(&http_client).await;
    }

    let mut refresh_attempted = false;
    let context = match request_provider.resolve_wham_context() {
        Ok(context) => context,
        Err(_) if request_provider.oauth_tokens.has_refresh_token() => {
            refresh_attempted = true;
            let rejected_access_token = request_provider.oauth_tokens.access_token.clone();
            request_provider = force_refresh_openai_codex_usage_for_retry(
                gcx.clone(),
                &http_client,
                provider_name,
                &rejected_access_token,
                None,
                epoch,
            )
            .await?
            .ok_or_else(|| {
                "OpenAI Codex usage access token is expired and refresh returned no access token. Log in again in OpenAI Codex provider settings."
                    .to_string()
            })?;
            request_provider.resolve_wham_context()?
        }
        Err(error) => return Err(error),
    };

    match request_provider
        .fetch_usage_once(
            &http_client,
            &context.access_token,
            &context.chatgpt_account_id,
        )
        .await
    {
        Ok(usage) => Ok(usage),
        Err(UsageRequestError::Status(status, _body))
            if OpenAICodexProvider::should_force_refresh_for_status(
                status,
                &request_provider.oauth_tokens.refresh_token,
                refresh_attempted,
            ) =>
        {
            let Some(retry_provider) = force_refresh_openai_codex_usage_for_retry(
                gcx,
                &http_client,
                provider_name,
                &context.access_token,
                Some(status),
                epoch,
            )
            .await?
            else {
                return Err(
                    "OpenAI Codex usage API rejected the access token and refresh returned no access token. Log in again in OpenAI Codex provider settings."
                        .to_string(),
                );
            };
            let retry_context = retry_provider.resolve_wham_context()?;
            retry_provider
                .fetch_usage_once(
                    &http_client,
                    &retry_context.access_token,
                    &retry_context.chatgpt_account_id,
                )
                .await
                .map_err(|error| {
                    OpenAICodexProvider::usage_request_error_to_string(error, retry_context.source)
                })
        }
        Err(error) => Err(OpenAICodexProvider::usage_request_error_to_string(
            error,
            context.source,
        )),
    }
}

async fn redeem_openai_codex_reset_credit_with_refresh(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    redeem_request_id: &str,
) -> Result<crate::providers::openai_codex::OpenAICodexResetRedeem, String> {
    let (mut request_provider, http_client, epoch) =
        current_openai_codex_provider(&gcx, provider_name).await?;
    if !request_provider.oauth_tokens.has_refresh_token() {
        return request_provider
            .redeem_reset_credit(&http_client, redeem_request_id)
            .await;
    }

    let mut refresh_attempted = false;
    let context = match request_provider.resolve_wham_context() {
        Ok(context) => context,
        Err(_) if request_provider.oauth_tokens.has_refresh_token() => {
            refresh_attempted = true;
            let rejected_access_token = request_provider.oauth_tokens.access_token.clone();
            request_provider = force_refresh_openai_codex_usage_for_retry(
                gcx.clone(),
                &http_client,
                provider_name,
                &rejected_access_token,
                None,
                epoch,
            )
            .await?
            .ok_or_else(|| {
                "OpenAI Codex reset access token is expired and refresh returned no access token. Log in again in OpenAI Codex provider settings."
                    .to_string()
            })?;
            request_provider.resolve_wham_context()?
        }
        Err(error) => return Err(error),
    };

    match request_provider
        .redeem_reset_credit_once(
            &http_client,
            &context.access_token,
            &context.chatgpt_account_id,
            redeem_request_id,
        )
        .await
    {
        Ok(redeem) => Ok(redeem),
        Err(UsageRequestError::Status(status, _body))
            if OpenAICodexProvider::should_force_refresh_for_status(
                status,
                &request_provider.oauth_tokens.refresh_token,
                refresh_attempted,
            ) =>
        {
            let Some(retry_provider) = force_refresh_openai_codex_usage_for_retry(
                gcx,
                &http_client,
                provider_name,
                &context.access_token,
                Some(status),
                epoch,
            )
            .await?
            else {
                return Err(
                    "OpenAI Codex reset API rejected the access token and refresh returned no access token. Log in again in OpenAI Codex provider settings."
                        .to_string(),
                );
            };
            let retry_context = retry_provider.resolve_wham_context()?;
            retry_provider
                .redeem_reset_credit_once(
                    &http_client,
                    &retry_context.access_token,
                    &retry_context.chatgpt_account_id,
                    redeem_request_id,
                )
                .await
                .map_err(|error| {
                    OpenAICodexProvider::usage_request_error_to_string(error, retry_context.source)
                })
        }
        Err(error) => Err(OpenAICodexProvider::usage_request_error_to_string(
            error,
            context.source,
        )),
    }
}

#[cfg(test)]
async fn sync_openai_codex_auth_state(
    gcx: Arc<GlobalContext>,
    provider_name: &str,
    source: &OpenAICodexProvider,
    previous_tokens: &crate::providers::openai_codex_oauth::OAuthTokens,
    previous_session_id: &str,
) -> Result<bool, ScratchError> {
    if source.auth_state_matches(previous_tokens, previous_session_id) {
        return Ok(false);
    }

    let mut registry = gcx.providers.write().await;
    let mut provider = registry.get_mut(provider_name).ok_or_else(|| {
        ScratchError::new(
            StatusCode::NOT_FOUND,
            format!("OpenAI Codex provider '{}' is not available", provider_name),
        )
    })?;
    let Some(current) = provider.as_any_mut().downcast_mut::<OpenAICodexProvider>() else {
        return Err(ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resolve OpenAI Codex provider type".to_string(),
        ));
    };
    Ok(current.update_auth_state_from_if_current(source, previous_tokens, previous_session_id))
}

fn ensure_openai_codex_session_id(yaml_map: &mut serde_yaml::Mapping) -> String {
    let key = serde_yaml::Value::String("session_id".to_string());
    if let Some(session_id) = yaml_map
        .get(&key)
        .and_then(|value| value.as_str())
        .filter(|session_id| !session_id.is_empty())
    {
        return session_id.to_string();
    }
    let session_id = uuid::Uuid::new_v4().to_string();
    yaml_map.insert(key, serde_yaml::Value::String(session_id.clone()));
    session_id
}

async fn save_provider_oauth_tokens(
    gcx: &Arc<GlobalContext>,
    config_dir: &std::path::Path,
    provider_name: &str,
    base_provider: &str,
    tokens_value: &serde_yaml::Value,
) -> Result<(), ScratchError> {
    validate_instance_id_for_http(provider_name)?;
    if !oauth_supported_for_base(base_provider) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("OAuth not supported for provider '{}'", provider_name),
        ));
    }
    let claude_mode = if base_provider == "claude_code" {
        use crate::providers::claude_code_oauth::{OAuthMode, OAuthTokens};
        let tokens: OAuthTokens = serde_yaml::from_value(tokens_value.clone()).map_err(|_| {
            ScratchError::new(StatusCode::BAD_REQUEST, "Invalid OAuth tokens".into())
        })?;
        Some(tokens.oauth_mode.unwrap_or(OAuthMode::Max))
    } else {
        None
    };
    let _claude_code_refresh_guard = if base_provider == "claude_code" {
        Some(
            ClaudeCodeProvider::lock_refresh_guard()
                .await
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        )
    } else {
        None
    };
    let _openai_codex_refresh_guard = if base_provider == "openai_codex" {
        Some(
            OpenAICodexProvider::lock_refresh_guard()
                .await
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        )
    } else {
        None
    };
    let _claude_code_oauth_file_guard = if base_provider == "claude_code" {
        Some(
            config_store::lock_provider_oauth_file(config_dir, provider_name)
                .await
                .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?,
        )
    } else {
        None
    };
    if let Some(mode) = claude_mode.as_ref() {
        let (provider, _) = resolve_provider_for_base(gcx, provider_name, "claude_code").await?;
        let claude = downcast_provider::<ClaudeCodeProvider>(provider.as_ref(), "Claude Code")?;
        if provider.is_readonly() || claude.oauth_mode().as_ref() != Some(mode) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Claude login mode changed; restart login".into(),
            ));
        }
    }
    let transaction = if claude_mode.is_some() {
        Some(
            gcx.providers
                .write()
                .await
                .begin_oauth_file_transaction(provider_name),
        )
    } else {
        None
    };
    config_store::update_provider_config_with(
        config_dir,
        provider_name,
        provider_config_store_error,
        |existing| {
            let mut yaml_map = match existing {
                Some(value) => value.as_mapping().cloned().ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "Config file root is not a YAML mapping. Cannot safely patch.".to_string(),
                    )
                })?,
                None => serde_yaml::Mapping::new(),
            };

            ensure_oauth_identity_for_instance_sync(
                config_dir,
                provider_name,
                base_provider,
                &mut yaml_map,
            )?;

            let token_field = if let Some(mode) = claude_mode.as_ref() {
                let mut current = ClaudeCodeProvider::default();
                current
                    .provider_settings_apply(serde_yaml::Value::Mapping(yaml_map.clone()))
                    .map_err(|_| {
                        ScratchError::new(StatusCode::CONFLICT, "Invalid Claude settings".into())
                    })?;
                if current.oauth_mode().as_ref() != Some(mode) {
                    return Err(ScratchError::new(
                        StatusCode::CONFLICT,
                        "Claude login mode changed; restart login".into(),
                    ));
                }
                if current.is_console_oauth() {
                    "console_oauth_tokens"
                } else {
                    "oauth_tokens"
                }
            } else {
                "oauth_tokens"
            };
            yaml_map.insert(
                serde_yaml::Value::String(token_field.to_string()),
                tokens_value.clone(),
            );

            if base_provider == "openai_codex" {
                // Subscription-only: never persist OPENAI_API_KEY at the provider level.
                yaml_map.remove(serde_yaml::Value::String("OPENAI_API_KEY".to_string()));
                ensure_openai_codex_session_id(&mut yaml_map);
            }

            Ok(serde_yaml::Value::Mapping(yaml_map))
        },
    )
    .await?;

    reload_provider_from_disk(gcx.clone(), provider_name, config_dir).await?;
    drop(transaction);

    let refresh_token =
        match base_provider {
            "claude_code" => serde_yaml::from_value::<
                crate::providers::claude_code_oauth::OAuthTokens,
            >(tokens_value.clone())
            .ok()
            .map(|tokens| tokens.refresh_token),
            "openai_codex" => serde_yaml::from_value::<
                crate::providers::openai_codex_oauth::OAuthTokens,
            >(tokens_value.clone())
            .ok()
            .map(|tokens| tokens.refresh_token),
            "xai_oauth" => serde_yaml::from_value::<crate::providers::xai_oauth_flow::OAuthTokens>(
                tokens_value.clone(),
            )
            .ok()
            .map(|tokens| tokens.refresh_token),
            "google_antigravity" => serde_yaml::from_value::<
                crate::providers::google_antigravity_oauth::OAuthTokens,
            >(tokens_value.clone())
            .ok()
            .map(|tokens| tokens.refresh_token),
            _ => None,
        };
    if let Some(refresh_token) = refresh_token {
        crate::providers::oauth_refresh::clear_invalid_refresh_token(provider_name, &refresh_token);
    }

    super::litellm_http::invalidate(gcx, provider_name);
    invalidate_provider_caps(gcx);
    Ok(())
}

#[cfg(test)]
#[path = "claude_backend_tests.rs"]
mod claude_backend_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_quota_mapping_is_private_and_normalizes_windows() {
        let details = json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 25.0,
                    "reset_at": "2026-01-01T00:00:00Z",
                    "limit_window_seconds": 18000
                }
            },
            "credits": {"balance": 12.5, "unlimited": false}
        });
        let snapshot = quota_snapshot_from_details(
            "codex-work",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            details.clone(),
        );
        assert_eq!(snapshot.plan.as_deref(), Some("pro"));
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, Some(25.0));
        assert_eq!(snapshot.facts.len(), 2);
        let serialized = serde_json::to_value(snapshot).unwrap();
        assert!(serialized.get("details").is_none());
        assert!(serialized.get("account_id").is_none());
    }

    #[test]
    fn quota_normalization_preserves_blocks_without_a_percentage_and_relative_xai_reset() {
        let blocked = quota_snapshot_from_details(
            "codex",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            json!({"rate_limit": {"allowed": false, "limit_reached": true}, "rate_limit_reached_type": "weekly"}),
        );
        assert!(blocked.available);
        assert_eq!(blocked.windows[0].status.as_deref(), Some("Limit reached"));
        assert!(blocked.windows[0].used_percent.is_none());
        assert!(blocked
            .facts
            .iter()
            .any(|fact| fact.id == "rate_limit_reason"));
        let xai = quota_snapshot_from_details(
            "xai",
            "xai_oauth",
            ProviderQuotaSource::XaiOauth,
            json!({"available":true, "windows":[{"name":"requests","limit":60,"remaining":25,"reset_at":"6m0s"}]}),
        );
        assert_eq!(xai.windows[0].reset_after_seconds, Some(360));
        assert!(xai.windows[0].reset_at.is_none());
    }

    #[test]
    fn subscription_quota_maps_reported_periods_and_surface_usage() {
        let claude = quota_snapshot_from_details(
            "claude",
            "claude_code",
            ProviderQuotaSource::ClaudeCode,
            json!({
                "seven_day":{"percent_used":100},
                "scoped_windows":[{"label":"Fable","is_active":false,"window":{"percent_used":10.3}}],
                "raw_extra":{"seven_day_breakdown":{"rows":[
                    {"key":"claude_code","percent":100,"percent_of_limit":24},
                    {"key":"chat","percent_of_limit":0},
                    {"key":"unknown","percent_of_limit":50}
                ]}}
            }),
        );
        assert_eq!(claude.windows[1].status.as_deref(), Some("Inactive"));
        assert_eq!(claude.windows[1].used_percent, Some(10.3));
        assert_eq!(claude.windows[1].window_seconds, Some(604_800));
        assert_eq!(claude.facts.len(), 2);
        assert_eq!(
            serde_json::to_value(&claude.facts[0].value).unwrap(),
            json!(24.0)
        );
        assert_eq!(
            serde_json::to_value(&claude.facts[1].value).unwrap(),
            json!(0.0)
        );
        let google = quota_snapshot_from_details(
            "google",
            "google_antigravity",
            ProviderQuotaSource::GoogleAntigravity,
            json!({
                "groups":[{"display_name":"Claude and GPT models","buckets":[
                    {"bucket_id":"3p-5h","remaining_fraction":1.0},
                    {"bucket_id":"3p-weekly","remaining_fraction":0.25,"reset":"2026-12-07T23:00:00Z"}
                ]}]
            }),
        );
        assert_eq!(google.windows[0].window_seconds, Some(18_000));
        assert_eq!(google.windows[0].used_percent, Some(0.0));
        assert_eq!(google.windows[0].reset_at, None);
        assert_eq!(google.windows[1].id, "antigravity_third_party_weekly");
        assert_eq!(google.windows[1].used_percent, Some(75.0));
        assert_eq!(
            google.windows[1].reset_at.as_deref(),
            Some("2026-12-07T23:00:00Z")
        );
    }

    #[test]
    fn opencode_go_usage_projects_all_three_quota_windows() {
        let usage = OpenCodeProvider::parse_usage_payload(&json!({"usage": {
            "rolling": {"percent": 31, "status": "ok", "resetsAt": "2026-12-04T20:00:00Z"},
            "weekly": {"percent": 100, "status": "rate-limited", "resetsAt": "2026-12-07T00:00:00Z"},
            "monthly": {"percent": 52, "status": "ok", "resetsAt": "2027-01-01T00:00:00Z"}
        }}));
        let snapshot = quota_snapshot_from_details(
            "opencode-work",
            "opencode",
            ProviderQuotaSource::Opencode,
            quota_details_json(usage).unwrap(),
        );
        assert!(snapshot.available);
        assert_eq!(
            snapshot
                .windows
                .iter()
                .map(|window| (window.id.as_str(), window.used_percent))
                .collect::<Vec<_>>(),
            [
                ("rolling", Some(31.0)),
                ("weekly", Some(100.0)),
                ("monthly", Some(52.0))
            ]
        );
        assert_eq!(snapshot.windows[1].status.as_deref(), Some("rate-limited"));
        assert_eq!(
            snapshot.windows[1].reset_at.as_deref(),
            Some("2026-12-07T00:00:00Z")
        );
    }

    #[test]
    fn quota_envelopes_and_items_serialize_for_gui_contract() {
        let snapshot = quota_snapshot_from_details(
            "codex-work",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            json!({
                "rate_limit": {"primary_window": {"limit": 100.0}},
                "credits": {"balance": 12.5, "opaque": {"ignored": true}}
            }),
        );
        let single = serde_json::to_value(ProviderQuotaResponse {
            quota: snapshot.clone(),
        })
        .unwrap();
        let multiple = serde_json::to_value(ProviderQuotasResponse {
            quotas: vec![snapshot],
            truncated: false,
        })
        .unwrap();

        assert_eq!(single.as_object().unwrap().len(), 1);
        assert!(single.get("quota").is_some());
        assert_eq!(multiple.as_object().unwrap().len(), 2);
        assert!(multiple.get("quotas").is_some());
        assert_eq!(multiple["truncated"], false);
        let quota = &single["quota"];
        for field in [
            "provider_name",
            "base_provider",
            "source",
            "available",
            "fetched_at",
            "stale",
            "windows",
            "facts",
        ] {
            assert!(
                quota.get(field).is_some(),
                "missing required quota field {field}"
            );
        }
        let window = &quota["windows"][0];
        assert!(window.get("id").is_some());
        assert!(window.get("label").is_some());
        assert!(window.get("used_percent").is_some());
        let fact = &quota["facts"][0];
        assert!(fact.get("id").is_some());
        assert!(fact.get("label").is_some());
        assert!(fact["value"].is_number());
        assert!(quota["facts"].as_array().unwrap().iter().all(|fact| {
            let value = &fact["value"];
            value.is_null() || value.is_boolean() || value.is_number() || value.is_string()
        }));
        assert!(quota_fact("opaque", Some(&json!({"ignored": true}))).is_none());
        assert!(quota.get("details").is_none());
        assert!(quota.get("account_id").is_none());
    }

    #[test]
    fn stale_fallback_preserves_prior_timestamp_and_skips_unavailable() {
        let mut prior = ProviderQuotaSnapshot::unavailable("codex-work", "openai_codex");
        prior.available = true;
        prior.source = ProviderQuotaSource::OpenaiCodex;
        prior.fetched_at = "old".to_string();
        let fetched = ProviderQuotaSnapshot::error(
            "codex-work",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            "upstream failed",
        );
        let fallback = stale_quota_fallback(&fetched, Some(prior)).unwrap();
        assert!(fallback.stale);
        assert_eq!(fallback.fetched_at, "old");
        assert_eq!(fallback.error.as_deref(), Some("upstream failed"));

        let unavailable = ProviderQuotaSnapshot::unavailable("other", "other");
        assert!(stale_quota_fallback(&unavailable, Some(fallback)).is_none());
    }

    fn test_codex_quota(plan: &str) -> ProviderQuotaSnapshot {
        quota_snapshot_from_details(
            "openai_codex",
            "openai_codex",
            ProviderQuotaSource::OpenaiCodex,
            json!({"plan_type": plan, "rate_limit": {"primary_window": {"used_percent": 25.0}}}),
        )
    }

    #[tokio::test]
    async fn quota_keeps_last_observed_snapshot_on_same_identity_refresh_failure() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let name = "openai_codex";
        gcx.providers
            .write()
            .await
            .add(Box::new(OpenAICodexProvider::default()));
        let prior = test_codex_quota("Observed");
        seed_provider_quota(&gcx, prior.clone()).await;

        let snapshot = provider_quota_with_fetch(&gcx, name, name, true, |_, _| async {
            ProviderQuotaSnapshot::error(
                name,
                name,
                ProviderQuotaSource::OpenaiCodex,
                "temporary failure",
            )
        })
        .await;
        assert!(snapshot.available);
        assert!(snapshot.stale);
        assert_eq!(snapshot.plan, prior.plan);
        assert_eq!(snapshot.fetched_at, prior.fetched_at);
        assert_eq!(snapshot.error.as_deref(), Some("temporary failure"));

        let cached = provider_quota_with_fetch(&gcx, name, name, false, |_, _| async {
            panic!("a same-identity failed refresh must not replace the existing entry");
        })
        .await;
        assert_eq!(cached, prior);
    }

    #[tokio::test]
    async fn quota_discards_held_result_after_in_place_auth_change() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "old-auth-fixture".into();
        gcx.providers.write().await.add(Box::new(provider));
        seed_provider_quota(&gcx, test_codex_quota("Old cached")).await;

        let (sent, received) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let old = tokio::spawn({
            let gcx = gcx.clone();
            async move {
                provider_quota_with_fetch(
                    &gcx,
                    "openai_codex",
                    "openai_codex",
                    true,
                    |provider, _| async move {
                        let provider = provider
                            .as_any()
                            .downcast_ref::<OpenAICodexProvider>()
                            .unwrap();
                        assert_eq!(provider.oauth_tokens.access_token, "old-auth-fixture");
                        sent.send(()).unwrap();
                        held.await.unwrap();
                        test_codex_quota("Late old response")
                    },
                )
                .await
            }
        });
        received.await.unwrap();
        {
            let mut registry = gcx.providers.write().await;
            let mut provider = registry.get_mut("openai_codex").unwrap();
            provider
                .as_any_mut()
                .downcast_mut::<OpenAICodexProvider>()
                .unwrap()
                .oauth_tokens
                .access_token = "new-auth-fixture".into();
        }

        let failed = provider_quota_with_fetch(
            &gcx,
            "openai_codex",
            "openai_codex",
            false,
            |provider, _| async move {
                let provider = provider
                    .as_any()
                    .downcast_ref::<OpenAICodexProvider>()
                    .unwrap();
                assert_eq!(provider.oauth_tokens.access_token, "new-auth-fixture");
                ProviderQuotaSnapshot::error(
                    "openai_codex",
                    "openai_codex",
                    ProviderQuotaSource::OpenaiCodex,
                    "new account temporarily unavailable",
                )
            },
        )
        .await;
        assert!(!failed.available);
        assert!(failed.plan.is_none());
        assert!(!failed.stale);
        let current =
            provider_quota_with_fetch(&gcx, "openai_codex", "openai_codex", true, |_, _| async {
                test_codex_quota("New response")
            })
            .await;
        assert_eq!(current.plan.as_deref(), Some("New response"));

        release.send(()).unwrap();
        let displaced = old.await.unwrap();
        assert!(!displaced.available);
        assert!(displaced.plan.is_none());
        assert!(displaced.error.is_none());
        let cached =
            provider_quota_with_fetch(&gcx, "openai_codex", "openai_codex", false, |_, _| async {
                panic!("current cache entry should survive the displaced completion");
            })
            .await;
        assert_eq!(cached, current);
    }

    #[tokio::test]
    async fn quota_discards_held_fallback_after_delete_and_recreate() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let provider = OpenAICodexProvider::default();
        gcx.providers.write().await.add(Box::new(provider.clone()));
        seed_provider_quota(&gcx, test_codex_quota("Old cached")).await;
        let (sent, received) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let old = tokio::spawn({
            let gcx = gcx.clone();
            async move {
                provider_quota_with_fetch(
                    &gcx,
                    "openai_codex",
                    "openai_codex",
                    true,
                    |_, _| async move {
                        sent.send(()).unwrap();
                        held.await.unwrap();
                        ProviderQuotaSnapshot::error(
                            "openai_codex",
                            "openai_codex",
                            ProviderQuotaSource::OpenaiCodex,
                            "failed old request",
                        )
                    },
                )
                .await
            }
        });
        received.await.unwrap();
        let deleting = gcx.quota_cache.lock().await.begin_delete("openai_codex");
        let blocked =
            provider_quota_with_fetch(&gcx, "openai_codex", "openai_codex", true, |_, _| async {
                panic!("a deleting provider must not use the former credential");
            })
            .await;
        assert!(!blocked.available);
        gcx.providers.write().await.remove("openai_codex");
        drop(deleting);
        gcx.providers.write().await.add(Box::new(provider));
        release.send(()).unwrap();
        let displaced = old.await.unwrap();
        assert!(!displaced.available);
        assert!(displaced.plan.is_none());
        assert!(!displaced.stale);
        assert!(displaced.error.is_none());
        assert!(gcx.quota_cache.lock().await.is_empty());
    }

    #[tokio::test]
    async fn quota_rejects_old_registry_state_when_persisted_auth_has_changed() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let name = "openai_codex";
        let settings = |token: &str| {
            serde_yaml::to_value(json!({
                "oauth_tokens": {"access_token": token},
                "session_id": "quota-fixture-session"
            }))
            .unwrap()
        };
        config_store::write_provider_config(&gcx.config_dir, name, settings("old-auth-fixture"))
            .await
            .unwrap();
        reload_provider_from_disk(gcx.clone(), name, &gcx.config_dir)
            .await
            .unwrap();
        seed_provider_quota(&gcx, test_codex_quota("Old cached")).await;

        config_store::write_provider_config(&gcx.config_dir, name, settings("new-auth-fixture"))
            .await
            .unwrap();
        let result = provider_quota_with_fetch(&gcx, name, name, false, |_, _| async {
            panic!("must not fetch with the live credential displaced on disk");
        })
        .await;
        assert!(!result.available);
        assert!(result.plan.is_none());

        reload_provider_from_disk(gcx.clone(), name, &gcx.config_dir)
            .await
            .unwrap();
        let result = provider_quota_with_fetch(&gcx, name, name, false, |provider, _| async move {
            let codex = provider
                .as_any()
                .downcast_ref::<OpenAICodexProvider>()
                .unwrap();
            assert_eq!(codex.oauth_tokens.access_token, "new-auth-fixture");
            test_codex_quota("New response")
        })
        .await;
        assert_eq!(result.plan.as_deref(), Some("New response"));
    }

    async fn response_json(response: Response<Body>) -> serde_json::Value {
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn provider_config_json(
        config_dir: &std::path::Path,
        provider_name: &str,
    ) -> serde_json::Value {
        let content = tokio::fs::read_to_string(provider_file_path(&config_dir, provider_name))
            .await
            .unwrap();
        serde_json::to_value(serde_yaml::from_str::<serde_yaml::Value>(&content).unwrap()).unwrap()
    }

    fn merged_settings_json(
        provider_name: &str,
        existing: &str,
        incoming: &str,
    ) -> serde_json::Value {
        let existing = serde_yaml::from_str(existing).unwrap();
        let incoming = serde_yaml::from_str(incoming).unwrap();
        serde_json::to_value(
            merge_yaml_preserving_secrets_for_provider(provider_name, existing, incoming).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn custom_provider_merge_replaces_extra_headers_map() {
        let merged = merged_settings_json(
            "custom",
            r#"
api_key: sk-old
extra_headers:
  X-Keep: keep-secret
  X-Replace: old-value
  X-Remove-Null: old-null
  X-Remove-Number: old-number
  X-Absent: old-absent
"#,
            r#"
api_key: "***"
extra_headers:
  X-Keep: "***"
  X-Replace: new-value
  X-Remove-Null:
  X-Remove-Number: 7
"#,
        );

        assert_eq!(merged["api_key"], "sk-old");
        assert_eq!(merged["extra_headers"]["X-Keep"], "keep-secret");
        assert_eq!(merged["extra_headers"]["X-Replace"], "new-value");
        assert!(merged["extra_headers"].get("X-Remove-Null").is_none());
        assert!(merged["extra_headers"].get("X-Remove-Number").is_none());
        assert!(merged["extra_headers"].get("X-Absent").is_none());
    }

    #[test]
    fn custom_provider_merge_empty_extra_headers_clears_all() {
        let merged = merged_settings_json(
            "custom",
            r#"
extra_headers:
  X-Secret: old-secret
"#,
            r#"
extra_headers: {}
"#,
        );

        assert!(merged["extra_headers"].as_object().unwrap().is_empty());
    }

    #[test]
    fn custom_provider_merge_null_extra_headers_clears_all() {
        let merged = merged_settings_json(
            "custom",
            r#"
extra_headers:
  X-Secret: old-secret
"#,
            r#"
extra_headers:
"#,
        );

        assert!(merged["extra_headers"].as_object().unwrap().is_empty());
    }

    #[test]
    fn custom_provider_merge_invalid_string_extra_headers_errors() {
        let existing = serde_yaml::from_str(
            r#"
extra_headers:
  X-Secret: old-secret
"#,
        )
        .unwrap();
        let incoming = serde_yaml::from_str("extra_headers: '['").unwrap();
        let err =
            merge_yaml_preserving_secrets_for_provider("custom", existing, incoming).unwrap_err();

        assert!(err.contains("extra_headers"));
    }

    #[test]
    fn custom_provider_merge_absent_extra_headers_preserves_existing() {
        let merged = merged_settings_json(
            "custom",
            r#"
api_key: sk-old
extra_headers:
  X-Secret: old-secret
"#,
            r#"
api_key: "***"
"#,
        );

        assert_eq!(merged["api_key"], "sk-old");
        assert_eq!(merged["extra_headers"]["X-Secret"], "old-secret");
    }

    #[test]
    fn custom_provider_merge_replaces_credential_object() {
        let merged = merged_settings_json(
            "custom",
            r#"
credential:
  type: command
  command: old-helper
  args: [token]
  cwd: /old/path
  env_passthrough: [PROFILE]
"#,
            r#"
credential:
  type: command
  command: new-helper
  args: [token]
"#,
        );

        assert_eq!(merged["credential"]["command"], "new-helper");
        assert!(merged["credential"].get("cwd").is_none());
        assert!(merged["credential"].get("env_passthrough").is_none());
    }

    #[test]
    fn provider_update_cannot_forge_managed_litellm_selections() {
        let submitted = serde_yaml::from_str("api_key: inference\nmcp_servers:\n  - server_id: forged\n    bound_identity: borrowed\n").unwrap();
        let stripped = strip_derived_fields(submitted);
        assert!(stripped.get("mcp_servers").is_none());
        assert_eq!(
            stripped.get("api_key").and_then(serde_yaml::Value::as_str),
            Some("inference")
        );
    }

    #[test]
    fn litellm_provider_merge_preserves_omitted_secrets() {
        let merged = merged_settings_json(
            "litellm",
            r#"
api_key: sk-old
extra_headers:
  Authorization: Bearer old-secret
enabled: true
"#,
            r#"
enabled: false
"#,
        );

        assert_eq!(merged["api_key"], "sk-old");
        assert_eq!(
            merged["extra_headers"]["Authorization"],
            "Bearer old-secret"
        );
        assert_eq!(merged["enabled"], false);
    }

    #[test]
    fn litellm_provider_merge_preserves_omitted_command_credential() {
        let merged = merged_settings_json(
            "litellm",
            r#"
credential:
  type: command
  command: old-helper
  args: [token]
enabled: true
"#,
            r#"
enabled: false
"#,
        );

        assert_eq!(merged["credential"]["command"], "old-helper");
        assert_eq!(merged["credential"]["args"], json!(["token"]));
        assert_eq!(merged["enabled"], false);
    }

    #[test]
    fn litellm_provider_merge_replaces_credential_object() {
        let merged = merged_settings_json(
            "litellm",
            r#"
credential:
  type: command
  command: old-helper
  args: [token]
  cwd: /old/path
  env_passthrough: [PROFILE]
"#,
            r#"
credential:
  type: command
  command: new-helper
  args: [token]
"#,
        );

        assert_eq!(merged["credential"]["command"], "new-helper");
        assert!(merged["credential"].get("cwd").is_none());
        assert!(merged["credential"].get("env_passthrough").is_none());
    }

    #[test]
    fn litellm_provider_merge_replaces_extra_headers_with_mask_preservation() {
        let merged = merged_settings_json(
            "litellm",
            r#"
extra_headers:
  X-Keep: keep-secret
  X-Replace: old-value
  X-Remove: remove-me
"#,
            r#"
extra_headers:
  X-Keep: "***"
  X-Replace: new-value
"#,
        );

        assert_eq!(merged["extra_headers"]["X-Keep"], "keep-secret");
        assert_eq!(merged["extra_headers"]["X-Replace"], "new-value");
        assert!(merged["extra_headers"].get("X-Remove").is_none());
    }

    #[test]
    fn unrelated_provider_retains_recursive_merge_behavior() {
        let merged = merged_settings_json(
            "openai_codex",
            r#"
oauth_tokens:
  access_token: old-access
  refresh_token: old-refresh
"#,
            r#"
oauth_tokens:
  access_token: new-access
"#,
        );

        assert_eq!(merged["oauth_tokens"]["access_token"], "new-access");
        assert_eq!(merged["oauth_tokens"]["refresh_token"], "old-refresh");
    }

    #[tokio::test]
    async fn provider_update_openai_alias_writes_instance_file_with_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let response = handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "openai_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "openai",
                    "display_name": "Work OpenAI",
                    "api_key": "sk-two",
                    "enabled": true,
                    "enabled_models": ["gpt-4.1"]
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(provider_file_exists(&config_dir, "openai_2"));
        assert!(!provider_file_exists(&config_dir, "openai"));
        let saved = provider_config_json(&config_dir, "openai_2").await;
        assert_eq!(saved["base_provider"], "openai");
        assert_eq!(saved["display_name"], "Work OpenAI");
        assert_eq!(saved["api_key"], "sk-two");

        let (name, base, display, enabled_models) = {
            let registry = gcx.providers.read().await;
            let provider = registry.get("openai_2").unwrap();
            (
                provider.name().to_string(),
                provider.base_provider_name().to_string(),
                provider.display_name().to_string(),
                provider.enabled_models().to_vec(),
            )
        };
        assert_eq!(name, "openai_2");
        assert_eq!(base, "openai");
        assert_eq!(display, "Work OpenAI");
        assert_eq!(enabled_models, vec!["gpt-4.1".to_string()]);
    }

    #[tokio::test]
    async fn provider_get_adopts_claude_tokens_refreshed_by_another_worker() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("claude_code.yaml"),
            "oauth_tokens:\n  access_token: fresh-access\n  refresh_token: fresh-refresh\n  expires_at: 9223372036854775807\nenabled_models:\n  - claude-sonnet-4-6\n",
        )
        .await
        .unwrap();
        let provider = ClaudeCodeProvider {
            enabled: true,
            enabled_models: vec!["claude-sonnet-4-6".to_string()],
            oauth_tokens: crate::providers::claude_code_oauth::OAuthTokens {
                access_token: "stale-access".to_string(),
                refresh_token: "stale-refresh".to_string(),
                expires_at: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(provider));
        }

        let response = handle_v1_provider_get(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "claude_code".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = response_json(response).await;

        assert_eq!(body["settings"]["oauth_connected"], true);
        assert_eq!(body["settings"]["auth_status"], "OK (OAuth login)");
        let registry = gcx.providers.read().await;
        let provider = registry.get("claude_code").unwrap();
        let provider = provider
            .as_any()
            .downcast_ref::<ClaudeCodeProvider>()
            .unwrap();
        assert_eq!(provider.oauth_tokens.access_token, "fresh-access");
    }

    #[tokio::test]
    async fn provider_model_toggle_updates_only_alias_file_and_preserves_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("openai.yaml"),
            "base_provider: openai\ndisplay_name: Main OpenAI\napi_key: sk-main\nenabled_models:\n  - gpt-4.1\n",
        )
        .await
        .unwrap();
        reload_provider_from_disk(gcx.clone(), "openai", &config_dir)
            .await
            .unwrap();
        handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "openai_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "openai",
                    "display_name": "Work OpenAI",
                    "api_key": "sk-two",
                    "enabled_models": ["gpt-4.1-mini"]
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();

        let response = handle_v1_provider_model_toggle(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "openai_2".to_string(),
            }),
            hyper::body::Bytes::from(r#"{"model_id":"gpt-4.1","enabled":true}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let main = provider_config_json(&config_dir, "openai").await;
        let alias = provider_config_json(&config_dir, "openai_2").await;
        assert_eq!(main["enabled_models"], json!(["gpt-4.1"]));
        assert_eq!(alias["base_provider"], "openai");
        assert_eq!(alias["display_name"], "Work OpenAI");
        assert_eq!(alias["enabled_models"], json!(["gpt-4.1-mini", "gpt-4.1"]));
    }

    #[tokio::test]
    async fn custom_alias_update_preserves_masked_api_key_and_replaces_extra_headers() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("custom_2.yaml"),
            r#"
base_provider: custom
display_name: Work Custom
api_key: sk-old
chat_endpoint: https://example.com/v1/chat/completions
enabled: true
enabled_models:
  - custom-model
custom_models:
  custom-model:
    n_ctx: 4096
extra_headers:
  X-Keep: keep-secret
  X-Replace: old-value
  X-Remove: remove-me
"#,
        )
        .await
        .unwrap();

        let response = handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "custom_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "custom",
                    "display_name": "Work Custom",
                    "api_key": "***",
                    "extra_headers": {
                        "X-Keep": "***",
                        "X-Replace": "new-value"
                    }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let saved = provider_config_json(&config_dir, "custom_2").await;
        assert_eq!(saved["base_provider"], "custom");
        assert_eq!(saved["display_name"], "Work Custom");
        assert_eq!(saved["api_key"], "sk-old");
        assert_eq!(saved["extra_headers"]["X-Keep"], "keep-secret");
        assert_eq!(saved["extra_headers"]["X-Replace"], "new-value");
        assert!(saved["extra_headers"].get("X-Remove").is_none());

        let runtime = {
            let registry = gcx.providers.read().await;
            registry.get("custom_2").unwrap().build_runtime().unwrap()
        };
        assert_eq!(runtime.name, "custom_2");
        assert_eq!(runtime.display_name, "Work Custom");
        assert_eq!(runtime.api_key, "sk-old");
        assert_eq!(
            runtime.extra_headers.get("X-Keep").map(String::as_str),
            Some("keep-secret")
        );
        assert_eq!(
            runtime.extra_headers.get("X-Replace").map(String::as_str),
            Some("new-value")
        );
        assert!(runtime.extra_headers.get("X-Remove").is_none());
    }

    #[tokio::test]
    async fn litellm_update_preserves_masked_api_key_and_replaces_extra_headers() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("litellm.yaml"),
            r#"
base_provider: litellm
display_name: LiteLLM
endpoint: https://gateway.example/v1
api_key: sk-old
enabled: false
extra_headers:
  X-Keep: keep-secret
  X-Replace: old-value
  X-Remove: remove-me
"#,
        )
        .await
        .unwrap();

        let response = handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "litellm".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "api_key": "***",
                    "extra_headers": {
                        "X-Keep": "***",
                        "X-Replace": "new-value"
                    }
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let saved = provider_config_json(&config_dir, "litellm").await;
        assert_eq!(saved["api_key"], "sk-old");
        assert_eq!(saved["extra_headers"]["X-Keep"], "keep-secret");
        assert_eq!(saved["extra_headers"]["X-Replace"], "new-value");
        assert!(saved["extra_headers"].get("X-Remove").is_none());

        let runtime = {
            let registry = gcx.providers.read().await;
            registry.get("litellm").unwrap().build_runtime().unwrap()
        };
        assert_eq!(runtime.api_key, "sk-old");
        assert_eq!(
            runtime.extra_headers.get("X-Keep").map(String::as_str),
            Some("keep-secret")
        );
        assert_eq!(
            runtime.extra_headers.get("X-Replace").map(String::as_str),
            Some("new-value")
        );
        assert!(runtime.extra_headers.get("X-Remove").is_none());
    }

    #[tokio::test]
    async fn provider_delete_instance_removes_only_that_instance() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("openai.yaml"),
            "base_provider: openai\ndisplay_name: Main OpenAI\napi_key: sk-main\n",
        )
        .await
        .unwrap();
        reload_provider_from_disk(gcx.clone(), "openai", &config_dir)
            .await
            .unwrap();
        handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "openai_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "openai",
                    "display_name": "Work OpenAI",
                    "api_key": "sk-two"
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();

        let response = handle_v1_provider_delete(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "openai_2".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(provider_file_exists(&config_dir, "openai"));
        assert!(!provider_file_exists(&config_dir, "openai_2"));
        let main = provider_config_json(&config_dir, "openai").await;
        assert_eq!(main["api_key"], "sk-main");
        let (has_main, has_alias) = {
            let registry = gcx.providers.read().await;
            (
                registry.get("openai").is_some(),
                registry.get("openai_2").is_some(),
            )
        };
        assert!(has_main);
        assert!(!has_alias);
    }

    #[tokio::test]
    async fn custom_provider_update_invalid_extra_headers_string_returns_422_and_preserves_file() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        let config_path = providers_dir.join("custom.yaml");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            &config_path,
            r#"
api_key: sk-old
chat_endpoint: https://example.com/v1/chat/completions
enabled: true
enabled_models:
  - custom-model
extra_headers:
  X-Secret: keep-secret
"#,
        )
        .await
        .unwrap();

        let body = serde_json::to_vec(&json!({
            "extra_headers": "["
        }))
        .unwrap();
        let err = handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "custom".to_string(),
            }),
            hyper::body::Bytes::from(body),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err.message.contains("extra_headers"));

        let content = tokio::fs::read_to_string(config_path).await.unwrap();
        let saved: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            saved
                .get("extra_headers")
                .and_then(|headers| headers.get("X-Secret"))
                .and_then(|value| value.as_str()),
            Some("keep-secret")
        );
    }

    #[tokio::test]
    async fn openai_codex_oauth_callback_html_escapes_interpolated_values() {
        let response = html_response(
            "<script>title</script>",
            "Heading & \"quoted\"",
            "#ef4444",
            "<script>alert('xss')</script> & \"quote\"",
        )
        .unwrap();
        assert_eq!(
            response
                .headers()
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();

        assert!(html.contains("&lt;script&gt;title&lt;/script&gt;"));
        assert!(html.contains("Heading &amp; &quot;quoted&quot;"));
        assert!(html.contains("&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"));
        assert!(html.contains("&amp; &quot;quote&quot;"));
        assert!(!html.contains("<script>alert"));
    }

    #[tokio::test]
    async fn openai_codex_oauth_logout_removes_top_level_api_key() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        // Pre-existing YAML may have stale top-level OPENAI_API_KEY from older versions.
        tokio::fs::write(
            providers_dir.join("openai_codex.yaml"),
            "OPENAI_API_KEY: sk-stale\noauth_tokens:\n  access_token: old\n",
        )
        .await
        .unwrap();
        let empty =
            serde_yaml::to_value(&crate::providers::openai_codex_oauth::OAuthTokens::default())
                .unwrap();

        save_provider_oauth_tokens(&gcx, &config_dir, "openai_codex", "openai_codex", &empty)
            .await
            .unwrap();

        let content = tokio::fs::read_to_string(providers_dir.join("openai_codex.yaml"))
            .await
            .unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        // Subscription-only: top-level OPENAI_API_KEY must never persist.
        assert!(yaml.get("OPENAI_API_KEY").is_none());
        // Saved oauth_tokens must not carry an openai_api_key field anymore.
        assert!(yaml
            .get("oauth_tokens")
            .and_then(|tokens| tokens.get("openai_api_key"))
            .is_none());
    }
    #[tokio::test]
    async fn github_copilot_oauth_save_writes_redactable_yaml() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let tokens = crate::providers::github_copilot_oauth::OAuthTokens {
            access_token: "gho-secret".to_string(),
            expires_at: 0,
            enterprise_url: Some("company.ghe.com".to_string()),
            api_base: Some("https://copilot-api.company.ghe.com".to_string()),
        };
        let tokens_value = serde_yaml::to_value(&tokens).unwrap();

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "github_copilot",
            "github_copilot",
            &tokens_value,
        )
        .await
        .unwrap();

        let content = tokio::fs::read_to_string(provider_file_path(&config_dir, "github_copilot"))
            .await
            .unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            yaml.get("oauth_tokens")
                .and_then(|tokens| tokens.get("access_token"))
                .and_then(|value| value.as_str()),
            Some("gho-secret")
        );
        assert_eq!(
            yaml.get("oauth_tokens")
                .and_then(|tokens| tokens.get("api_base"))
                .and_then(|value| value.as_str()),
            Some("https://copilot-api.company.ghe.com")
        );

        let stored = {
            let registry = gcx.providers.read().await;
            registry
                .get("github_copilot")
                .unwrap()
                .provider_settings_as_json()
        };
        assert_eq!(stored["oauth_tokens"]["access_token"], "***");
        assert!(!stored.to_string().contains("gho-secret"));
    }

    #[tokio::test]
    async fn github_copilot_oauth_logout_clears_token_fields() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("github_copilot.yaml"),
            "oauth_tokens:\n  access_token: gho-secret\n  expires_at: 0\n  api_base: https://api.githubcopilot.com\n",
        )
        .await
        .unwrap();
        let empty =
            serde_yaml::to_value(&crate::providers::github_copilot_oauth::OAuthTokens::default())
                .unwrap();

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "github_copilot",
            "github_copilot",
            &empty,
        )
        .await
        .unwrap();

        let content = tokio::fs::read_to_string(providers_dir.join("github_copilot.yaml"))
            .await
            .unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            yaml.get("oauth_tokens")
                .and_then(|tokens| tokens.get("access_token"))
                .and_then(|value| value.as_str()),
            Some("")
        );
        assert_eq!(
            yaml.get("oauth_tokens")
                .and_then(|tokens| tokens.get("expires_at"))
                .and_then(|value| value.as_i64()),
            Some(0)
        );
    }

    #[tokio::test]
    async fn save_oauth_tokens_writes_alias_config_and_preserves_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("openai_codex_2.yaml"),
            "base_provider: openai_codex\ndisplay_name: Work Codex\noauth_tokens:\n  access_token: old\n",
        )
        .await
        .unwrap();
        let tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "alias-access".to_string(),
            refresh_token: "alias-refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };
        crate::providers::oauth_refresh::mark_invalid_refresh_token(
            "openai_codex_2",
            "alias-refresh",
        );
        assert!(crate::providers::oauth_refresh::is_invalid_refresh_token(
            "openai_codex_2",
            "alias-refresh"
        ));

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "openai_codex_2",
            "openai_codex",
            &serde_yaml::to_value(&tokens).unwrap(),
        )
        .await
        .unwrap();
        assert!(!crate::providers::oauth_refresh::is_invalid_refresh_token(
            "openai_codex_2",
            "alias-refresh"
        ));

        assert!(provider_file_exists(&config_dir, "openai_codex_2"));
        assert!(!provider_file_exists(&config_dir, "openai_codex"));
        let saved = provider_config_json(&config_dir, "openai_codex_2").await;
        assert_eq!(saved["base_provider"], "openai_codex");
        assert_eq!(saved["display_name"], "Work Codex");
        // Subscription-only: top-level OPENAI_API_KEY must never persist.
        assert!(saved.get("OPENAI_API_KEY").is_none());
        assert_eq!(saved["oauth_tokens"]["access_token"], "alias-access");
        let identity = {
            let registry = gcx.providers.read().await;
            let provider = registry.get("openai_codex_2").unwrap();
            (
                provider.name().to_string(),
                provider.base_provider_name().to_string(),
                provider.display_name().to_string(),
            )
        };
        assert_eq!(
            identity,
            (
                "openai_codex_2".to_string(),
                "openai_codex".to_string(),
                "Work Codex".to_string()
            )
        );
    }

    #[tokio::test]
    async fn claude_code_oauth_save_clears_invalid_refresh_suppression() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("claude_code_2.yaml"),
            "base_provider: claude_code\ndisplay_name: Work Claude\noauth_tokens:\n  access_token: old\n",
        )
        .await
        .unwrap();
        let tokens = crate::providers::claude_code_oauth::OAuthTokens {
            access_token: "alias-access".to_string(),
            refresh_token: "alias-refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };
        crate::providers::oauth_refresh::mark_invalid_refresh_token(
            "claude_code_2",
            "alias-refresh",
        );
        assert!(crate::providers::oauth_refresh::is_invalid_refresh_token(
            "claude_code_2",
            "alias-refresh"
        ));

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "claude_code_2",
            "claude_code",
            &serde_yaml::to_value(&tokens).unwrap(),
        )
        .await
        .unwrap();

        assert!(!crate::providers::oauth_refresh::is_invalid_refresh_token(
            "claude_code_2",
            "alias-refresh"
        ));
        let saved = provider_config_json(&config_dir, "claude_code_2").await;
        assert_eq!(saved["base_provider"], "claude_code");
        assert_eq!(saved["display_name"], "Work Claude");
        assert_eq!(saved["oauth_tokens"]["access_token"], "alias-access");
    }

    #[tokio::test]
    async fn concurrent_oauth_save_and_model_toggle_preserve_auth_and_models() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let providers_dir = config_dir.join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(
            providers_dir.join("openai_codex_2.yaml"),
            "base_provider: openai_codex\ndisplay_name: Work Codex\noauth_tokens:\n  access_token: old\n",
        )
        .await
        .unwrap();
        reload_provider_from_disk(gcx.clone(), "openai_codex_2", &config_dir)
            .await
            .unwrap();
        let tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "alias-access".to_string(),
            refresh_token: "alias-refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };
        let tokens_value = serde_yaml::to_value(&tokens).unwrap();

        let save = save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "openai_codex_2",
            "openai_codex",
            &tokens_value,
        );
        let toggle =
            update_model_enabled_state(gcx.clone(), "openai_codex_2", "gpt-5.6-codex", true);
        let (save_result, toggle_result) = tokio::join!(save, toggle);
        save_result.unwrap();
        toggle_result.unwrap();

        let saved = provider_config_json(&config_dir, "openai_codex_2").await;
        assert_eq!(saved["oauth_tokens"]["access_token"], "alias-access");
        assert_eq!(saved["oauth_tokens"]["refresh_token"], "alias-refresh");
        // Subscription-only: top-level OPENAI_API_KEY must never persist.
        assert!(saved.get("OPENAI_API_KEY").is_none());
        assert!(saved["enabled_models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model.as_str() == Some("gpt-5.6-codex")));
    }

    #[tokio::test]
    async fn concurrent_token_save_and_custom_model_update_preserve_auth_and_models() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "custom_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "custom",
                    "display_name": "Work Custom",
                    "api_key": "sk-old",
                    "chat_endpoint": "https://example.com/v1/chat/completions",
                    "enabled": true,
                    "enabled_models": []
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        {
            let mut registry = gcx.providers.write().await;
            registry.get_mut("custom_2").unwrap().add_custom_model(
                "my-custom".to_string(),
                CustomModelConfig {
                    n_ctx: Some(4096),
                    ..Default::default()
                },
            );
        }

        let update_auth = handle_v1_provider_update(
            axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await),
            Path(ProviderPathParams {
                name: "custom_2".to_string(),
            }),
            hyper::body::Bytes::from(
                serde_json::to_vec(&json!({
                    "base_provider": "custom",
                    "display_name": "Work Custom",
                    "api_key": "sk-new"
                }))
                .unwrap(),
            ),
        );
        let patch_model = patch_provider_model_config(gcx.clone(), &config_dir, "custom_2");
        let (auth_result, model_result) = tokio::join!(update_auth, patch_model);
        auth_result.unwrap();
        model_result.unwrap();

        let saved = provider_config_json(&config_dir, "custom_2").await;
        assert_eq!(saved["api_key"], "sk-new");
        assert_eq!(saved["custom_models"]["my-custom"]["n_ctx"], 4096);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_secret_writes_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "openai_codex",
            "openai_codex",
            &serde_yaml::to_value(&tokens).unwrap(),
        )
        .await
        .unwrap();

        let metadata = std::fs::metadata(provider_file_path(&config_dir, "openai_codex")).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn github_copilot_oauth_alias_redacts_settings() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        let tokens = crate::providers::github_copilot_oauth::OAuthTokens {
            access_token: "gho-alias-secret".to_string(),
            expires_at: i64::MAX,
            ..Default::default()
        };

        save_provider_oauth_tokens(
            &gcx,
            &config_dir,
            "github_copilot_2",
            "github_copilot",
            &serde_yaml::to_value(&tokens).unwrap(),
        )
        .await
        .unwrap();

        let saved = provider_config_json(&config_dir, "github_copilot_2").await;
        assert_eq!(saved["base_provider"], "github_copilot");
        assert_eq!(saved["oauth_tokens"]["access_token"], "gho-alias-secret");
        let settings = {
            let registry = gcx.providers.read().await;
            registry
                .get("github_copilot_2")
                .unwrap()
                .provider_settings_as_json()
        };
        assert_eq!(settings["base_provider"], "github_copilot");
        assert_eq!(settings["oauth_tokens"]["access_token"], "***");
        assert!(!settings.to_string().contains("gho-alias-secret"));
    }

    async fn assert_remove_custom_model_clears_enabled_entry(
        provider_name: &'static str,
        provider: Box<dyn crate::providers::traits::ProviderTrait>,
    ) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        {
            let mut registry = gcx.providers.write().await;
            registry.add(provider);
        }

        handle_v1_provider_remove_custom_model_impl(
            gcx.clone(),
            provider_name,
            hyper::body::Bytes::from(r#"{"model_id":"stale-custom"}"#),
        )
        .await
        .unwrap();

        let (enabled_models, has_custom_model) = {
            let registry = gcx.providers.read().await;
            let provider = registry.get(provider_name).unwrap();
            (
                provider.enabled_models().to_vec(),
                provider.custom_models().contains_key("stale-custom"),
            )
        };
        assert!(!enabled_models.iter().any(|model| model == "stale-custom"));
        assert!(!has_custom_model);

        let content = tokio::fs::read_to_string(provider_file_path(&config_dir, provider_name))
            .await
            .unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert!(yaml
            .get("enabled_models")
            .and_then(|value| value.as_sequence())
            .map(|models| models.is_empty())
            .unwrap_or(false));
        assert!(yaml
            .get("custom_models")
            .and_then(|value| value.as_mapping())
            .map(|models| models.is_empty())
            .unwrap_or(false));
    }

    #[tokio::test]
    async fn openai_codex_usage_rotation_preserves_caps_and_auth_epoch() {
        use crate::providers::oauth_refresh::with_oauth_refresh_url_for_test;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = "openai_codex";
        let yaml = serde_yaml::from_str("session_id: same-session\noauth_tokens:\n  access_token: old-access\n  refresh_token: old-refresh\n  chatgpt_account_id: same-account\n  expires_at: 1\n").unwrap();
        config_store::write_provider_config(&gcx.config_dir, id, yaml)
            .await
            .unwrap();
        reload_provider_from_disk(gcx.clone(), id, &gcx.config_dir)
            .await
            .unwrap();
        let (epoch, caps_revision) = {
            let registry = gcx.providers.read().await;
            (registry.auth_epoch(id).unwrap(), registry.caps_revision())
        };
        let caps = Arc::new(crate::caps::CodeAssistantCaps::default());
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            caps.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let generation = gcx.client_state_refresh.caps_generation();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/refresh", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::Server::from_tcp(listener.into_std().unwrap()).unwrap().serve(
                axum::Router::new().route("/refresh", axum::routing::post(|| async {
                    axum::Json(json!({"access_token":"refreshed", "refresh_token":"next-refresh", "expires_in":3600}))
                })).into_make_service()
            ).await.unwrap();
        });
        let refreshed = with_oauth_refresh_url_for_test(
            url,
            force_refresh_openai_codex_usage_for_retry(
                gcx.clone(),
                &gcx.http_client,
                id,
                "old-access",
                Some(reqwest::StatusCode::UNAUTHORIZED),
                epoch,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        assert_eq!(refreshed.oauth_tokens.access_token, "refreshed");
        assert_eq!(refreshed.session_id, "same-session");
        assert_eq!(gcx.client_state_refresh.caps_generation(), generation);
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps
        ));
        let registry = gcx.providers.read().await;
        assert_eq!(registry.auth_epoch(id), Some(epoch));
        assert_eq!(registry.caps_revision(), caps_revision);
    }

    #[tokio::test]
    async fn openai_codex_usage_no_token_change_does_not_replace_registry_provider() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut current = OpenAICodexProvider::default();
        current.enabled_models = vec!["keep-enabled".to_string()];
        current.custom_models.insert(
            "keep-custom".to_string(),
            CustomModelConfig {
                n_ctx: Some(4096),
                ..Default::default()
            },
        );
        current.oauth_tokens.access_token = "same-access".to_string();
        current.session_id = "same-session".to_string();
        let previous_tokens = current.oauth_tokens.clone();
        let previous_session_id = current.session_id.clone();
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current.clone()));
        }
        let mut source = OpenAICodexProvider::default();
        source.enabled_models = vec!["clobber-enabled".to_string()];
        source.oauth_tokens = previous_tokens.clone();
        source.session_id = previous_session_id.clone();

        let changed = sync_openai_codex_auth_state(
            gcx.clone(),
            "openai_codex",
            &source,
            &previous_tokens,
            &previous_session_id,
        )
        .await
        .unwrap();

        let stored = {
            let registry = gcx.providers.read().await;
            registry
                .get("openai_codex")
                .unwrap()
                .as_any()
                .downcast_ref::<OpenAICodexProvider>()
                .unwrap()
                .clone()
        };
        assert!(!changed);
        assert_eq!(stored.enabled_models, vec!["keep-enabled".to_string()]);
        assert!(stored.custom_models.contains_key("keep-custom"));
    }

    #[tokio::test]
    async fn openai_codex_stale_auth_sync_does_not_overwrite_newer_registry_token() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut current = OpenAICodexProvider::default();
        current.oauth_tokens.access_token = "newer-access".to_string();
        current.oauth_tokens.refresh_token = "newer-refresh".to_string();
        current.session_id = "newer-session".to_string();
        let previous_tokens = crate::providers::openai_codex_oauth::OAuthTokens {
            access_token: "old-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            ..Default::default()
        };
        let previous_session_id = "old-session".to_string();
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current));
        }
        let mut source = OpenAICodexProvider::default();
        source.oauth_tokens.access_token = "stale-refresh-access".to_string();
        source.oauth_tokens.refresh_token = "stale-refresh".to_string();
        source.session_id = "stale-refresh-session".to_string();

        let changed = sync_openai_codex_auth_state(
            gcx.clone(),
            "openai_codex",
            &source,
            &previous_tokens,
            &previous_session_id,
        )
        .await
        .unwrap();

        let stored = {
            let registry = gcx.providers.read().await;
            registry
                .get("openai_codex")
                .unwrap()
                .as_any()
                .downcast_ref::<OpenAICodexProvider>()
                .unwrap()
                .clone()
        };
        assert!(!changed);
        assert_eq!(stored.oauth_tokens.access_token, "newer-access");
        assert_eq!(stored.oauth_tokens.refresh_token, "newer-refresh");
        assert_eq!(stored.session_id, "newer-session");
    }

    #[tokio::test]
    async fn openai_codex_usage_refresh_rereads_registry_and_skips_stale_token() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut current = OpenAICodexProvider::default();
        current.oauth_tokens.access_token = "fresh-access".to_string();
        current.oauth_tokens.refresh_token = "refresh".to_string();
        current.oauth_tokens.expires_at = i64::MAX;
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current));
        }
        let http_client = gcx.http_client.clone();
        let epoch = gcx
            .providers
            .read()
            .await
            .auth_epoch("openai_codex")
            .unwrap();

        let refreshed = force_refresh_openai_codex_usage_for_retry(
            gcx,
            &http_client,
            "openai_codex",
            "stale-access",
            Some(reqwest::StatusCode::UNAUTHORIZED),
            epoch,
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(refreshed.oauth_tokens.access_token, "fresh-access");
    }

    #[tokio::test]
    async fn openai_codex_token_refresh_preserves_concurrent_model_settings() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut current = OpenAICodexProvider::default();
        current.enabled_models = vec!["keep-enabled".to_string()];
        current.custom_models.insert(
            "keep-custom".to_string(),
            CustomModelConfig {
                n_ctx: Some(4096),
                ..Default::default()
            },
        );
        current.oauth_tokens.access_token = "old-access".to_string();
        current.session_id = "old-session".to_string();
        let previous_tokens = current.oauth_tokens.clone();
        let previous_session_id = current.session_id.clone();
        {
            let mut registry = gcx.providers.write().await;
            registry.add(Box::new(current));
        }
        let mut source = OpenAICodexProvider::default();
        source.enabled_models = vec!["clobber-enabled".to_string()];
        source.oauth_tokens.access_token = "new-access".to_string();
        source.oauth_tokens.refresh_token = "new-refresh".to_string();
        source.oauth_tokens.expires_at = 42;
        source.session_id = "new-session".to_string();

        let changed = sync_openai_codex_auth_state(
            gcx.clone(),
            "openai_codex",
            &source,
            &previous_tokens,
            &previous_session_id,
        )
        .await
        .unwrap();

        let stored = {
            let registry = gcx.providers.read().await;
            registry
                .get("openai_codex")
                .unwrap()
                .as_any()
                .downcast_ref::<OpenAICodexProvider>()
                .unwrap()
                .clone()
        };
        assert!(changed);
        assert_eq!(stored.oauth_tokens.access_token, "new-access");
        assert_eq!(stored.oauth_tokens.refresh_token, "new-refresh");
        assert_eq!(stored.session_id, "new-session");
        assert_eq!(stored.enabled_models, vec!["keep-enabled".to_string()]);
        assert!(stored.custom_models.contains_key("keep-custom"));
    }
}
