use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use refact_core::model_caps::ModelCapabilities;
use refact_core::provider_types::ProviderDefaults;

use crate::model_records::{
    CapsMetadata, ChatModelRecord, DefaultModels, default_hf_tokenizer_template,
};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CodeAssistantCaps {
    #[serde(flatten, skip_deserializing)]
    pub legacy_output: crate::legacy_output::LegacyCapsOutput,
    #[serde(skip_deserializing)]
    pub chat_models: IndexMap<String, Arc<ChatModelRecord>>,

    #[serde(flatten, skip_deserializing)]
    pub defaults: DefaultModels,

    #[serde(default)]
    pub caps_version: i64,

    #[serde(default)]
    pub customization: String,

    #[serde(default = "default_hf_tokenizer_template")]
    pub hf_tokenizer_template: String,

    #[serde(default)]
    pub metadata: CapsMetadata,

    #[serde(skip)]
    pub model_caps: Arc<HashMap<String, ModelCapabilities>>,

    #[serde(skip)]
    pub user_defaults: ProviderDefaults,

    #[serde(skip)]
    pub provider_base_names: HashMap<String, Vec<String>>,

    /// Per provider instance, the models its discovery listed, so a local projection can
    /// rebuild them under the committed provider instead of reusing whole records.
    #[serde(skip)]
    pub discovered_models: HashMap<String, Arc<DiscoveredModels>>,
}

/// Model metadata one provider's discovery returned, without runtime or credentials.
#[derive(Debug, Clone, Default)]
pub struct DiscoveredModels {
    /// The provider's OAuth auth epoch discovery ran under; `None` without OAuth.
    pub auth_epoch: Option<u64>,
    pub models: Vec<refact_core::provider_types::AvailableModel>,
    /// Dispatch authority under the discovery provider snapshot, by exact listed model id.
    /// The enclosing `discovered_models` map supplies the provider instance.
    pub model_authorities: HashMap<String, [u8; 32]>,
}

impl Default for CodeAssistantCaps {
    fn default() -> Self {
        Self {
            legacy_output: Default::default(),
            chat_models: IndexMap::new(),
            defaults: DefaultModels::default(),
            caps_version: 0,
            customization: String::new(),
            hf_tokenizer_template: default_hf_tokenizer_template(),
            metadata: CapsMetadata::default(),
            model_caps: Arc::new(HashMap::new()),
            user_defaults: ProviderDefaults::default(),
            provider_base_names: HashMap::new(),
            discovered_models: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obsolete_caps_input_cannot_enable_removed_models() {
        let caps: CodeAssistantCaps = serde_json::from_value(serde_json::json!({
            "completion_models": {"old/model": {"enabled": true}},
            "completion_default_model": "old/model",
            "embedding_model": {"name": "old/embedding"}
        }))
        .unwrap();
        let value = serde_json::to_value(caps).unwrap();
        assert_eq!(value["completion_models"], serde_json::json!({}));
        assert_eq!(value["completion_default_model"], "");
        assert_eq!(
            value["embedding_model"],
            serde_json::to_value(crate::legacy_output::LegacyDisabledEmbeddingOutput::default())
                .unwrap()
        );
    }

    #[test]
    fn serde_defaults_and_skip_fields_match_caps_contract() {
        let decoded: CodeAssistantCaps = serde_json::from_value(serde_json::json!({})).unwrap();

        assert!(decoded.legacy_output.completion_models.is_empty());
        assert!(decoded.chat_models.is_empty());
        assert_eq!(decoded.defaults, DefaultModels::default());
        assert_eq!(
            decoded.hf_tokenizer_template,
            default_hf_tokenizer_template()
        );
        assert!(decoded.model_caps.is_empty());
        assert!(decoded.provider_base_names.is_empty());

        let mut model_caps = HashMap::new();
        model_caps.insert(
            "provider/model".to_string(),
            ModelCapabilities {
                n_ctx: 123,
                ..Default::default()
            },
        );
        let mut caps = CodeAssistantCaps {
            model_caps: Arc::new(model_caps),
            ..Default::default()
        };
        caps.provider_base_names
            .insert("provider".to_string(), vec!["base".to_string()]);

        let value = serde_json::to_value(&caps).unwrap();
        assert!(value.get("model_caps").is_none());
        assert!(value.get("provider_base_names").is_none());
        assert!(value.get("user_defaults").is_none());
        assert!(value["metadata"].get("pricing").is_none());
    }
}
