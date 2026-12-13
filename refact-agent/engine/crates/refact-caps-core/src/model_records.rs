use serde::{Deserialize, Serialize};

use refact_core::llm_types::{BaseModelRecord, HasBaseModelRecord, default_true};
use refact_core::provider_types::{LiveModelFields, ModelPricing};

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(remote = "Self")]
pub struct ChatModelRecord {
    #[serde(flatten)]
    pub base: BaseModelRecord,

    #[serde(default = "default_chat_scratchpad", skip_serializing)]
    pub scratchpad: String,
    #[serde(default, skip_serializing)]
    pub scratchpad_patch: serde_json::Value,

    #[serde(default)]
    pub supports_tools: bool,
    #[serde(default)]
    pub supports_multimodality: bool,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub supports_audio: bool,
    #[serde(default)]
    pub supports_video: bool,
    #[serde(default)]
    pub supports_pdf: bool,
    #[serde(default, skip_deserializing)]
    pub supports_file_upload: bool,
    #[serde(default)]
    pub supports_clicks: bool,
    #[serde(default)]
    pub supports_agent: bool,
    #[serde(default)]
    pub reasoning_effort_options: Option<Vec<String>>,
    #[serde(default)]
    pub supports_thinking_budget: bool,
    #[serde(default)]
    pub supports_adaptive_thinking_budget: bool,
    #[serde(default)]
    pub max_thinking_tokens: Option<usize>,
    #[serde(default)]
    pub default_temperature: Option<f32>,
    #[serde(default)]
    pub default_frequency_penalty: Option<f32>,
    #[serde(default)]
    pub default_max_tokens: Option<usize>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub supports_parallel_tools: bool,
    #[serde(default)]
    pub supports_strict_tools: bool,
    #[serde(default = "default_true")]
    pub supports_temperature: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_provider: Option<String>,
    #[serde(default, skip_serializing)]
    pub live_fields: LiveModelFields,
}

impl Serialize for ChatModelRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ChatModelRecord::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ChatModelRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Input {
            #[serde(default)]
            supports_multimodality: bool,
            supports_vision: Option<bool>,
            supports_audio: Option<bool>,
            supports_video: Option<bool>,
            supports_pdf: Option<bool>,
            #[serde(flatten, with = "ChatModelRecord")]
            rest: ChatModelRecord,
        }
        let input = Input::deserialize(deserializer)?;
        let mut record = input.rest;
        record.supports_vision = input.supports_vision.unwrap_or_else(|| {
            input.supports_multimodality
                && input.supports_audio.is_none()
                && input.supports_video.is_none()
                && input.supports_pdf.is_none()
        });
        record.supports_audio = input.supports_audio.unwrap_or(false);
        record.supports_video = input.supports_video.unwrap_or(false);
        record.supports_pdf = input.supports_pdf.unwrap_or(false);
        record.supports_multimodality = input.supports_multimodality
            || record.supports_vision
            || record.supports_audio
            || record.supports_video
            || record.supports_pdf;
        Ok(record)
    }
}

impl Default for ChatModelRecord {
    fn default() -> Self {
        Self {
            base: default_base_model_record(),
            scratchpad: default_chat_scratchpad(),
            scratchpad_patch: serde_json::Value::Null,
            supports_tools: false,
            supports_multimodality: false,
            supports_vision: false,
            supports_audio: false,
            supports_video: false,
            supports_pdf: false,
            supports_file_upload: false,
            supports_clicks: false,
            supports_agent: false,
            reasoning_effort_options: None,
            supports_thinking_budget: false,
            supports_adaptive_thinking_budget: false,
            max_thinking_tokens: None,
            default_temperature: None,
            default_frequency_penalty: None,
            default_max_tokens: None,
            max_output_tokens: None,
            supports_parallel_tools: false,
            supports_strict_tools: false,
            supports_temperature: default_true(),
            pricing: None,
            available_providers: Vec::new(),
            selected_provider: None,
            live_fields: LiveModelFields::default(),
        }
    }
}

pub fn default_chat_scratchpad() -> String {
    String::new()
}

impl ChatModelRecord {
    pub fn has_reasoning_support(&self) -> bool {
        self.reasoning_effort_options
            .as_ref()
            .is_some_and(|options| !options.is_empty())
            || self.supports_thinking_budget
            || self.supports_adaptive_thinking_budget
    }

    pub fn reasoning_type_string(&self) -> Option<String> {
        if self.supports_adaptive_thinking_budget {
            Some("anthropic_effort".to_string())
        } else if self.supports_thinking_budget {
            Some("anthropic_budget".to_string())
        } else if self
            .reasoning_effort_options
            .as_ref()
            .is_some_and(|options| !options.is_empty())
        {
            Some("effort".to_string())
        } else {
            None
        }
    }
}

