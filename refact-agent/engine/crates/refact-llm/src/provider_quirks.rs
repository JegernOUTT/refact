use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Value};

use refact_core::chat_types::ChatContent;
use crate::adapter::AdapterSettings;
use crate::canonical::LlmRequest;
use crate::params::ReasoningIntent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefactProvider {
    Qwen,
    Zhipu,
}

fn refact_provider(model_id: &str) -> Option<RefactProvider> {
    let (provider, _) = model_id.split_once('/')?;
    match provider {
        "qwen" => Some(RefactProvider::Qwen),
        "zhipu" => Some(RefactProvider::Zhipu),
        _ => None,
    }
}

fn reasoning_requested(intent: &ReasoningIntent) -> bool {
    !matches!(intent, ReasoningIntent::Off | ReasoningIntent::NoReasoning)
}

fn is_github_copilot_endpoint(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "api.githubcopilot.com" || host.starts_with("copilot-api.")
}

pub fn is_github_copilot_request(req: &LlmRequest, settings: &AdapterSettings) -> bool {
    req.model_id.starts_with("github_copilot/")
        || req.model_id.starts_with("github-copilot/")
        || is_github_copilot_endpoint(&settings.endpoint)
}

pub fn is_opencode_responses_endpoint(endpoint: &str) -> bool {
    is_opencode_inference_endpoint(endpoint, "openai/v1/responses")
}

pub(crate) fn is_opencode_inference_endpoint(endpoint: &str, protocol_path: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("opencode.ai")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path() == format!("/inference/{protocol_path}")
            || url.path() == format!("/inference/go/{protocol_path}"))
}

fn content_has_image(content: &ChatContent) -> bool {
    match content {
        ChatContent::Multimodal(elements) => elements.iter().any(|element| element.is_image()),
        _ => false,
    }
}

fn request_has_image(req: &LlmRequest) -> bool {
    req.messages
        .iter()
        .any(|message| content_has_image(&message.content))
}

fn github_copilot_initiator(req: &LlmRequest) -> &'static str {
    req.messages
        .iter()
        .rev()
        .find(|message| message.role != "context_file")
        .map(|message| {
            if message.role == "user" {
                "user"
            } else {
                "agent"
            }
        })
        .unwrap_or("user")
}

pub fn apply_github_copilot_request_headers(
    headers: &mut HeaderMap,
    req: &LlmRequest,
    settings: &AdapterSettings,
) {
    if !is_github_copilot_request(req, settings) {
        return;
    }

    headers.insert(
        "Openai-Intent",
        HeaderValue::from_static("conversation-edits"),
    );
    headers.insert(
        "x-initiator",
        HeaderValue::from_static(github_copilot_initiator(req)),
    );

    if request_has_image(req) {
        headers.insert("Copilot-Vision-Request", HeaderValue::from_static("true"));
    } else {
        headers.remove("Copilot-Vision-Request");
    }
}

pub fn uses_openai_provider_reasoning_controls(req: &LlmRequest) -> bool {
    matches!(
        refact_provider(&req.model_id),
        Some(RefactProvider::Qwen | RefactProvider::Zhipu)
    )
}

pub fn apply_openai_chat_body_quirks(
    body: &mut Value,
    req: &LlmRequest,
    settings: &AdapterSettings,
) {
    let Some(provider) = refact_provider(&req.model_id) else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    match provider {
        RefactProvider::Qwen => {
            obj.remove("reasoning_effort");
            let enabled = reasoning_requested(&req.reasoning);
            if enabled || settings.supports_reasoning {
                obj.insert("enable_thinking".to_string(), json!(enabled));
                if let ReasoningIntent::BudgetTokens(budget) = req.reasoning {
                    if enabled {
                        obj.insert("thinking_budget".to_string(), json!(budget));
                    }
                } else {
                    obj.remove("thinking_budget");
                }
            }
        }
        RefactProvider::Zhipu => {
            obj.remove("reasoning_effort");
            let enabled = reasoning_requested(&req.reasoning);
            if enabled || settings.supports_reasoning {
                let thinking_type = if enabled { "enabled" } else { "disabled" };
                obj.insert("thinking".to_string(), json!({"type": thinking_type}));
            }
        }
    }
}

fn remove_anthropic_reasoning_blocks(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        content.retain(|block| {
            !matches!(
                block.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        });
        if content.is_empty() {
            content.push(json!({"type": "text", "text": "(empty)"}));
        }
    }
}

pub fn remove_anthropic_unsupported_fields(body: &mut Value, settings: &AdapterSettings) {
    if !body.is_object() {
        return;
    }

    if !settings.supports_tools {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("tools");
            obj.remove("tool_choice");
        }
    }
    if !settings.supports_reasoning {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("thinking");
            obj.remove("output_config");
        }
        remove_anthropic_reasoning_blocks(body);
    }
}
