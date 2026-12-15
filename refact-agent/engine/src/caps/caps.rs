use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::{stream, StreamExt};
use indexmap::IndexMap;
use tracing::{info, warn};

use crate::global_context::GlobalContext;
use crate::caps::providers::{
    add_models_to_caps, post_process_provider, read_providers_d, resolve_provider_api_key,
    CapsProvider,
};
use refact_core::provider_types::{
    CredentialSpec, ImageTokenMode, ModelTypeDefaults, ProjectModelDefaults, ProviderDefaults,
    is_legacy_refact_model, project_model_defaults_path,
};
use crate::caps::model_caps::{get_model_caps, resolve_model_caps, ModelCapabilities};
use refact_core::provider_types::AvailableModel;

const PROVIDER_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
const PROVIDER_MODEL_DISCOVERY_CONCURRENCY: usize = 4;
pub(crate) const MODEL_BASE_PROVIDER_HEADER: &str = "x-refact-internal-base-provider";

fn resolve_image_token_mode(configured: ImageTokenMode, wire_format: WireFormat) -> ImageTokenMode {
    if configured != ImageTokenMode::Provider {
        return configured;
    }
    match wire_format {
        WireFormat::AnthropicMessages => ImageTokenMode::Detail,
        WireFormat::OpenaiChatCompletions | WireFormat::OpenaiResponses => ImageTokenMode::Tile,
        WireFormat::OllamaNative => ImageTokenMode::Provider,
        WireFormat::GoogleCloudCode => ImageTokenMode::Provider,
    }
}

pub use refact_core::llm_types::{BaseModelRecord, HasBaseModelRecord, WireFormat, default_true};

pub use refact_caps_core::model_records::{
    CapsMetadata, ChatModelRecord, DefaultModels, default_chat_scratchpad,
    default_hf_tokenizer_template, normalize_string,
};

pub use refact_caps_core::code_assistant_caps::{CodeAssistantCaps, DiscoveredModels};

fn resolve_model_caps_for_provider_model(
    model_caps: &HashMap<String, ModelCapabilities>,
    model_id: &str,
) -> Option<crate::caps::model_caps::ResolvedCaps> {
    resolve_model_caps_for_provider_model_with_bases(model_caps, model_id, &[])
}

fn resolve_model_caps_for_provider_model_with_bases(
    model_caps: &HashMap<String, ModelCapabilities>,
    model_id: &str,
    base_provider_names: &[String],
) -> Option<crate::caps::model_caps::ResolvedCaps> {
    if let Some(resolved) = resolve_model_caps(model_caps, model_id) {
        return Some(resolved);
    }

    let Some((provider_name, bare_model_id)) = model_id.split_once('/') else {
        return None;
    };

    let mut aliases = model_caps_provider_aliases(provider_name);
    for base_provider_name in base_provider_names {
        aliases.extend(model_caps_provider_aliases(base_provider_name));
    }
    aliases.sort();
    aliases.dedup();

    for provider_alias in aliases {
        let qualified = format!("{provider_alias}/{bare_model_id}");
        if let Some(resolved) = resolve_model_caps(model_caps, &qualified) {
            return Some(resolved);
        }
    }

    None
}

fn model_caps_provider_aliases(provider_name: &str) -> Vec<String> {
    let mut aliases = vec![provider_name.replace('_', "-")];
    for suffix in ["_responses", "-responses"] {
        if let Some(stripped) = provider_name.strip_suffix(suffix) {
            aliases.push(stripped.to_string());
            aliases.push(stripped.replace('_', "-"));
        }
    }
    if provider_name == "google_gemini" {
        aliases.push("google".to_string());
    }
    aliases.sort();
    aliases.dedup();
    aliases
}

/// The id a model's provider lists, selects and authorizes it by: the listed id, kept as
/// the record's name. The chat id adds the instance only when the listed id does not
/// already start with it, so for `openrouter/auto` on instance `openrouter` the id after
/// the instance (`auto`) is not the model's own id.
pub(crate) fn provider_model_id(model: &BaseModelRecord) -> &str {
    if model.name.is_empty() {
        model.id.split_once('/').map_or("", |(_, model)| model)
    } else {
        &model.name
    }
}