impl HasBaseModelRecord for ChatModelRecord {
    fn base(&self) -> &BaseModelRecord {
        &self.base
    }

    fn base_mut(&mut self) -> &mut BaseModelRecord {
        &mut self.base
    }
}

fn default_base_model_record() -> BaseModelRecord {
    BaseModelRecord {
        enabled: default_true(),
        supports_cache_control: default_true(),
        ..Default::default()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct CapsMetadata {
    #[serde(default)]
    pub features: Vec<String>,
}

pub fn default_hf_tokenizer_template() -> String {
    "https://huggingface.co/$HF_MODEL/resolve/main/tokenizer.json".to_string()
}

pub fn normalize_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let s: String = String::deserialize(deserializer)?;
    Ok(s.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect())
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct DefaultModels {
    #[serde(default, alias = "code_chat_default_model", alias = "chat_model")]
    pub chat_default_model: String,
    #[serde(default)]
    pub chat_model_2: String,
    #[serde(default)]
    pub task_planner_agent_model: String,
    #[serde(default)]
    pub chat_thinking_model: String,
    #[serde(default)]
    pub chat_light_model: String,
    #[serde(default)]
    pub chat_buddy_model: String,
    #[serde(default)]
    pub chat_memory_model: String,
}

impl DefaultModels {
    fn qualify_model(model: &str, provider_name: Option<&str>) -> String {
        let Some(provider) = provider_name else {
            return model.to_string();
        };
        if model.is_empty() {
            return String::new();
        }
        if model.starts_with(&format!("{}/", provider)) {
            model.to_string()
        } else {
            format!("{}/{}", provider, model)
        }
    }

    pub fn apply_override(&mut self, other: &DefaultModels, provider_name: Option<&str>) {
        if !other.chat_default_model.is_empty() {
            self.chat_default_model = Self::qualify_model(&other.chat_default_model, provider_name);
        }
        if !other.chat_model_2.is_empty() {
            self.chat_model_2 = Self::qualify_model(&other.chat_model_2, provider_name);
        }
        if !other.task_planner_agent_model.is_empty() {
            self.task_planner_agent_model =
                Self::qualify_model(&other.task_planner_agent_model, provider_name);
        }
        if !other.chat_thinking_model.is_empty() {
            self.chat_thinking_model =
                Self::qualify_model(&other.chat_thinking_model, provider_name);
        }
        if !other.chat_light_model.is_empty() {
            self.chat_light_model = Self::qualify_model(&other.chat_light_model, provider_name);
        }
        if !other.chat_buddy_model.is_empty() {
            self.chat_buddy_model = Self::qualify_model(&other.chat_buddy_model, provider_name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_generic_means_images_only_without_detailed_modality_info() {
        let legacy: ChatModelRecord = serde_yaml::from_str("supports_multimodality: true").unwrap();
        assert!(legacy.supports_vision);
        let audio: ChatModelRecord = serde_yaml::from_str(
            "supports_multimodality: true\nsupports_audio: true\nsupports_file_upload: true",
        )
        .unwrap();
        let json = serde_json::to_value(audio).unwrap();
        assert_eq!(json["supports_multimodality"], true);
        assert_eq!(json["supports_audio"], true);
        for field in [
            "supports_vision",
            "supports_video",
            "supports_pdf",
            "supports_file_upload",
        ] {
            assert_eq!(json[field], false, "{field}");
        }
    }

    #[test]
    fn reasoning_support_and_type_strings_follow_precedence() {
        let none = ChatModelRecord::default();
        assert!(!none.has_reasoning_support());
        assert_eq!(none.reasoning_type_string(), None);

        let empty_effort = ChatModelRecord {
            reasoning_effort_options: Some(vec![]),
            ..Default::default()
        };
        assert!(!empty_effort.has_reasoning_support());
        assert_eq!(empty_effort.reasoning_type_string(), None);

        let effort = ChatModelRecord {
            reasoning_effort_options: Some(vec!["low".to_string(), "high".to_string()]),
            ..Default::default()
        };
        assert!(effort.has_reasoning_support());
        assert_eq!(effort.reasoning_type_string().as_deref(), Some("effort"));

        let budget = ChatModelRecord {
            reasoning_effort_options: Some(vec!["medium".to_string()]),
            supports_thinking_budget: true,
            ..Default::default()
        };
        assert!(budget.has_reasoning_support());
        assert_eq!(
            budget.reasoning_type_string().as_deref(),
            Some("anthropic_budget")
        );

        let adaptive = ChatModelRecord {
            reasoning_effort_options: Some(vec!["medium".to_string()]),
            supports_thinking_budget: true,
            supports_adaptive_thinking_budget: true,
            ..Default::default()
        };
        assert!(adaptive.has_reasoning_support());
        assert_eq!(
            adaptive.reasoning_type_string().as_deref(),
            Some("anthropic_effort")
        );
    }
}
