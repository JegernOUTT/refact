use std::collections::BTreeMap;

use refact_core::provider_types::{ModelPricing, ModelPricingTier};
use serde::Serialize;

use crate::caps::{ChatModelRecord, CodeAssistantCaps};
#[cfg(any(test, feature = "test-support"))]
use crate::codegraph::cg_status::CodeGraphStatus;
use crate::yaml_configs::customization_types::ModeConfig;

fn label(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn labels(values: &[String], max_items: usize) -> Vec<String> {
    values
        .iter()
        .take(max_items)
        .map(|value| label(value, 64))
        .collect()
}

#[derive(Serialize)]
pub struct CapsMetadata {
    caps_version: i64,
    chat_models: BTreeMap<String, ModelMetadata>,
    chat_default_model: String,
    chat_model_2: String,
    task_planner_agent_model: String,
    chat_thinking_model: String,
    chat_light_model: String,
    chat_buddy_model: String,
    chat_memory_model: String,
    metadata: Features,
}

#[derive(Serialize)]
struct Features {
    features: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_model_discovery: Vec<String>,
}

impl CapsMetadata {
    pub fn from_caps(caps: &CodeAssistantCaps) -> Self {
        let chat_models = caps
            .chat_models
            .iter()
            .filter(|(id, _)| identifier(id))
            .map(|(id, model)| (id.clone(), ModelMetadata::from_model(id, model)))
            .collect::<BTreeMap<_, _>>();
        let model_id = |id: &str| {
            if identifier(id) {
                id.to_owned()
            } else {
                String::new()
            }
        };
        let defaults = &caps.defaults;
        Self {
            caps_version: caps.caps_version,
            chat_models,
            chat_default_model: model_id(&defaults.chat_default_model),
            chat_model_2: model_id(&defaults.chat_model_2),
            task_planner_agent_model: model_id(&defaults.task_planner_agent_model),
            chat_thinking_model: model_id(&defaults.chat_thinking_model),
            chat_light_model: model_id(&defaults.chat_light_model),
            chat_buddy_model: model_id(&defaults.chat_buddy_model),
            chat_memory_model: model_id(&defaults.chat_memory_model),
            metadata: Features {
                features: labels(&caps.metadata.features, 64),
                pending_model_discovery: Vec::new(),
            },
        }
    }

    pub(crate) fn with_pending_model_discovery(mut self, mut providers: Vec<String>) -> Self {
        providers
            .retain(|id| refact_providers::identity::validate_provider_instance_id(id).is_ok());
        providers.sort_unstable();
        providers.dedup();
        providers.truncate(64);
        self.metadata.pending_model_discovery = providers;
        self
    }
}

#[derive(Serialize)]
struct ModelMetadata {
    #[serde(rename = "type")]
    model_type: &'static str,
    id: String,
    name: String,
    display_name: Option<String>,
    n_ctx: usize,
    enabled: bool,
    supports_tools: bool,
    supports_multimodality: bool,
    supports_vision: bool,
    supports_audio: bool,
    supports_video: bool,
    supports_pdf: bool,
    supports_file_upload: bool,
    supports_clicks: bool,
    supports_agent: bool,
    reasoning_effort_options: Option<Vec<String>>,
    supports_thinking_budget: bool,
    supports_adaptive_thinking_budget: bool,
    max_thinking_tokens: Option<usize>,
    supports_temperature: bool,
    default_temperature: Option<f32>,
    default_frequency_penalty: Option<f32>,
    default_max_tokens: Option<usize>,
    max_output_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pricing: Option<Pricing>,
}

impl ModelMetadata {
    fn from_model(id: &str, model: &ChatModelRecord) -> Self {
        Self {
            model_type: "chat",
            id: id.to_owned(),
            name: label(&model.base.name, 256),
            display_name: model
                .base
                .display_name
                .as_ref()
                .map(|name| label(name, 256)),
            n_ctx: model.base.n_ctx,
            enabled: model.base.enabled,
            supports_tools: model.supports_tools,
            supports_multimodality: model.supports_multimodality,
            supports_vision: model.supports_vision,
            supports_audio: model.supports_audio,
            supports_video: model.supports_video,
            supports_pdf: model.supports_pdf,
            supports_file_upload: model.supports_file_upload,
            supports_clicks: model.supports_clicks,
            supports_agent: model.supports_agent,
            reasoning_effort_options: model
                .reasoning_effort_options
                .as_ref()
                .map(|v| labels(v, 16)),
            supports_thinking_budget: model.supports_thinking_budget,
            supports_adaptive_thinking_budget: model.supports_adaptive_thinking_budget,
            max_thinking_tokens: model.max_thinking_tokens,
            supports_temperature: model.supports_temperature,
            default_temperature: model.default_temperature.filter(|v| v.is_finite()),
            default_frequency_penalty: model.default_frequency_penalty.filter(|v| v.is_finite()),
            default_max_tokens: model.default_max_tokens,
            max_output_tokens: model.max_output_tokens,
            pricing: model
                .pricing
                .as_ref()
                .filter(|v| v.is_valid())
                .map(Pricing::from),
        }
    }
}

#[test]
fn attachment_metadata_reaches_the_composer_without_credentials() {
    let mut caps = CodeAssistantCaps::default();
    let mut model = ChatModelRecord {
        supports_multimodality: true,
        supports_audio: true,
        supports_pdf: true,
        supports_file_upload: true,
        ..Default::default()
    };
    model.base.api_key = "not-for-the-composer".into();
    caps.chat_models.insert("test/audio".into(), model.into());
    let view = serde_json::to_value(CapsMetadata::from_caps(&caps)).unwrap();
    let model = &view["chat_models"]["test/audio"];
    assert_eq!(model["supports_vision"], false);
    assert_eq!(model["supports_audio"], true);
    assert_eq!(model["supports_video"], false);
    assert_eq!(model["supports_pdf"], true);
    assert_eq!(model["supports_file_upload"], true);
    assert!(!view.to_string().contains("not-for-the-composer"));
}

#[derive(Serialize)]
struct Pricing {
    prompt: f64,
    generated: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_over_200k: Option<PricingTier>,
}

impl From<&ModelPricing> for Pricing {
    fn from(value: &ModelPricing) -> Self {
        Self {
            prompt: value.prompt,
            generated: value.generated,
            cache_read: value.cache_read,
            cache_creation: value.cache_creation,
            context_over_200k: value.context_over_200k.as_ref().map(PricingTier::from),
        }
    }
}

#[derive(Serialize)]
struct PricingTier {
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation: Option<f64>,
}

impl From<&ModelPricingTier> for PricingTier {
    fn from(value: &ModelPricingTier) -> Self {
        Self {
            prompt: value.prompt,
            generated: value.generated,
            cache_read: value.cache_read,
            cache_creation: value.cache_creation,
        }
    }
}

#[derive(Serialize)]
pub struct ModesMetadata {
    modes: Vec<ModeMetadata>,
}

#[derive(Serialize)]
struct ModeMetadata {
    id: String,
    title: String,
    description: String,
    tools_count: usize,
    thread_defaults: ThreadDefaults,
    ui: ModeUi,
}

#[derive(Serialize)]
struct ThreadDefaults {
    include_project_info: bool,
    auto_approve_editing_tools: bool,
    auto_approve_dangerous_commands: bool,
}

#[derive(Serialize)]
struct ModeUi {
    order: i32,
    tags: Vec<String>,
}

impl ModesMetadata {
    pub fn from_modes<'a>(modes: impl IntoIterator<Item = &'a ModeConfig>) -> Self {
        let mut modes = modes
            .into_iter()
            .filter(|mode| !mode.specific && identifier(&mode.id))
            .map(|mode| ModeMetadata {
                id: mode.id.clone(),
                title: if mode.title.is_empty() {
                    mode.id.clone()
                } else {
                    label(&mode.title, 256)
                },
                description: label(&mode.description, 1024),
                tools_count: mode.tools.len(),
                thread_defaults: ThreadDefaults {
                    include_project_info: mode.thread_defaults.include_project_info.unwrap_or(true),
                    auto_approve_editing_tools: mode
                        .thread_defaults
                        .auto_approve_editing_tools
                        .unwrap_or(false),
                    auto_approve_dangerous_commands: mode
                        .thread_defaults
                        .auto_approve_dangerous_commands
                        .unwrap_or(false),
                },
                ui: ModeUi {
                    order: mode.ui.order.unwrap_or(100),
                    tags: labels(&mode.ui.tags, 16),
                },
            })
            .collect::<Vec<_>>();
        modes.sort_by(|a, b| (a.ui.order, &a.id).cmp(&(b.ui.order, &b.id)));
        Self {
            modes,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexingState {
    #[default]
    TurnedOff,
    Indexing,
    Working,
    Error,
}

#[derive(Clone, Default, Serialize)]
struct IndexingCounts {
    nodes: i64,
    edges: i64,
    files: i64,
    fts_docs: i64,
}

#[derive(Clone, Default, Serialize)]
pub struct IndexingMetadata {
    counts: Option<IndexingCounts>,
    queued: usize,
    cross_file_edges: Option<i64>,
    cross_file_ready: bool,
    throughput_files_per_min: f64,
    eta_seconds: Option<u64>,
    state: IndexingState,
    parse_failures: Option<i64>,
    parse_failure_note: Option<&'static str>,
    file_index: Option<crate::file_index::FileIndexStatus>,
}

impl IndexingMetadata {
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_codegraph(status: &CodeGraphStatus) -> Self {
        let state = match status.state.as_str() {
            "turned_off" => IndexingState::TurnedOff,
            "indexing" => IndexingState::Indexing,
            "working" => IndexingState::Working,
            _ => IndexingState::Error,
        };
        let mut metadata = Self::from_producer(
            state,
            status.queued,
            status.throughput_files_per_min,
            status.eta_seconds,
            Some(&status.counts),
            Some(status.parse_failures),
        );
        metadata.cross_file_edges = Some(status.cross_file_edges);
        metadata.cross_file_ready = status.cross_file_ready;
        metadata
    }

    pub fn from_producer(
        state: IndexingState,
        queued: usize,
        throughput: f64,
        eta_seconds: Option<u64>,
        counts: Option<&refact_codegraph::Counts>,
        parse_failures: Option<i64>,
    ) -> Self {
        Self {
            counts: counts.map(|counts| IndexingCounts {
                nodes: counts.nodes,
                edges: counts.edges,
                files: counts.files,
                fts_docs: counts.fts_docs,
            }),
            queued,
            cross_file_edges: None,
            cross_file_ready: false,
            throughput_files_per_min: if throughput.is_finite() {
                throughput
            } else {
                0.0
            },
            eta_seconds,
            state,
            parse_failures,
            parse_failure_note: parse_failures.filter(|&count| count > 0).map(|_| {
                "Some files failed to parse; their symbols may be missing from the index."
            }),
            file_index: None,
        }
    }

    pub(crate) fn with_cross_file(mut self, edges: Option<i64>, ready: bool) -> Self {
        self.cross_file_edges = edges;
        self.cross_file_ready = ready;
        self
    }

    pub(super) fn with_file_index(
        mut self,
        status: Option<crate::file_index::FileIndexStatus>,
    ) -> Self {
        self.file_index = status;
        self
    }

    pub fn workspace_seed(state: IndexingState, queued: usize) -> Self {
        Self {
            queued,
            state,
            ..Self::default()
        }
    }
}
