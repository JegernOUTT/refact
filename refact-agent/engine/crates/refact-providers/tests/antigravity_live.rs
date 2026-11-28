use std::{path::PathBuf, time::Duration};

use refact_core::chat_types::{ChatContent, ChatMessage, ChatToolCall, MultimodalElement};
use refact_llm::adapter::{get_adapter, AdapterSettings, WireFormat};
use refact_llm::canonical::{LlmRequest, LlmStreamDelta};
use refact_providers::google_antigravity::GoogleAntigravityProvider;
use refact_providers::google_antigravity_oauth::refresh_access_token;
use refact_providers::traits::ProviderTrait;
use serde_json::{json, Value};

const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAA00lEQVR4AQHIADf/AP8AAP8AAP8AAP8AAP8AAP8AAP8AAP8AAAD/AAD/AAD/AAD/AAD/AAD/AAD/AAD/AAAA/wAA/wAA/wAA/wAA/wAA/wAA/wAA/wAAAP8AAP8AAP8AAP8AAP8AAP8AAP8AAP8AAAD/AAD/AAD/AAD/AAD/AAD/AAD/AAD/AAAA/wAA/wAA/wAA/wAA/wAA/wAA/wAA/wAAAP8AAP8AAP8AAP8AAP8AAP8AAP8AAP8AAAD/AAD/AAD/AAD/AAD/AAD/AAD/AAD/AAAo/z/BgmUMEAAAAABJRU5ErkJggg==";

async fn send(
    client: &reqwest::Client,
    settings: &AdapterSettings,
    input: &LlmRequest,
) -> (String, Vec<ChatToolCall>) {
    let adapter = get_adapter(WireFormat::GoogleCloudCode);
    let request = adapter
        .build_http(input, settings)
        .expect("build Antigravity wire request");
    assert_eq!(
        request.url,
        "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse"
    );
    let mut response = client
        .post(&request.url)
        .headers(request.headers)
        .json(&request.body)
        .send()
        .await
        .unwrap_or_else(|error| {
            panic!(
                "Antigravity transport failed: timeout={}, connect={}",
                error.is_timeout(),
                error.is_connect()
            )
        });
    assert!(
        response.status().is_success(),
        "Antigravity HTTP {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.expect("read Antigravity SSE") {
        assert!(
            bytes.len() + chunk.len() <= 1024 * 1024,
            "oversized Antigravity SSE"
        );
        bytes.extend_from_slice(&chunk);
    }
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut finished = false;
    let mut used_tokens = false;
    for data in std::str::from_utf8(&bytes)
        .expect("UTF-8 Antigravity SSE")
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
    {
        for delta in adapter
            .parse_stream_chunk(data.trim())
            .expect("parse Antigravity SSE")
        {
            match delta {
                LlmStreamDelta::AppendContent {
                    text: chunk, ..
                } => text.push_str(&chunk),
                LlmStreamDelta::FinalizeToolCalls {
                    tool_calls,
                } => {
                    calls.extend(
                        tool_calls
                            .into_iter()
                            .map(|value| serde_json::from_value(value).expect("decode tool call")),
                    );
                }
                LlmStreamDelta::SetUsage {
                    usage,
                } => used_tokens |= usage.prompt_tokens > 0,
                LlmStreamDelta::SetFinishReason {
                    ..
                } => finished = true,
                _ => {}
            }
        }
    }
    assert!(finished, "missing Antigravity finish event");
    assert!(used_tokens, "missing Antigravity usage event");
    (text, calls)
}

