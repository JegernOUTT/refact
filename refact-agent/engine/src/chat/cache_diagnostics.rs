use std::collections::BTreeMap;

use refact_chat_api::SentProviderHistory;
use refact_core::llm_types::WireFormat;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<_, _> = object
                .iter()
                .map(|(key, value)| (key.clone(), canonicalize_json(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.iter().map(canonicalize_json).collect()),
        scalar => scalar.clone(),
    }
}

pub fn sha256_hex(value: &Value) -> String {
    let canonical = canonicalize_json(value);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRequestHashes {
    pub tools_sha256: Option<String>,
    pub system_sha256: Option<String>,
    pub messages_sha256: Option<String>,
    pub full_body_sha256: String,
}

pub fn compute_provider_request_hashes(body: &Value) -> ProviderRequestHashes {
    let messages = body.get("messages").or_else(|| body.get("input"));
    let system = body
        .get("system")
        .or_else(|| body.get("instructions"))
        .or_else(|| first_system_message(messages));

    ProviderRequestHashes {
        tools_sha256: body.get("tools").map(sha256_hex),
        system_sha256: system.map(sha256_hex),
        messages_sha256: messages.map(sha256_hex),
        full_body_sha256: sha256_hex(body),
    }
}

pub fn log_provider_request_hashes(chat_id: Option<&str>, model: &str, body: &Value) {
    if !tracing::enabled!(target: "cache_diag", tracing::Level::INFO) {
        return;
    }

    let hashes = compute_provider_request_hashes(body);
    let tools_sha = hashes.tools_sha256.as_deref();
    let system_sha = hashes.system_sha256.as_deref();
    let messages_sha = hashes.messages_sha256.as_deref();

    tracing::info!(
        target: "cache_diag",
        chat_id = ?chat_id,
        model = ?model,
        tools = ?tools_sha,
        system = ?system_sha,
        messages = ?messages_sha,
        full = ?hashes.full_body_sha256,
        "provider_request_hashes"
    );
}

fn first_system_message(messages: Option<&Value>) -> Option<&Value> {
    messages?
        .as_array()?
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("system"))
}

const SENT_HISTORY_SCHEMA: &str = "sent-provider-history-v2";
const LITELLM_CHAT_HISTORY_SCHEMA: &str = "sent-provider-history-v2/litellm-chat";
const MALFORMED_HISTORY: &str = "Reply not sent: preparation produced invalid provider history.";
pub(super) const CHANGED_HISTORY: &str = "Reply not sent: preparation changed already-sent provider history. Compress the chat or start a new chat before continuing.";

pub(super) fn sent_history_route(
    model_id: &str,
    model_name: &str,
    wire: WireFormat,
    url: &str,
) -> String {
    sha256_hex(&serde_json::json!([
        SENT_HISTORY_SCHEMA,
        model_id,
        model_name,
        wire,
        url
    ]))
}

pub(super) struct PreparedSentHistory {
    checkpoint: SentProviderHistory,
    prefix_digests: Vec<[u8; 32]>,
    conversation_digests: Vec<[u8; 32]>,
    omits_tool_declarations: bool,
    disables_tool_choice: bool,
    verified_legacy_checkpoint: Option<SentProviderHistory>,
}

impl PreparedSentHistory {
    pub(super) fn with_image_projection_start(mut self, start: Option<usize>) -> Self {
        self.checkpoint.image_projection_start = start;
        self
    }

    pub(super) fn candidate(&self) -> &SentProviderHistory {
        &self.checkpoint
    }

    pub(super) fn changed_from(
        &self,
        previous: Option<&SentProviderHistory>,
    ) -> Result<bool, String> {
        let Some(previous) = previous.filter(|old| old.route == self.checkpoint.route) else {
            return Ok(false);
        };
        if hex::decode_to_slice(&previous.digest, &mut [0; 32]).is_err()
            || previous.image_projection_start.is_some_and(|start| start > previous.len)
        {
            return Err(MALFORMED_HISTORY.into());
        }
        Ok(!matches_checkpoint(&self.prefix_digests, previous)
            && self.verified_legacy_checkpoint.as_ref() != Some(previous))
    }

