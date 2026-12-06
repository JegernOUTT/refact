use std::any::Any;
use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::json;

use refact_core::model_caps::ModelCapabilities;
use refact_core::models_dev::{
    load_models_dev_snapshot_catalog, models_dev_snapshot_catalog, ModelsDevCatalog,
};
use refact_core::llm_types::WireFormat;
use crate::config::resolve_env_var;
use crate::models_dev_provider::{
    build_models_dev_available_models, models_dev_provider_wire_format,
    models_dev_runtime_endpoint, ModelsDevProviderConfig, ModelsDevProviderFamily,
};
use crate::traits::{
    parse_custom_models, parse_enabled_models, set_model_enabled_impl, AvailableModel,
    CustomModelConfig, ModelPricing, ModelSource, ProviderRuntime, ProviderTrait,
};

const QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const QUOTA_MAX_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ZhipuQuotaMeter {
    pub id: &'static str,
    pub used_percent: f64,
    pub reset_at: Option<String>,
    pub window_seconds: Option<u64>,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub remaining: Option<u64>,
}

#[derive(Deserialize)]
struct ZhipuQuotaResponse {
    data: Option<ZhipuQuotaData>,
    limits: Option<Vec<ZhipuQuotaLimit>>,
}

#[derive(Deserialize)]
struct ZhipuQuotaData {
    limits: Vec<ZhipuQuotaLimit>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ZhipuQuotaLimit {
    #[serde(rename = "TOKENS_LIMIT")]
    Tokens(ZhipuQuotaWindow),
    #[serde(rename = "TIME_LIMIT")]
    Time(ZhipuQuotaWindow),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZhipuQuotaWindow {
    percentage: f64,
    unit: Option<u64>,
    number: Option<u64>,
    next_reset_time: Option<i64>,
    usage: Option<u64>,
    current_value: Option<u64>,
    remaining: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ZhipuEndpointType {
    Zhipuai,
    Zai,
    ZhipuaiCodingPlan,
    ZaiCodingPlan,
}

impl Default for ZhipuEndpointType {
    fn default() -> Self {
        Self::Zai
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZhipuProvider {
    pub api_key: String,
    #[serde(default)]
    endpoint_type: ZhipuEndpointType,
    pub enabled: bool,
    #[serde(default)]
    pub enabled_models: Vec<String>,
    #[serde(default)]
    pub custom_models: HashMap<String, CustomModelConfig>,
}

impl ZhipuProvider {
    // Contract: vendor's GLM Plan Usage plugin, linked from
    // https://docs.z.ai/devpack/extension/usage-query-plugin.
    pub fn quota_endpoint(&self) -> Option<&'static str> {
        match self.endpoint_type {
            ZhipuEndpointType::ZhipuaiCodingPlan => {
                Some("https://open.bigmodel.cn/api/monitor/usage/quota/limit")
            }
            ZhipuEndpointType::ZaiCodingPlan => {
                Some("https://api.z.ai/api/monitor/usage/quota/limit")
            }
            ZhipuEndpointType::Zhipuai | ZhipuEndpointType::Zai => None,
        }
    }

    fn quota_request(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<reqwest::RequestBuilder, String> {
        let endpoint = self
            .quota_endpoint()
            .ok_or("Zhipu quota is only available for GLM Coding Plan endpoints")?;
        let api_key = resolve_env_var(&self.api_key, "", "zhipu api_key");
        if api_key.trim().is_empty() {
            return Err("Zhipu API key is not configured".into());
        }
        // The quota endpoint uses the key itself, not the inference Bearer format.
        let mut auth = HeaderValue::from_str(&api_key).map_err(|_| "Invalid Zhipu API key")?;
        auth.set_sensitive(true);
        Ok(http_client
            .get(endpoint)
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, "application/json")
            .timeout(QUOTA_REQUEST_TIMEOUT))
    }

    /// Read personal GLM Coding Plan quota with the configured regional API key.
    pub async fn fetch_quota(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<Vec<ZhipuQuotaMeter>, String> {
        let mut response = self
            .quota_request(http_client)?
            .send()
            .await
            .map_err(|error| format!("Zhipu quota request failed: {}", error.without_url()))?;
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(format!("Zhipu quota returned HTTP {status}"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("Zhipu quota response read failed: {}", error.without_url()))?
        {
            if bytes.len().saturating_add(chunk.len()) > QUOTA_MAX_RESPONSE_BYTES {
                return Err("Zhipu quota response is too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Self::parse_quota_response(&bytes)
    }

    fn parse_quota_response(bytes: &[u8]) -> Result<Vec<ZhipuQuotaMeter>, String> {
        let response: ZhipuQuotaResponse = serde_json::from_slice(bytes)
            .map_err(|_| "Zhipu quota returned an invalid response")?;
        let limits = match response.data {
            Some(data) => data.limits,
            None => response
                .limits
                .ok_or("Zhipu quota response has no limits")?,
        };
        let mut meters = Vec::new();
        for limit in limits {
            let (window, id, seconds) = match limit {
                ZhipuQuotaLimit::Tokens(window) => match (window.unit, window.number) {
                    (Some(3), Some(5)) | (None, None) => {
                        (window, "zhipu_five_hour_tokens", Some(18_000))
                    }
                    (Some(6), Some(1)) => (window, "zhipu_weekly_tokens", Some(604_800)),
                    _ => continue,
                },
                ZhipuQuotaLimit::Time(window)
                    if matches!(
                        (window.unit, window.number),
                        (Some(5), Some(1)) | (None, None)
                    ) =>
                {
                    (window, "zhipu_monthly_mcp", None)
                }
                _ => continue,
            };
            if !window.percentage.is_finite() || window.percentage < 0.0 {
                return Err("Zhipu quota returned an invalid usage percentage".into());
            }
            if meters.iter().any(|meter: &ZhipuQuotaMeter| meter.id == id) {
                return Err("Zhipu quota returned a duplicate window".into());
            }
            let reset_at = window
                .next_reset_time
                .map(|ms| {
                    chrono::DateTime::from_timestamp_millis(ms)
                        .map(|time| time.to_rfc3339())
                        .ok_or("Zhipu quota returned an invalid reset timestamp")
                })
                .transpose()?;
            let is_mcp = id == "zhipu_monthly_mcp";
            meters.push(ZhipuQuotaMeter {
                id,
                used_percent: window.percentage,
                reset_at,
                window_seconds: seconds,
                limit: if is_mcp { window.usage } else { None },
                used: if is_mcp { window.current_value } else { None },
                remaining: if is_mcp { window.remaining } else { None },
            });
        }
        if meters.is_empty() {
            return Err("Zhipu quota response contains no supported windows".into());
        }
        Ok(meters)
    }

    fn models_dev_provider_id_for(endpoint_type: ZhipuEndpointType) -> &'static str {
        match endpoint_type {
            ZhipuEndpointType::Zhipuai => "zhipuai",
            ZhipuEndpointType::Zai => "zai",
            ZhipuEndpointType::ZhipuaiCodingPlan => "zhipuai-coding-plan",
            ZhipuEndpointType::ZaiCodingPlan => "zai-coding-plan",
        }
    }

    fn models_dev_provider_id(&self) -> &'static str {
        Self::models_dev_provider_id_for(self.endpoint_type)
    }

    fn models_dev_config(&self) -> ModelsDevProviderConfig {
        ModelsDevProviderConfig::new(self.models_dev_provider_id(), ModelsDevProviderFamily::Zai)
            .with_wire_format_override(WireFormat::OpenaiChatCompletions)
    }

    fn available_models_from_catalog(
        &self,
        catalog: &ModelsDevCatalog,
    ) -> Result<Vec<AvailableModel>, String> {
        build_models_dev_available_models(
            catalog,
            &self.models_dev_config(),
            &self.enabled_models,
            &self.custom_models,
        )
    }

    fn build_runtime_from_catalog(
        &self,
        catalog: &ModelsDevCatalog,
    ) -> Result<ProviderRuntime, String> {
        let api_key = resolve_env_var(&self.api_key, "", "zhipu api_key");
        let config = self.models_dev_config();
        let chat_endpoint = models_dev_runtime_endpoint(catalog, &config)?;
        let wire_format = models_dev_provider_wire_format(catalog, &config);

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
}

#[async_trait]
impl ProviderTrait for ZhipuProvider {
    fn name(&self) -> &str {
        "zhipu"
    }

    fn model_selected(&self, model_id: &str) -> bool {
        models_dev_snapshot_catalog().as_ref().is_ok_and(|catalog| {
            crate::models_dev_provider::models_dev_model_selected(
                catalog,
                &self.models_dev_config(),
                &self.enabled_models,
                model_id,
            )
        }) || crate::traits::default_model_selected(self, model_id)
    }

    fn display_name(&self) -> &str {
        "Zhipu / Z.AI / GLM"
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
    f_desc: "Zhipu/Z.AI API key. You can set $ZHIPU_API_KEY or paste a key from the Z.AI/BigModel console."
    f_placeholder: "sk-... or $ZHIPU_API_KEY"
    f_label: "API Key"
    smartlinks:
      - sl_label: "Get Z.AI API Key"
        sl_goto: "https://docs.z.ai/guides/overview/pricing"
  endpoint_type:
    f_type: string
    f_desc: "Endpoint type: zai, zhipuai, zai_coding_plan, or zhipuai_coding_plan"
    f_default: "zai"
    f_label: "Endpoint Type"
description: |
  Zhipu / Z.AI / GLM models using models.dev catalog metadata.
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
        if let Some(endpoint_type) = yaml.get("endpoint_type") {
            self.endpoint_type = serde_yaml::from_value(endpoint_type.clone())
                .map_err(|e| format!("invalid zhipu endpoint_type: {e}"))?;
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
            "endpoint_type": self.endpoint_type,
            "enabled": self.enabled,
            "enabled_models": self.enabled_models,
            "custom_models": self.custom_models
        })
    }

    fn build_runtime(&self) -> Result<ProviderRuntime, String> {
        let catalog = models_dev_snapshot_catalog()
            .as_ref()
            .map_err(Clone::clone)?;
        self.build_runtime_from_catalog(catalog)
    }

    fn has_credentials(&self) -> bool {
        let key = resolve_env_var(&self.api_key, "", "zhipu api_key");
        !key.is_empty()
    }

    fn model_source(&self) -> ModelSource {
        ModelSource::ModelCaps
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
        _http_client: &reqwest::Client,
        _model_caps: &HashMap<String, ModelCapabilities>,
    ) -> Vec<AvailableModel> {
        match load_models_dev_snapshot_catalog() {
            Ok(catalog) => match self.available_models_from_catalog(&catalog) {
                Ok(models) => models,
                Err(e) => {
                    tracing::warn!("Zhipu: failed to build models.dev model list: {e}");
                    self.get_custom_models_only()
                }
            },
            Err(e) => {
                tracing::warn!("Zhipu: failed to load models.dev catalog: {e}");
                self.get_custom_models_only()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::models_dev::{
        ModelsDevLimit, ModelsDevModalities, ModelsDevModel, ModelsDevProvider,
    };

    #[test]
    fn quota_request_uses_fixed_region_and_raw_sensitive_authorization() {
        let client = reqwest::Client::new();
        for (endpoint_type, expected_url) in [
            (
                ZhipuEndpointType::ZaiCodingPlan,
                "https://api.z.ai/api/monitor/usage/quota/limit",
            ),
            (
                ZhipuEndpointType::ZhipuaiCodingPlan,
                "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
            ),
        ] {
            let provider = ZhipuProvider {
                endpoint_type,
                api_key: "synthetic.secret".into(),
                ..Default::default()
            };
            let request = provider.quota_request(&client).unwrap().build().unwrap();
            assert_eq!(request.method(), reqwest::Method::GET);
            assert_eq!(request.url().as_str(), expected_url);
            let authorization = &request.headers()[AUTHORIZATION];
            assert_eq!(authorization.to_str().unwrap(), "synthetic.secret");
            assert!(authorization.is_sensitive());
        }
    }

    #[test]
    fn quota_request_rejects_standard_plans_and_unusable_keys_before_network() {
        let client = reqwest::Client::new();
        for endpoint_type in [ZhipuEndpointType::Zai, ZhipuEndpointType::Zhipuai] {
            let provider = ZhipuProvider {
                endpoint_type,
                api_key: "synthetic.secret".into(),
                ..Default::default()
            };
            assert!(provider.quota_endpoint().is_none());
            assert!(provider.quota_request(&client).is_err());
        }
        for api_key in ["", " ", "synthetic\nsecret"] {
            let provider = ZhipuProvider {
                endpoint_type: ZhipuEndpointType::ZaiCodingPlan,
                api_key: api_key.into(),
                ..Default::default()
            };
            assert!(provider.quota_request(&client).is_err());
        }
    }

    #[test]
    fn quota_preserves_five_hour_weekly_and_mcp_meters_from_live_shape() {
        let response = br#"{"data":{"limits":[
            {"type":"TIME_LIMIT","unit":5,"number":1,"percentage":20,"usage":100,"currentValue":20,"remaining":80},
            {"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":40.5,"nextResetTime":1767225600000},
            {"type":"TOKENS_LIMIT","unit":6,"number":1,"percentage":85,"nextResetTime":1767312000000},
            {"type":"NEW_LIMIT","percentage":77}
        ]}}"#;
        let meters = ZhipuProvider::parse_quota_response(response).unwrap();
        assert_eq!(meters.len(), 3);
        assert_eq!(
            (meters[0].id, meters[0].limit, meters[0].remaining),
            ("zhipu_monthly_mcp", Some(100), Some(80))
        );
        assert_eq!(
            (
                meters[1].id,
                meters[1].used_percent,
                meters[1].window_seconds
            ),
            ("zhipu_five_hour_tokens", 40.5, Some(18_000))
        );
        assert_eq!(
            meters[1].reset_at.as_deref(),
            Some("2026-01-01T00:00:00+00:00")
        );
        assert_eq!(
            (
                meters[2].id,
                meters[2].used_percent,
                meters[2].window_seconds
            ),
            ("zhipu_weekly_tokens", 85.0, Some(604_800))
        );
        assert_eq!(meters[2].remaining, None);
    }

    #[test]
    fn quota_rejects_empty_malformed_and_duplicate_windows() {
        for payload in [
            r#"{"message":"quota unavailable"}"#,
            r#"{"data":{"limits":[]}}"#,
            r#"{"data":{"limits":[{"type":"UNKNOWN","percentage":42}]}}"#,
            r#"{"data":{"limits":[{"type":"TOKENS_LIMIT"}]}}"#,
            r#"{"limits":[{"type":"TOKENS_LIMIT","percentage":"10"}]}"#,
            r#"{"limits":[{"type":"TOKENS_LIMIT","percentage":-1}]}"#,
            r#"{"data":{},"limits":[{"type":"TOKENS_LIMIT","percentage":10}]}"#,
            r#"{"limits":[{"type":"TIME_LIMIT","percentage":2},{"type":"TIME_LIMIT","percentage":7}]}"#,
        ] {
            assert!(
                ZhipuProvider::parse_quota_response(payload.as_bytes()).is_err(),
                "unexpectedly accepted {payload}"
            );
        }
    }

    fn text_chat_model(model_id: &str) -> ModelsDevModel {
        ModelsDevModel {
            id: model_id.to_string(),
            name: model_id.to_string(),
            tool_call: Some(true),
            limit: Some(ModelsDevLimit {
                context: Some(128_000),
                output: Some(16_384),
                ..Default::default()
            }),
            modalities: Some(ModelsDevModalities {
                input: vec!["text".to_string()],
                output: vec!["text".to_string()],
            }),
            ..Default::default()
        }
    }

    fn provider(provider_id: &str, api: &str, model_id: &str) -> ModelsDevProvider {
        ModelsDevProvider {
            id: provider_id.to_string(),
            name: provider_id.to_string(),
            api: Some(api.to_string()),
            npm: Some("@ai-sdk/openai-compatible".to_string()),
            models: HashMap::from([(model_id.to_string(), text_chat_model(model_id))]),
            ..Default::default()
        }
    }

    fn zhipu_catalog() -> ModelsDevCatalog {
        HashMap::from([
            (
                "zhipuai".to_string(),
                provider(
                    "zhipuai",
                    "https://open.bigmodel.cn/api/paas/v4",
                    "glm-zhipuai",
                ),
            ),
            (
                "zai".to_string(),
                provider("zai", "https://api.z.ai/api/paas/v4", "glm-zai"),
            ),
            (
                "zhipuai-coding-plan".to_string(),
                provider(
                    "zhipuai-coding-plan",
                    "https://open.bigmodel.cn/api/coding/paas/v4",
                    "glm-zhipuai-coding",
                ),
            ),
            (
                "zai-coding-plan".to_string(),
                provider(
                    "zai-coding-plan",
                    "https://api.z.ai/api/coding/paas/v4",
                    "glm-zai-coding",
                ),
            ),
        ])
    }

    #[test]
    fn zhipu_endpoint_type_maps_to_models_dev_provider_id() {
        assert_eq!(
            ZhipuProvider::models_dev_provider_id_for(ZhipuEndpointType::Zhipuai),
            "zhipuai"
        );
        assert_eq!(
            ZhipuProvider::models_dev_provider_id_for(ZhipuEndpointType::Zai),
            "zai"
        );
        assert_eq!(
            ZhipuProvider::models_dev_provider_id_for(ZhipuEndpointType::ZhipuaiCodingPlan),
            "zhipuai-coding-plan"
        );
        assert_eq!(
            ZhipuProvider::models_dev_provider_id_for(ZhipuEndpointType::ZaiCodingPlan),
            "zai-coding-plan"
        );
    }

    #[test]
    fn zhipu_settings_apply_and_as_json_preserve_secret_redaction() {
        let mut provider = ZhipuProvider {
            api_key: "old-secret".to_string(),
            ..Default::default()
        };
        provider
            .provider_settings_apply(
                serde_yaml::from_str(
                    "api_key: '***'\nendpoint_type: zhipuai_coding_plan\nenabled: true\nenabled_models:\n  - glm-zai\n",
                )
                .unwrap(),
            )
            .unwrap();

        assert_eq!(provider.api_key, "old-secret");
        assert_eq!(provider.endpoint_type, ZhipuEndpointType::ZhipuaiCodingPlan);
        assert!(provider.enabled);
        assert_eq!(provider.enabled_models, vec!["glm-zai"]);

        let settings = provider.provider_settings_as_json();
        assert_eq!(settings["api_key"], "***");
        assert_eq!(settings["endpoint_type"], "zhipuai_coding_plan");
    }

    #[test]
    fn zhipu_endpoint_types_derive_openai_chat_endpoints() {
        let catalog = zhipu_catalog();
        for (endpoint_type, expected_endpoint) in [
            (
                ZhipuEndpointType::Zhipuai,
                "https://open.bigmodel.cn/api/paas/v4/chat/completions",
            ),
            (
                ZhipuEndpointType::Zai,
                "https://api.z.ai/api/paas/v4/chat/completions",
            ),
            (
                ZhipuEndpointType::ZhipuaiCodingPlan,
                "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions",
            ),
            (
                ZhipuEndpointType::ZaiCodingPlan,
                "https://api.z.ai/api/coding/paas/v4/chat/completions",
            ),
        ] {
            let provider = ZhipuProvider {
                endpoint_type,
                ..Default::default()
            };
            let runtime = provider.build_runtime_from_catalog(&catalog).unwrap();
            assert_eq!(runtime.wire_format, WireFormat::OpenaiChatCompletions);
            assert_eq!(runtime.chat_endpoint, expected_endpoint);
        }
    }
}
