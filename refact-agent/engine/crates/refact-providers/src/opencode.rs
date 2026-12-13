use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use refact_core::llm_types::WireFormat;
use refact_core::model_caps::ModelCapabilities;
use refact_core::provider_types::{
    available_model_from_catalog_and_live, merge_custom_models, LiveModelFields,
};
use crate::config::resolve_env_var;
use crate::models_dev_provider::{
    validate_models_dev_endpoint, ModelsDevEndpointSource, ModelsDevProviderFamily,
};
use crate::traits::{
    parse_custom_models, parse_enabled_models, set_model_enabled_impl, AvailableModel,
    CustomModelConfig, ModelPricing, ModelSource, ProviderRuntime, ProviderTrait,
};

const DEFAULT_MODELS_DEV_PROVIDER_ID: &str = "opencode-go";
const GO_USAGE_ENDPOINT: &str = "https://opencode.ai/inference/go/v1/usage";
const OPENCODE_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const OPENCODE_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn default_models_dev_provider_id() -> String {
    DEFAULT_MODELS_DEV_PROVIDER_ID.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeProvider {
    pub api_key: String,
    #[serde(default = "default_models_dev_provider_id")]
    pub models_dev_provider_id: String,
    #[serde(default)]
    pub usage_endpoint: String,
    pub enabled: bool,
    #[serde(default)]
    pub enabled_models: Vec<String>,
    #[serde(default)]
    pub custom_models: HashMap<String, CustomModelConfig>,
}

impl Default for OpenCodeProvider {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            models_dev_provider_id: default_models_dev_provider_id(),
            usage_endpoint: String::new(),
            enabled: false,
            enabled_models: Vec::new(),
            custom_models: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct OpenCodeUsageWindow {
    pub used_percent: Option<f64>,
    pub reset_at: Option<String>,
    pub reset_after_seconds: Option<u64>,
    pub limit_window_seconds: Option<u64>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct OpenCodeUsage {
    pub plan_type: Option<String>,
    pub workspace_id: Option<String>,
    pub balance: Option<f64>,
    pub rolling: Option<OpenCodeUsageWindow>,
    pub weekly: Option<OpenCodeUsageWindow>,
    pub monthly: Option<OpenCodeUsageWindow>,
    pub raw_extra: Map<String, Value>,
}

pub struct OpenCodeCatalog {
    pub models: Vec<AvailableModel>,
    pub unavailable: Vec<String>,
}

impl OpenCodeProvider {
    fn inference_base(&self) -> Result<&'static str, String> {
        match self.models_dev_provider_id.as_str() {
            "opencode-go" => Ok("https://opencode.ai/inference/go"),
            "opencode" => Ok("https://opencode.ai/inference"),
            _ => Err("OpenCode catalog must be opencode-go or opencode".into()),
        }
    }

    pub fn effective_usage_endpoint(&self) -> Option<&str> {
        let configured = self.usage_endpoint.trim();
        if !configured.is_empty() {
            Some(configured)
        } else {
            (self.models_dev_provider_id == DEFAULT_MODELS_DEV_PROVIDER_ID)
                .then_some(GO_USAGE_ENDPOINT)
        }
    }

    pub async fn fetch_catalog(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<OpenCodeCatalog, String> {
        let base = self.inference_base()?;
        let api_key = resolve_env_var(&self.api_key, "", "opencode api_key");
        if api_key.trim().is_empty() && !self.api_key.trim().is_empty() {
            return Err("Configured OpenCode API key could not be resolved".into());
        }
        let endpoint = format!("{base}/v1/models");
        let request = http_client.get(endpoint);
        let request = if api_key.is_empty() {
            request
        } else {
            request.bearer_auth(api_key)
        };
        let payload = fetch_json(request, "model discovery").await?;
        self.parse_catalog(&payload, base)
    }

    fn parse_catalog(&self, root: &Value, base: &str) -> Result<OpenCodeCatalog, String> {
        let entries = root
            .get("data")
            .and_then(Value::as_array)
            .ok_or("OpenCode model response is missing its data array")?;
        let enabled: HashSet<_> = self.enabled_models.iter().map(String::as_str).collect();
        let mut models = Vec::new();
        let mut ids = HashSet::new();
        let mut unavailable = Vec::new();
        for entry in entries {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("OpenCode model response has a missing model ID")?;
            if !ids.insert(id) {
                return Err("OpenCode model response contains a duplicate model ID".into());
            }
            let Some(model_type) = entry["type"].as_str().filter(|value| !value.is_empty()) else {
                unavailable.push(id.to_owned());
                continue;
            };
            if model_type != "chat" {
                continue;
            }
            let Some((wire_format, endpoint)) = model_route(&entry["api"], base) else {
                tracing::warn!(
                    model = id,
                    "OpenCode chat model has no supported official inference route"
                );
                unavailable.push(id.to_owned());
                continue;
            };
            let n_ctx = entry["limit"]["context"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0);
            if n_ctx.is_none() {
                tracing::warn!(model = id, "OpenCode chat model has no context limit");
                unavailable.push(id.to_owned());
                continue;
            }
            let capabilities = &entry["capabilities"];
            let max_output_tokens = entry["limit"]["output"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0);
            let tools = capabilities.get("tools");
            let supports_tools = tools.and_then(|value| value["supported"].as_bool());
            if (entry["limit"].get("output").is_some() && max_output_tokens.is_none())
                || tools.is_some_and(|value| {
                    !value.is_object()
                        || (value.get("supported").is_some() && supports_tools.is_none())
                })
            {
                unavailable.push(id.to_owned());
                continue;
            }
            let modalities = entry["modalities"]["input"].as_array();
            let accepts = |prefix: &str| {
                modalities.is_some_and(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|value| value.starts_with(prefix))
                })
            };
            let live = LiveModelFields {
                display_name: entry["name"].as_str().map(str::to_owned),
                n_ctx,
                max_output_tokens,
                supports_tools,
                supports_multimodality: modalities.map(|_| {
                    accepts("image/")
                        || accepts("audio/")
                        || accepts("video/")
                        || accepts("application/pdf")
                }),
                supports_vision: modalities.map(|_| accepts("image/")),
                supports_audio: modalities.map(|_| accepts("audio/")),
                supports_video: modalities.map(|_| accepts("video/")),
                supports_pdf: modalities.map(|_| accepts("application/pdf")),
                reasoning_effort_options: capabilities["reasoning"]["effort"].as_array().map(
                    |values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    },
                ),
                pricing: model_pricing(&entry["cost"]),
                wire_format_override: Some(wire_format),
                endpoint_override: Some(endpoint),
                ..Default::default()
            };
            models.push(available_model_from_catalog_and_live(
                id,
                None,
                &live,
                enabled.contains(id),
                0,
            ));
        }
        if models.is_empty() && !unavailable.is_empty() {
            return Err("OpenCode model response has no usable chat metadata".into());
        }
        let live_ids: HashSet<_> = models.iter().map(|model| model.id.as_str()).collect();
        let overrides = self
            .custom_models
            .iter()
            .filter(|(id, _)| live_ids.contains(id.as_str()))
            .map(|(id, config)| (id.clone(), config.clone()))
            .collect();
        merge_custom_models(&mut models, &overrides, &enabled);
        models.sort_by(|a, b| a.id.cmp(&b.id));
        unavailable.sort();
        Ok(OpenCodeCatalog {
            models,
            unavailable,
        })
    }

    fn build_live_runtime(&self) -> Result<ProviderRuntime, String> {
        let api_key = resolve_env_var(&self.api_key, "", "opencode api_key");
        let chat_endpoint = format!("{}/openai/v1/chat/completions", self.inference_base()?);
        let wire_format = self.default_wire_format();

        Ok(ProviderRuntime {
            name: self.name().to_string(),
            display_name: self.display_name().to_string(),
            enabled: self.enabled && !api_key.is_empty() && !self.enabled_models.is_empty(),
            readonly: false,
            wire_format,
            chat_endpoint,

            api_key,
            auth_token: String::new(),
            tokenizer_api_key: String::new(),
            extra_headers: HashMap::new(),
            supports_cache_control: true,
            chat_models: Vec::new(),
        })
    }

    pub async fn fetch_usage(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<OpenCodeUsage, String> {
        let api_key = resolve_env_var(&self.api_key, "", "opencode api_key");
        if api_key.is_empty() {
            return Err("OpenCode API key is not configured".to_string());
        }
        let usage_endpoint = self
            .effective_usage_endpoint()
            .ok_or("OpenCode Go quota is not available for this catalog")?;
        validate_models_dev_endpoint(
            usage_endpoint,
            ModelsDevProviderFamily::OpenCode,
            ModelsDevEndpointSource::UserConfigured,
            &[],
        )
        .map_err(|_| "OpenCode usage endpoint is not safe")?;
        let payload = fetch_json(
            http_client.get(usage_endpoint).bearer_auth(api_key),
            "usage",
        )
        .await?;
        let usage = Self::parse_usage_payload(&payload);
        if usage.balance.is_none()
            && usage.rolling.is_none()
            && usage.weekly.is_none()
            && usage.monthly.is_none()
        {
            return Err("OpenCode usage response contains no valid quota data".into());
        }
        Ok(usage)
    }

    pub fn parse_usage_payload(root: &Value) -> OpenCodeUsage {
        let data = root.get("data").unwrap_or(root);
        let meters = data.get("usage").unwrap_or(data);
        let mut usage = OpenCodeUsage {
            plan_type: first_string(data, &["plan_type", "planType", "plan", "subscription"]),
            workspace_id: first_string(data, &["workspace_id", "workspaceID", "workspace"]),
            balance: first_f64(
                data,
                &["balance", "credits", "credit_balance", "creditBalance"],
            ),
            rolling: first_window(
                meters,
                &["rolling", "rolling_usage", "rollingUsage", "five_hour"],
            ),
            weekly: first_window(meters, &["weekly", "weekly_usage", "weeklyUsage", "week"]),
            monthly: first_window(
                meters,
                &["monthly", "monthly_usage", "monthlyUsage", "month"],
            ),
            raw_extra: collect_raw_extra(
                data,
                &[
                    "usage",
                    "plan_type",
                    "planType",
                    "plan",
                    "subscription",
                    "workspace_id",
                    "workspaceID",
                    "workspace",
                    "balance",
                    "credits",
                    "credit_balance",
                    "creditBalance",
                    "rolling",
                    "rolling_usage",
                    "rollingUsage",
                    "five_hour",
                    "weekly",
                    "weekly_usage",
                    "weeklyUsage",
                    "week",
                    "monthly",
                    "monthly_usage",
                    "monthlyUsage",
                    "month",
                ],
            ),
        };

        if usage.rolling.is_none() && usage.weekly.is_none() && usage.monthly.is_none() {
            usage.rolling = parse_usage_window(meters);
        }
        usage
    }
}

#[async_trait]
impl ProviderTrait for OpenCodeProvider {
    fn name(&self) -> &str {
        "opencode"
    }

    // parse_catalog matches the complete live id, even when it contains a provider prefix.
    fn exact_model_selection(&self) -> bool {
        true
    }

    fn display_name(&self) -> &str {
        "OpenCode Go"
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
  api_key:
    f_type: string_long
    f_desc: "OpenCode API key. You can set $OPENCODE_API_KEY or paste a key from OpenCode settings."
    f_placeholder: "$OPENCODE_API_KEY or sk-..."
    f_label: "API Key"
    smartlinks:
      - sl_label: "Open OpenCode settings"
        sl_goto: "https://opencode.ai/settings"
  models_dev_provider_id:
    f_type: string
    f_desc: "Live OpenCode catalog: opencode-go for Go subscriptions, or opencode for OpenCode Models."
    f_default: "opencode-go"
    f_label: "Catalog Provider"
    f_extra: true
  usage_endpoint:
    f_type: string_long
    f_desc: "Optional OpenCode usage endpoint override. Leave blank for the official Go quota endpoint."
    f_default: ""
    f_label: "Usage Endpoint"
    f_extra: true
description: |
  OpenCode Go / Zen subscription models via the OpenCode OpenAI-compatible API.
available:
  on_your_laptop_possible: true
  when_isolated_possible: true
"#
    }

    fn provider_settings_apply(&mut self, yaml: serde_yaml::Value) -> Result<(), String> {
        if let Some(api_key) = yaml.get("api_key").and_then(|v| v.as_str()) {
            if api_key != "***" {
                self.api_key = api_key.to_string();
            }
        }
        if let Some(provider_id) = yaml.get("models_dev_provider_id").and_then(|v| v.as_str()) {
            let provider_id = provider_id.trim();
            if !provider_id.is_empty() {
                self.models_dev_provider_id = provider_id.to_string();
            }
        }
        if let Some(usage_endpoint) = yaml.get("usage_endpoint").and_then(|v| v.as_str()) {
            self.usage_endpoint = usage_endpoint.trim().to_string();
        }
        if let Some(enabled) = yaml.get("enabled").and_then(|v| v.as_bool()) {
            self.enabled = enabled;
        }
        parse_enabled_models(&yaml, &mut self.enabled_models);
        parse_custom_models(&yaml, &mut self.custom_models);
        Ok(())
    }

    fn provider_settings_as_json(&self) -> serde_json::Value {
        json!({
            "api_key": if self.api_key.is_empty() { "" } else { "***" },
            "models_dev_provider_id": self.models_dev_provider_id,
            "usage_endpoint": self.usage_endpoint,
            "enabled": self.enabled,
            "enabled_models": self.enabled_models,
            "custom_models": self.custom_models
        })
    }

    fn build_runtime(&self) -> Result<ProviderRuntime, String> {
        self.build_live_runtime()
    }

    fn has_credentials(&self) -> bool {
        let key = resolve_env_var(&self.api_key, "", "opencode api_key");
        !key.is_empty()
    }

    fn model_source(&self) -> ModelSource {
        ModelSource::Api
    }

    fn enabled_models(&self) -> &[String] {
        &self.enabled_models
    }

    fn custom_models(&self) -> &HashMap<String, CustomModelConfig> {
        &self.custom_models
    }

    fn set_model_enabled(&mut self, model_id: &str, enabled: bool) {
        set_model_enabled_impl(&mut self.enabled_models, model_id, enabled);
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
            .and_then(|config| config.pricing.clone())
    }

    async fn fetch_available_models(
        &self,
        http_client: &reqwest::Client,
        _model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        match self.fetch_catalog(http_client).await {
            Ok(catalog) => {
                if !catalog.unavailable.is_empty() {
                    tracing::warn!(models = ?catalog.unavailable, "OpenCode catalog omitted models with unusable metadata");
                }
                catalog.models
            }
            Err(error) => {
                tracing::warn!(%error, "OpenCode live model discovery failed");
                Vec::new()
            }
        }
    }

    fn get_available_models_from_caps(
        &self,
        _model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        Vec::new()
    }
}

fn first_window(data: &Value, keys: &[&str]) -> Option<OpenCodeUsageWindow> {
    keys.iter()
        .filter_map(|key| data.get(*key))
        .find_map(parse_usage_window)
}

fn model_route(api: &Value, base: &str) -> Option<(WireFormat, String)> {
    [
        (
            "chat-completions",
            "openai/v1",
            "/chat/completions",
            WireFormat::OpenaiChatCompletions,
        ),
        (
            "responses",
            "openai/v1",
            "/responses",
            WireFormat::OpenaiResponses,
        ),
        (
            "messages",
            "anthropic/v1",
            "/messages",
            WireFormat::AnthropicMessages,
        ),
        (
            "generate-content",
            "google/v1beta",
            "",
            WireFormat::GoogleCloudCode,
        ),
    ]
    .into_iter()
    .find_map(|(protocol, path, suffix, wire)| {
        let expected = format!("{base}/{path}");
        (api[protocol]["base_url"].as_str()?.trim_end_matches('/') == expected)
            .then(|| (wire, format!("{expected}{suffix}")))
    })
}

fn model_pricing(cost: &Value) -> Option<ModelPricing> {
    let input = &cost["text"]["input"];
    let output = &cost["text"]["output"];
    let pricing = ModelPricing {
        prompt: input["price"].as_f64()?,
        generated: output["price"].as_f64()?,
        cache_read: input["cache"]["read"].as_f64(),
        cache_creation: input["cache"]["write"].as_f64(),
        context_over_200k: None,
    };
    pricing.is_valid().then_some(pricing)
}

async fn fetch_json(request: reqwest::RequestBuilder, operation: &str) -> Result<Value, String> {
    let mut response = request
        .header("Accept", "application/json")
        .timeout(OPENCODE_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            format!(
                "OpenCode {operation} request failed: {}",
                error.without_url()
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("OpenCode {operation} returned HTTP {status}"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        format!(
            "OpenCode {operation} response read failed: {}",
            error.without_url()
        )
    })? {
        if bytes.len().saturating_add(chunk.len()) > OPENCODE_MAX_RESPONSE_BYTES {
            return Err(format!("OpenCode {operation} response is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("OpenCode {operation} returned invalid JSON: {error}"))
}

fn parse_usage_window(value: &Value) -> Option<OpenCodeUsageWindow> {
    let object = value.as_object()?;
    let used_percent = first_f64_from_object(
        object,
        &[
            "percent",
            "used_percent",
            "usedPercent",
            "usage_percent",
            "usagePercent",
            "percent_used",
            "percentUsed",
            "utilization",
        ],
    );
    let window = OpenCodeUsageWindow {
        used_percent,
        reset_at: first_timestamp_or_string_from_object(
            object,
            &["reset_at", "resetAt", "resets_at", "resetsAt"],
        ),
        reset_after_seconds: first_u64_from_object(
            object,
            &[
                "reset_after_seconds",
                "resetAfterSeconds",
                "resetInSec",
                "reset_in_sec",
            ],
        ),
        limit_window_seconds: first_u64_from_object(
            object,
            &[
                "limit_window_seconds",
                "limitWindowSeconds",
                "window_seconds",
                "windowSeconds",
            ],
        ),
        status: first_string_from_object(object, &["status"]),
    };
    (window.used_percent.is_some()
        || window.status.is_some()
        || window.reset_at.is_some()
        || window.reset_after_seconds.is_some())
    .then_some(window)
}

fn first_timestamp_or_string_from_object(
    object: &Map<String, Value>,
    keys: &[&str],
) -> Option<String> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(timestamp_or_string))
}

fn timestamp_or_string(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let timestamp = value.as_i64()?;
    if timestamp < 0 {
        return None;
    }
    let seconds = if timestamp > 1_000_000_000_000 {
        timestamp / 1000
    } else {
        timestamp
    };
    use std::time::UNIX_EPOCH;
    let datetime: chrono::DateTime<chrono::Utc> =
        (UNIX_EPOCH + Duration::from_secs(seconds as u64)).into();
    Some(datetime.to_rfc3339())
}

fn first_string(data: &Value, keys: &[&str]) -> Option<String> {
    let object = data.as_object()?;
    first_string_from_object(object, keys)
}

fn first_string_from_object(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object.get(*key).and_then(|value| match value {
            Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(value) => Some(value.to_string()),
            _ => None,
        })
    })
}

fn first_f64(data: &Value, keys: &[&str]) -> Option<f64> {
    let object = data.as_object()?;
    first_f64_from_object(object, keys)
}

fn first_f64_from_object(object: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(as_f64_loose))
}

fn first_u64_from_object(object: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(as_u64_loose))
}