/// Build ChatModelRecord from an AvailableModel and provider runtime info
fn build_chat_model_record(
    provider_name: &str,
    base_provider_names: &[String],
    model: &AvailableModel,
    model_caps: &HashMap<String, ModelCapabilities>,
    runtime_wire_format: WireFormat,
    runtime_endpoint: &str,
    runtime_api_key: &str,
    runtime_auth_token: &str,
    runtime_tokenizer_api_key: &str,
    runtime_extra_headers: &HashMap<String, String>,
    runtime_credential: Option<&CredentialSpec>,
    runtime_supports_cache_control: bool,
) -> ChatModelRecord {
    let prefix = format!("{}/", provider_name);
    let model_id = if model.id.starts_with(&prefix) {
        model.id.clone()
    } else {
        format!("{}/{}", provider_name, model.id)
    };

    let resolved_caps = if provider_name == "vllm" {
        model
            .base_model
            .as_deref()
            .map(str::trim)
            .filter(|base_model| !base_model.is_empty())
            .and_then(|base_model| resolve_model_caps(model_caps, base_model))
    } else {
        None
    }
    .or_else(|| {
        resolve_model_caps_for_provider_model_with_bases(model_caps, &model_id, base_provider_names)
    })
    .or_else(|| {
        if model_id.starts_with("openrouter/") {
            None
        } else {
            resolve_model_caps(model_caps, &model.id)
        }
    });

    let (
        n_ctx,
        supports_tools,
        reasoning_effort_options,
        supports_thinking_budget,
        supports_adaptive_thinking_budget,
        tokenizer,
        supports_clicks,
        max_output_tokens,
        supports_parallel_tools,
        supports_strict_tools,
    ) = if !model.live_fields.is_empty() {
        (
            model.n_ctx,
            model.supports_tools,
            model.reasoning_effort_options.clone(),
            model.supports_thinking_budget,
            model.supports_adaptive_thinking_budget,
            model.tokenizer.clone().unwrap_or_default(),
            model.supports_clicks,
            model.max_output_tokens,
            model.supports_parallel_tools,
            model.supports_strict_tools,
        )
    } else if let Some(ref resolved) = resolved_caps {
        let caps = &resolved.caps;
        if model.is_custom {
            let clamped_n_ctx = if caps.n_ctx > 0 {
                model.n_ctx.min(caps.n_ctx)
            } else {
                model.n_ctx
            };
            let clamped_max_output = model.max_output_tokens.map(|v| {
                if caps.max_output_tokens > 0 {
                    v.min(caps.max_output_tokens)
                } else {
                    v
                }
            });
            let tok = model
                .tokenizer
                .clone()
                .unwrap_or_else(|| caps.tokenizer.clone());
            (
                clamped_n_ctx,
                model.supports_tools,
                model.reasoning_effort_options.clone(),
                model.supports_thinking_budget,
                model.supports_adaptive_thinking_budget,
                tok,
                caps.supports_clicks,
                clamped_max_output,
                model.supports_parallel_tools,
                model.supports_strict_tools,
            )
        } else {
            let effective_n_ctx = if model.n_ctx > 0 && caps.n_ctx > 0 {
                model.n_ctx.min(caps.n_ctx)
            } else if caps.n_ctx > 0 {
                caps.n_ctx
            } else {
                model.n_ctx
            };
            let effective_max_output = if caps.max_output_tokens > 0 {
                model
                    .max_output_tokens
                    .map(|v| v.min(caps.max_output_tokens))
                    .or(Some(caps.max_output_tokens))
            } else {
                model.max_output_tokens
            };
            (
                effective_n_ctx,
                caps.supports_tools,
                caps.reasoning_effort_options.clone(),
                caps.supports_thinking_budget,
                caps.supports_adaptive_thinking_budget,
                model
                    .tokenizer
                    .clone()
                    .unwrap_or_else(|| caps.tokenizer.clone()),
                caps.supports_clicks,
                effective_max_output,
                caps.supports_parallel_tools,
                caps.supports_strict_tools,
            )
        }
    } else {
        // No registry entry for this model: trust whatever the provider reported.
        // supports_clicks defaults to false because click support is a UI-level
        // capability that no local provider currently reports.
        (
            model.n_ctx,
            model.supports_tools,
            model.reasoning_effort_options.clone(),
            model.supports_thinking_budget,
            model.supports_adaptive_thinking_budget,
            model.tokenizer.clone().unwrap_or_default(),
            false,
            model.max_output_tokens,
            model.supports_parallel_tools,
            model.supports_strict_tools,
        )
    };

    let supports_agent = supports_tools;
    let supports_cache_control = if model.live_fields.is_empty() {
        model.supports_cache_control
            || resolved_caps
                .as_ref()
                .is_some_and(|resolved| resolved.caps.supports_cache_control)
    } else {
        model.supports_cache_control
    };
    let effective_wire_format = model.wire_format_override.unwrap_or(runtime_wire_format);
    let effective_endpoint = model
        .endpoint_override
        .as_deref()
        .unwrap_or(runtime_endpoint);
    let endpoint = effective_endpoint.replace("$MODEL", &model.id);

    let endpoint_style = match effective_wire_format {
        WireFormat::AnthropicMessages => "anthropic",
        _ => "openai",
    }
    .to_string();
    let tokenizer = if tokenizer.trim().is_empty() {
        base_provider_names
            .iter()
            .find_map(|base_provider| {
                refact_core::model_caps::predefined_cloud_tokenizer_for_model(
                    base_provider,
                    &model_id,
                )
            })
            .or_else(|| {
                refact_core::model_caps::predefined_cloud_tokenizer_for_model(
                    provider_name,
                    &model_id,
                )
            })
            .unwrap_or("fake")
            .to_string()
    } else {
        refact_core::model_caps::normalize_tokenizer_or_default(
            provider_name,
            &model_id,
            &tokenizer,
        )
    };

    let mut extra_headers = runtime_extra_headers.clone();
    if let Some(base_provider) = base_provider_names.first() {
        extra_headers.insert(
            MODEL_BASE_PROVIDER_HEADER.to_string(),
            base_provider.clone(),
        );
    }

    let image_token_mode = resolve_image_token_mode(model.image_token_mode, effective_wire_format);

    let mut record = ChatModelRecord {
        base: BaseModelRecord {
            n_ctx,
            name: model.id.clone(),
            id: model_id,
            display_name: model
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
            endpoint,
            endpoint_style,
            wire_format: effective_wire_format,
            api_key: runtime_api_key.to_string(),
            credential: runtime_credential.cloned(),
            provider_caps_revision: None,
            provider_model_authority: None,
            auth_token: runtime_auth_token.to_string(),
            tokenizer_api_key: runtime_tokenizer_api_key.to_string(),
            extra_headers,
            similar_models: Vec::new(),
            tokenizer,
            enabled: model.enabled,
            experimental: false,
            supports_max_completion_tokens: if model.live_fields.is_empty() {
                resolved_caps
                    .as_ref()
                    .map(|r| r.caps.supports_max_completion_tokens)
                    .unwrap_or(false)
            } else {
                model.supports_max_completion_tokens
            },
            eof_is_done: false,
            supports_web_search: if model.live_fields.is_empty() {
                resolved_caps
                    .as_ref()
                    .map(|r| r.caps.supports_web_search)
                    .unwrap_or(false)
            } else {
                model.supports_web_search
            },
            supports_cache_control: runtime_supports_cache_control && supports_cache_control,
            image_max_side_px: model.image_max_side_px,
            image_preferred_side_px: model.image_preferred_side_px,
            image_token_mode,
            removable: model.is_custom,
            user_configured: model.is_custom,
        },
        scratchpad: String::new(),
        scratchpad_patch: serde_json::Value::Null,
        supports_tools,
        supports_multimodality: model.supports_multimodality,
        supports_vision: model.supports_vision,
        supports_audio: model.supports_audio,
        supports_video: model.supports_video,
        supports_pdf: model.supports_pdf,
        supports_file_upload: false,
        supports_clicks,
        supports_agent,
        reasoning_effort_options,
        supports_thinking_budget,
        supports_adaptive_thinking_budget,
        max_thinking_tokens: if model.live_fields.is_empty() {
            resolved_caps
                .as_ref()
                .and_then(|r| r.caps.max_thinking_tokens)
        } else {
            model.max_thinking_tokens
        },
        default_temperature: if model.live_fields.is_empty() {
            resolved_caps
                .as_ref()
                .and_then(|r| r.caps.default_temperature)
        } else {
            model.default_temperature
        },
        default_frequency_penalty: None,
        default_max_tokens: if model.live_fields.is_empty() {
            resolved_caps
                .as_ref()
                .and_then(|r| r.caps.default_max_tokens)
        } else {
            model.default_max_tokens
        },
        max_output_tokens,
        supports_parallel_tools,
        supports_strict_tools: if model.live_fields.is_empty() {
            resolved_caps
                .as_ref()
                .map(|r| {
                    if model.is_custom {
                        supports_strict_tools
                    } else {
                        r.caps.supports_strict_tools
                    }
                })
                .unwrap_or(supports_strict_tools)
        } else {
            model.supports_strict_tools
        },
        supports_temperature: if model.live_fields.is_empty() {
            resolved_caps
                .as_ref()
                .map(|r| r.caps.supports_temperature)
                .unwrap_or(true)
        } else {
            model.supports_temperature
        },
        pricing: model.pricing.clone(),
        available_providers: model.available_providers.clone(),
        selected_provider: model.selected_provider.clone(),
        live_fields: model.live_fields.clone(),
    };
    if let Some(resolved) = &resolved_caps {
        apply_registry_modalities(&mut record, &resolved.caps);
    }
    record.supports_file_upload = crate::chat::supports_image_file_upload(&record.base);
    record
}

struct DiscoveredProvider {
    index: usize,
    provider: Box<dyn crate::providers::traits::ProviderTrait>,
    runtime: crate::providers::traits::ProviderRuntime,
    base_provider_names: Vec<String>,
    models: Vec<AvailableModel>,
    /// Discovery did not answer in time; `models` is the catalog fallback.
    timed_out: bool,
}

#[cfg(test)]
tokio::task_local! {
    /// Test-only discovery outcomes by provider, with the discovery timeout to apply:
    /// `None` never answers, `Some` answers at once.
    pub(crate) static DISCOVERY_FIXTURE: (HashMap<String, Option<Vec<AvailableModel>>>, Duration);
}

fn discover_provider(
    index: usize,
    provider: Box<dyn crate::providers::traits::ProviderTrait>,
    runtime: crate::providers::traits::ProviderRuntime,
    base_provider_names: Vec<String>,
    http_client: reqwest::Client,
    model_caps: Arc<HashMap<String, ModelCapabilities>>,
) -> futures::future::BoxFuture<'static, DiscoveredProvider> {
    Box::pin(async move {
        #[cfg(test)]
        let fixture = DISCOVERY_FIXTURE
            .try_with(|(fixture, timeout)| {
                fixture
                    .get(provider.name())
                    .cloned()
                    .map(|answer| (answer, *timeout))
            })
            .ok()
            .flatten();
        #[cfg(not(test))]
        let fixture: Option<(Option<Vec<AvailableModel>>, Duration)> = None;
        let limit = fixture
            .as_ref()
            .map_or(PROVIDER_MODEL_DISCOVERY_TIMEOUT, |(_, limit)| *limit);
        let fetch = async {
            match fixture {
                Some((Some(models), _)) => models,
                Some((None, _)) => std::future::pending().await,
                None => {
                    provider
                        .fetch_available_models(&http_client, &model_caps)
                        .await
                }
            }
        };
        let (models, timed_out) = match tokio::time::timeout(limit, fetch).await {
            Ok(models) => (models, false),
            Err(_) => {
                warn!(
                    "Timed out fetching available models for provider '{}'; using model_caps fallback",
                    provider.name()
                );
                (provider.get_available_models_from_caps(&model_caps), true)
            }
        };
        DiscoveredProvider {
            index,
            provider,
            runtime,
            base_provider_names,
            models,
            timed_out,
        }
    })
}

fn discovery_base_provider_names(
    provider: &dyn crate::providers::traits::ProviderTrait,
    runtime: &crate::providers::traits::ProviderRuntime,
) -> Vec<String> {
    let mut base_provider_names = vec![provider.base_provider_name().to_string()];
    if runtime.name != provider.name() {
        base_provider_names.push(provider.name().to_string());
    }
    base_provider_names.sort();
    base_provider_names.dedup();
    base_provider_names
}

fn discover_provider_models(
    providers: Vec<Box<dyn crate::providers::traits::ProviderTrait>>,
    http_client: reqwest::Client,
    model_caps: Arc<HashMap<String, ModelCapabilities>>,
) -> futures::future::BoxFuture<'static, Vec<DiscoveredProvider>> {
    Box::pin(async move {
        let mut enabled_providers = Vec::new();
        for provider in providers {
            let runtime = match provider.build_runtime() {
                Ok(r) => r,
                Err(e) => {
                    warn!(
                        "Failed to build runtime for provider '{}': {}",
                        provider.name(),
                        e
                    );
                    continue;
                }
            };

            if !runtime.enabled {
                continue;
            }

            let base_provider_names = discovery_base_provider_names(provider.as_ref(), &runtime);
            enabled_providers.push((provider, runtime, base_provider_names));
        }

        let mut discoveries = Vec::with_capacity(enabled_providers.len());
        for (index, (provider, runtime, base_provider_names)) in
            enabled_providers.into_iter().enumerate()
        {
            discoveries.push(discover_provider(
                index,
                provider,
                runtime,
                base_provider_names,
                http_client.clone(),
                model_caps.clone(),
            ));
        }
        let mut discovered = stream::iter(discoveries)
            .buffer_unordered(PROVIDER_MODEL_DISCOVERY_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        discovered.sort_by_key(|provider| provider.index);
        discovered
    })
}

