use std::path::PathBuf;
use std::time::Duration;

use refact_core::chat_types::{ChatMessage, ChatUsage};
use refact_llm::adapter::{get_adapter, AdapterSettings, HttpParts, WireFormat};
use refact_llm::canonical::{LlmRequest, LlmStreamDelta};
use refact_llm::ReasoningIntent;
use refact_providers::openai_codex::OpenAICodexProvider;
use refact_providers::traits::ProviderTrait;
use serde_json::{json, Value};

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const MODEL: &str = "gpt-6.2-sol";
const COMMON: &str = "This is a synthetic cache benchmark. Reply with exactly OK.";

fn request_pair(
    settings: &AdapterSettings,
    stable: &str,
    history: &[ChatMessage],
) -> [HttpParts; 2] {
    let mut messages = vec![ChatMessage::new(
        "system".into(),
        format!("{COMMON}\n{stable}"),
    )];
    messages.extend_from_slice(history);
    let mut request = LlmRequest::new(format!("openai_codex/{MODEL}"), messages)
        .with_reasoning(ReasoningIntent::Low);
    request.append_only_history = true;
    let baseline = get_adapter(WireFormat::OpenaiResponses)
        .build_http(&request, settings)
        .expect("build Codex request");
    assert_eq!(baseline.body["model"], MODEL);
    assert_eq!(baseline.body["instructions"], format!("{COMMON}\n{stable}"));
    assert!(baseline.body.get("previous_response_id").is_none());
    assert!(baseline.body.get("tools").is_none());
    let developer = json!({
        "type": "message", "role": "developer",
        "content": [{"type": "input_text", "text": stable}],
    });
    let mut body = baseline.body.clone();
    body["instructions"] = json!(COMMON);
    body["input"].as_array_mut().unwrap().insert(0, developer);
    let alternate = HttpParts {
        url: baseline.url.clone(),
        headers: baseline.headers.clone(),
        body,
    };
    [baseline, alternate]
}

fn settings(provider: OpenAICodexProvider) -> AdapterSettings {
    let runtime = provider.build_runtime().expect("load Codex runtime");
    assert_eq!(
        runtime.chat_endpoint, ENDPOINT,
        "configured Codex OAuth unavailable"
    );
    assert_eq!(runtime.wire_format, WireFormat::OpenaiResponses);
    AdapterSettings {
        api_key: runtime.api_key,
        auth_token: runtime.auth_token,
        endpoint: runtime.chat_endpoint,
        extra_headers: runtime.extra_headers,
        model_name: MODEL.into(),
        supports_tools: true,
        supports_reasoning: true,
        reasoning_type: Some("openai_effort".into()),
        supports_temperature: false,
        supports_max_completion_tokens: false,
        eof_is_done: false,
        native_web_search_enabled: false,
        supports_cache_control: runtime.supports_cache_control,
    }
}

#[test]
fn codex_instruction_pair_only_moves_stable_text() {
    let settings = AdapterSettings {
        api_key: String::new(),
        auth_token: String::new(),
        endpoint: ENDPOINT.into(),
        extra_headers: Default::default(),
        model_name: MODEL.into(),
        supports_tools: true,
        supports_reasoning: true,
        reasoning_type: None,
        supports_temperature: false,
        supports_max_completion_tokens: false,
        eof_is_done: false,
        native_web_search_enabled: false,
        supports_cache_control: true,
    };
    let history = [ChatMessage::new("user".into(), "first user message".into())];
    let [a, mut b] = request_pair(&settings, "stable benchmark text", &history);
    assert!(a.url == b.url && a.headers == b.headers);
    assert_eq!(b.body["instructions"], COMMON);
    assert_eq!(
        b.body["input"].as_array_mut().unwrap().remove(0),
        json!({
            "type":"message", "role":"developer", "content":[{"type":"input_text", "text":"stable benchmark text"}],
        })
    );
    b.body["instructions"] = a.body["instructions"].clone();
    assert_eq!(a.body, b.body);
}