#[tokio::test]
#[ignore = "requires configured Antigravity OAuth; sends only synthetic text and pixels"]
async fn live_antigravity_stream_image_and_tool_replay() {
    let config = std::env::var_os("REFACT_DAEMON_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".config/refact")
        });
    let instance = std::env::var("REFACT_LIVE_ANTIGRAVITY_INSTANCE")
        .unwrap_or_else(|_| "google_antigravity".into());
    assert!(instance
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
    let file = refact_providers::config_store::provider_config_path(&config, &instance);
    let yaml = std::fs::read(file).expect("read configured Antigravity instance");
    let mut provider = GoogleAntigravityProvider::default();
    provider
        .provider_settings_apply(
            serde_yaml::from_slice(&yaml).unwrap_or_else(|_| panic!("invalid Antigravity YAML")),
        )
        .unwrap_or_else(|_| panic!("invalid Antigravity settings"));
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .expect("client");
    if provider.oauth_tokens.expires_at <= chrono::Utc::now().timestamp_millis() + 60_000 {
        provider.oauth_tokens = refresh_access_token(&client, &provider.oauth_tokens.refresh_token)
            .await
            .unwrap_or_else(|_| panic!("could not refresh configured Antigravity OAuth"));
    }
    let runtime = provider.build_runtime().expect("Antigravity runtime");
    assert!(runtime.enabled, "Antigravity instance is not enabled");
    assert_eq!(runtime.wire_format, WireFormat::GoogleCloudCode);
    let selected = std::env::var("REFACT_LIVE_ANTIGRAVITY_MODEL").ok();
    let models = provider
        .fetch_available_models(&client, &Default::default())
        .await;
    let model = models
        .into_iter()
        .filter(|model| {
            model.enabled
                && model.supports_tools
                && model.id.starts_with("gemini")
                && selected.as_ref().is_none_or(|id| id == &model.id)
        })
        .map(|model| model.id)
        .next()
        .expect("no enabled Gemini model advertised by Antigravity discovery");
    eprintln!("Testing configured Antigravity model {model}");
    let settings = AdapterSettings {
        api_key: runtime.api_key,
        auth_token: runtime.auth_token,
        endpoint: runtime.chat_endpoint,
        extra_headers: runtime.extra_headers,
        model_name: model.clone(),
        supports_tools: true,
        supports_reasoning: true,
        reasoning_type: None,
        supports_temperature: false,
        supports_max_completion_tokens: true,
        eof_is_done: false,
        native_web_search_enabled: false,
        supports_cache_control: false,
    };
    let plain = ChatMessage::new("user".into(), "Reply with exactly STREAM_OK.".into());
    let make = |messages| {
        let mut request = LlmRequest::new(format!("{instance}/{model}"), messages);
        request.append_only_history = true;
        request
    };
    let (text, calls) = send(&client, &settings, &make(vec![plain])).await;
    assert_eq!(text.trim(), "STREAM_OK");
    assert!(calls.is_empty());
    let visual = ChatMessage {
        role: "user".into(),
        content: ChatContent::Multimodal(vec![
            MultimodalElement {
                m_type: "text".into(),
                m_content: "What is the dominant color? Reply with one basic English color word."
                    .into(),
            },
            MultimodalElement {
                m_type: "image/png".into(),
                m_content: RED_PNG.into(),
            },
        ]),
        ..Default::default()
    };
    let (text, _) = send(&client, &settings, &make(vec![visual])).await;
    assert_eq!(
        text.trim().trim_end_matches('.').to_ascii_lowercase(),
        "red"
    );
    let prompt = ChatMessage::new("user".into(), "Call fixture_lookup to get the fixture token. Then reply with only the token returned, without punctuation.".into());
    let tools = vec![
        json!({"type":"function", "function":{"name":"fixture_lookup", "description":"Returns the synthetic fixture token", "parameters":{"type":"object", "properties":{}}}}),
    ];
    let request = make(vec![prompt.clone()]).with_tools(tools.clone(), None);
    let (text, mut calls) = send(&client, &settings, &request).await;
    assert_eq!(calls.len(), 1, "expected one fixture_lookup call");
    let call = calls.remove(0);
    assert_eq!(call.function.name, "fixture_lookup");
    assert!(
        call.extra_content
            .as_ref()
            .and_then(|v| v.get("thoughtSignature"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "missing Antigravity tool signature"
    );
    let call_id = call.id.clone();
    let assistant = ChatMessage {
        tool_calls: Some(vec![call]),
        ..ChatMessage::new("assistant".into(), text)
    };
    let output = ChatMessage {
        tool_call_id: call_id,
        ..ChatMessage::new("tool".into(), "FIXTURE_79".into())
    };
    let (text, calls) = send(
        &client,
        &settings,
        &make(vec![prompt, assistant, output]).with_tools(tools, None),
    )
    .await;
    assert_eq!(text.trim(), "FIXTURE_79");
    assert!(calls.is_empty());
    eprintln!(
        "Antigravity live verified text, image, signed tool continuation and usage on {model}"
    );
}