    pub(super) fn checkpoint(
        &self,
        previous: Option<&SentProviderHistory>,
    ) -> Result<&SentProviderHistory, String> {
        self.checkpoint_for_phase(previous, false, false)
    }

    pub(super) fn omits_tool_declarations(&self) -> bool {
        self.omits_tool_declarations
    }

    pub(super) fn checkpoint_for_phase(
        &self,
        previous: Option<&SentProviderHistory>,
        terminal: bool,
        runner: bool,
    ) -> Result<&SentProviderHistory, String> {
        if terminal && !(self.omits_tool_declarations || self.disables_tool_choice) {
            return Err("A terminal runner turn still permits provider tool calls.".into());
        }
        if self.changed_from(previous)? {
            let same_conversation = previous.is_some_and(|previous| {
                (terminal && self.omits_tool_declarations || (runner && previous.terminal_without_tools))
                    && previous.conversation_digest.as_ref().is_some_and(|digest| {
                        self.conversation_digests.get(previous.len)
                            .is_some_and(|actual| hex::encode(actual) == *digest)
                    })
            });
            if !same_conversation {
                return Err(CHANGED_HISTORY.into());
            }
        }
        Ok(&self.checkpoint)
    }
}

fn matches_checkpoint(digests: &[[u8; 32]], previous: &SentProviderHistory) -> bool {
    let mut digest = [0; 32];
    hex::decode_to_slice(&previous.digest, &mut digest).is_ok()
        && digests.get(previous.len) == Some(&digest)
}

#[cfg(test)]
pub(super) fn prepare_sent_history(
    route: String,
    body: &Value,
    wire: WireFormat,
    litellm: bool,
    previous: Option<&SentProviderHistory>,
    check_cancelled: impl Fn() -> Result<(), String>,
) -> Result<PreparedSentHistory, String> {
    prepare_sent_history_with_tool_order(
        route,
        body,
        wire,
        litellm,
        previous,
        None,
        check_cancelled,
    )
}