type ReusableProviderCaps<'a> = (&'a CodeAssistantCaps, &'a HashMap<String, u64>);

async fn populate_chat_models_from_providers(
    caps: &mut CodeAssistantCaps,
    gcx: Arc<GlobalContext>,
    reuse: Option<ReusableProviderCaps<'_>>,
) {
    let (providers, providers_snapshot, auth_epochs) = {
        let registry = gcx.providers.read().await;
        let mut providers = Vec::new();
        let mut snapshot = Vec::new();
        let mut auth_epochs = HashMap::new();
        for (id, provider) in registry.iter() {
            let unchanged = reuse.is_some_and(|(_, revisions)| {
                // A model-selection edit changes the inventory but not every model's send pin.
                revisions
                    .get(id)
                    .is_some_and(|revision| registry.instance_revisions().get(id) == Some(revision))
            });
            providers.push((id.to_owned(), unchanged));
            if unchanged {
                continue;
            }
            snapshot.push(provider.clone_box());
            if matches!(
                provider.base_provider_name(),
                "openai_codex" | "claude_code" | "xai_oauth" | "google_antigravity"
            ) {
                if let Some(epoch) = registry.auth_epoch(id) {
                    auth_epochs.insert(id.to_owned(), epoch);
                }
            }
        }
        (providers, snapshot, auth_epochs)
    };
    let mut discovered: HashMap<_, _> = discover_provider_models(
        providers_snapshot,
        gcx.http_client.clone(),
        caps.model_caps.clone(),
    )
    .await
    .into_iter()
    .map(|provider| (provider.provider.name().to_owned(), provider))
    .collect();
    let previous = gcx.client_state_refresh.discovery();
    let mut previous_models: HashMap<&str, Vec<_>> = HashMap::new();
    if let Some((previous, _)) = reuse {
        for (id, record) in &previous.chat_models {
            if let Some((provider, _)) = id.split_once('/') {
                previous_models
                    .entry(provider)
                    .or_default()
                    .push((id, record));
            }
        }
    }
    for (id, unchanged) in providers {
        if unchanged {
            if let Some((previous, _)) = reuse {
                // Keep the exact listed ids and their discovery authorities alongside the public records.
                if let Some(metadata) = previous.discovered_models.get(&id) {
                    caps.discovered_models.insert(id.clone(), metadata.clone());
                }
                if let Some(names) = previous.provider_base_names.get(&id) {
                    caps.provider_base_names.insert(id.clone(), names.clone());
                }
            }
            if let Some(models) = previous_models.remove(id.as_str()) {
                caps.chat_models.extend(
                    models
                        .into_iter()
                        .map(|(id, record)| (id.clone(), record.clone())),
                );
            }
        } else if let Some(mut provider) = discovered.remove(&id) {
            let auth_epoch = auth_epochs.get(provider.provider.name()).copied();
            // Discovery that did not answer withdraws nothing: what the last discovery found
            // stays while the provider's identity, account and each model's authority are
            // unchanged, as for local projections.
            let reused = previous
                .as_ref()
                .filter(|_| provider.timed_out)
                .and_then(|previous| {
                    previous.reusable_models(provider.provider.as_ref(), auth_epoch)
                });
            if let Some(reused) = reused {
                provider
                    .models
                    .retain(|model| reused.iter().all(|kept| kept.id != model.id));
                provider.models.splice(0..0, reused);
            }
            if let Some(epoch) = auth_epoch {
                provider.runtime.extra_headers.insert(
                    crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.to_owned(),
                    epoch.to_string(),
                );
            }
            let models = discovered_model_metadata(
                provider.provider.as_ref(),
                auth_epoch,
                provider.models.clone(),
            );
            caps.discovered_models
                .insert(provider.provider.name().to_owned(), Arc::new(models));
            add_discovered_chat_models(caps, std::iter::once(provider));
        }
    }
}

