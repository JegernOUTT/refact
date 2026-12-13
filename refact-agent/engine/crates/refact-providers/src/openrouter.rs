use std::any::Any;
use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use refact_core::model_caps::{resolve_model_caps, ModelCapabilities};
use refact_core::provider_types::{available_model_from_catalog_and_live, LiveModelFields};
use refact_core::llm_types::WireFormat;
use refact_llm::adapter::OPENROUTER_EXTRA_BODY_HEADER;
use crate::config::resolve_env_var;
use crate::traits::{
    AvailableModel, CustomModelConfig, ModelPricing, ModelSource, ProviderRuntime, ProviderTrait,
    ProviderVariant, merge_custom_models, parse_enabled_models, parse_custom_models,
    set_model_enabled_impl,
};

const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
const OPENROUTER_AUTH_KEY_URL: &str = "https://openrouter.ai/api/v1/auth/key";
const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const OPENROUTER_MODEL_ENDPOINTS_URL: &str = "https://openrouter.ai/api/v1/models";
const OPENROUTER_APP_REFERER_HEADER: &str = "HTTP-Referer";
const OPENROUTER_APP_TITLE_HEADER: &str = "X-OpenRouter-Title";
const OPENROUTER_APP_CATEGORIES_HEADER: &str = "X-OpenRouter-Categories";
const OPENROUTER_APP_REFERER_VALUE: &str = "https://github.com/JegernOUTT/refact";
const OPENROUTER_APP_TITLE_VALUE: &str = "Refact";
const OPENROUTER_APP_CATEGORIES_VALUE: &str = "ide-extension,cli-agent";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenRouterProvider {
    pub api_key: String,
    pub enabled: bool,
    #[serde(default)]
    pub enabled_models: Vec<String>,
    #[serde(default)]
    pub custom_models: HashMap<String, CustomModelConfig>,
    #[serde(default)]
    pub selected_providers: HashMap<String, String>,
    #[serde(default)]
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenRouterAccountInfo {
    pub key_name: Option<String>,
    pub key_label: Option<String>,
    pub limit: Option<f64>,
    pub usage: Option<f64>,
    pub remaining: Option<f64>,
    pub is_free_tier: Option<bool>,
    pub rate_limit: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenRouterQuotaInfo {
    pub limit: Option<f64>,
    pub usage: Option<f64>,
    pub limit_remaining: Option<f64>,
    pub limit_reset: Option<String>,
    pub usage_daily: Option<f64>,
    pub usage_weekly: Option<f64>,
    pub usage_monthly: Option<f64>,
    pub byok_usage: Option<f64>,
    pub byok_usage_daily: Option<f64>,
    pub byok_usage_weekly: Option<f64>,
    pub byok_usage_monthly: Option<f64>,
    pub include_byok_in_limit: Option<bool>,
    pub is_free_tier: Option<bool>,
    pub free_model_daily_requests: Option<OpenRouterQuotaMeter>,
    pub effective_budget: Option<OpenRouterQuotaMeter>,
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
pub struct OpenRouterQuotaMeter {
    #[serde(alias = "limit_usd")]
    pub limit: Option<f64>,
    #[serde(alias = "spend_usd")]
    pub used: Option<f64>,
    #[serde(alias = "remaining_usd")]
    pub remaining: Option<f64>,
    pub resets_at: Option<String>,
    pub scope: Option<String>,
    pub reset_interval: Option<String>,
    pub include_byok: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenRouterHealthInfo {
    pub ok: bool,
    pub key_label: Option<String>,
    pub key_name: Option<String>,
    pub rate_limit: Option<serde_json::Value>,
}

impl OpenRouterProvider {
    fn quota_info_from_key_json(key_json: &serde_json::Value) -> OpenRouterQuotaInfo {
        let key_data = &key_json["data"];
        let number = |key: &str| key_data.get(key).and_then(serde_json::Value::as_f64);
        let flag = |key: &str| key_data.get(key).and_then(serde_json::Value::as_bool);
        let meter = |key: &str| serde_json::from_value(key_data[key].clone()).ok();
        OpenRouterQuotaInfo {
            limit: number("limit"),
            usage: number("usage"),
            limit_remaining: number("limit_remaining"),
            limit_reset: key_data["limit_reset"].as_str().map(str::to_owned),
            usage_daily: number("usage_daily"),
            usage_weekly: number("usage_weekly"),
            usage_monthly: number("usage_monthly"),
            byok_usage: number("byok_usage"),
            byok_usage_daily: number("byok_usage_daily"),
            byok_usage_weekly: number("byok_usage_weekly"),
            byok_usage_monthly: number("byok_usage_monthly"),
            include_byok_in_limit: flag("include_byok_in_limit"),
            is_free_tier: flag("is_free_tier"),
            free_model_daily_requests: meter("free_model_daily_requests"),
            effective_budget: meter("effective_budget"),
        }
    }

    fn parse_price_value(raw: Option<&serde_json::Value>) -> Option<f64> {
        raw.and_then(|v| {
            if let Some(s) = v.as_str() {
                s.parse::<f64>().ok()
            } else {
                v.as_f64()
            }
        })
        .map(|per_token| per_token * 1_000_000.0)
    }

    fn parse_model_pricing(pricing: &serde_json::Value) -> Option<ModelPricing> {
        let prompt = Self::parse_price_value(pricing.get("prompt"))?;
        let generated = Self::parse_price_value(pricing.get("completion"))?;
        let cache_read = Self::parse_price_value(pricing.get("input_cache_read"));
        let cache_creation = Self::parse_price_value(pricing.get("input_cache_write"));

        Some(ModelPricing {
            prompt,
            generated,
            cache_read,
            cache_creation,
            context_over_200k: None,
        })
    }

    fn parse_reasoning_effort_options(endpoint: &serde_json::Value) -> Option<Vec<String>> {
        endpoint
            .get("supported_parameters")
            .and_then(|v| v.as_array())
            .and_then(|params| {
                if params.iter().any(|p| {
                    p.as_str() == Some("reasoning") || p.as_str() == Some("reasoning_effort")
                }) {
                    Some(vec![
                        "low".to_string(),
                        "medium".to_string(),
                        "high".to_string(),
                    ])
                } else {
                    None
                }
            })
    }

    fn parse_openrouter_model(
        model: &serde_json::Value,
        enabled: bool,
        selected_provider: Option<String>,
        catalog_caps: Option<&ModelCapabilities>,
    ) -> Option<AvailableModel> {
        let id = model.get("id")?.as_str()?.to_string();
        let mut available_providers: Vec<String> = Vec::new();
        let mut provider_variants_map: HashMap<String, ProviderVariant> = HashMap::new();
        let mut selected_pricing: Option<ModelPricing> = None;
        let mut selected_n_ctx: Option<usize> = None;
        let mut selected_max_output: Option<usize> = None;
        let mut supports_tools = None;
        let mut supports_parallel_tools = None;
        let mut input_modalities = model
            .pointer("/architecture/input_modalities")
            .and_then(Value::as_array);
        let mut endpoint_vision = None;
        let mut reasoning_effort_options: Option<Vec<String>> = None;
        let mut selected_parameters: Option<Vec<String>> = None;

        if let Some(endpoints) = model.get("endpoints").and_then(|v| v.as_array()) {
            for ep in endpoints {
                let provider_tag = ep
                    .get("tag")
                    .and_then(|v| v.as_str())
                    .or_else(|| ep.get("provider_name").and_then(|v| v.as_str()))
                    .or_else(|| ep.get("name").and_then(|v| v.as_str()))
                    .unwrap_or_default()
                    .to_string();
                if !provider_tag.is_empty() && !available_providers.contains(&provider_tag) {
                    available_providers.push(provider_tag);
                }

                let pricing = ep.get("pricing").and_then(Self::parse_model_pricing);
                let supported_parameters = ep
                    .get("supported_parameters")
                    .and_then(|v| v.as_array())
                    .map(|params| {
                        params
                            .iter()
                            .filter_map(|p| p.as_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>()
                    });

                let variant_id = ep
                    .get("tag")
                    .and_then(|v| v.as_str())
                    .or_else(|| ep.get("provider_name").and_then(|v| v.as_str()))
                    .or_else(|| ep.get("name").and_then(|v| v.as_str()))
                    .unwrap_or_default()
                    .to_string();

                if !variant_id.is_empty() {
                    provider_variants_map.insert(
                        variant_id.clone(),
                        ProviderVariant {
                            id: variant_id,
                            name: ep
                                .get("provider_name")
                                .and_then(|v| v.as_str())
                                .map(|v| v.to_string()),
                            tag: ep
                                .get("tag")
                                .and_then(|v| v.as_str())
                                .map(|v| v.to_string()),
                            context_length: ep
                                .get("context_length")
                                .and_then(|v| v.as_u64())
                                .map(|v| v as usize),
                            max_output_tokens: ep
                                .get("max_completion_tokens")
                                .and_then(|v| v.as_u64())
                                .map(|v| v as usize),
                            pricing,
                            latency_last_30m: ep.get("latency_last_30m").and_then(|v| v.as_f64()),
                            throughput_last_30m: ep
                                .get("throughput_last_30m")
                                .and_then(|v| v.as_f64()),
                            uptime_last_30m: ep.get("uptime_last_30m").and_then(|v| v.as_f64()),
                            supported_parameters,
                        },
                    );
                }
            }

            let sanitized_selected = selected_provider
                .as_ref()
                .filter(|provider| available_providers.contains(&provider.to_string()))
                .cloned();

            let selected_endpoint = sanitized_selected
                .as_ref()
                .and_then(|provider| {
                    endpoints.iter().find(|ep| {
                        ep.get("tag").and_then(|v| v.as_str()) == Some(provider.as_str())
                            || ep.get("provider_name").and_then(|v| v.as_str())
                                == Some(provider.as_str())
                            || ep.get("name").and_then(|v| v.as_str()) == Some(provider.as_str())
                    })
                })
                .or_else(|| (endpoints.len() == 1).then(|| &endpoints[0]));

            if let Some(ep) = selected_endpoint {
                selected_parameters = ep
                    .get("supported_parameters")
                    .and_then(|v| v.as_array())
                    .map(|params| {
                        params
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    });
                selected_pricing = ep.get("pricing").and_then(Self::parse_model_pricing);
                selected_n_ctx = ep
                    .get("context_length")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                selected_max_output = ep
                    .get("max_completion_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);

                supports_tools = ep
                    .get("supported_parameters")
                    .and_then(|v| v.as_array())
                    .map(|params| {
                        params.iter().any(|p| {
                            matches!(
                                p.as_str(),
                                Some("tools") | Some("tool_choice") | Some("functions")
                            )
                        })
                    });

                supports_parallel_tools = ep
                    .get("supported_parameters")
                    .and_then(|v| v.as_array())
                    .map(|params| {
                        params
                            .iter()
                            .any(|p| p.as_str() == Some("parallel_tool_calls"))
                    });

                if let Some(modalities) = ep.get("input_modalities").and_then(Value::as_array) {
                    input_modalities = Some(modalities);
                }
                endpoint_vision = selected_parameters.as_ref().and_then(|params| {
                    params
                        .iter()
                        .any(|p| matches!(p.as_str(), "vision" | "image" | "images"))
                        .then_some(true)
                });

                reasoning_effort_options = Self::parse_reasoning_effort_options(ep);
            }
        }

        let mut provider_variants: Vec<ProviderVariant> =
            provider_variants_map.into_values().collect();
        available_providers.sort();
        provider_variants.sort_by(|a, b| a.id.cmp(&b.id));

        let fallback_pricing = model.get("pricing").and_then(Self::parse_model_pricing);
        let fallback_n_ctx = model
            .get("top_provider")
            .and_then(|tp| tp.get("context_length"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .or_else(|| {
                model
                    .get("context_length")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
            });
        let fallback_max_output = model
            .get("top_provider")
            .and_then(|tp| tp.get("max_completion_tokens"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        let selected_provider = if available_providers.is_empty() {
            selected_provider
        } else {
            selected_provider.filter(|provider| available_providers.contains(provider))
        };

        let model_parameters = model
            .get("top_provider")
            .and_then(|v| v.get("supported_parameters"))
            .and_then(|v| v.as_array())
            .or_else(|| model.get("supported_parameters").and_then(|v| v.as_array()));
        let accepts = |kind| {
            input_modalities.map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|value| refact_core::models_dev::modality_matches(value, kind))
            })
        };
        let live = LiveModelFields {
            display_name: model
                .get("name")
                .and_then(|v| v.as_str())
                .map(|v| v.to_string()),
            n_ctx: selected_n_ctx.or(fallback_n_ctx),
            max_output_tokens: selected_max_output.or(fallback_max_output),
            supports_tools: supports_tools.or_else(|| {
                model_parameters.map(|params| {
                    params.iter().any(|p| {
                        matches!(
                            p.as_str(),
                            Some("tools") | Some("tool_choice") | Some("functions")
                        )
                    })
                })
            }),
            supports_parallel_tools: supports_parallel_tools.or_else(|| {
                model_parameters.map(|params| {
                    params
                        .iter()
                        .any(|p| p.as_str() == Some("parallel_tool_calls"))
                })
            }),
            supports_vision: accepts("image").or(endpoint_vision),
            supports_audio: accepts("audio"),
            supports_video: accepts("video"),
            supports_pdf: accepts("pdf"),
            reasoning_effort_options,
            pricing: selected_pricing.or(fallback_pricing),
            supported_parameters: selected_parameters.or_else(|| {
                model_parameters.map(|params| {
                    params
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
            }),
            ..Default::default()
        };
        let mut available =
            available_model_from_catalog_and_live(&id, catalog_caps, &live, enabled, 128_000);
        available.available_providers = available_providers;
        available.selected_provider = selected_provider;
        available.provider_variants = provider_variants;
        Some(available)
    }

    async fn fetch_key_json(
        &self,
        http_client: &reqwest::Client,
        api_key: &str,
    ) -> Result<serde_json::Value, String> {
        let auth_header = format!("Bearer {api_key}");
        let request = http_client
            .get(OPENROUTER_KEY_URL)
            .header(reqwest::header::AUTHORIZATION, auth_header.clone());
        let key_resp = request
            .send()
            .await
            .map_err(|e| format!("OpenRouter key request failed: {e}"))?;

        if key_resp.status().is_success() {
            return key_resp
                .json()
                .await
                .map_err(|e| format!("Failed to parse OpenRouter key response: {e}"));
        }

        let fallback_resp = http_client
            .get(OPENROUTER_AUTH_KEY_URL)
            .header(reqwest::header::AUTHORIZATION, auth_header)
            .send()
            .await
            .map_err(|e| format!("OpenRouter auth/key request failed: {e}"))?;

        if !fallback_resp.status().is_success() {
            return Err(format!(
                "OpenRouter key endpoints returned status {}",
                fallback_resp.status()
            ));
        }

        fallback_resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse OpenRouter auth/key response: {e}"))
    }

    pub fn openrouter_variants_from_endpoints(
        endpoints: &[serde_json::Value],
    ) -> (Vec<ProviderVariant>, Vec<String>) {
        let mut available_providers: Vec<String> = Vec::new();
        let mut provider_variants: Vec<ProviderVariant> = Vec::new();

        for ep in endpoints {
            let provider_id = ep
                .get("tag")
                .and_then(|v| v.as_str())
                .or_else(|| ep.get("provider_name").and_then(|v| v.as_str()))
                .or_else(|| ep.get("name").and_then(|v| v.as_str()))
                .unwrap_or_default()
                .to_string();

            if provider_id.is_empty() {
                continue;
            }

            if !available_providers.contains(&provider_id) {
                available_providers.push(provider_id.clone());
            }

            let pricing = ep.get("pricing").and_then(Self::parse_model_pricing);
            let supported_parameters = ep
                .get("supported_parameters")
                .and_then(|v| v.as_array())
                .map(|params| {
                    params
                        .iter()
                        .filter_map(|p| p.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                });

            provider_variants.push(ProviderVariant {
                id: provider_id.clone(),
                name: ep
                    .get("provider_name")
                    .and_then(|v| v.as_str())
                    .map(|v| v.to_string()),
                tag: ep
                    .get("tag")
                    .and_then(|v| v.as_str())
                    .map(|v| v.to_string()),
                context_length: ep
                    .get("context_length")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize),
                max_output_tokens: ep
                    .get("max_completion_tokens")
                    .or_else(|| ep.get("max_output_tokens"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize),
                pricing,
                latency_last_30m: ep.get("latency_last_30m").and_then(|v| v.as_f64()),
                throughput_last_30m: ep.get("throughput_last_30m").and_then(|v| v.as_f64()),
                uptime_last_30m: ep.get("uptime_last_30m").and_then(|v| v.as_f64()),
                supported_parameters,
            });
        }

        available_providers.sort();
        provider_variants.sort_by(|a, b| a.id.cmp(&b.id));

        (provider_variants, available_providers)
    }

    pub async fn fetch_model_endpoints(
        &self,
        http_client: &reqwest::Client,
        model_id: &str,
    ) -> Result<(Vec<ProviderVariant>, Vec<String>), String> {
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        if api_key.is_empty() {
            return Err("OpenRouter API key is not configured".to_string());
        }

        let mut parts = model_id.splitn(2, '/');
        let author = parts.next().unwrap_or("");
        let slug = parts.next().unwrap_or("");
        if author.is_empty() || slug.is_empty() {
            return Err("OpenRouter model id must be in author/slug format".to_string());
        }

        let url = format!(
            "{}/{}/{}/endpoints",
            OPENROUTER_MODEL_ENDPOINTS_URL, author, slug
        );

        let response = http_client
            .get(url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
            .send()
            .await
            .map_err(|e| format!("OpenRouter endpoints request failed: {e}"))?;

        if !response.status().is_success() {
            return Err(format!(
                "OpenRouter endpoints returned status {}",
                response.status()
            ));
        }

        let json: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("Failed to parse OpenRouter endpoints response: {e}"))?;

        let endpoints = json
            .get("data")
            .and_then(|d| d.get("endpoints"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| "OpenRouter endpoints response missing data.endpoints".to_string())?;

        Ok(Self::openrouter_variants_from_endpoints(endpoints))
    }

    pub async fn fetch_account_info(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<OpenRouterAccountInfo, String> {
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        if api_key.is_empty() {
            return Err("OpenRouter API key is not configured".to_string());
        }

        let key_json = self.fetch_key_json(http_client, &api_key).await?;

        let credits_resp = http_client
            .get(OPENROUTER_CREDITS_URL)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
            .send()
            .await
            .map_err(|e| format!("OpenRouter credits request failed: {e}"))?;
        if !credits_resp.status().is_success() {
            return Err(format!(
                "OpenRouter credits returned status {}",
                credits_resp.status()
            ));
        }
        let credits_json: serde_json::Value = credits_resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse OpenRouter credits response: {e}"))?;

        let key_data = key_json.get("data");
        let credits_data = credits_json.get("data");

        let key_limit = key_data
            .and_then(|d| d.get("limit"))
            .and_then(|v| v.as_f64());
        let key_remaining = key_data
            .and_then(|d| d.get("limit_remaining"))
            .and_then(|v| v.as_f64());
        let key_usage = key_data
            .and_then(|d| d.get("usage"))
            .and_then(|v| v.as_f64());

        let credits_total = credits_data
            .and_then(|d| d.get("total_credits"))
            .and_then(|v| v.as_f64());
        let credits_usage = credits_data
            .and_then(|d| d.get("total_usage"))
            .and_then(|v| v.as_f64());

        let limit = key_limit.or(credits_total);
        let usage = key_usage.or(credits_usage);
        let remaining = key_remaining.or_else(|| match (limit, usage) {
            (Some(lim), Some(used)) => Some((lim - used).max(0.0)),
            _ => None,
        });

        Ok(OpenRouterAccountInfo {
            key_name: key_data
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .map(|v| v.to_string()),
            key_label: key_data
                .and_then(|d| d.get("label"))
                .and_then(|v| v.as_str())
                .map(|v| v.to_string()),
            limit,
            usage,
            remaining,
            is_free_tier: key_data
                .and_then(|d| d.get("is_free_tier"))
                .and_then(|v| v.as_bool()),
            rate_limit: key_data.and_then(|d| d.get("rate_limit")).cloned(),
        })
    }

    pub async fn fetch_quota_info(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<OpenRouterQuotaInfo, String> {
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        if api_key.is_empty() {
            return Err("OpenRouter API key is not configured".to_string());
        }

        let key_json = self.fetch_key_json(http_client, &api_key).await?;
        Ok(Self::quota_info_from_key_json(&key_json))
    }

    pub async fn check_api_key_health(
        &self,
        http_client: &reqwest::Client,
    ) -> Result<OpenRouterHealthInfo, String> {
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        if api_key.is_empty() {
            return Err("OpenRouter API key is not configured".to_string());
        }

        let key_json = self.fetch_key_json(http_client, &api_key).await?;

        Ok(OpenRouterHealthInfo {
            ok: true,
            key_name: key_json
                .get("data")
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .map(|v| v.to_string()),
            key_label: key_json
                .get("data")
                .and_then(|d| d.get("label"))
                .and_then(|v| v.as_str())
                .map(|v| v.to_string()),
            rate_limit: key_json
                .get("data")
                .and_then(|d| d.get("rate_limit"))
                .cloned(),
        })
    }

    fn runtime_extra_headers(&self) -> HashMap<String, String> {
        let mut extra_headers = HashMap::new();
        extra_headers.insert(
            OPENROUTER_APP_REFERER_HEADER.to_string(),
            OPENROUTER_APP_REFERER_VALUE.to_string(),
        );
        extra_headers.insert(
            OPENROUTER_APP_TITLE_HEADER.to_string(),
            OPENROUTER_APP_TITLE_VALUE.to_string(),
        );
        extra_headers.insert(
            OPENROUTER_APP_CATEGORIES_HEADER.to_string(),
            OPENROUTER_APP_CATEGORIES_VALUE.to_string(),
        );
        if let Some(fields) = &self.extra_body {
            if !fields.is_empty() {
                extra_headers.insert(
                    OPENROUTER_EXTRA_BODY_HEADER.to_string(),
                    serde_json::Value::Object(fields.clone()).to_string(),
                );
            }
        }
        extra_headers
    }
}

#[async_trait]
impl ProviderTrait for OpenRouterProvider {
    fn name(&self) -> &str {
        "openrouter"
    }

    /// Listings enable a model only by an entry with its exact id.
    fn exact_model_selection(&self) -> bool {
        true
    }

    fn display_name(&self) -> &str {
        "OpenRouter"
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
        None // OpenRouter has many models, use API instead
    }

    fn provider_schema(&self) -> &'static str {
        r#"
fields:
  api_key:
    f_type: string_long
    f_desc: "OpenRouter API key from openrouter.ai"
    f_placeholder: "sk-or-..."
    f_label: "API Key"
    smartlinks:
      - sl_label: "Get API Key"
        sl_goto: "https://openrouter.ai/keys"
  extra_body:
    f_type: string_long
    f_extra: true
    f_desc: "Advanced JSON object merged into every chat request body. Protected fields (model, messages, stream, tools, tool_choice) are rejected."
    f_label: "Extra Body"
description: |
  OpenRouter aggregator - access models from multiple providers.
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
        if let Some(enabled) = yaml.get("enabled").and_then(|v| v.as_bool()) {
            self.enabled = enabled;
        }
        parse_enabled_models(&yaml, &mut self.enabled_models);
        parse_custom_models(&yaml, &mut self.custom_models);
        if let Some(selected) = yaml.get("selected_providers").and_then(|v| v.as_mapping()) {
            self.selected_providers.clear();
            for (k, v) in selected {
                if let (Some(model), Some(provider)) = (k.as_str(), v.as_str()) {
                    if !provider.is_empty() {
                        self.selected_providers
                            .insert(model.to_string(), provider.to_string());
                    }
                }
            }
        }
        match yaml.get("extra_body") {
            None | Some(serde_yaml::Value::Null) => {
                self.extra_body = None;
            }
            Some(serde_yaml::Value::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    self.extra_body = None;
                } else {
                    let parsed: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
                        format!("openrouter extra_body must be a valid JSON object: {e}")
                    })?;
                    match parsed {
                        serde_json::Value::Object(map) => self.extra_body = Some(map),
                        _ => {
                            return Err(
                                "openrouter extra_body must be a JSON/YAML object".to_string()
                            )
                        }
                    }
                }
            }
            Some(other) => {
                let parsed = serde_json::to_value(other)
                    .map_err(|e| format!("openrouter extra_body conversion failed: {e}"))?;
                match parsed {
                    serde_json::Value::Object(map) => self.extra_body = Some(map),
                    _ => return Err("openrouter extra_body must be a JSON/YAML object".to_string()),
                }
            }
        }
        Ok(())
    }

    fn provider_settings_as_json(&self) -> serde_json::Value {
        let extra_body = self
            .extra_body
            .as_ref()
            .map(|fields| serde_json::Value::Object(fields.clone()));
        json!({
            "api_key": if self.api_key.is_empty() { "" } else { "***" },
            "enabled": self.enabled,
            "enabled_models": self.enabled_models,
            "custom_models": self.custom_models,
            "selected_providers": self.selected_providers,
            "extra_body": extra_body
        })
    }

    fn build_runtime(&self) -> Result<ProviderRuntime, String> {
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");

        Ok(ProviderRuntime {
            name: self.name().to_string(),
            display_name: self.display_name().to_string(),
            enabled: self.enabled && !api_key.is_empty() && !self.enabled_models.is_empty(),
            readonly: false,
            wire_format: self.default_wire_format(),
            chat_endpoint: "https://openrouter.ai/api/v1/chat/completions".to_string(),

            api_key,
            auth_token: String::new(),
            tokenizer_api_key: String::new(),
            extra_headers: self.runtime_extra_headers(),
            supports_cache_control: true,
            chat_models: Vec::new(),
        })
    }

    fn has_credentials(&self) -> bool {
        let key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        !key.is_empty()
    }

    fn model_source(&self) -> ModelSource {
        ModelSource::Api // OpenRouter has an API for models
    }

    fn enabled_models(&self) -> &[String] {
        &self.enabled_models
    }

    fn custom_models(&self) -> &HashMap<String, CustomModelConfig> {
        &self.custom_models
    }

    fn selected_providers(&self) -> &HashMap<String, String> {
        &self.selected_providers
    }

    fn set_model_enabled(&mut self, model_id: &str, enabled: bool) {
        set_model_enabled_impl(&mut self.enabled_models, model_id, enabled);
    }

    fn set_selected_provider(&mut self, model_id: &str, provider: Option<String>) {
        if let Some(provider_name) = provider.filter(|p| !p.is_empty()) {
            self.selected_providers
                .insert(model_id.to_string(), provider_name);
        } else {
            self.selected_providers.remove(model_id);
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
        let api_key = resolve_env_var(&self.api_key, "", "openrouter api_key");
        if api_key.is_empty() {
            return self.get_custom_models_only();
        }

        let response = match http_client
            .get(OPENROUTER_MODELS_URL)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!("OpenRouter: failed to fetch models: {}", e);
                return self.get_custom_models_only();
            }
        };

        if !response.status().is_success() {
            tracing::warn!(
                "OpenRouter: models endpoint returned status {}",
                response.status()
            );
            return self.get_custom_models_only();
        }

        let json: serde_json::Value = match response.json().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("OpenRouter: failed to parse models response: {}", e);
                return self.get_custom_models_only();
            }
        };

        let enabled_set: std::collections::HashSet<&str> =
            self.enabled_models.iter().map(|s| s.as_str()).collect();

        let mut models: Vec<AvailableModel> = json
            .get("data")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let model_id = m.get("id").and_then(|v| v.as_str())?;
                        let enabled = enabled_set.contains(model_id);
                        let selected_provider = self.selected_providers.get(model_id).cloned();
                        let resolved =
                            resolve_model_caps(model_caps, &format!("openrouter/{model_id}"))
                                .or_else(|| resolve_model_caps(model_caps, model_id));
                        Self::parse_openrouter_model(
                            m,
                            enabled,
                            selected_provider,
                            resolved.as_ref().map(|resolved| &resolved.caps),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        merge_custom_models(&mut models, &self.custom_models, &enabled_set);
        models.sort_by(|a, b| a.id.cmp(&b.id));
        models
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_info_uses_only_authenticated_key_fields() {
        let quota = OpenRouterProvider::quota_info_from_key_json(&json!({
            "data": {
                "limit": 100.0,
                "usage": 35.0,
                "limit_remaining": 65.0,
                "limit_reset": "monthly",
                "usage_daily": 5.0,
                "include_byok_in_limit": false,
                "effective_budget": {"scope":"member", "limit_usd":15.0,"spend_usd":2.0,"remaining_usd":13.0},
                "free_model_daily_requests": {"limit":50,"used":10,"remaining":40},
                "total_credits": 999.0,
                "total_usage": 998.0
            }
        }));

        assert_eq!(quota.limit, Some(100.0));
        assert_eq!(quota.usage, Some(35.0));
        assert_eq!(quota.limit_remaining, Some(65.0));
        assert_eq!(quota.limit_reset.as_deref(), Some("monthly"));
        assert_eq!(quota.usage_daily, Some(5.0));
        assert_eq!(quota.include_byok_in_limit, Some(false));
        assert_eq!(quota.effective_budget.unwrap().remaining, Some(13.0));
        assert_eq!(
            quota.free_model_daily_requests.unwrap().remaining,
            Some(40.0)
        );
    }

    #[test]
    fn extra_body_round_trips_through_settings_and_runtime() {
        let mut provider = OpenRouterProvider::default();
        provider
            .provider_settings_apply(
                serde_yaml::from_str(
                    r#"
extra_body: |
  {"provider": {"sort": "throughput"}, "usage": {"include": true}}
"#,
                )
                .unwrap(),
            )
            .unwrap();

        let settings = provider.provider_settings_as_json();
        assert_eq!(settings["extra_body"]["provider"]["sort"], "throughput");
        assert_eq!(settings["extra_body"]["usage"]["include"], true);

        let runtime = provider.build_runtime().unwrap();
        let raw = runtime
            .extra_headers
            .get(OPENROUTER_EXTRA_BODY_HEADER)
            .expect("extra body header must be set");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed["provider"]["sort"], json!("throughput"));
        assert_eq!(parsed["usage"]["include"], json!(true));
    }

    #[test]
    fn extra_body_yaml_mapping_and_clearing_work() {
        let mut provider = OpenRouterProvider::default();
        provider
            .provider_settings_apply(serde_yaml::from_str("extra_body:\n  top_k: 40\n").unwrap())
            .unwrap();
        assert_eq!(
            provider.extra_body.as_ref().unwrap().get("top_k"),
            Some(&json!(40))
        );

        provider
            .provider_settings_apply(serde_yaml::from_str("extra_body: null\n").unwrap())
            .unwrap();
        assert!(provider.extra_body.is_none());

        provider.enabled = true;
        provider.api_key = "sk-or-test".to_string();
        provider.enabled_models = vec!["m".to_string()];
        let runtime = provider.build_runtime().unwrap();
        assert!(!runtime
            .extra_headers
            .contains_key(OPENROUTER_EXTRA_BODY_HEADER));
    }

    #[test]
    fn extra_body_rejects_non_object_payloads() {
        let mut provider = OpenRouterProvider::default();
        let err = provider
            .provider_settings_apply(serde_yaml::from_str("extra_body: \"[1,2]\"\n").unwrap())
            .unwrap_err();
        assert!(err.contains("must be a JSON/YAML object") || err.contains("valid JSON object"));
    }

    #[test]
    fn selected_endpoint_input_list_overrides_model_architecture() {
        let model = json!({
            "id": "author/model", "context_length": 4096,
            "architecture": {"input_modalities": ["text", "image"]},
            "endpoints": [{"tag":"alpha", "input_modalities": ["text", "audio", "file"], "supported_parameters": ["tools"]}]
        });
        let parsed = OpenRouterProvider::parse_openrouter_model(&model, true, None, None).unwrap();
        assert!(parsed.supports_audio && parsed.supports_multimodality);
        assert!(!parsed.supports_vision && !parsed.supports_pdf && !parsed.supports_video);
    }

    #[test]
    fn ambiguous_endpoints_do_not_silently_supply_live_capabilities() {
        let model = json!({
            "id": "author/model",
            "context_length": 64_000,
            "endpoints": [
                {"tag": "alpha", "context_length": 1_000, "supported_parameters": ["tools"]},
                {"tag": "beta", "context_length": 2_000, "supported_parameters": ["vision"]}
            ]
        });

        let ambiguous =
            OpenRouterProvider::parse_openrouter_model(&model, false, None, None).unwrap();
        assert_eq!(ambiguous.n_ctx, 64_000);
        assert!(!ambiguous.supports_tools);
        assert!(!ambiguous.supports_multimodality);
        assert_eq!(ambiguous.provider_variants.len(), 2);

        let selected = OpenRouterProvider::parse_openrouter_model(
            &model,
            false,
            Some("alpha".to_string()),
            None,
        )
        .unwrap();
        assert_eq!(selected.n_ctx, 1_000);
        assert!(selected.supports_tools);
        assert_eq!(selected.selected_provider.as_deref(), Some("alpha"));
    }

    #[test]
    fn live_model_fields_override_catalog_while_absent_fields_survive() {
        let model = json!({
            "id": "author/model",
            "name": "Live name",
            "context_length": 8_192
        });
        let caps = ModelCapabilities {
            n_ctx: 4_096,
            supports_tools: true,
            supports_strict_tools: true,
            ..Default::default()
        };

        let parsed =
            OpenRouterProvider::parse_openrouter_model(&model, true, None, Some(&caps)).unwrap();
        assert_eq!(parsed.display_name.as_deref(), Some("Live name"));
        assert_eq!(parsed.n_ctx, 8_192);
        assert!(parsed.supports_tools);
        assert!(parsed.supports_strict_tools);
    }

    #[test]
    fn tools_do_not_imply_parallel_tool_calls() {
        let without_parallel = json!({
            "id": "author/model",
            "supported_parameters": ["tools"]
        });
        let parsed =
            OpenRouterProvider::parse_openrouter_model(&without_parallel, false, None, None)
                .unwrap();
        assert!(parsed.supports_tools);
        assert!(!parsed.supports_parallel_tools);

        let with_parallel = json!({
            "id": "author/model",
            "supported_parameters": ["tools", "parallel_tool_calls"]
        });
        let parsed =
            OpenRouterProvider::parse_openrouter_model(&with_parallel, false, None, None).unwrap();
        assert!(parsed.supports_parallel_tools);

        let absent_live_metadata = json!({"id": "author/model"});
        let caps = ModelCapabilities {
            supports_parallel_tools: true,
            ..Default::default()
        };
        let parsed = OpenRouterProvider::parse_openrouter_model(
            &absent_live_metadata,
            false,
            None,
            Some(&caps),
        )
        .unwrap();
        assert!(parsed.supports_parallel_tools);
    }
}