pub(super) fn prepare_sent_history_with_tool_order(
    route: String,
    body: &Value,
    wire: WireFormat,
    litellm: bool,
    previous: Option<&SentProviderHistory>,
    tool_order: Option<&crate::llm::adapters::openai_chat::ToolResultOrder>,
    check_cancelled: impl Fn() -> Result<(), String>,
) -> Result<PreparedSentHistory, String> {
    let body = body.as_object().ok_or(MALFORMED_HISTORY)?;
    let (request, key) = match wire {
        WireFormat::OpenaiResponses => (body, "input"),
        WireFormat::GoogleCloudCode if body.contains_key("contents") => (body, "contents"),
        WireFormat::GoogleCloudCode => (
            body.get("request")
                .and_then(Value::as_object)
                .ok_or(MALFORMED_HISTORY)?,
            "contents",
        ),
        WireFormat::OpenaiChatCompletions
        | WireFormat::AnthropicMessages
        | WireFormat::OllamaNative => (body, "messages"),
    };
    let items = match request.get(key) {
        Some(Value::Array(items)) => items.as_slice(),
        None if wire == WireFormat::OpenaiResponses => &[],
        _ => return Err(MALFORMED_HISTORY.into()),
    };
    let mut head = ["system", "instructions", "systemInstruction", "tools"]
        .map(|key| canonicalize_json(request.get(key).unwrap_or(&Value::Null)));
    if wire == WireFormat::AnthropicMessages {
        remove_cache_markers(&mut head[0]);
        remove_cache_markers(&mut head[3]);
    }

    let litellm_chat = litellm && wire == WireFormat::OpenaiChatCompletions;
    let mut rolling = Sha256::new();
    rolling.update(if litellm_chat {
        LITELLM_CHAT_HISTORY_SCHEMA
    } else {
        SENT_HISTORY_SCHEMA
    });
    let mut encoded = Vec::new();
    let mut conversation = rolling.clone();
    extend_history_digest(&mut conversation, &mut encoded, &&head[..3])?;
    let mut conversation_digests = Vec::with_capacity(items.len() + 1);
    conversation_digests.push(conversation.clone().finalize().into());
    extend_history_digest(&mut rolling, &mut encoded, &head)?;
    let mut prefix_digests: Vec<[u8; 32]> = Vec::with_capacity(items.len() + 1);
    prefix_digests.push(rolling.clone().finalize().into());
    for item in items {
        check_cancelled()?;
        if !item.is_object() {
            return Err(MALFORMED_HISTORY.into());
        }
        let mut item = canonicalize_json(item);
        if let Some(content) = item.get_mut("content") {
            if wire == WireFormat::AnthropicMessages {
                remove_cache_markers(content);
            } else if litellm_chat {
                normalize_litellm_cache_content(content);
            }
        }
        extend_history_digest(&mut rolling, &mut encoded, &item)?;
        prefix_digests.push(rolling.clone().finalize().into());
        // Reuse the same encoded item frame for both digest chains.
        conversation.update((encoded.len() as u64).to_be_bytes());
        conversation.update(&encoded);
        conversation_digests.push(conversation.clone().finalize().into());
    }
    let mut verified_legacy_checkpoint = None;
    if let Some(previous) = previous.filter(|previous| {
        litellm_chat
            && previous.route == route
            && previous.len <= items.len()
            && !matches_checkpoint(&prefix_digests, previous)
    }) {
        let prefix = &items[..previous.len];
        let indices = tool_order.and_then(|order| order.legacy_prefix(previous.len));
        let verified_order = if let Some(indices) = indices {
            verify_legacy_litellm_checkpoint(
                indices.iter().map(|&index| &prefix[index]),
                &head,
                previous,
                true,
                &check_cancelled,
            )?
        } else {
            false
        };
        if verified_order
            || verify_legacy_litellm_checkpoint(prefix.iter(), &head, previous, false, &check_cancelled)?
        {
            verified_legacy_checkpoint = Some(previous.clone());
        }
    }
    let checkpoint = SentProviderHistory {
        route,
        len: items.len(),
        digest: hex::encode(prefix_digests[items.len()]),
        conversation_digest: Some(hex::encode(conversation_digests[items.len()])),
        terminal_without_tools: false,
        image_projection_start: None,
    };
    Ok(PreparedSentHistory {
        checkpoint,
        prefix_digests,
        conversation_digests,
        omits_tool_declarations: head[3].is_null() || head[3].as_array().is_some_and(Vec::is_empty),
        disables_tool_choice: match wire {
            WireFormat::OpenaiChatCompletions | WireFormat::OpenaiResponses =>
                request.get("tool_choice").and_then(Value::as_str) == Some("none"),
            WireFormat::AnthropicMessages =>
                request.get("tool_choice").and_then(|choice| choice.get("type")).and_then(Value::as_str) == Some("none"),
            WireFormat::GoogleCloudCode | WireFormat::OllamaNative => false,
        },
        verified_legacy_checkpoint,
    })
}

fn normalize_litellm_cache_content(content: &mut Value) {
    remove_cache_markers(content);
    *content =
        super::cache_guard::canonicalize_content_shape(std::mem::take(content), Some("content"));
}

fn verify_legacy_litellm_checkpoint<'a>(
    items: impl ExactSizeIterator<Item = &'a Value>,
    head: &[Value; 4],
    previous: &SentProviderHistory,
    reordered: bool,
    check_cancelled: &impl Fn() -> Result<(), String>,
) -> Result<bool, String> {
    let mut previous_items = Vec::with_capacity(items.len());
    for item in items {
        check_cancelled()?;
        let mut item = item.clone();
        if let Some(content) = item.get_mut("content") {
            normalize_litellm_cache_content(content);
        }
        previous_items.push(item);
    }
    let matches = |items: &[Value], schema: &str| -> Result<bool, String> {
        let mut digest = Sha256::new();
        digest.update(schema);
        let mut encoded = Vec::new();
        extend_history_digest(&mut digest, &mut encoded, head)?;
        for item in items {
            check_cancelled()?;
            extend_history_digest(&mut digest, &mut encoded, &canonicalize_json(item))?;
        }
        Ok(hex::encode(digest.finalize()) == previous.digest)
    };
    if (reordered && matches(&previous_items, LITELLM_CHAT_HISTORY_SCHEMA)?)
        || matches(&previous_items, SENT_HISTORY_SCHEMA)?
    {
        return Ok(true);
    }
    check_cancelled()?;
    crate::llm::adapters::openai_chat::inject_litellm_cache_control(&mut previous_items);
    matches(&previous_items, SENT_HISTORY_SCHEMA)
}