pub(crate) fn discovered_model_metadata(
    provider: &dyn crate::providers::traits::ProviderTrait,
    auth_epoch: Option<u64>,
    models: Vec<AvailableModel>,
) -> DiscoveredModels {
    let model_authorities = refact_providers::SettingsAuthority::new(provider)
        .map(|settings| {
            models
                .iter()
                .filter(|model| model.enabled)
                .map(|model| {
                    (
                        model.id.clone(),
                        settings.model(provider, &model.id).digest(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    DiscoveredModels {
        auth_epoch,
        models,
        model_authorities,
    }
}

fn add_discovered_chat_models(
    caps: &mut CodeAssistantCaps,
    discovered: impl IntoIterator<Item = DiscoveredProvider>,
) {
    let model_caps = &*caps.model_caps;

    for DiscoveredProvider {
        provider,
        runtime,
        base_provider_names,
        models: available_models,
        ..
    } in discovered
    {
        let runtime_credential = provider.credential();

        for model in available_models {
            if !model.enabled {
                continue;
            }

            let chat_record = build_chat_model_record(
                &runtime.name,
                &base_provider_names,
                &model,
                model_caps,
                runtime.wire_format,
                &runtime.chat_endpoint,
                &runtime.api_key,
                &runtime.auth_token,
                &runtime.tokenizer_api_key,
                &runtime.extra_headers,
                runtime_credential,
                runtime.supports_cache_control,
            );

            let model_id = chat_record.base.id.clone();

            let map = caps
                .provider_base_names
                .entry(runtime.name.clone())
                .or_default();
            map.extend(base_provider_names.iter().cloned());
            map.sort();
            map.dedup();

            caps.chat_models.insert(model_id, Arc::new(chat_record));
        }
    }

    // Chat default model slots are intentionally not auto-filled. The Default Models UI can
    // leave each slot unset, and tools that require a model type report a setup error instead
    // of silently falling back to another model type.
}

fn resolve_user_default_chat_model(
    model: &str,
    chat_models: &IndexMap<String, Arc<ChatModelRecord>>,
) -> Option<String> {
    if model.is_empty() {
        return None;
    }
    if chat_models.contains_key(model) {
        return Some(model.to_string());
    }
    if !model.contains('/') {
        for key in chat_models.keys() {
            if let Some(name) = key.split('/').last() {
                if name == model {
                    return Some(key.clone());
                }
            }
        }
    }
    None
}

fn apply_user_default_chat_model(
    target: &mut String,
    defaults: &ModelTypeDefaults,
    label: &str,
    chat_models: &IndexMap<String, Arc<ChatModelRecord>>,
) {
    let Some(model) = defaults.model.as_deref() else {
        return;
    };

    let model = model.trim();
    if model.is_empty() {
        target.clear();
        return;
    }

    if is_legacy_refact_model(model) {
        warn!(
            "Legacy Refact Cloud {} default '{}' was reset to none",
            label, model
        );
        target.clear();
        return;
    }

    match resolve_user_default_chat_model(model, chat_models) {
        Some(resolved) => *target = resolved,
        None => {
            warn!(
                "User default {} model '{}' not found in available models; keeping configured value for setup diagnostics",
                label, model
            );
            *target = model.to_string();
        }
    }
}

fn clear_legacy_refact_chat_defaults(caps: &mut CodeAssistantCaps) {
    let defaults = &mut caps.defaults;
    clear_legacy_refact_chat_default("chat", &mut defaults.chat_default_model);
    clear_legacy_refact_chat_default("chat 2", &mut defaults.chat_model_2);
    clear_legacy_refact_chat_default("task planner agent", &mut defaults.task_planner_agent_model);
    clear_legacy_refact_chat_default("light", &mut defaults.chat_light_model);
    clear_legacy_refact_chat_default("thinking", &mut defaults.chat_thinking_model);
    clear_legacy_refact_chat_default("buddy", &mut defaults.chat_buddy_model);
}

fn clear_legacy_refact_chat_default(label: &str, value: &mut String) {
    if is_legacy_refact_model(value) {
        warn!(
            "Legacy Refact Cloud {} default '{}' was reset to none",
            label, value
        );
        value.clear();
    }
}

fn remove_legacy_refact_models_from_caps(caps: &mut CodeAssistantCaps) {
    caps.chat_models.retain(|model_id, _| {
        let keep = !is_legacy_refact_model(model_id);
        if !keep {
            warn!(
                "Legacy Refact Cloud chat model '{}' was removed from caps",
                model_id
            );
        }
        keep
    });

    clear_legacy_refact_chat_defaults(caps);
}

async fn take_models_dev_startup_refresh_flag(gcx: Arc<GlobalContext>) -> bool {
    let caps_state = gcx.caps_state.clone();
    let mut caps_state = caps_state.write().await;
    if caps_state.models_dev_startup_refresh_attempted {
        false
    } else {
        caps_state.models_dev_startup_refresh_attempted = true;
        true
    }
}

pub async fn project_model_defaults_state(
    gcx: Arc<GlobalContext>,
) -> (Option<std::path::PathBuf>, u64) {
    let project_root = crate::files_correction::get_project_dirs(gcx)
        .await
        .into_iter()
        .next();
    let Some(root) = project_root.as_deref() else {
        return (None, 0);
    };
    let mtime = tokio::fs::metadata(project_model_defaults_path(root))
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    (project_root, mtime)
}

pub(crate) async fn load_caps(
    gcx: Arc<GlobalContext>,
    reuse: Option<ReusableProviderCaps<'_>>,
) -> Result<(Arc<CodeAssistantCaps>, RootNeutralDefaults, ProjectDefaults), String> {
    let (config_dir, cmdline_api_key) = (gcx.config_dir.clone(), String::new());

    let mut caps = CodeAssistantCaps::default();
    let server_providers = Vec::new();

    let (mut providers, error_log): (Vec<CapsProvider>, Vec<_>) =
        read_providers_d(server_providers, &config_dir).await;
    providers.retain(|p| p.enabled);
    for e in error_log {
        tracing::error!("{e}");
    }
    for provider in &mut providers {
        post_process_provider(provider, false);
        provider.api_key = resolve_provider_api_key(&provider, &cmdline_api_key);
        if !provider.base_provider.is_empty() && provider.base_provider != provider.name {
            caps.provider_base_names
                .entry(provider.name.clone())
                .or_default()
                .push(provider.base_provider.clone());
        }
    }

    caps.model_caps = if let Some((previous, _)) = reuse {
        previous.model_caps.clone()
    } else {
        let force_models_dev_refresh = take_models_dev_startup_refresh_flag(gcx.clone()).await;
        if force_models_dev_refresh {
            info!("Refreshing models.dev catalog on engine startup");
        }
        Arc::new(get_model_caps(gcx.clone(), force_models_dev_refresh).await.map_err(|e| {
            format!("Failed to load models.dev capabilities. Check the bundled snapshot or runtime cache: {e}")
        })?)
    };

    // Clear chat models from legacy CapsProviders that have a new ProviderTrait implementation.
    // The new system (populate_chat_models_from_providers) is the sole source of truth for
    // chat models — it respects enabled_models selection. Legacy running_models from YAML
    // templates would otherwise bypass model selection, showing all template models.
    {
        let registry = gcx.providers.read().await;
        for p in &mut providers {
            if registry.get(&p.name).is_some() {
                p.chat_models.clear();
            }
        }
    }

    add_models_to_caps(&mut caps, providers);
    populate_chat_models_from_providers(&mut caps, gcx.clone(), reuse).await;
    apply_model_caps_to_all_chat_models(&mut caps);
    remove_legacy_refact_models_from_caps(&mut caps);

    let project_root = crate::files_correction::get_project_dirs(gcx.clone())
        .await
        .into_iter()
        .next();

    let user_defaults = ProviderDefaults::load(&config_dir)
        .await
        .unwrap_or_else(|error| {
            warn!("Failed to load user defaults from providers.d/defaults.yaml: {error}");
            ProviderDefaults::default()
        });
    let global_defaults = RootNeutralDefaults::new(&caps, user_defaults, false);
    let project = ProjectDefaults::load(project_root).await;
    global_defaults.apply(&mut caps, &project.overrides);
    validate_default_models(&caps)?;
    Ok((Arc::new(caps), global_defaults, project))
}

#[derive(Clone, Default)]
pub(crate) struct ProjectDefaults {
    pub(crate) root: Option<std::path::PathBuf>,
    pub(crate) overrides: ProjectModelDefaults,
}

impl ProjectDefaults {
    pub(crate) async fn load(root: Option<std::path::PathBuf>) -> Self {
        let overrides = load_project_defaults(root.as_deref()).await;
        Self {
            root,
            overrides,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RootNeutralDefaults {
    models: DefaultModels,
    user: ProviderDefaults,
    discovery_pending: bool,
}

impl RootNeutralDefaults {
    pub(crate) fn new(
        caps: &CodeAssistantCaps,
        user: ProviderDefaults,
        discovery_pending: bool,
    ) -> Self {
        Self {
            models: caps.defaults.clone(),
            user,
            discovery_pending,
        }
    }

    pub(crate) fn apply(&self, caps: &mut CodeAssistantCaps, project: &ProjectModelDefaults) {
        caps.defaults = self.models.clone();
        let mut user = self.user.clone();
        user.apply_project_overrides(project);
        apply_model_defaults(caps, user);
        if self.discovery_pending {
            // A bare ID must not bind to the wrong provider before discovery completes.
            let user = &caps.user_defaults;
            for (resolved, configured) in [
                (&mut caps.defaults.chat_default_model, &user.chat),
                (&mut caps.defaults.chat_model_2, &user.chat_model_2),
                (
                    &mut caps.defaults.task_planner_agent_model,
                    &user.task_planner_agent_model,
                ),
                (&mut caps.defaults.chat_light_model, &user.chat_light),
                (&mut caps.defaults.chat_thinking_model, &user.chat_thinking),
                (&mut caps.defaults.chat_buddy_model, &user.chat_buddy),
            ] {
                if configured
                    .model
                    .as_ref()
                    .is_some_and(|model| !model.contains('/'))
                {
                    resolved.clear();
                }
            }
        }
    }
}

pub(crate) async fn load_project_defaults(root: Option<&std::path::Path>) -> ProjectModelDefaults {
    let Some(root) = root else {
        return ProjectModelDefaults::default();
    };
    let root = root.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        use std::io::{self, Read};
        let path = project_model_defaults_path(&root);
        let target = match dunce::canonicalize(path) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ProjectModelDefaults::default());
            }
            Err(error) => return Err(error),
        };
        if !std::fs::symlink_metadata(&target)?.is_file() {
            return Ok(ProjectModelDefaults::default());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        let file = options.open(target)?;
        if !file.metadata()?.is_file() {
            return Ok(ProjectModelDefaults::default());
        }
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let mut content = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut content)?;
        if content.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("model defaults exceed the size limit"));
        }
        let mut parsed: ProjectModelDefaults = serde_yaml::from_slice(&content)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        parsed.normalize();
        Ok(parsed)
    });
    match read.await {
        Ok(Ok(defaults)) => defaults,
        Ok(Err(error)) => {
            warn!("Failed to load project model defaults: {error}");
            ProjectModelDefaults::default()
        }
        Err(error) => {
            warn!("Project model defaults reader failed: {error}");
            ProjectModelDefaults::default()
        }
    }
}

fn apply_model_defaults(caps: &mut CodeAssistantCaps, user_defaults: ProviderDefaults) {
    apply_user_default_chat_model(
        &mut caps.defaults.chat_default_model,
        &user_defaults.chat,
        "chat",
        &caps.chat_models,
    );
    apply_user_default_chat_model(
        &mut caps.defaults.chat_model_2,
        &user_defaults.chat_model_2,
        "chat 2",
        &caps.chat_models,
    );
    apply_user_default_chat_model(
        &mut caps.defaults.task_planner_agent_model,
        &user_defaults.task_planner_agent_model,
        "task planner agent",
        &caps.chat_models,
    );
    apply_user_default_chat_model(
        &mut caps.defaults.chat_light_model,
        &user_defaults.chat_light,
        "light",
        &caps.chat_models,
    );
    apply_user_default_chat_model(
        &mut caps.defaults.chat_buddy_model,
        &user_defaults.chat_buddy,
        "buddy",
        &caps.chat_models,
    );
    caps.defaults.chat_memory_model = user_defaults
        .chat_memory
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| caps.chat_models.contains_key(*model))
        .unwrap_or_default()
        .to_owned();
    apply_user_default_chat_model(
        &mut caps.defaults.chat_thinking_model,
        &user_defaults.chat_thinking,
        "thinking",
        &caps.chat_models,
    );
    caps.user_defaults = user_defaults;
}

pub(crate) async fn project_local_caps(
    gcx: Arc<GlobalContext>,
    providers: Vec<(
        Box<dyn crate::providers::traits::ProviderTrait>,
        Option<u64>,
    )>,
    discovery: Option<Arc<crate::global_context::Discovery>>,
    defaults: ProviderDefaults,
) -> Result<
    (
        CodeAssistantCaps,
        Vec<String>,
        RootNeutralDefaults,
        ProjectDefaults,
    ),
    String,
> {
    use refact_core::provider_types::ModelSource;

    let mut caps = CodeAssistantCaps::default();
    let mut pending = Vec::new();
    if let Some(discovery) = &discovery {
        caps.model_caps = discovery.caps.model_caps.clone();
        caps.metadata = discovery.caps.metadata.clone();
        caps.caps_version = discovery.caps.caps_version;
    } else {
        caps.model_caps = Arc::new(get_model_caps(gcx.clone(), false).await?);
    }
    let mut local = Vec::new();
    // `auth_epoch` belongs to the provider state each provider was copied from, so every
    // record below is built and stamped under one account.
    for (provider, auth_epoch) in providers {
        let Ok(mut runtime) = provider.build_runtime() else {
            continue;
        };
        if !runtime.enabled {
            continue;
        }
        if let Some(epoch) = auth_epoch {
            runtime.extra_headers.insert(
                crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.to_owned(),
                epoch.to_string(),
            );
        }
        let reused = discovery
            .as_ref()
            .and_then(|discovery| discovery.reusable_models(provider.as_ref(), auth_epoch));
        if reused.is_none()
            && matches!(
                provider.model_source(),
                ModelSource::Api | ModelSource::Local
            )
        {
            pending.push(provider.name().to_owned());
        }
        let models = provider
            .get_available_models_from_caps(&caps.model_caps)
            .into_iter()
            .filter(|model| {
                reused
                    .as_ref()
                    .is_none_or(|reused| reused.iter().all(|kept| kept.id != model.id))
            })
            .collect();
        if let Some(reused) = reused {
            // Only discovered metadata is reused: runtime, endpoint and headers come from
            // the committed provider.
            let metadata = discovered_model_metadata(provider.as_ref(), auth_epoch, reused.clone());
            caps.discovered_models
                .insert(provider.name().to_owned(), Arc::new(metadata));
            local.push(DiscoveredProvider {
                index: local.len(),
                provider: provider.clone_box(),
                runtime: runtime.clone(),
                base_provider_names: discovery_base_provider_names(provider.as_ref(), &runtime),
                models: reused,
                timed_out: false,
            });
        }
        let base_provider_names = vec![provider.base_provider_name().to_owned()];
        local.push(DiscoveredProvider {
            index: local.len(),
            provider,
            runtime,
            base_provider_names,
            models,
            timed_out: false,
        });
    }
    add_discovered_chat_models(&mut caps, local);
    apply_model_caps_to_all_chat_models(&mut caps);
    remove_legacy_refact_models_from_caps(&mut caps);
    let project_root = crate::files_correction::get_project_dirs(gcx)
        .await
        .into_iter()
        .next();
    let global_defaults = RootNeutralDefaults::new(&caps, defaults, !pending.is_empty());
    let project = ProjectDefaults::load(project_root).await;
    global_defaults.apply(&mut caps, &project.overrides);
    Ok((caps, pending, global_defaults, project))
}

/// Projects one model from a committed provider without reading configuration from disk.
/// `discovered` is metadata of a discovery-only model, rebuilt under `provider`; the
/// provider's own catalog and custom models take precedence. `auth_epoch` must belong to
/// the same provider state. Only listings of `provider_model`, the id the provider lists
/// the model by, are projected: another listed id with the same chat id never takes its
/// place.
pub(crate) fn project_committed_model(
    provider: &dyn crate::providers::traits::ProviderTrait,
    auth_epoch: Option<u64>,
    model_caps: &Arc<HashMap<String, ModelCapabilities>>,
    model_id: &str,
    provider_model: &str,
    discovered: Option<&AvailableModel>,
) -> Option<Arc<ChatModelRecord>> {
    let mut runtime = provider
        .build_runtime()
        .ok()
        .filter(|runtime| runtime.enabled)?;
    if let Some(epoch) = auth_epoch {
        runtime.extra_headers.insert(
            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.to_owned(),
            epoch.to_string(),
        );
    }
    let mut caps = CodeAssistantCaps {
        model_caps: model_caps.clone(),
        ..Default::default()
    };
    let mut projected = Vec::new();
    if let Some(model) = discovered.filter(|model| model.id == provider_model) {
        projected.push(DiscoveredProvider {
            index: 0,
            provider: provider.clone_box(),
            runtime: runtime.clone(),
            base_provider_names: discovery_base_provider_names(provider, &runtime),
            models: vec![model.clone()],
            timed_out: false,
        });
    }
    let mut models = provider.get_available_models_from_caps(model_caps);
    models.retain(|model| model.id == provider_model);
    projected.push(DiscoveredProvider {
        index: projected.len(),
        provider: provider.clone_box(),
        runtime,
        base_provider_names: vec![provider.base_provider_name().to_owned()],
        models,
        timed_out: false,
    });
    add_discovered_chat_models(&mut caps, projected);
    apply_model_caps_to_all_chat_models(&mut caps);
    remove_legacy_refact_models_from_caps(&mut caps);
    caps.chat_models.get(model_id).cloned()
}

fn validate_default_models(caps: &CodeAssistantCaps) -> Result<(), String> {
    validate_default_chat_model(caps, "chat", &caps.defaults.chat_default_model);
    validate_default_chat_model(caps, "chat 2", &caps.defaults.chat_model_2);
    validate_default_chat_model(
        caps,
        "task planner agent",
        &caps.defaults.task_planner_agent_model,
    );
    validate_default_chat_model(caps, "thinking", &caps.defaults.chat_thinking_model);
    validate_default_chat_model(caps, "buddy", &caps.defaults.chat_buddy_model);
    validate_default_chat_model(caps, "light", &caps.defaults.chat_light_model);
    Ok(())
}

fn validate_default_chat_model(caps: &CodeAssistantCaps, label: &str, model: &str) {
    if model.is_empty() || caps.chat_models.contains_key(model) {
        return;
    }
    if resolve_model_caps_for_provider_model(&caps.model_caps, model).is_none() {
        warn!(
            "Default {} model '{}' is not in chat_models and not found in model capabilities registry",
            label, model
        );
    }
}

pub fn strip_model_from_finetune(model: &str) -> String {
    model.split(":").next().unwrap().to_string()
}

pub fn resolve_model<'a, T>(
    models: &'a IndexMap<String, Arc<T>>,
    model_id: &str,
) -> Result<Arc<T>, String> {
    models
        .get(model_id)
        .or_else(|| models.get(&strip_model_from_finetune(model_id)))
        .cloned()
        .ok_or(format!(
            "Model '{}' not found. Server has the following models: {:?}",
            model_id,
            models.keys()
        ))
}

