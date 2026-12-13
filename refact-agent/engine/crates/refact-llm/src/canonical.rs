use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use refact_chat_api::ClaudeCodeIdentity;
use refact_core::chat_types::{ChatMessage, ChatUsage};
use crate::params::{CacheControl, CommonParams, ReasoningIntent};

pub use crate::codex::CodexMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentImage {
    pub digest: [u8; 32],
    pub message_id: String,
    pub slot: Option<usize>,
    pub may_upload: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model_id: String,
    #[serde(default)]
    pub native_web_search_enabled: bool,
    #[serde(skip)]
    pub append_only_history: bool,
    #[serde(skip)]
    pub codex_developer_instructions: bool,
    #[serde(skip)]
    pub codex_mode: Option<CodexMode>,
    #[serde(skip)]
    pub attachment_images: std::collections::HashMap<String, Vec<AttachmentImage>>,
    pub messages: Vec<ChatMessage>,
    pub params: CommonParams,
    #[serde(skip)]
    pub output_token_room: Option<usize>,
    #[serde(default)]
    pub reasoning: ReasoningIntent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<CanonicalToolChoice>,
    #[serde(default)]
    pub parallel_tool_calls: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    #[serde(default)]
    pub cache_control: CacheControl,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_identity: Option<ClaudeCodeIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        schema: Value,
        #[serde(default)]
        strict: bool,
    },
}

impl LlmRequest {
    pub fn new(model_id: String, messages: Vec<ChatMessage>) -> Self {
        Self {
            model_id,
            native_web_search_enabled: false,
            append_only_history: false,
            codex_developer_instructions: false,
            codex_mode: None,
            attachment_images: Default::default(),
            messages,
            params: CommonParams::default(),
            output_token_room: None,
            reasoning: ReasoningIntent::Off,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: false,
            stream: true,
            response_format: None,
            cache_control: CacheControl::Off,
            extra_body: None,
            previous_response_id: None,
            claude_code_identity: None,
        }
    }

    pub fn with_params(mut self, params: CommonParams) -> Self {
        self.params = params;
        self
    }

    pub fn with_tools(mut self, tools: Vec<Value>, choice: Option<CanonicalToolChoice>) -> Self {
        if !tools.is_empty() {
            self.tools = Some(tools);
            self.tool_choice = choice;
        }
        self
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningIntent) -> Self {
        self.reasoning = reasoning;
        self
    }

    pub fn with_parallel_tool_calls(mut self, parallel: bool) -> Self {
        self.parallel_tool_calls = parallel;
        self
    }

    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = cache_control;
        self
    }

    pub fn with_previous_response_id(mut self, previous_response_id: Option<String>) -> Self {
        self.previous_response_id = previous_response_id;
        self
    }

    pub fn with_claude_code_identity(mut self, identity: Option<ClaudeCodeIdentity>) -> Self {
        self.claude_code_identity = identity;
        self
    }

    #[cfg(test)]
    pub fn with_extra_body(mut self, extra: std::collections::HashMap<String, Value>) -> Self {
        self.extra_body = Some(extra.into_iter().collect());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalToolChoice {
    Auto,
    None,
    Required,
    Function { name: String },
}

impl Default for CanonicalToolChoice {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone)]
pub enum LlmStreamDelta {
    Activity,
    AppendContent {
        text: String,
        /// Content block index for per-block content tracking (Anthropic interleaved output).
        /// When set, the content text is associated with a specific content block.
        block_index: Option<u64>,
    },
    AppendResponsesText {
        text: String,
    },
    FinalizeResponsesText {
        text: String,
    },
    AppendReasoning {
        text: String,
        /// Content block index for per-block reasoning tracking (Anthropic interleaved thinking).
        /// When set, the reasoning text is associated with a specific thinking block.
        block_index: Option<u64>,
    },
    FinalizeReasoning {
        text: String,
        block_index: Option<u64>,
    },
    AppendKeyedReasoning {
        text: String,
        reasoning_key: String,
    },
    FinalizeKeyedReasoning {
        text: String,
        reasoning_key: String,
    },
    SetToolCalls {
        tool_calls: Vec<Value>,
    },
    FinalizeToolCalls {
        tool_calls: Vec<Value>,
    },
    SetThinkingBlocks {
        blocks: Vec<Value>,
    },
    AddCitation {
        citation: Value,
    },
    AddServerContentBlock {
        block: Value,
    },
    SetUsage {
        usage: ChatUsage,
    },
    SetFinishReason {
        reason: String,
    },
    MergeExtra {
        extra: serde_json::Map<String, Value>,
    },
    Done,
}