fn extend_history_digest(
    rolling: &mut Sha256,
    encoded: &mut Vec<u8>,
    frame: &impl serde::Serialize,
) -> Result<(), String> {
    encoded.clear();
    serde_json::to_writer(&mut *encoded, frame).map_err(|_| MALFORMED_HISTORY.to_owned())?;
    rolling.update((encoded.len() as u64).to_be_bytes());
    rolling.update(encoded.as_slice());
    Ok(())
}

#[cfg(test)]
pub(super) fn check_sent_history(
    route: String,
    body: &Value,
    wire: WireFormat,
    previous: Option<&SentProviderHistory>,
) -> Result<SentProviderHistory, String> {
    prepare_sent_history(route, body, wire, false, previous, || Ok(()))?
        .checkpoint(previous)
        .cloned()
}

fn remove_cache_markers(blocks: &mut Value) {
    if let Some(blocks) = blocks.as_array_mut() {
        for block in blocks {
            if let Some(object) = block.as_object_mut() {
                object.shift_remove("cache_control");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skill_activation_updates_preserve_sent_provider_history() {
        use refact_core::chat_types::ChatMessage;
        use refact_llm::adapter::{get_adapter, AdapterSettings};
        use refact_llm::canonical::LlmRequest;
        let settings = AdapterSettings {
            api_key: String::new(), auth_token: String::new(),
            endpoint: "https://example.invalid/v1/chat/completions".into(),
            extra_headers: Default::default(), model_name: "test-model".into(),
            supports_tools: true, supports_reasoning: false, reasoning_type: None,
            supports_temperature: true, supports_max_completion_tokens: false,
            eof_is_done: false, native_web_search_enabled: false, supports_cache_control: false,
        };
        for wire in [WireFormat::OpenaiChatCompletions, WireFormat::OpenaiResponses, WireFormat::AnthropicMessages] {
            let mut request = LlmRequest::new("test-model".into(), vec![
                ChatMessage::new("system".into(), "stable instructions".into()),
                ChatMessage::new("user".into(), "first request".into()),
            ]);
            request.append_only_history = true;
            let mut previous = None;
            for index in [Some("skill one"), Some("skill two"), None, None] {
                if let Some(update) = crate::ext::skill_activation::next_skill_update(&request.messages, &[], index) {
                    request.messages.push(update);
                }
                let body = get_adapter(wire).build_http(&request, &settings).unwrap().body;
                let checkpoint = prepare_sent_history("route".into(), &body, wire, false, previous.as_ref(), || Ok(())).unwrap();
                previous = Some(checkpoint.checkpoint(previous.as_ref()).unwrap().clone());
                request.messages.push(ChatMessage::new("assistant".into(), "reply".into()));
                request.messages.push(ChatMessage::new("user".into(), "continue".into()));
            }
        }
    }

    #[test]
    fn terminal_choice_preserves_declarations_and_rejects_schema_or_history_drift() {
        let prepare = |body| {
            prepare_sent_history("route".into(), &body, WireFormat::OpenaiChatCompletions, false, None, || Ok(())).unwrap()
        };
        let first = prepare(json!({
            "messages": [{"role":"user", "content":"first"}],
            "tools": [{"name":"python"}],
        }));
        let previous = first.checkpoint(None).unwrap();
        let mut terminal = json!({
            "messages": [{"role":"user", "content":"first"}, {"role":"user", "content":"finish"}],
            "tools": [{"name":"python"}],
            "tool_choice": "none",
        });
        let checked = prepare(terminal.clone());
        assert!(!checked.omits_tool_declarations());
        assert!(checked.checkpoint_for_phase(Some(previous), true, true).is_ok());
        terminal["tool_choice"] = json!("auto");
        assert!(prepare(terminal.clone()).checkpoint_for_phase(Some(previous), true, true).is_err());
        terminal["tool_choice"] = json!("none");
        terminal["tools"][0]["name"] = json!("other");
        assert!(prepare(terminal.clone()).checkpoint_for_phase(Some(previous), true, true).is_err());
        terminal["tools"][0]["name"] = json!("python");
        terminal["messages"][0]["content"] = json!("edited");
        assert!(prepare(terminal).checkpoint_for_phase(Some(previous), true, true).is_err());
    }

    #[test]
    fn terminal_tool_removal_checks_the_same_conversation_prefix() {
        let prepare = |body: Value| {
            prepare_sent_history("route".into(), &body, WireFormat::OpenaiResponses, false, None, || Ok(())).unwrap()
        };
        let first = prepare(json!({"instructions":"stable", "input":[{"content":"first"}], "tools":[{"name":"cat"}]}));
        let previous = first.checkpoint(None).unwrap();
        let terminal = prepare(json!({"instructions":"stable", "input":[{"content":"first"},{"content":"finish"}]}));
        assert!(terminal.checkpoint(Some(previous)).is_err());
        let mut checkpoint = terminal.checkpoint_for_phase(Some(previous), true, true).unwrap().clone();
        checkpoint.terminal_without_tools = true;
        let resumed = prepare(json!({"instructions":"stable", "input":[{"content":"first"},{"content":"finish"},{"content":"next"}], "tools":[{"name":"cat"}]}));
        assert!(resumed.checkpoint_for_phase(Some(&checkpoint), false, true).is_ok());
        assert!(resumed.checkpoint_for_phase(Some(&checkpoint), true, true).is_err());
        let edited = prepare(json!({"instructions":"changed", "input":[{"content":"first"}]}));
        assert!(edited.checkpoint_for_phase(Some(previous), true, true).is_err());
        let edited = prepare(json!({"instructions":"stable", "input":[{"content":"changed"}]}));
        assert!(edited.checkpoint_for_phase(Some(previous), true, true).is_err());
    }

    #[test]
    fn sent_history_rejects_malformed_envelopes_even_without_a_checkpoint() {
        use WireFormat::*;

        for (wire, body) in [
            (OpenaiChatCompletions, json!({})),
            (OllamaNative, json!({"messages": null})),
            (AnthropicMessages, json!({"messages": [null]})),
            (OpenaiResponses, json!([])),
            (OpenaiResponses, json!({"input": "not an array"})),
            (OpenaiResponses, json!({"input": null})),
            (GoogleCloudCode, json!({"contents": null})),
            (GoogleCloudCode, json!({"request": []})),
            (GoogleCloudCode, json!({"request": {"contents": {}}})),
        ] {
            assert_eq!(
                check_sent_history("new-route".into(), &body, wire, None).unwrap_err(),
                MALFORMED_HISTORY,
                "{wire}: {body}",
            );
        }
    }

    #[test]
    fn sent_history_treats_intentional_responses_omission_as_empty_but_checks_head() {
        let wire = WireFormat::OpenaiResponses;
        let omitted = json!({"instructions": "first"});
        let previous = check_sent_history("route".into(), &omitted, wire, None).unwrap();
        assert_eq!(previous.len, 0);
        let explicit = json!({"instructions": "first", "input": []});
        assert_eq!(
            check_sent_history("route".into(), &explicit, wire, Some(&previous)).unwrap(),
            previous,
        );
        let changed = json!({"instructions": "second", "input": [{"role": "user"}]});
        assert_eq!(
            check_sent_history("route".into(), &changed, wire, Some(&previous)).unwrap_err(),
            CHANGED_HISTORY,
        );
        assert_eq!(
            check_sent_history("other-route".into(), &changed, wire, Some(&previous))
                .unwrap()
                .len,
            1,
        );
    }

    #[test]
    fn repaired_litellm_tool_order_accepts_only_the_exact_saved_history() {
        use crate::llm::adapters::openai_chat::OpenAiChatAdapter;
        use crate::llm::{CacheControl, LlmRequest};

        let wire = WireFormat::OpenaiChatCompletions;
        let settings = litellm_test_settings();
        let mut messages: Vec<refact_core::chat_types::ChatMessage> = serde_json::from_value(json!([
            {"role":"system", "content":"Instructions"},
            {"role":"user", "content":"Open a review"},
            {"role":"assistant", "content":"", "tool_calls":[{"id":"call_review", "type":"function", "function":{"name":"review_open", "arguments":"{}"}}]},
            {"role":"cd_instruction", "content":"WORKTREE_ENABLED", "tool_call_id":"worktree_enabled"},
            {"role":"tool", "content":"Review opened", "tool_call_id":"call_review"}
        ])).unwrap();
        let render = |messages| {
            let mut request = LlmRequest::new("litellm/claude-sonnet".into(), messages)
                .with_cache_control(CacheControl::Ephemeral);
            request.append_only_history = true;
            OpenAiChatAdapter
                .build_http_before_tool_result_order(&request, &settings)
                .unwrap()
        };
        let (rejected, _) = render(messages.clone());
        assert_eq!(rejected.body["messages"][3]["role"], "user");
        assert_eq!(rejected.body["messages"][4]["role"], "tool");
        let saved =
            prepare_sent_history("sonnet".into(), &rejected.body, wire, true, None, || Ok(()))
                .unwrap()
                .candidate()
                .clone();
        let saved: SentProviderHistory =
            serde_json::from_value(serde_json::to_value(saved).unwrap()).unwrap();
        let truncated = prepare_sent_history(
            "sonnet".into(),
            &json!({"messages": &rejected.body["messages"].as_array().unwrap()[..4]}),
            wire,
            true,
            None,
            || Ok(()),
        )
        .unwrap()
        .candidate()
        .clone();

        messages.push(refact_core::chat_types::ChatMessage::new(
            "user".into(),
            "Continue".into(),
        ));
        let (mut corrected, order) = render(messages);
        order.apply(&mut corrected);
        assert_eq!(corrected.body["messages"][3]["tool_call_id"], "call_review");
        assert_eq!(corrected.body["messages"][4]["role"], "user");
        let checkpoint = |body: &Value, previous: &SentProviderHistory| {
            prepare_sent_history_with_tool_order(
                "sonnet".into(),
                body,
                wire,
                true,
                Some(previous),
                Some(&order),
                || Ok(()),
            )?
            .checkpoint(Some(previous))
            .cloned()
        };
        assert!(prepare_sent_history(
            "sonnet".into(),
            &corrected.body,
            wire,
            true,
            Some(&saved),
            || Ok(())
        )
        .unwrap()
        .checkpoint(Some(&saved))
        .is_err());
        let repaired = checkpoint(&corrected.body, &saved).unwrap();
        let older_saved = check_sent_history("sonnet".into(), &rejected.body, wire, None).unwrap();
        assert_ne!(older_saved.digest, saved.digest);
        assert_eq!(checkpoint(&corrected.body, &older_saved).unwrap(), repaired);
        assert_ne!(repaired.digest, saved.digest);
        assert_eq!(repaired.len, 6);
        assert_eq!(checkpoint(&corrected.body, &repaired).unwrap(), repaired);
        assert_eq!(
            checkpoint(&corrected.body, &truncated).unwrap_err(),
            CHANGED_HISTORY
        );
        for (index, changed) in [
            (1, "Changed user prompt"),
            (3, "Changed tool result"),
            (4, "Changed notice"),
        ] {
            let mut body = corrected.body.clone();
            body["messages"][index]["content"] = json!(changed);
            assert_eq!(checkpoint(&body, &saved).unwrap_err(), CHANGED_HISTORY);
        }
    }

    fn litellm_test_settings() -> crate::llm::adapter::AdapterSettings {
        crate::llm::adapter::AdapterSettings {
            api_key: String::new(),
            auth_token: String::new(),
            endpoint: "http://localhost/v1/chat/completions".into(),
            extra_headers: [(
                crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
                "litellm".into(),
            )]
            .into(),
            model_name: "claude-sonnet".into(),
            supports_tools: true,
            supports_reasoning: true,
            reasoning_type: None,
            supports_temperature: false,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: true,
        }
    }

    #[test]
    fn litellm_tool_continuation_preserves_legacy_and_current_history() {
        use crate::llm::adapter::LlmWireAdapter;
        use crate::llm::adapters::openai_chat::OpenAiChatAdapter;
        use crate::llm::{CacheControl, LlmRequest};
        use refact_core::chat_types::ChatMessage;

        let wire = WireFormat::OpenaiChatCompletions;
        let settings = litellm_test_settings();
        let mut messages: Vec<ChatMessage> = serde_json::from_value(json!([
            {"role":"system", "content":"instructions"},
            {"role":"cd_instruction", "content":"workspace"},
            {"role":"user", "content":"context one"},
            {"role":"user", "content":"context two"},
            {"role":"user", "content":[{"m_type":"image/png", "m_content":"aW1hZ2U="}]},
            {"role":"user", "content":"use the tool"},
            {"role":"assistant", "content":"calling", "tool_calls":[{"id":"call_1", "index":0, "type":"function", "function":{"name":"python", "arguments":"{}"}}]},
            {"role":"tool", "content":"done", "tool_call_id":"call_1"}
        ])).unwrap();
        let render = |messages| {
            let mut request = LlmRequest::new("litellm/claude-sonnet".into(), messages)
                .with_cache_control(CacheControl::Ephemeral)
                .with_tools(vec![json!({"type":"function", "function":{"name":"python", "parameters":{"type":"object"}}})], None);
            request.append_only_history = true;
            OpenAiChatAdapter
                .build_http(&request, &settings)
                .unwrap()
                .body
        };
        let first = render(messages[..6].to_vec());
        let next = render(messages.clone());
        assert!(first["messages"][5]["content"][0]
            .get("cache_control")
            .is_some());
        assert_eq!(next["messages"][5]["content"], "use the tool");
        assert!(next["messages"][7]["content"][0]
            .get("cache_control")
            .is_some());
        let legacy = check_sent_history("sonnet".into(), &first, wire, None).unwrap();
        assert_eq!(
            check_sent_history("sonnet".into(), &next, wire, Some(&legacy)).unwrap_err(),
            CHANGED_HISTORY
        );
        let prepare = |body: &Value, previous: Option<&SentProviderHistory>| {
            prepare_sent_history("sonnet".into(), body, wire, true, previous, || Ok(()))
                .and_then(|prepared| prepared.checkpoint(previous).cloned())
        };
        let current = prepare(&first, None).unwrap();
        let upgraded = prepare(&next, Some(&legacy)).unwrap();
        assert_eq!(upgraded, prepare(&next, Some(&current)).unwrap());
        assert_eq!(upgraded.len, 8);
        assert_ne!(legacy.digest, current.digest);
        messages.push(ChatMessage::new("assistant".into(), "done".into()));
        assert_eq!(prepare(&render(messages), Some(&upgraded)).unwrap().len, 9);
        for (path, value) in [
            ("/messages/0/content/0/text", json!("changed instructions")),
            ("/messages/5/content", json!("changed request")),
            (
                "/messages/4/content/0/image_url/url",
                json!("data:image/png;base64,Yg=="),
            ),
            ("/tools/0/function/parameters/type", json!("string")),
        ] {
            let mut changed = next.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert_eq!(
                prepare(&changed, Some(&legacy)).unwrap_err(),
                CHANGED_HISTORY,
                "{path}"
            );
            assert_eq!(
                prepare(&changed, Some(&current)).unwrap_err(),
                CHANGED_HISTORY,
                "{path}"
            );
        }
        let mut changed_tool_result = next;
        changed_tool_result["messages"][7]["content"][0]["text"] = json!("rewritten output");
        assert_eq!(
            prepare(&changed_tool_result, Some(&upgraded)).unwrap_err(),
            CHANGED_HISTORY
        );
    }

    #[test]
    fn sent_history_keeps_anthropic_marker_normalization_and_canonical_keys() {
        let first = json!({
            "system": [{"text": "head", "type": "text", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "first", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [{"text": "sent", "type": "text"}]}],
        });
        let wire = WireFormat::AnthropicMessages;
        let previous = check_sent_history("claude".into(), &first, wire, None).unwrap();
        let mut next = json!({
            "system": [{"type": "text", "text": "head"}],
            "tools": [{"input_schema": {"type": "object"}, "name": "first", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"content": [{"cache_control": {"type": "ephemeral"}, "type": "text", "text": "sent"}], "role": "user"},
                {"role": "assistant", "content": "appended"},
            ],
        });
        assert_eq!(
            check_sent_history("claude".into(), &next, wire, Some(&previous))
                .unwrap()
                .len,
            2,
        );
        next["messages"][0]["content"][0]["text"] = json!("changed");
        assert_eq!(
            check_sent_history("claude".into(), &next, wire, Some(&previous)).unwrap_err(),
            CHANGED_HISTORY,
        );
    }
}