pub fn resolve_chat_model(
    caps: Arc<CodeAssistantCaps>,
    requested_model_id: &str,
) -> Result<Arc<ChatModelRecord>, String> {
    let model_id = if !requested_model_id.is_empty() {
        requested_model_id
    } else {
        &caps.defaults.chat_default_model
    };

    let base_record = resolve_model(&caps.chat_models, model_id)?;

    let base_provider_names = model_id
        .split_once('/')
        .and_then(|(provider_name, _)| caps.provider_base_names.get(provider_name))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let resolved = resolve_model_caps_for_provider_model_with_bases(
        &caps.model_caps,
        model_id,
        base_provider_names,
    );

    match resolved {
        Some(resolved_caps) => {
            tracing::debug!(
                "Model '{}' resolved via {:?}, matched key: '{}'",
                model_id,
                resolved_caps.source,
                resolved_caps.matched_key
            );
            let mut effective = (*base_record).clone();
            apply_registry_caps_to_chat_model(&mut effective, &resolved_caps.caps);
            Ok(Arc::new(effective))
        }
        None => {
            // Model not in registry (e.g., custom model) - use base_record as-is
            // The base_record already has capabilities from build_chat_model_record
            tracing::debug!(
                "Model '{}' not in model_caps registry, using configured capabilities",
                model_id
            );
            Ok(base_record)
        }
    }
}

fn apply_model_caps_to_all_chat_models(caps: &mut CodeAssistantCaps) {
    let model_ids: Vec<String> = caps.chat_models.keys().cloned().collect();
    for model_id in model_ids {
        let base_provider_names = model_id
            .split_once('/')
            .and_then(|(provider_name, _)| caps.provider_base_names.get(provider_name))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(resolved) = resolve_model_caps_for_provider_model_with_bases(
            &caps.model_caps,
            &model_id,
            base_provider_names,
        ) {
            if let Some(record) = caps.chat_models.get(&model_id) {
                let mut updated = (**record).clone();
                apply_registry_caps_to_chat_model(&mut updated, &resolved.caps);
                caps.chat_models.insert(model_id.clone(), Arc::new(updated));
            }
        }
        if let Some(record) = caps.chat_models.get_mut(&model_id) {
            if !crate::chat::codex_modes::supported(record)
                && record
                    .reasoning_effort_options
                    .as_ref()
                    .is_some_and(|options| {
                        options
                            .iter()
                            .any(|level| refact_llm::codex::CodexMode::selection(level).is_some())
                    })
            {
                if let Some(options) = &mut Arc::make_mut(record).reasoning_effort_options {
                    options
                        .retain(|level| refact_llm::codex::CodexMode::selection(level).is_none());
                }
            }
        }
    }
}

fn apply_registry_modalities(record: &mut ChatModelRecord, caps: &ModelCapabilities) {
    let live = &record.live_fields;
    if record.base.user_configured && live.is_empty() {
        return;
    }
    record.supports_vision = live
        .supports_vision
        .or(live.supports_multimodality)
        .unwrap_or(record.supports_vision || caps.supports_vision);
    record.supports_audio = live
        .supports_audio
        .unwrap_or(record.supports_audio || caps.supports_audio);
    record.supports_video = live
        .supports_video
        .unwrap_or(record.supports_video || caps.supports_video);
    record.supports_pdf = live
        .supports_pdf
        .unwrap_or(record.supports_pdf || caps.supports_pdf);
    record.supports_multimodality = record.supports_vision
        || record.supports_audio
        || record.supports_video
        || record.supports_pdf;
}