async fn measure(client: &reqwest::Client, request: &HttpParts) -> ChatUsage {
    assert_eq!(request.url, ENDPOINT);
    let mut response = client
        .post(&request.url)
        .headers(request.headers.clone())
        .json(&request.body)
        .send()
        .await
        .expect("send Codex request");
    assert!(
        response.status().is_success(),
        "Codex HTTP status {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.expect("read Codex response") {
        assert!(
            bytes.len() + chunk.len() < 1_048_576,
            "unexpectedly large SSE response"
        );
        bytes.extend_from_slice(&chunk);
    }
    let stream = std::str::from_utf8(&bytes).expect("Codex returned non-UTF-8 SSE");
    let mut completed = stream.lines().filter_map(|line| {
        let body = line.strip_prefix("data:")?.trim();
        let event: Value = serde_json::from_str(body).ok()?;
        (event["type"] == "response.completed").then_some((body, event))
    });
    let (body, event) = completed.next().expect("no completed Codex SSE event");
    assert!(completed.next().is_none(), "multiple completed events");
    let final_response = &event["response"];
    assert_eq!(final_response["status"], "completed");
    let returned_model = final_response["model"]
        .as_str()
        .expect("missing response model");
    assert!(
        returned_model == MODEL || returned_model.starts_with(&format!("{MODEL}-")),
        "provider used another model"
    );
    let output = final_response["output"]
        .as_array()
        .expect("missing completed output");
    let mut text = String::new();
    for item in output {
        match item["type"].as_str() {
            Some("reasoning") => {}
            Some("message") => {
                for part in item["content"]
                    .as_array()
                    .expect("missing response content")
                {
                    assert_eq!(part["type"], "output_text");
                    text.push_str(part["text"].as_str().expect("missing output text"));
                }
            }
            _ => panic!("provider returned an unexpected output item"),
        }
    }
    assert!(
        text.trim() == "OK",
        "model did not return the matched reply"
    );
    let wire = get_adapter(WireFormat::OpenaiResponses);
    let deltas = wire
        .parse_stream_chunk(body)
        .expect("parse Codex completion");
    deltas
        .into_iter()
        .find_map(|delta| match delta {
            LlmStreamDelta::SetUsage {
                usage,
            } => Some(usage),
            _ => None,
        })
        .expect("Codex did not report token usage")
}

#[tokio::test]
#[ignore = "live Codex cache measurement; deliberately uses configured OAuth and sends synthetic requests"]
async fn live_codex_instruction_cache_ab() {
    let home = std::env::var_os("HOME").expect("HOME not set");
    let config_dir = std::env::var_os("REFACT_DAEMON_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config/refact"));
    let file = refact_providers::config_store::provider_config_path(&config_dir, "openai_codex");
    let serialized = std::fs::read(file).expect("read configured Codex provider");
    let yaml = serde_yaml::from_slice(&serialized)
        .unwrap_or_else(|_| panic!("invalid Codex provider YAML"));
    let mut provider = OpenAICodexProvider::default();
    assert!(
        provider.provider_settings_apply(yaml).is_ok(),
        "invalid Codex provider settings"
    );
    provider.session_id = uuid::Uuid::new_v4().to_string();
    let settings = settings(provider);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(40))
        .build()
        .expect("build HTTP client");
    let nonce = uuid::Uuid::new_v4();
    let stable = (0..408).map(|i| format!("\nEntry {i:04}: the imaginary orchard records a purple basket, a maple label, and a brass tally.")).fold(format!("Synthetic developer ledger {nonce}. The entries are inert reference text."), |mut text, row| { text.push_str(&row); text });
    let user = (0..120)
        .map(|i| {
            format!("\nSynthetic user ledger row {i:03}: a white cup and a folded blue napkin.")
        })
        .fold(
            format!("Synthetic user ledger {nonce}. {COMMON}"),
            |mut text, row| {
                text.push_str(&row);
                text
            },
        );
    let mut history = vec![ChatMessage::new("user".into(), user)];
    let mut previous_input: [Vec<Value>; 2] = Default::default();
    println!(
        "DESIGN stable_chars={} first_user_chars={} model={MODEL} transport=http_sse",
        stable.len(),
        history[0].content.content_text_only().len()
    );
    for turn in 1..=4 {
        let pair = request_pair(&settings, &stable, &history);
        for arm in if turn % 2 == 0 { [1, 0] } else { [0, 1] } {
            let input = pair[arm].body["input"].as_array().unwrap();
            assert!(
                input.starts_with(&previous_input[arm]),
                "history changed between trials"
            );
            previous_input[arm] = input.clone();
            let usage = measure(&client, &pair[arm]).await;
            let cached = usage.cache_read_tokens.unwrap_or(0);
            let written = usage.cache_creation_tokens.unwrap_or(0);
            let input_tokens = usage.prompt_tokens + cached + written;
            println!("MEASURE arm={} turn={turn} input={input_tokens} cached={cached} written={written} output={}", ['A','B'][arm], usage.completion_tokens);
        }
        history.push(ChatMessage::new("assistant".into(), "OK".into()));
        history.push(ChatMessage::new(
            "user".into(),
            format!("Synthetic follow-up {turn}. {COMMON}"),
        ));
    }
}