fn as_f64_loose(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn as_u64_loose(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|v| v as u64)),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    }
}

fn collect_raw_extra(data: &Value, known_keys: &[&str]) -> Map<String, Value> {
    let mut raw_extra = Map::new();
    let Some(object) = data.as_object() else {
        return raw_extra;
    };
    for (key, value) in object {
        if !known_keys.iter().any(|known| known == key) {
            raw_extra.insert(key.clone(), value.clone());
        }
    }
    raw_extra
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_catalog_exact_listing_keeps_only_the_selected_sibling_authorized() {
        let mut provider = OpenCodeProvider {
            enabled_models: vec!["model".into(), "opencode/model".into()],
            ..Default::default()
        };
        let base = provider.inference_base().unwrap();
        let entries = ["model", "opencode/model"].map(|id| {
            json!({
                "id": id, "type": "chat", "limit": {"context": 8192},
                "api": {"chat-completions": {"base_url": format!("{base}/openai/v1")}},
            })
        });
        let listing = json!({"data": entries});
        let before = crate::SettingsAuthority::new(&provider).unwrap();
        let bare = before.model(&provider, "model");
        let qualified = before.model(&provider, "opencode/model");
        provider.set_model_enabled("model", false);
        let after = crate::SettingsAuthority::new(&provider).unwrap();
        let catalog = provider.parse_catalog(&listing, base).unwrap();
        assert_eq!(catalog.models.len(), 2);
        for model in catalog.models {
            assert_eq!(model.enabled, model.id == "opencode/model");
            assert_eq!(provider.model_selected(&model.id), model.enabled);
        }
        assert_ne!(after.model(&provider, "model"), bare);
        assert_eq!(after.model(&provider, "opencode/model"), qualified);
    }

    #[test]
    fn opencode_catalog_uses_live_ids_routes_and_limits_without_enabling_new_models() {
        let provider = OpenCodeProvider {
            enabled_models: vec!["kimi-k3".into(), "kimi-k2.5".into(), "bad-route".into()],
            custom_models: HashMap::from([
                (
                    "kimi-k3".into(),
                    CustomModelConfig {
                        supports_parallel_tools: Some(true),
                        ..Default::default()
                    },
                ),
                ("bad-route".into(), CustomModelConfig::default()),
                ("kimi-k2.5".into(), CustomModelConfig::default()),
            ]),
            ..Default::default()
        };
        let base = provider.inference_base().unwrap();
        let mut entries = Vec::new();
        for (id, protocol, path) in [
            ("kimi-k3", "chat-completions", "openai/v1"),
            ("gpt-6-luna", "responses", "openai/v1"),
            ("claude-haiku-5-5", "messages", "anthropic/v1"),
            ("gemini-4-argon", "generate-content", "google/v1beta"),
        ] {
            entries.push(json!({
                "id": id, "type": "chat", "name": id,
                "limit": {"context": 1000000, "output": 32000},
                "capabilities": {"tools": {"supported": true}},
                "cost": {"text": {"input": {"price": 3, "cache": {"read": 0.3}}, "output": {"price": 15}}},
                "api": {(protocol): {"base_url": format!("{base}/{path}")}},
            }));
        }
        entries.push(json!({"id":"embed","type":"embedding"}));
        entries.push(json!({"id":"invalid-type","type":null}));
        entries.push(
            json!({"id":"invalid-tools","type":"chat", "limit":{"context":100},
            "capabilities":{"tools":true},
            "api":{"chat-completions":{"base_url":format!("{base}/openai/v1")}}}),
        );
        entries.push(json!({"id":"invalid-limit","type":"chat",
            "limit":{"context":100,"output":"invalid"},
            "api":{"chat-completions":{"base_url":format!("{base}/openai/v1")}}}));
        entries.push(
            json!({"id":"bad-route","type":"chat","limit":{"context":100},
            "api":{"chat-completions":{"base_url":"https://opencode.ai.example/openai/v1"}}}),
        );
        let catalog = provider
            .parse_catalog(&json!({"data": entries}), base)
            .unwrap();
        assert_eq!(
            catalog.unavailable,
            [
                "bad-route",
                "invalid-limit",
                "invalid-tools",
                "invalid-type"
            ]
        );
        let models = catalog.models;
        assert_eq!(models.len(), 4);
        for (id, wire, route) in [
            (
                "kimi-k3",
                WireFormat::OpenaiChatCompletions,
                "openai/v1/chat/completions",
            ),
            (
                "gpt-6-luna",
                WireFormat::OpenaiResponses,
                "openai/v1/responses",
            ),
            (
                "claude-haiku-5-5",
                WireFormat::AnthropicMessages,
                "anthropic/v1/messages",
            ),
            (
                "gemini-4-argon",
                WireFormat::GoogleCloudCode,
                "google/v1beta",
            ),
        ] {
            let model = models.iter().find(|model| model.id == id).unwrap();
            assert_eq!(model.endpoint_override, Some(format!("{base}/{route}")));
            assert_eq!(model.wire_format_override, Some(wire));
            assert_eq!(model.enabled, id == "kimi-k3");
            assert_eq!(model.n_ctx, 1000000);
            assert_eq!(model.max_output_tokens, Some(32000));
            assert!(model.supports_tools);
            assert_eq!(model.supports_parallel_tools, id == "kimi-k3");
            assert_eq!(model.pricing.as_ref().unwrap().cache_read, Some(0.3));
        }
        assert!(provider
            .parse_catalog(&json!({"error":"unavailable"}), base)
            .is_err());
        assert!(provider
            .parse_catalog(&json!({"data":[{"id":"no-metadata"}]}), base)
            .is_err());
        assert!(provider
            .parse_catalog(&json!({"data":[]}), base)
            .unwrap()
            .models
            .is_empty());
    }

    #[test]
    fn opencode_go_defaults_to_official_usage_and_parses_documented_meters() {
        let mut provider = OpenCodeProvider::default();
        assert_eq!(
            provider.effective_usage_endpoint(),
            Some("https://opencode.ai/inference/go/v1/usage")
        );
        provider.models_dev_provider_id = "opencode".into();
        assert_eq!(provider.effective_usage_endpoint(), None);
        let usage = OpenCodeProvider::parse_usage_payload(&json!({"usage": {
            "rolling": {"percent": 0, "status":"ok", "resetsAt":"2026-11-21T15:00:00.000Z"},
            "weekly": {"percent":100,"status":"rate-limited","resetsAt":"2026-11-23T00:00:00.000Z"},
            "monthly": {"percent":50,"status":"ok","resetsAt":"2026-12-01T00:00:00.000Z"}
        }}));
        let rolling = usage.rolling.unwrap();
        let weekly = usage.weekly.unwrap();
        let monthly = usage.monthly.unwrap();
        assert_eq!(rolling.used_percent, Some(0.0));
        assert_eq!(weekly.used_percent, Some(100.0));
        assert_eq!(weekly.status.as_deref(), Some("rate-limited"));
        assert_eq!(monthly.used_percent, Some(50.0));
        assert_eq!(
            monthly.reset_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn opencode_usage_parser_keeps_a_block_without_fabricating_a_percentage() {
        let usage = OpenCodeProvider::parse_usage_payload(&json!({
            "balance": 5,
            "usage": {"weekly": {"status": "rate-limited"}, "monthly": {}}
        }));
        let weekly = usage.weekly.unwrap();
        assert_eq!(weekly.status.as_deref(), Some("rate-limited"));
        assert_eq!(weekly.used_percent, None);
        assert!(usage.monthly.is_none());
        assert_eq!(usage.balance, Some(5.0));
    }

    #[test]
    fn opencode_usage_parser_preserves_go_quota_windows() {
        let usage = OpenCodeProvider::parse_usage_payload(&json!({
            "data": {
                "plan": "lite",
                "workspaceID": "wrk_123",
                "balance": "12.5",
                "rollingUsage": {
                    "usagePercent": 42,
                    "reset_at": 1781096163,
                    "resetInSec": 3600,
                    "limitWindowSeconds": 18000,
                    "status": "ok"
                },
                "weeklyUsage": {
                    "usagePercent": "77",
                    "reset_after_seconds": "7200"
                },
                "monthlyUsage": {
                    "used_percent": 100,
                    "status": "rate-limited"
                },
                "unknown": {"kept": true}
            }
        }));

        assert_eq!(usage.plan_type.as_deref(), Some("lite"));
        assert_eq!(usage.workspace_id.as_deref(), Some("wrk_123"));
        assert_eq!(usage.balance, Some(12.5));
        let rolling = usage.rolling.unwrap();
        assert_eq!(rolling.used_percent, Some(42.0));
        assert_eq!(
            rolling.reset_at.as_deref(),
            Some("2026-06-10T12:56:03+00:00")
        );
        assert_eq!(usage.weekly.unwrap().reset_after_seconds, Some(7200));
        assert_eq!(
            usage.monthly.unwrap().status.as_deref(),
            Some("rate-limited")
        );
        assert!(usage.raw_extra.contains_key("unknown"));
    }

    #[tokio::test]
    async fn opencode_usage_endpoint_rejects_untrusted_hosts() {
        let provider = OpenCodeProvider {
            api_key: "sk-test".to_string(),
            usage_endpoint: "https://example.com/usage".to_string(),
            ..Default::default()
        };

        let err = provider
            .fetch_usage(&reqwest::Client::new())
            .await
            .unwrap_err();

        assert!(err.contains("OpenCode usage endpoint is not safe"));
    }
}