fn apply_registry_caps_to_chat_model(record: &mut ChatModelRecord, caps: &ModelCapabilities) {
    apply_registry_modalities(record, caps);
    if record.pricing.is_none() {
        record.pricing = caps.pricing.clone();
    }

    if !record.live_fields.is_empty() {
        let live = &record.live_fields;
        if live.n_ctx.is_none() && caps.n_ctx > 0 {
            record.base.n_ctx = caps.n_ctx;
        }
        if live.max_output_tokens.is_none() && caps.max_output_tokens > 0 {
            record.max_output_tokens = Some(caps.max_output_tokens);
        }
        if live.supports_tools.is_none() {
            record.supports_tools = caps.supports_tools;
        }
        if live.supports_parallel_tools.is_none() {
            record.supports_parallel_tools = caps.supports_parallel_tools;
        }
        if live.supports_strict_tools.is_none() {
            record.supports_strict_tools = caps.supports_strict_tools;
        }
        if live.supports_clicks.is_none() {
            record.supports_clicks = caps.supports_clicks;
        }
        if live.reasoning_effort_options.is_none() {
            record.reasoning_effort_options = caps.reasoning_effort_options.clone();
        }
        if live.supports_thinking_budget.is_none() {
            record.supports_thinking_budget = caps.supports_thinking_budget;
        }
        if live.supports_adaptive_thinking_budget.is_none() {
            record.supports_adaptive_thinking_budget = caps.supports_adaptive_thinking_budget;
        }
        if live.max_thinking_tokens.is_none() {
            record.max_thinking_tokens = caps.max_thinking_tokens;
        }
        if live.tokenizer.is_none() && !caps.tokenizer.is_empty() {
            record.base.tokenizer = caps.tokenizer.clone();
        }
        if live.default_temperature.is_none() {
            record.default_temperature = caps.default_temperature;
        }
        if live.default_max_tokens.is_none() {
            record.default_max_tokens = caps.default_max_tokens;
        }
        if live.supports_temperature.is_none() {
            record.supports_temperature = caps.supports_temperature;
        }
        if live.supports_web_search.is_none() {
            record.base.supports_web_search = caps.supports_web_search;
        }
        if live.supports_max_completion_tokens.is_none() {
            record.base.supports_max_completion_tokens = caps.supports_max_completion_tokens;
        }
        record.supports_agent = record.supports_tools;
        return;
    }

    if record.base.user_configured {
        if caps.n_ctx > 0 {
            record.base.n_ctx = record.base.n_ctx.min(caps.n_ctx);
        }
        if caps.max_output_tokens > 0 {
            record.max_output_tokens = record
                .max_output_tokens
                .map(|v| v.min(caps.max_output_tokens))
                .or(Some(caps.max_output_tokens));
        }
        if record.base.tokenizer.is_empty() && !caps.tokenizer.is_empty() {
            record.base.tokenizer = caps.tokenizer.clone();
        }
        if record.default_temperature.is_none() {
            record.default_temperature = caps.default_temperature;
        }
        if record.default_max_tokens.is_none() {
            record.default_max_tokens = caps.default_max_tokens;
        }
        record.base.supports_max_completion_tokens = caps.supports_max_completion_tokens;
        return;
    }

    if caps.n_ctx > 0 {
        record.base.n_ctx = if record.base.n_ctx > 0 {
            record.base.n_ctx.min(caps.n_ctx)
        } else {
            caps.n_ctx
        };
    }
    record.base.supports_max_completion_tokens = caps.supports_max_completion_tokens;

    // For live provider-discovered models (ollama, vllm, lmstudio), the provider
    // already reported these booleans accurately. The registry should only add
    // capability knowledge the provider omitted, never remove what the provider reported.
    // For cloud/catalog models the registry is authoritative, and build_chat_model_record
    // already set these from registry caps before this point — so ||= is safe for both.
    record.supports_tools = record.supports_tools || caps.supports_tools;
    record.supports_parallel_tools = record.supports_parallel_tools || caps.supports_parallel_tools;
    record.supports_strict_tools = record.supports_strict_tools || caps.supports_strict_tools;
    record.supports_clicks = record.supports_clicks || caps.supports_clicks;
    record.default_temperature = caps.default_temperature;
    record.default_max_tokens = caps.default_max_tokens;
    if caps.max_output_tokens > 0 {
        record.max_output_tokens = record
            .max_output_tokens
            .map(|v| v.min(caps.max_output_tokens))
            .or(Some(caps.max_output_tokens));
    }

    if !caps.tokenizer.is_empty() {
        record.base.tokenizer = caps.tokenizer.clone();
    }

    record.reasoning_effort_options = caps.reasoning_effort_options.clone();
    record.supports_thinking_budget = caps.supports_thinking_budget;
    record.supports_adaptive_thinking_budget = caps.supports_adaptive_thinking_budget;
    record.supports_agent = record.supports_tools;
    record.supports_temperature = caps.supports_temperature;
    record.base.supports_web_search = caps.supports_web_search;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::custom::CustomProvider;
    use crate::providers::traits::{ProviderRuntime, ProviderTrait};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{mpsc, Notify};

    #[derive(Clone)]
    struct DiscoveryProvider {
        name: String,
        inner: CustomProvider,
        release: Arc<Notify>,
        started: mpsc::UnboundedSender<String>,
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        invalid_runtime: bool,
    }

    struct ActiveDiscovery(Arc<AtomicUsize>);

    impl Drop for ActiveDiscovery {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl ProviderTrait for DiscoveryProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn display_name(&self) -> &str {
            &self.name
        }
        fn base_provider_name(&self) -> &str {
            "custom"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn clone_box(&self) -> Box<dyn ProviderTrait> {
            Box::new(self.clone())
        }
        fn default_wire_format(&self) -> WireFormat {
            self.inner.default_wire_format()
        }
        fn model_filter_regex(&self) -> Option<&'static str> {
            None
        }
        fn provider_schema(&self) -> &'static str {
            self.inner.provider_schema()
        }
        fn provider_settings_apply(&mut self, yaml: serde_yaml::Value) -> Result<(), String> {
            self.inner.provider_settings_apply(yaml)
        }
        fn provider_settings_as_json(&self) -> serde_json::Value {
            self.inner.provider_settings_as_json()
        }
        fn build_runtime(&self) -> Result<ProviderRuntime, String> {
            if self.invalid_runtime {
                return Err("invalid fixture runtime".to_string());
            }
            let mut runtime = self.inner.build_runtime()?;
            runtime.name = self.name.clone();
            Ok(runtime)
        }
        fn credential(&self) -> Option<&CredentialSpec> {
            self.inner.credential()
        }
        fn get_available_models_from_caps(
            &self,
            model_caps: &HashMap<String, ModelCapabilities>,
        ) -> Vec<AvailableModel> {
            self.inner.get_available_models_from_caps(model_caps)
        }
        async fn fetch_available_models(
            &self,
            _client: &reqwest::Client,
            model_caps: &HashMap<String, ModelCapabilities>,
        ) -> Vec<AvailableModel> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            let _active = ActiveDiscovery(self.active.clone());
            self.started.send(self.name.clone()).unwrap();
            self.release.notified().await;
            self.get_available_models_from_caps(model_caps)
        }
    }

    fn discovery_provider(
        name: &str,
        started: &mpsc::UnboundedSender<String>,
        active: &Arc<AtomicUsize>,
        peak: &Arc<AtomicUsize>,
    ) -> DiscoveryProvider {
        DiscoveryProvider {
            name: name.to_string(),
            inner: CustomProvider {
                enabled: true,
                chat_endpoint: "https://unused.invalid/chat".to_string(),
                enabled_models: vec!["first".to_string(), "second".to_string()],
                credential: Some(
                    serde_yaml::from_str(
                        "type: command\ncommand: must-not-execute-during-discovery\n",
                    )
                    .unwrap(),
                ),
                ..Default::default()
            },
            release: Arc::new(Notify::new()),
            started: started.clone(),
            active: active.clone(),
            peak: peak.clone(),
            invalid_runtime: false,
        }
    }

    fn discovery_caps() -> CodeAssistantCaps {
        let mut caps = CodeAssistantCaps::default();
        caps.model_caps = Arc::new(
            ["first", "second", "disabled-model"]
                .into_iter()
                .map(|id| {
                    (
                        id.to_string(),
                        ModelCapabilities {
                            n_ctx: 8192,
                            tokenizer: "fake".to_string(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        );
        caps
    }

    #[tokio::test]
    async fn provider_settings_refresh_reuses_unrelated_caps() {
        use crate::global_context::refresh_caps_if_needed;
        use crate::providers::http::{invalidate_caps, update_provider_settings};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (started, mut starts) = mpsc::unbounded_channel();
        let counter = Arc::new(AtomicUsize::new(0));
        let mut other = discovery_provider("unrelated", &started, &counter, &counter);
        other
            .inner
            .custom_models
            .insert("first".into(), Default::default());
        let release_other = other.release.clone();
        gcx.providers.write().await.add(Box::new(other));

        let save = |settings: &'static str| {
            let gcx = gcx.clone();
            async move {
                update_provider_settings(gcx, "custom", serde_yaml::from_str(settings).unwrap())
                    .await
                    .unwrap();
            }
        };
        save("enabled: true\nchat_endpoint: https://one.invalid/chat\nenabled_models: [test-model]\ncustom_models: {test-model: {n_ctx: 8192}}\n").await;

        let full_refresh = async {
            let refresh = refresh_caps_if_needed(&gcx, 0);
            tokio::pin!(refresh);
            tokio::select! {
                result = &mut refresh => panic!("expected unrelated provider discovery: {result:?}"),
                name = starts.recv() => assert_eq!(name.as_deref(), Some("unrelated")),
            }
            release_other.notify_one();
            refresh.await.unwrap()
        };
        let initial = full_refresh.await;
        assert!(initial.chat_models.contains_key("unrelated/first"));
        let unrelated_inventory = &initial.discovered_models["unrelated"];
        assert!(unrelated_inventory
            .models
            .iter()
            .any(|m| m.id == "first" && m.enabled));
        assert!(initial.chat_models.contains_key("custom/test-model"));

        for (settings, expected_endpoint) in [
            (
                "chat_endpoint: https://two.invalid/chat",
                Some("https://two.invalid/chat"),
            ),
            ("enabled: false", None),
            ("enabled: true", Some("https://two.invalid/chat")),
        ] {
            save(settings).await;
            let refresh = refresh_caps_if_needed(&gcx, 0);
            tokio::pin!(refresh);
            let caps = tokio::select! {
                biased;
                name = starts.recv() => panic!("provider settings refresh probed {name:?}"),
                result = &mut refresh => result.unwrap(),
            };
            assert!(starts.try_recv().is_err());
            assert!(caps.chat_models.contains_key("unrelated/first"));
            assert!(Arc::ptr_eq(
                &caps.discovered_models["unrelated"],
                unrelated_inventory
            ));
            assert_eq!(
                caps.chat_models
                    .get("custom/test-model")
                    .map(|model| model.base.endpoint.as_str()),
                expected_endpoint,
            );
        }

        invalidate_caps(gcx.clone()).await;
        save("chat_endpoint: https://three.invalid/chat").await;
        let refresh = refresh_caps_if_needed(&gcx, 0);
        tokio::pin!(refresh);
        tokio::select! {
            result = &mut refresh => panic!("provider save hid an explicit full refresh: {result:?}"),
            name = starts.recv() => assert_eq!(name.as_deref(), Some("unrelated")),
        }
        release_other.notify_one();
        assert!(refresh
            .await
            .unwrap()
            .chat_models
            .contains_key("custom/test-model"));
    }

    #[tokio::test]
    async fn caps_refresh_keeps_live_readers_on_last_publication_until_discovery_finishes() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (started, mut starts) = mpsc::unbounded_channel();
        let counter = Arc::new(AtomicUsize::new(0));
        let mut provider = discovery_provider("refresh-fixture", &started, &counter, &counter);
        provider
            .inner
            .custom_models
            .insert("first".into(), Default::default());
        let releases = provider.release.clone();
        gcx.providers.write().await.add(Box::new(provider));
        let timeout = Duration::from_secs(10);
        let start = |gcx: Arc<GlobalContext>| {
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                crate::global_context::refresh_caps_if_needed(&gcx, 0).await
            }))
        };
        let first = start(gcx.clone());
        assert_eq!(
            tokio::time::timeout(timeout, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            "refresh-fixture"
        );
        releases.notify_one();
        let old = tokio::time::timeout(timeout, first)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(old.chat_models.contains_key("refresh-fixture/first"));

        crate::providers::http::invalidate_caps(gcx.clone()).await;
        let superseded = start(gcx.clone());
        assert_eq!(
            tokio::time::timeout(timeout, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            "refresh-fixture"
        );
        let still_old = tokio::time::timeout(
            timeout,
            crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(Arc::ptr_eq(&old, &still_old));
        assert!(Arc::ptr_eq(
            &old,
            &crate::chat::test_published_caps(&gcx).await.unwrap()
        ));

        crate::providers::http::invalidate_caps(gcx.clone()).await;
        releases.notify_one();
        let error = tokio::time::timeout(timeout, superseded)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.status_code, hyper::StatusCode::SERVICE_UNAVAILABLE);
        assert!(Arc::ptr_eq(
            &old,
            &crate::chat::test_published_caps(&gcx).await.unwrap()
        ));

        let latest = start(gcx.clone());
        assert_eq!(
            tokio::time::timeout(timeout, starts.recv())
                .await
                .unwrap()
                .unwrap(),
            "refresh-fixture"
        );
        releases.notify_one();
        let latest = tokio::time::timeout(timeout, latest)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!Arc::ptr_eq(&old, &latest));
        assert!(Arc::ptr_eq(
            &latest,
            &crate::chat::test_published_caps(&gcx).await.unwrap()
        ));
    }

    #[tokio::test]
    async fn provider_discovery_overlaps_with_bound_and_merges_in_snapshot_order() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (started, mut starts) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let providers: Vec<_> = (0..6)
            .map(|i| {
                let mut provider =
                    discovery_provider(&format!("provider_{i}"), &started, &active, &peak);
                if i % 2 == 0 {
                    provider.inner.credential = None;
                    provider.inner.api_key = format!("fixture-key-{i}");
                }
                provider
            })
            .collect();
        {
            let mut registry = gcx.providers.write().await;
            *registry = crate::providers::ProviderRegistry::new();
            for provider in &providers {
                registry.add(Box::new(provider.clone()));
            }
            let mut disabled = discovery_provider("disabled", &started, &active, &peak);
            disabled.inner.enabled = false;
            registry.add(Box::new(disabled));
            let mut invalid = discovery_provider("invalid", &started, &active, &peak);
            invalid.invalid_runtime = true;
            registry.add(Box::new(invalid));
        }
        let mut caps = discovery_caps();
        let defaults_before = serde_json::to_value(&caps.defaults).unwrap();
        {
            let discovery = populate_chat_models_from_providers(&mut caps, gcx, None);
            tokio::pin!(discovery);
            // Explicitly poll to pending: all four slots must be waiting on Notify, not a clock.
            assert!(futures::poll!(&mut discovery).is_pending());
            assert_eq!(active.load(Ordering::SeqCst), 4);
            for i in 0..4 {
                assert_eq!(starts.try_recv().unwrap(), format!("provider_{i}"));
            }
            assert!(starts.try_recv().is_err());
            // Complete later providers first and prove a newly free slot is used even while
            // the first provider remains blocked (no ordered-buffer head-of-line stall).
            providers[3].release.notify_one();
            assert!(futures::poll!(&mut discovery).is_pending());
            assert_eq!(starts.try_recv().unwrap(), "provider_4");
            providers[4].release.notify_one();
            assert!(futures::poll!(&mut discovery).is_pending());
            assert_eq!(starts.try_recv().unwrap(), "provider_5");
            for i in [5, 2, 1, 0] {
                providers[i].release.notify_one();
            }
            tokio::time::timeout(Duration::from_secs(5), &mut discovery)
                .await
                .unwrap();
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        assert!(
            starts.try_recv().is_err(),
            "disabled/invalid providers must not fetch"
        );
        let expected: Vec<_> = (0..6)
            .flat_map(|i| {
                [
                    format!("provider_{i}/first"),
                    format!("provider_{i}/second"),
                ]
            })
            .collect();
        assert_eq!(
            caps.chat_models.keys().cloned().collect::<Vec<_>>(),
            expected
        );
        for provider in &providers {
            assert_eq!(caps.provider_base_names[&provider.name], vec!["custom"]);
            let record = &caps.chat_models[&format!("{}/first", provider.name)];
            assert_eq!(record.base.api_key, provider.inner.api_key);
            assert_eq!(record.base.credential, provider.inner.credential);
            assert_eq!(
                record.base.extra_headers[MODEL_BASE_PROVIDER_HEADER],
                "custom"
            );
        }
        assert_eq!(
            serde_json::to_value(&caps.defaults).unwrap(),
            defaults_before
        );
    }

    #[tokio::test(start_paused = true)]
    async fn provider_discovery_timeout_cancels_fetch_and_uses_caps_fallback() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (started, mut starts) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let provider = discovery_provider("timed_out", &started, &active, &peak);
        {
            let mut registry = gcx.providers.write().await;
            *registry = crate::providers::ProviderRegistry::new();
            registry.add(Box::new(provider));
        }
        let mut caps = discovery_caps();
        {
            let discovery = populate_chat_models_from_providers(&mut caps, gcx, None);
            tokio::pin!(discovery);
            assert!(futures::poll!(&mut discovery).is_pending());
            assert_eq!(starts.try_recv().unwrap(), "timed_out");
            assert_eq!(active.load(Ordering::SeqCst), 1);
            tokio::time::advance(PROVIDER_MODEL_DISCOVERY_TIMEOUT).await;
            tokio::time::timeout(Duration::from_secs(1), discovery)
                .await
                .unwrap();
        }
        assert_eq!(
            active.load(Ordering::SeqCst),
            0,
            "timed out IO must be dropped"
        );
        assert_eq!(
            caps.chat_models
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["timed_out/first", "timed_out/second"]
        );
        assert_eq!(caps.chat_models["timed_out/first"].base.n_ctx, 8192);
        assert!(!caps.chat_models.contains_key("timed_out/disabled-model"));
    }

    fn create_test_caps() -> CodeAssistantCaps {
        let mut caps = CodeAssistantCaps::default();

        let test_model = ChatModelRecord {
            base: BaseModelRecord {
                id: "test-provider/test-model".to_string(),
                n_ctx: 8192,
                ..Default::default()
            },
            ..Default::default()
        };

        caps.chat_models
            .insert("test-provider/test-model".to_string(), Arc::new(test_model));

        caps.defaults.chat_default_model = "test-provider/test-model".to_string();

        caps
    }

    #[test]
    fn memory_model_requires_an_explicit_available_model() {
        let mut caps = create_test_caps();
        caps.defaults.chat_buddy_model = caps.defaults.chat_default_model.clone();
        let mut user = ProviderDefaults::default();
        apply_model_defaults(&mut caps, user.clone());
        assert!(caps.defaults.chat_memory_model.is_empty());

        user.chat_memory.model = Some("test-provider/test-model".into());
        apply_model_defaults(&mut caps, user.clone());
        assert_eq!(caps.defaults.chat_memory_model, "test-provider/test-model");

        for model in ["", "test-model", "missing/test-model"] {
            user.chat_memory.model = Some(model.into());
            apply_model_defaults(&mut caps, user.clone());
            assert!(caps.defaults.chat_memory_model.is_empty(), "{model}");
        }
        assert_eq!(caps.defaults.chat_default_model, "test-provider/test-model");
    }

    #[test]
    fn project_memory_override_can_disable_then_restore_user_selection() {
        let mut caps = create_test_caps();
        let user = serde_yaml::from_str("chat_memory: {model: test-provider/test-model}").unwrap();
        let defaults = RootNeutralDefaults::new(&caps, user, false);
        let disabled = serde_yaml::from_str("chat_memory: {model: ''}").unwrap();

        defaults.apply(&mut caps, &ProjectModelDefaults::default());
        assert_eq!(caps.defaults.chat_memory_model, "test-provider/test-model");
        defaults.apply(&mut caps, &disabled);
        assert!(caps.defaults.chat_memory_model.is_empty());
        defaults.apply(&mut caps, &ProjectModelDefaults::default());
        assert_eq!(caps.defaults.chat_memory_model, "test-provider/test-model");
    }

    #[test]
    fn image_token_mode_uses_effective_provider_wire_format() {
        assert_eq!(
            resolve_image_token_mode(ImageTokenMode::Provider, WireFormat::AnthropicMessages),
            ImageTokenMode::Detail
        );
        assert_eq!(
            resolve_image_token_mode(ImageTokenMode::Provider, WireFormat::OpenaiChatCompletions,),
            ImageTokenMode::Tile
        );
        assert_eq!(
            resolve_image_token_mode(ImageTokenMode::Provider, WireFormat::OpenaiResponses),
            ImageTokenMode::Tile
        );
        assert_eq!(
            resolve_image_token_mode(ImageTokenMode::Provider, WireFormat::OllamaNative),
            ImageTokenMode::Provider
        );
        assert_eq!(
            resolve_image_token_mode(ImageTokenMode::Detail, WireFormat::OpenaiResponses),
            ImageTokenMode::Detail
        );
    }

    #[test]
    fn test_resolve_chat_model_with_empty_string_uses_default() {
        let caps = Arc::new(create_test_caps());
        let result = resolve_chat_model(caps, "");

        assert!(result.is_ok());
        let model = result.unwrap();
        assert_eq!(model.base.id, "test-provider/test-model");
    }

    #[test]
    fn test_resolve_chat_model_with_nonexistent_model() {
        let caps = Arc::new(create_test_caps());
        let result = resolve_chat_model(caps, "nonexistent-provider/nonexistent-model");

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Model"));
    }

    #[test]
    fn live_modality_negatives_survive_chat_caps_projection_and_resolution() {
        let catalog = ModelCapabilities {
            supports_vision: true,
            supports_pdf: true,
            supports_video: true,
            ..Default::default()
        };
        let live = refact_core::provider_types::LiveModelFields {
            supports_vision: Some(false),
            supports_video: Some(false),
            supports_audio: Some(true),
            ..Default::default()
        };
        let available = refact_core::provider_types::available_model_from_catalog_and_live(
            "model",
            Some(&catalog),
            &live,
            true,
            4096,
        );
        let mut caps = CodeAssistantCaps::default();
        Arc::make_mut(&mut caps.model_caps).insert("provider/model".into(), catalog);
        let record = build_chat_model_record(
            "provider",
            &[],
            &available,
            &caps.model_caps,
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
            "",
            "",
            "",
            &HashMap::new(),
            None,
            true,
        );
        caps.chat_models
            .insert(record.base.id.clone(), Arc::new(record));
        apply_model_caps_to_all_chat_models(&mut caps);
        let record = resolve_chat_model(Arc::new(caps), "provider/model").unwrap();
        assert!(record.supports_audio && record.supports_pdf && record.supports_multimodality);
        assert!(!record.supports_vision && !record.supports_video);
        assert!(record.supports_file_upload);
    }

    #[test]
    fn test_build_chat_model_record_uses_registry_cache_control_with_runtime_gate() {
        let mut model_caps = HashMap::new();
        model_caps.insert(
            "anthropic/claude-sonnet-4".to_string(),
            ModelCapabilities {
                n_ctx: 200_000,
                supports_tools: true,
                supports_cache_control: true,
                tokenizer: "fake".to_string(),
                ..Default::default()
            },
        );

        let model = AvailableModel {
            id: "claude-sonnet-4".to_string(),
            display_name: None,
            n_ctx: 0,
            supports_tools: false,
            supports_parallel_tools: false,
            supports_strict_tools: false,
            supports_multimodality: false,
            supports_vision: false,
            supports_video: false,
            supports_audio: false,
            supports_pdf: false,
            supports_clicks: false,
            image_max_side_px: None,
            image_preferred_side_px: None,
            image_token_mode: ImageTokenMode::Provider,
            reasoning_effort_options: None,
            supports_thinking_budget: false,
            supports_adaptive_thinking_budget: false,
            supports_cache_control: false,
            tokenizer: None,
            enabled: true,
            is_custom: false,
            pricing: None,
            available_providers: Vec::new(),
            selected_provider: None,
            max_output_tokens: None,
            provider_variants: Vec::new(),
            wire_format_override: None,
            endpoint_override: None,
            base_model: None,
            max_thinking_tokens: None,
            min_thinking_budget: None,
            supports_temperature: true,
            default_temperature: None,
            default_max_tokens: None,
            supports_web_search: false,
            supports_max_completion_tokens: false,
            supported_parameters: None,
            upstream_provider: None,
            api_mode: None,
            live_fields: Default::default(),
        };

        let record = build_chat_model_record(
            "anthropic",
            &["anthropic".to_string()],
            &model,
            &model_caps,
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
            "sk-ant",
            "",
            "",
            &HashMap::new(),
            None,
            true,
        );

        assert!(record.base.supports_cache_control);

        let unsupported_runtime_record = build_chat_model_record(
            "anthropic_proxy",
            &["anthropic".to_string()],
            &model,
            &model_caps,
            WireFormat::AnthropicMessages,
            "https://proxy.example/v1/messages",
            "sk-ant",
            "",
            "",
            &HashMap::new(),
            None,
            false,
        );

        assert!(!unsupported_runtime_record.base.supports_cache_control);
        assert!(!unsupported_runtime_record.supports_file_upload);
    }

    #[test]
    fn custom_chat_record_carries_command_credential_without_executing_it() {
        let model = AvailableModel::from_caps(
            "custom-model",
            &ModelCapabilities {
                n_ctx: 8_192,
                tokenizer: "fake".to_string(),
                ..Default::default()
            },
            true,
            None,
        );
        let credential: CredentialSpec =
            serde_yaml::from_str("type: command\ncommand: helper-that-must-not-run-during-caps\n")
                .unwrap();

        let record = build_chat_model_record(
            "custom_2",
            &["custom".to_string()],
            &model,
            &HashMap::new(),
            WireFormat::OpenaiChatCompletions,
            "https://example.com/v1/chat/completions",
            "",
            "",
            "",
            &HashMap::new(),
            Some(&credential),
            true,
        );

        assert_eq!(record.base.credential, Some(credential));
        assert!(serde_json::to_value(&record.base)
            .unwrap()
            .get("credential")
            .is_none());
    }
}
