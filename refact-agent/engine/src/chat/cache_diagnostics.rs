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
const MALFORMED_HISTORY: &str = "Reply not sent: preparation produced invalid provider history.";
const CHANGED_HISTORY: &str = "Reply not sent: preparation changed already-sent provider history. Compress the chat or start a new chat before continuing.";

pub(super) fn sent_history_route(
    model_id: &str,
    model_name: &str,
    wire: WireFormat,
    url: &str,
) -> String {
    sha256_hex(&serde_json::json!([SENT_HISTORY_SCHEMA, model_id, model_name, wire, url]))
}

pub(super) struct PreparedSentHistory {
    checkpoint: SentProviderHistory,
    prefix_digests: Vec<[u8; 32]>,
}

impl PreparedSentHistory {
    pub(super) fn checkpoint(
        &self,
        previous: Option<&SentProviderHistory>,
    ) -> Result<&SentProviderHistory, String> {
        if let Some(previous) = previous.filter(|old| old.route == self.checkpoint.route) {
            let mut digest = [0; 32];
            if hex::decode_to_slice(&previous.digest, &mut digest).is_err()
                || self.prefix_digests.get(previous.len) != Some(&digest)
            {
                return Err(CHANGED_HISTORY.into());
            }
        }
        Ok(&self.checkpoint)
    }
}

pub(super) fn prepare_sent_history(
    route: String,
    body: &Value,
    wire: WireFormat,
    check_cancelled: impl Fn() -> Result<(), String>,
) -> Result<PreparedSentHistory, String> {
    let body = body.as_object().ok_or(MALFORMED_HISTORY)?;
    let (request, key) = match wire {
        WireFormat::OpenaiResponses => (body, "input"),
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

    let mut rolling = Sha256::new();
    rolling.update(SENT_HISTORY_SCHEMA);
    let mut encoded = Vec::new();
    extend_history_digest(&mut rolling, &mut encoded, &head)?;
    let mut prefix_digests: Vec<[u8; 32]> = Vec::with_capacity(items.len() + 1);
    prefix_digests.push(rolling.clone().finalize().into());
    for item in items {
        check_cancelled()?;
        if !item.is_object() {
            return Err(MALFORMED_HISTORY.into());
        }
        let mut item = canonicalize_json(item);
        if wire == WireFormat::AnthropicMessages {
            if let Some(content) = item.get_mut("content") {
                remove_cache_markers(content);
            }
        }
        extend_history_digest(&mut rolling, &mut encoded, &item)?;
        prefix_digests.push(rolling.clone().finalize().into());
    }
    let checkpoint = SentProviderHistory {
        route,
        len: items.len(),
        digest: hex::encode(prefix_digests[items.len()]),
    };
    Ok(PreparedSentHistory {
        checkpoint,
        prefix_digests,
    })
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
    prepare_sent_history(route, body, wire, || Ok(()))?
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
    fn sent_history_rejects_malformed_envelopes_even_without_a_checkpoint() {
        use WireFormat::*;

        for (wire, body) in [
            (OpenaiChatCompletions, json!({})),
            (OllamaNative, json!({"messages": null})),
            (AnthropicMessages, json!({"messages": [null]})),
            (OpenaiResponses, json!([])),
            (OpenaiResponses, json!({"input": "not an array"})),
            (OpenaiResponses, json!({"input": null})),
            (GoogleCloudCode, json!({"contents": []})),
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
            check_sent_history("claude".into(), &next, wire, Some(&previous)).unwrap().len,
            2,
        );
        next["messages"][0]["content"][0]["text"] = json!("changed");
        assert_eq!(
            check_sent_history("claude".into(), &next, wire, Some(&previous)).unwrap_err(),
            CHANGED_HISTORY,
        );
    }
}
