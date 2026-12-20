use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};

use refact_core::chat_types::ChatUsage;
use crate::adapter::{
    AdapterSettings, HttpParts, LlmWireAdapter, StreamParseError, extract_extra_fields,
    insert_extra_headers,
};
use crate::canonical::{CanonicalToolChoice, CodexMode, LlmRequest, LlmStreamDelta, ResponseFormat};
use crate::params::ReasoningIntent;

pub const CODEX_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";

/// Fields that cannot be overridden via extra_body for security
const PROTECTED_FIELDS: &[&str] = &[
    "model",
    "input",
    "stream",
    "tools",
    "tool_choice",
    "instructions",
    "include",
    "store",
    "previous_response_id",
    "conversation",
    "top_p",
];

pub struct OpenAiResponsesAdapter;

const CHATGPT_BACKEND_DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

const ALL_INCLUDE_FIELDS: &[&str] = &[
    // Tool outputs / results
    "web_search_call.results",
    "web_search_call.action.sources",
    "file_search_call.results",
    "code_interpreter_call.outputs",
    "computer_call_output.output.image_url",
    // Message extras
    "message.input_image.image_url",
];

fn supports_openai_include_extensions(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host == "api.openai.com")
}

impl LlmWireAdapter for OpenAiResponsesAdapter {
    fn build_http_with_images(
        &self,
        req: &LlmRequest,
        settings: &AdapterSettings,
        wire_images: &mut crate::adapter::WireImages,
    ) -> Result<HttpParts, String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !settings.api_key.is_empty() {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", settings.api_key))
                    .map_err(|e| format!("invalid api_key for header: {e}"))?,
            );
        }
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&format!("refact-lsp {}", env!("CARGO_PKG_VERSION")))
                .unwrap_or_else(|_| HeaderValue::from_static("refact-lsp")),
        );

        insert_extra_headers(&mut headers, &settings.extra_headers);
        crate::provider_quirks::apply_github_copilot_request_headers(&mut headers, req, settings);

        let codex = settings.endpoint == CODEX_ENDPOINT;
        if req.codex_mode.is_some() && (!codex || !req.append_only_history) {
            return Err("Codex turn modes require the ChatGPT Codex chat route".into());
        }
        let special = matches!(
            req.codex_mode,
            Some(CodexMode::Persistent | CodexMode::Ultra)
        );
        if special && (!settings.supports_reasoning || !settings.supports_tools) {
            return Err("This Codex model does not support agent reasoning".into());
        }
        let (mut input, mut instructions) = convert_to_responses_format(
            &req.messages,
            req.append_only_history,
            req.codex_mode.is_some(),
            wire_images,
        );
        let mut body = json!({
            "model": settings.model_name,
            "stream": req.stream,
        });

        // ChatGPT backend (Codex-style) only accepts a minimal set of fields:
        // model, instructions, input, tools, tool_choice, parallel_tool_calls,
        // reasoning, store, stream, stream_options, include, text.
        // It rejects max_output_tokens, temperature, frequency_penalty, stop, etc.
        let is_chatgpt_backend = settings.endpoint.contains("chatgpt.com/backend-api");
        let supports_openai_include_extensions =
            supports_openai_include_extensions(&settings.endpoint);

        let is_opencode =
            crate::provider_quirks::is_opencode_responses_endpoint(&settings.endpoint);
        let supports_response_storage = !is_chatgpt_backend && !is_opencode;
        body["store"] = json!(supports_response_storage);

        if is_chatgpt_backend {
            // ChatGPT backend rejects most sampling params.
        } else {
            body["max_output_tokens"] = json!(req.params.max_tokens);

            if settings.supports_temperature {
                if let Some(temp) = req.params.temperature {
                    body["temperature"] = json!(temp);
                }

                if let Some(top_p) = req.params.top_p {
                    body["top_p"] = json!(top_p);
                }
            }

            if let Some(freq_penalty) = req.params.frequency_penalty {
                body["frequency_penalty"] = json!(freq_penalty);
            }
        }

        if is_chatgpt_backend && req.append_only_history && req.codex_developer_instructions {
            if let Some(text) = instructions.take().filter(|text| !text.trim().is_empty()) {
                if input.is_null() {
                    input = json!([]);
                }
                if let Some(items) = input.as_array_mut() {
                    items.insert(
                        0,
                        json!({
                            "type": "message",
                            "role": "developer",
                            "content": [{"type": "input_text", "text": text}],
                        }),
                    );
                }
            }
        }

        if !input.is_null() {
            // ChatGPT backend uses store=false, so reasoning items (rs_*) aren't
            // persisted server-side. Sending them back causes 404 "Item not found".
            if is_chatgpt_backend {
                if let Some(arr) = input.as_array() {
                    let filtered: Vec<_> = arr
                        .iter()
                        .filter(|item| {
                            item.get("type").and_then(|t| t.as_str()) != Some("reasoning")
                        })
                        .cloned()
                        .collect();
                    body["input"] = json!(filtered);
                } else {
                    body["input"] = input;
                }
            } else {
                body["input"] = input;
            }
        }
        match instructions.as_deref() {
            Some(inst) if !inst.trim().is_empty() => {
                body["instructions"] = json!(inst);
            }
            _ if is_chatgpt_backend => {
                body["instructions"] = json!(CHATGPT_BACKEND_DEFAULT_INSTRUCTIONS);
            }
            _ => {}
        }

        if supports_response_storage {
            if let Some(prev) = &req.previous_response_id {
                if !prev.is_empty() {
                    body["previous_response_id"] = json!(prev);
                }
            }
        }

        if settings.supports_tools {
            if let Some(tools) = &req.tools {
                if !tools.is_empty() {
                    body["tools"] = convert_tools_to_responses(tools);
                    if let Some(choice) = &req.tool_choice {
                        body["tool_choice"] = tool_choice_to_responses(choice);
                    }
                    if req.parallel_tool_calls {
                        body["parallel_tool_calls"] = json!(true);
                    }
                }
            }
        } else if req.tools.is_some() {
            tracing::warn!(
                "model {} does not support tools, skipping tools in request",
                settings.model_name
            );
        }

        if settings.supports_reasoning {
            let effort = match (&req.reasoning, req.codex_mode) {
                (_, Some(CodexMode::Persistent)) => Some("disabled"),
                (ReasoningIntent::Max, _) if codex || supports_openai_include_extensions => {
                    Some("max")
                }
                (effort, _) => effort.to_openai_effort(),
            };
            if let Some(effort) = effort {
                body["reasoning"] = json!({"effort": effort, "summary": "auto"});
                if is_chatgpt_backend && req.stream {
                    body["stream_options"] = json!({
                        "reasoning_summary_delivery": "sequential_cutoff"
                    });
                }
            }
            body.as_object_mut().map(|obj| obj.remove("temperature"));
            body.as_object_mut().map(|obj| obj.remove("top_p"));
        }

        if supports_openai_include_extensions {
            let mut include_fields: Vec<&str> = ALL_INCLUDE_FIELDS.to_vec();
            if settings.supports_reasoning {
                include_fields.push("reasoning.encrypted_content");
            }
            body["include"] = json!(include_fields);
        }

        if !is_chatgpt_backend && !req.params.stop.is_empty() {
            body["stop"] = json!(req.params.stop);
        }

        if let Some(ref response_format) = req.response_format {
            body["text"] = response_format_to_responses(response_format);
        }

        if let Some(extra) = &req.extra_body {
            // Fields the ChatGPT backend rejects — block even via extra_body.
            const CHATGPT_REJECTED: &[&str] = &[
                "max_output_tokens",
                "max_tokens",
                "max_completion_tokens",
                "temperature",
                "top_p",
                "frequency_penalty",
                "stop",
            ];
            if let Some(obj) = body.as_object_mut() {
                for (k, v) in extra {
                    if special && matches!(k.as_str(), "reasoning" | "reasoning_effort") {
                        return Err("Cannot override reasoning in a Codex turn mode".into());
                    }
                    if PROTECTED_FIELDS.contains(&k.as_str())
                        || (is_chatgpt_backend && k == "stream_options")
                    {
                        tracing::warn!(
                            "extra_body attempted to override protected field '{}', ignoring",
                            k
                        );
                        continue;
                    }
                    if is_chatgpt_backend && CHATGPT_REJECTED.contains(&k.as_str()) {
                        tracing::warn!(
                            "extra_body field '{}' rejected by ChatGPT backend, ignoring",
                            k
                        );
                        continue;
                    }
                    obj.insert(k.clone(), v.clone());
                }
            }
        }

        tracing::info!(
            model = %settings.model_name,
            endpoint = %settings.endpoint,
            stream = %req.stream,
            max_tokens = %req.params.max_tokens,
            temperature = ?req.params.temperature,
            frequency_penalty = ?req.params.frequency_penalty,
            stop_sequences = ?req.params.stop.len(),
            tools_count = ?req.tools.as_ref().map(|t| t.len()),
            tool_choice = ?req.tool_choice,
            reasoning = ?req.reasoning,
            response_format = ?req.response_format.is_some(),
            messages_count = %req.messages.len(),
            "openai responses adapter request"
        );

        Ok(HttpParts {
            url: settings.endpoint.clone(),
            headers,
            body,
        })
    }

    fn parse_stream_chunk(&self, data: &str) -> Result<Vec<LlmStreamDelta>, StreamParseError> {
        let trimmed = data.trim();

        if trimmed.is_empty() {
            return Err(StreamParseError::Skip);
        }

        let json: Value = serde_json::from_str(trimmed)
            .map_err(|e| StreamParseError::MalformedChunk(format!("json parse: {e}")))?;

        Self::parse_stream_event(&json)
    }
}

impl OpenAiResponsesAdapter {
    pub fn parse_stream_event(json: &Value) -> Result<Vec<LlmStreamDelta>, StreamParseError> {
        let event_type = json.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let mut deltas = Vec::new();

        // IMPORTANT: Some Responses events (e.g. MCP/tool failures) legitimately carry an `error` field.
        // Only treat errors as fatal when the event itself is a fatal error lifecycle event.
        if let Some(error) = json.get("error").filter(|e| !e.is_null()) {
            if event_type == "error" {
                let mut error_msg = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown error")
                    .to_string();
                if let Some(code) = error.get("code").and_then(|c| c.as_str()) {
                    error_msg = format!("{code}: {error_msg}");
                }
                if let Some(error_type) = error.get("type").and_then(|t| t.as_str()) {
                    error_msg = format!("{error_type}: {error_msg}");
                }
                return Err(StreamParseError::FatalError(error_msg));
            }
        }

        match event_type {
            // ── Response lifecycle (extract ID only, no server content block) ──
            "response.created" | "response.queued" | "response.in_progress" => {
                push_response_id(&json, &mut deltas);
            }

            // ── Text content streaming ──
            "response.output_text.delta" => {
                if let Some(delta) = json.get("delta").and_then(|d| d.as_str()) {
                    deltas.push(LlmStreamDelta::AppendResponsesText {
                        text: delta.to_string(),
                    });
                }
            }

            // Text already accumulated via output_text.delta — skip redundant .done
            "response.output_text.done" => {
                tracing::trace!("output_text.done (redundant, text already streamed via deltas)");
            }

            // Raw reasoning content is not safe for end-user display.
            "response.reasoning.delta" | "response.reasoning_text.delta" => {
                if json
                    .get("delta")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                {
                    deltas.push(LlmStreamDelta::Activity);
                }
            }

            // Summary deltas keep standard Responses streams live. Sequential-cutoff may only
            // expose a partial heading here; reasoning_summary_text.done is authoritative.
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = json.get("delta").and_then(|value| value.as_str()) {
                    deltas.push(LlmStreamDelta::AppendKeyedReasoning {
                        text: delta.to_string(),
                        reasoning_key: reasoning_summary_key(&json),
                    });
                }
            }
            "response.reasoning_summary_text.done" => {
                if let Some(text) = json.get("text").and_then(|value| value.as_str()) {
                    if !text.is_empty() {
                        deltas.push(LlmStreamDelta::FinalizeKeyedReasoning {
                            text: text.to_string(),
                            reasoning_key: reasoning_summary_key(&json),
                        });
                    }
                }
            }

            // Reasoning summary part lifecycle events carry boundaries, not authoritative text.
            "response.reasoning_summary_part.added" => {
                tracing::trace!("reasoning_summary_part.added (summary part opened)");
            }
            "response.reasoning_summary_part.done" => {
                tracing::trace!(
                    "reasoning_summary_part.done (summary text captured by reasoning_summary_text.done)"
                );
            }

            // ── Refusal streaming ──
            "response.refusal.delta" => {
                if let Some(delta) = json.get("delta").and_then(|d| d.as_str()) {
                    deltas.push(LlmStreamDelta::AppendResponsesText {
                        text: delta.to_string(),
                    });
                }
            }

            // ── Built-in tool lifecycle events (preserve as server content blocks) ──
            "response.web_search_call.searching"
            | "response.web_search_call.in_progress"
            | "response.web_search_call.completed"
            | "response.file_search_call.searching"
            | "response.file_search_call.in_progress"
            | "response.file_search_call.completed"
            | "response.code_interpreter_call.interpreting"
            | "response.code_interpreter_call.in_progress"
            | "response.code_interpreter_call.completed"
            | "response.image_generation_call.generating"
            | "response.image_generation_call.in_progress"
            | "response.image_generation_call.completed"
            | "response.image_generation_call.partial_image"
            | "response.audio.delta"
            | "response.audio.done"
            | "response.audio.transcript.delta"
            | "response.audio.transcript.done"
            | "response.code_interpreter_call_code.delta"
            | "response.code_interpreter_call_code.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done"
            | "response.mcp_call_arguments.delta"
            | "response.mcp_call_arguments.done"
            | "response.mcp_call.in_progress"
            | "response.mcp_call.completed"
            | "response.mcp_call.failed"
            | "response.mcp_list_tools.in_progress"
            | "response.mcp_list_tools.completed"
            | "response.mcp_list_tools.failed" => {
                deltas.push(LlmStreamDelta::AddServerContentBlock {
                    block: json!({
                        "type": event_type,
                        "payload": json,
                    }),
                });
            }

            // ── Redundant lifecycle/done events — data already captured by deltas ──
            "response.reasoning_text.done"
            | "response.refusal.done"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.metadata"
            | "responsesapi.websocket_timing" => {
                tracing::trace!("{} (redundant/lifecycle, skipping)", event_type);
            }
            "keepalive" => deltas.push(LlmStreamDelta::Activity),

            // ── Text annotations (citations in output text) ──
            "response.output_text.annotation.added" => {
                if let Some(annotation) = json.get("annotation") {
                    deltas.push(LlmStreamDelta::AddCitation {
                        citation: annotation.clone(),
                    });
                }
            }

            // ── Function call / output item start ──
            "response.output_item.added" => {
                if let Some(item) = json.get("item") {
                    let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    match item_type {
                        "function_call" => {
                            if let Some(tc) = extract_tool_call_from_item(item, &json) {
                                deltas.push(LlmStreamDelta::SetToolCalls {
                                    tool_calls: vec![tc],
                                });
                            }
                        }
                        // Server-executed tools: register as srvtoolu_ but no content block yet
                        // (the real content arrives in output_item.done)
                        "web_search_call"
                        | "file_search_call"
                        | "code_interpreter_call"
                        | "computer_call"
                        | "image_generation_call"
                        | "mcp_call" => {
                            if let Some(tc) = extract_server_tool_call_from_output_item(item, &json)
                            {
                                deltas.push(LlmStreamDelta::SetToolCalls {
                                    tool_calls: vec![tc],
                                });
                            }
                        }
                        // reasoning, message, etc. — just "starting", no useful data yet
                        _ => {
                            tracing::trace!(
                                "output_item.added type={} (no content yet)",
                                item_type
                            );
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(tc) = extract_tool_call_delta(&json) {
                    deltas.push(LlmStreamDelta::SetToolCalls {
                        tool_calls: vec![tc],
                    });
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(tc) = extract_tool_call_final(&json) {
                    deltas.push(LlmStreamDelta::FinalizeToolCalls {
                        tool_calls: vec![tc],
                    });
                }
            }

            // ── Output item completion ──
            "response.output_item.done" => {
                if let Some(item) = json.get("item") {
                    let item_type = item.get("type").and_then(|t| t.as_str());
                    match item_type {
                        Some("function_call") => {
                            if let Some(tc) = extract_tool_call_from_item(item, &json) {
                                deltas.push(LlmStreamDelta::FinalizeToolCalls {
                                    tool_calls: vec![tc],
                                });
                            }
                        }
                        Some("web_search_call") => {
                            deltas.push(LlmStreamDelta::AddServerContentBlock {
                                block: json!({
                                    "type": "web_search_call",
                                    "payload": item,
                                }),
                            });
                            if let Some(results) = item.get("results").and_then(|r| r.as_array()) {
                                for result in results {
                                    deltas.push(LlmStreamDelta::AddCitation {
                                        citation: result.clone(),
                                    });
                                }
                            }
                        }
                        Some("reasoning") => {
                            deltas.push(LlmStreamDelta::SetThinkingBlocks {
                                blocks: vec![item.clone()],
                            });
                            let item_id = item.get("id").and_then(|v| v.as_str());
                            let output_index = json.get("output_index").and_then(|v| v.as_u64());
                            for (text, key) in safe_reasoning_summaries(item, item_id, output_index)
                            {
                                deltas.push(LlmStreamDelta::FinalizeKeyedReasoning {
                                    text,
                                    reasoning_key: key,
                                });
                            }
                        }
                        // Server-executed tools with results — emit content block
                        Some("file_search_call")
                        | Some("code_interpreter_call")
                        | Some("computer_call")
                        | Some("computer_call_output")
                        | Some("image_generation_call")
                        | Some("audio") => {
                            if let Some(tc) = extract_server_tool_call_from_output_item(item, &json)
                            {
                                deltas.push(LlmStreamDelta::FinalizeToolCalls {
                                    tool_calls: vec![tc],
                                });
                            }
                            deltas.push(LlmStreamDelta::AddServerContentBlock {
                                block: json!({
                                    "type": item_type.unwrap_or("output_item"),
                                    "payload": item,
                                }),
                            });
                        }
                        // message, output_text, refusal — content already streamed via deltas
                        Some("message") | Some("output_text") | Some("refusal") => {
                            tracing::trace!(
                                "output_item.done type={:?} (redundant, content already streamed)",
                                item_type
                            );
                        }
                        _ => {
                            deltas.push(LlmStreamDelta::AddServerContentBlock {
                                block: json!({
                                    "type": event_type,
                                    "payload": json,
                                }),
                            });
                        }
                    }
                }
            }

            // ── Incomplete response (hit max_output_tokens or content_filter) ──
            "response.incomplete" => {
                push_response_id(&json, &mut deltas);
                let finish_reason = json
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(|r| r.as_str())
                    .map(|s| match s {
                        "max_output_tokens" => "length",
                        "content_filter" => "content_filter",
                        other => other,
                    })
                    .unwrap_or("length");
                deltas.push(LlmStreamDelta::SetFinishReason {
                    reason: finish_reason.to_string(),
                });
                if let Some(usage) = extract_usage(&json) {
                    deltas.push(LlmStreamDelta::SetUsage {
                        usage,
                    });
                }
                rehydrate_response_output(&json, &mut deltas, event_type);
                deltas.push(LlmStreamDelta::Done);
            }

            // ── Completed response ──
            "response.completed" => {
                push_response_id(&json, &mut deltas);

                let raw_status = json
                    .get("response")
                    .and_then(|r| r.get("status"))
                    .and_then(|s| s.as_str())
                    .or_else(|| json.get("status").and_then(|s| s.as_str()));
                let finish_reason = raw_status
                    .map(|s| match s {
                        "completed" => "stop",
                        "cancelled" => "stop",
                        "failed" => "error",
                        "incomplete" => "length",
                        other => other,
                    })
                    .unwrap_or("stop");
                tracing::info!(
                    "response.completed: raw_status={:?}, finish_reason={}",
                    raw_status,
                    finish_reason
                );
                deltas.push(LlmStreamDelta::SetFinishReason {
                    reason: finish_reason.to_string(),
                });
                if let Some(usage) = extract_usage(&json) {
                    deltas.push(LlmStreamDelta::SetUsage {
                        usage,
                    });
                }
                rehydrate_response_output(&json, &mut deltas, event_type);
                deltas.push(LlmStreamDelta::Done);
            }
            // ── Codex metadata events — preserve but do not render as server blocks ──
            "codex.rate_limits" => {
                let mut extra = serde_json::Map::new();
                extra.insert(
                    "codex_rate_limits".to_string(),
                    json!([
                        {
                            "sequence_number": json.get("sequence_number").cloned().unwrap_or(Value::Null),
                            "payload": json,
                        }
                    ]),
                );
                deltas.push(LlmStreamDelta::MergeExtra {
                    extra,
                });
            }
            // Carries response headers such as x-codex-safety-buffering-enabled and
            // x-codex-safety-buffering-faster-model (the internal draft model).
            "codex.response.metadata" => {
                let mut extra = serde_json::Map::new();
                extra.insert(
                    "codex_response_metadata".to_string(),
                    json!([
                        {
                            "sequence_number": json.get("sequence_number").cloned().unwrap_or(Value::Null),
                            "payload": json,
                        }
                    ]),
                );
                deltas.push(LlmStreamDelta::MergeExtra {
                    extra,
                });
            }

            // ── Error events ──
            "response.failed" => {
                let error = json
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| json.get("error"));
                let error_msg = error
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("response failed");
                let mut full_error = format!("response.failed: {error_msg}");
                if let Some(error) = error {
                    if let Some(code) = error.get("code").and_then(|c| c.as_str()) {
                        full_error = format!("{full_error} (code={code})");
                    }
                    if let Some(error_type) = error.get("type").and_then(|t| t.as_str()) {
                        full_error = format!("{full_error} (type={error_type})");
                    }
                }
                return Err(StreamParseError::FatalError(full_error));
            }
            "error" => {
                let error_msg = json
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("stream error");
                let mut full_error = format!("error event: {error_msg}");
                if let Some(code) = json.get("code").and_then(|c| c.as_str()) {
                    full_error = format!("{full_error} (code={code})");
                }
                if let Some(error_type) = json.get("type").and_then(|t| t.as_str()) {
                    full_error = format!("{full_error} (type={error_type})");
                }
                return Err(StreamParseError::FatalError(full_error));
            }

            // ── Unhandled events — preserve raw payload and make it visible ──
            _ => {
                // Unknown codex.* events are server-side telemetry/metadata by contract:
                // keep them in extra for diagnostics but never render a server block.
                if event_type.starts_with("codex.") || event_type.starts_with("responsesapi.") {
                    tracing::info!("Codex metadata event (absorbed): {}", event_type);
                    let mut extra = serde_json::Map::new();
                    extra.insert(
                        "codex_metadata_events".to_string(),
                        json!([
                            {
                                "sequence_number": json.get("sequence_number").cloned().unwrap_or(Value::Null),
                                "event_type": event_type,
                                "payload": json,
                            }
                        ]),
                    );
                    deltas.push(LlmStreamDelta::MergeExtra {
                        extra,
                    });
                } else {
                    tracing::warn!("Unhandled Responses API event: {}", event_type);
                    // Keep an append-only array in extra (don't overwrite prior events).
                    // We still emit a visible server_content_block for every event.
                    let mut extra = serde_json::Map::new();
                    extra.insert(
                        "unhandled_openai_responses_events".to_string(),
                        json!([
                            {
                                "sequence_number": json.get("sequence_number").cloned().unwrap_or(Value::Null),
                                "event_type": event_type,
                                "payload": json,
                            }
                        ]),
                    );
                    deltas.push(LlmStreamDelta::MergeExtra {
                        extra,
                    });
                    deltas.push(LlmStreamDelta::AddServerContentBlock {
                        block: json!({
                            "type": "unhandled_openai_responses_event",
                            "event_type": event_type,
                            "payload": json,
                        }),
                    });
                }
            }
        }

        // Extract Refact-specific extra fields on ALL events consistently
        // This handles both top-level and nested "response" wrapper fields
        let extra = extract_extra_fields(&json);
        if !extra.is_empty() {
            deltas.push(LlmStreamDelta::MergeExtra {
                extra,
            });
        }

        Ok(deltas)
    }
}

fn convert_to_responses_format(
    messages: &[refact_core::chat_types::ChatMessage],
    append_only: bool,
    codex_turn: bool,
    wire_images: &mut crate::adapter::WireImages,
) -> (Value, Option<String>) {
    use super::render_extra::{
        is_context_role, is_event_role, is_goal_role, is_plan_role, render_context_message,
        render_event_message, render_goal_message, render_plan_message,
    };

    let mut instructions = None;
    let mut input_messages: Vec<Value> = Vec::new();
    let mut system_count = 0;
    // Unified buffer of Responses API content blocks to inject into the next user turn.
    // Text-context blocks ({"type":"input_text",...}) and images deferred from tool
    // results ({"type":"input_image",...}) both accumulate here.
    let mut pending_user_content: Vec<Value> = Vec::new();

    for msg in messages {
        if refact_core::chat_types::is_never_model_visible(msg) {
            continue;
        }
        if crate::codex::TurnNotice::is_marker(msg) {
            if let Some(notice) = crate::codex::TurnNotice::read(msg).filter(|_| codex_turn) {
                input_messages.push(json!({
                    "type": "message", "role": "developer",
                    "content": [{"type": "input_text", "text": notice.render()}],
                }));
            }
            continue;
        }
        let projected = refact_core::edit_results::project_edit_result(msg);
        let msg = projected.as_ref();
        match msg.role.as_str() {
            "system" | "developer" => {
                system_count += 1;
                if system_count > 1 {
                    tracing::warn!(
                        "Multiple instruction messages detected ({}), only the last one will be used",
                        system_count
                    );
                }
                instructions = Some(msg.content.content_text_only());
            }
            role if is_goal_role(role) || is_plan_role(role) => {
                if !pending_user_content.is_empty() {
                    input_messages.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": std::mem::take(&mut pending_user_content),
                    }));
                }
                let text = if is_goal_role(role) {
                    render_goal_message(msg)
                } else {
                    render_plan_message(msg)
                };
                if let Some(text) = text {
                    input_messages.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": text}]
                    }));
                }
            }
            role if is_context_role(role) || is_event_role(role) => {
                let text = if is_event_role(role) {
                    Some(render_event_message(msg))
                } else {
                    render_context_message(msg)
                };
                let Some(text) = text else {
                    continue;
                };
                let images = feed_event_image_parts(msg, wire_images);
                if append_only {
                    let content =
                        [vec![json!({"type": "input_text", "text": text})], images].concat();
                    input_messages.push(json!({
                        "type": "message", "role": "user",
                        "content": content,
                    }));
                } else if is_context_role(role) {
                    // Fold into the matching function_call_output by call_id when possible
                    // so the model receives file content as part of the correct tool output.
                    // Fall back to the last function_call_output if tool_call_id is absent.
                    let target = if !msg.tool_call_id.is_empty() {
                        input_messages.iter_mut().rev().find(|m| {
                            m["type"].as_str() == Some("function_call_output")
                                && m["call_id"].as_str() == Some(msg.tool_call_id.as_str())
                        })
                    } else {
                        input_messages
                            .last_mut()
                            .filter(|m| m["type"].as_str() == Some("function_call_output"))
                    };
                    if let Some(item) = target {
                        let existing = item["output"].as_str().unwrap_or("").to_string();
                        item["output"] = json!(if existing.is_empty() {
                            text
                        } else {
                            format!("{}\n\n{}", existing, text)
                        });
                    } else {
                        pending_user_content.push(json!({"type": "input_text", "text": text}));
                    }
                } else {
                    pending_user_content.push(json!({"type": "input_text", "text": text}));
                    pending_user_content.extend(images);
                }
            }
            "user" => {
                let mut content = msg_content_to_responses(&msg.content);
                wire_images.record(
                    msg,
                    content
                        .iter()
                        .filter(|b| b["type"] == "input_image")
                        .count(),
                );
                // Prepend pending blocks (context text + deferred tool images).
                if !pending_user_content.is_empty() {
                    content = [std::mem::take(&mut pending_user_content), content].concat();
                }
                input_messages.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content
                }));
            }
            "assistant" => {
                // Flush pending user content before an assistant turn so ordering is preserved.
                if !pending_user_content.is_empty() {
                    input_messages.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": std::mem::take(&mut pending_user_content),
                    }));
                }
                // Re-send reasoning items from prior turns for multi-turn tool-calling.
                // OpenAI Responses API reasoning items are opaque JSON with type="reasoning",
                // and must be included in input[] for the model to continue its reasoning.
                if let Some(blocks) = &msg.thinking_blocks {
                    for block in blocks {
                        if block.get("type").and_then(|t| t.as_str()) == Some("reasoning") {
                            input_messages.push(block.clone());
                        }
                    }
                }
                let text_content = msg.content.content_text_only();
                if !text_content.is_empty() {
                    input_messages.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": text_content
                    }));
                }
                if let Some(tool_calls) = &msg.tool_calls {
                    for tc in tool_calls {
                        if !tc.id.starts_with("srvtoolu_") {
                            input_messages.push(json!({
                                "type": "function_call",
                                "call_id": tc.id,
                                "name": tc.function.name,
                                "arguments": tc.function.arguments
                            }));
                        }
                    }
                }
            }
            "tool" | "diff" => {
                if !msg.tool_call_id.starts_with("srvtoolu_") {
                    input_messages.push(json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id,
                        "output": msg.content.content_text_only()
                    }));

                    if let refact_core::chat_types::ChatContent::Multimodal(elements) = &msg.content
                    {
                        for el in elements.iter().filter(|el| el.is_image()) {
                            wire_images.record(msg, 1);
                            pending_user_content.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{};base64,{}", el.m_type, el.m_content)
                            }));
                        }
                        if append_only && !pending_user_content.is_empty() {
                            input_messages.push(json!({
                                "type": "message", "role": "user",
                                "content": std::mem::take(&mut pending_user_content),
                            }));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !pending_user_content.is_empty() {
        input_messages.push(json!({
            "type": "message",
            "role": "user",
            "content": pending_user_content,
        }));
    }

    let input = if input_messages.is_empty() {
        Value::Null
    } else {
        json!(input_messages)
    };

    (input, instructions)
}

/// Typed `input_image` parts for a feed event's images, recorded in wire order.
fn feed_event_image_parts(
    msg: &refact_core::chat_types::ChatMessage,
    wire_images: &mut crate::adapter::WireImages,
) -> Vec<Value> {
    let images = super::render_extra::feed_event_images(msg);
    if !images.is_empty() {
        wire_images.record(msg, images.len());
    }
    images
        .into_iter()
        .map(|el| {
            json!({
                "type": "input_image",
                "image_url": format!("data:{};base64,{}", el.m_type, el.m_content)
            })
        })
        .collect()
}

fn msg_content_to_responses(content: &refact_core::chat_types::ChatContent) -> Vec<Value> {
    match content {
        refact_core::chat_types::ChatContent::SimpleText(text) => {
            vec![json!({"type": "input_text", "text": text})]
        }
        refact_core::chat_types::ChatContent::Multimodal(elements) => elements
            .iter()
            .filter_map(|el| {
                let data_url = || format!("data:{};base64,{}", el.m_type, el.m_content);
                match el.m_type.as_str() {
                    "text" => Some(json!({"type": "input_text", "text": el.m_content})),
                    _ if el.is_image() => {
                        Some(json!({"type": "input_image", "image_url": data_url()}))
                    }
                    "audio/wav" | "audio/mpeg" | "audio/mp4" | "audio/ogg" | "audio/webm" => {
                        Some(json!({"type": "input_audio", "audio_url": data_url()}))
                    }
                    "application/pdf" => Some(json!({
                        "type": "input_file", "filename": "attachment.pdf", "file_data": data_url()
                    })),
                    _ => None,
                }
            })
            .collect(),
        refact_core::chat_types::ChatContent::ContextFiles(_) => {
            vec![json!({"type": "input_text", "text": content.content_text_only()})]
        }
    }
}

fn convert_tools_to_responses(tools: &[Value]) -> Value {
    let converted: Vec<Value> = tools
        .iter()
        .filter_map(|tool| {
            // Chat Completions format: {"type":"function","function":{"name":...,"parameters":...}}
            if let Some(func) = tool.get("function") {
                return Some(json!({
                    "type": "function",
                    "name": func.get("name")?,
                    "description": func.get("description").unwrap_or(&json!("")),
                    "parameters": func.get("parameters").unwrap_or(&json!({})),
                    // Responses API defaults strict=true, which causes the model to fill optional
                    // parameters with empty strings "" instead of omitting them. Pass through the
                    // strict value from the original tool definition, defaulting to false so that
                    // optional params are simply absent (matching Chat Completions behavior).
                    "strict": func.get("strict").unwrap_or(&json!(false))
                }));
            }
            // Already in Responses API format (has "type" + "name" but no "function" wrapper)
            if tool.get("type").is_some() && tool.get("name").is_some() {
                return Some(tool.clone());
            }
            tracing::warn!("Dropping unrecognized tool shape: {}", tool);
            None
        })
        .collect();
    json!(converted)
}

fn tool_choice_to_responses(choice: &CanonicalToolChoice) -> Value {
    match choice {
        CanonicalToolChoice::Auto => json!("auto"),
        CanonicalToolChoice::None => json!("none"),
        CanonicalToolChoice::Required => json!("required"),
        CanonicalToolChoice::Function {
            name,
        } => json!({"type": "function", "name": name}),
    }
}

fn response_format_to_responses(format: &ResponseFormat) -> Value {
    match format {
        ResponseFormat::Text => json!({"format": {"type": "text"}}),
        ResponseFormat::JsonObject => json!({"format": {"type": "json_object"}}),
        ResponseFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        } => {
            let mut json_schema = json!({
                "type": "json_schema",
                "name": name,
                "schema": schema,
                "strict": strict,
            });
            if let Some(desc) = description {
                json_schema["description"] = json!(desc);
            }
            json!({"format": json_schema})
        }
    }
}

fn value_to_arguments_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn positive_usize(value: Option<&Value>) -> Option<usize> {
    value
        .and_then(|t| t.as_u64())
        .filter(|&v| v > 0)
        .map(|v| v as usize)
}

fn extract_tool_call_from_item(item: &Value, event: &Value) -> Option<Value> {
    let call_id = item.get("call_id")?;
    let output_index = event
        .get("output_index")
        .and_then(|i| i.as_u64())
        .unwrap_or(0);
    let arguments = item
        .get("arguments")
        .map(value_to_arguments_string)
        .unwrap_or_default();
    Some(json!({
        "index": output_index,
        "id": call_id,
        "type": "function",
        "function": {
            "name": item.get("name"),
            "arguments": arguments
        }
    }))
}

fn extract_tool_call_final(json: &Value) -> Option<Value> {
    let output_index = json
        .get("output_index")
        .and_then(|i| i.as_u64())
        .unwrap_or(0);
    let call_id = json
        .get("call_id")
        .or_else(|| json.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            json.get("item_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| format!("pending_call_{}", output_index));
    let name = json.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let arguments = json
        .get("arguments")
        .map(value_to_arguments_string)
        .unwrap_or_default();
    Some(json!({
        "index": output_index,
        "id": call_id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": arguments
        }
    }))
}

fn extract_tool_call_delta(json: &Value) -> Option<Value> {
    let output_index = json
        .get("output_index")
        .and_then(|i| i.as_u64())
        .unwrap_or(0);
    let arguments = json.get("delta").map(value_to_arguments_string)?;
    Some(json!({
        "index": output_index,
        "type": "function",
        "function": {
            "arguments": arguments
        }
    }))
}

fn extract_server_tool_call_from_output_item(item: &Value, event: &Value) -> Option<Value> {
    let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if item_type.is_empty() {
        return None;
    }

    let output_index = event
        .get("output_index")
        .and_then(|i| i.as_u64())
        .unwrap_or(0);

    let item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");

    // Must start with srvtoolu_ so chat/tools.rs treats it as server-executed.
    let id = if !item_id.is_empty() {
        format!("srvtoolu_{}", item_id)
    } else {
        format!("srvtoolu_output_{}", output_index)
    };

    // Keep the entire output item as JSON in arguments so GUI can show it
    // and so we can round-trip/debug.
    let arguments = serde_json::to_string(item).unwrap_or_else(|_| "{}".to_string());

    Some(json!({
        "index": output_index,
        "id": id,
        "type": "function",
        "function": {
            "name": format!("openai_{}", item_type),
            "arguments": arguments,
        }
    }))
}

fn extract_usage(json: &Value) -> Option<ChatUsage> {
    let usage = json
        .get("usage")
        .or_else(|| json.get("response").and_then(|r| r.get("usage")))?;
    let raw_prompt_tokens = usage
        .get("input_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0) as usize;
    let completion_tokens = usage
        .get("output_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0) as usize;

    let cache_creation = positive_usize(usage.get("cache_creation_input_tokens"));
    let top_level_cache_read = positive_usize(usage.get("cache_read_input_tokens"));
    let details_cache_read = usage
        .get("input_tokens_details")
        .or_else(|| usage.get("prompt_tokens_details"))
        .and_then(|details| positive_usize(details.get("cached_tokens")));
    let cache_read = top_level_cache_read.or(details_cache_read);

    let prompt_tokens = raw_prompt_tokens
        .saturating_sub(cache_read.unwrap_or(0))
        .saturating_sub(cache_creation.unwrap_or(0));
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|t| t.as_u64())
        .map(|t| t as usize)
        .unwrap_or_else(|| {
            prompt_tokens
                + completion_tokens
                + cache_creation.unwrap_or(0)
                + cache_read.unwrap_or(0)
        });

    Some(ChatUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cache_creation_tokens: cache_creation,
        cache_read_tokens: cache_read,
        metering_usd: None,
    })
}

fn push_response_id(json: &Value, deltas: &mut Vec<LlmStreamDelta>) {
    let response_id = json
        .get("response")
        .and_then(|response| response.get("id"))
        .or_else(|| json.get("id"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty());
    if let Some(response_id) = response_id {
        let mut extra = serde_json::Map::new();
        extra.insert("openai_response_id".to_string(), json!(response_id));
        deltas.push(LlmStreamDelta::MergeExtra {
            extra,
        });
    }
}

fn rehydrate_response_output(json: &Value, deltas: &mut Vec<LlmStreamDelta>, event_type: &str) {
    let Some(output) = json
        .get("response")
        .and_then(|response| response.get("output"))
        .or_else(|| json.get("output"))
        .and_then(|value| value.as_array())
    else {
        return;
    };

    let output_types: Vec<_> = output
        .iter()
        .map(|item| {
            item.get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
        })
        .collect();
    tracing::info!("{} output items: {:?}", event_type, output_types);

    let mut visible_text = String::new();
    for (output_index, item) in output.iter().enumerate() {
        let item_type = item.get("type").and_then(|value| value.as_str());
        match item_type {
            Some("function_call") => {
                let event_wrapper = json!({"output_index": output_index});
                if let Some(tool_call) = extract_tool_call_from_item(item, &event_wrapper) {
                    deltas.push(LlmStreamDelta::FinalizeToolCalls {
                        tool_calls: vec![tool_call],
                    });
                }
            }
            Some("reasoning") => {
                deltas.push(LlmStreamDelta::SetThinkingBlocks {
                    blocks: vec![item.clone()],
                });
                let item_id = item.get("id").and_then(|value| value.as_str());
                for (text, reasoning_key) in
                    safe_reasoning_summaries(item, item_id, Some(output_index as u64))
                {
                    deltas.push(LlmStreamDelta::FinalizeKeyedReasoning {
                        text,
                        reasoning_key,
                    });
                }
            }
            Some(
                "web_search_call"
                | "file_search_call"
                | "code_interpreter_call"
                | "computer_call"
                | "computer_call_output"
                | "image_generation_call"
                | "audio"
                | "mcp_call"
                | "mcp_list_tools",
            ) => {
                let event_wrapper = json!({"output_index": output_index});
                if let Some(tool_call) =
                    extract_server_tool_call_from_output_item(item, &event_wrapper)
                {
                    deltas.push(LlmStreamDelta::FinalizeToolCalls {
                        tool_calls: vec![tool_call],
                    });
                }
                deltas.push(LlmStreamDelta::AddServerContentBlock {
                    block: json!({
                        "type": item_type.unwrap_or("output_item"),
                        "payload": item,
                    }),
                });
            }
            Some("message") if item.get("role").and_then(Value::as_str) == Some("assistant") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        append_response_text_part(&mut visible_text, part);
                    }
                }
            }
            Some("output_text" | "refusal") => append_response_text_part(&mut visible_text, item),
            _ => {}
        }
    }
    if !visible_text.is_empty() {
        deltas.push(LlmStreamDelta::FinalizeResponsesText {
            text: visible_text,
        });
    }
}

fn append_response_text_part(visible_text: &mut String, part: &Value) {
    let field = match part.get("type").and_then(Value::as_str) {
        Some("output_text") => "text",
        Some("refusal") => "refusal",
        _ => return,
    };
    if let Some(text) = part.get(field).and_then(Value::as_str) {
        visible_text.push_str(text);
    }
}

fn reasoning_summary_key(json: &Value) -> String {
    let summary_index = json
        .get("summary_index")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if let Some(item_id) = json
        .get("item_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        format!("item:{item_id}#s{summary_index}")
    } else {
        let output_index = json
            .get("output_index")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        format!("out:{output_index}#s{summary_index}")
    }
}

fn reasoning_summary_key_for_item(
    item_id: Option<&str>,
    output_index: Option<u64>,
    summary_index: u64,
) -> String {
    match item_id.filter(|s| !s.is_empty()) {
        Some(id) => format!("item:{id}#s{summary_index}"),
        None => format!("out:{}#s{summary_index}", output_index.unwrap_or(0)),
    }
}

fn safe_reasoning_summaries(
    item: &Value,
    item_id: Option<&str>,
    output_index: Option<u64>,
) -> Vec<(String, String)> {
    let Some(summary) = item.get("summary").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (summary_index, entry) in summary.iter().enumerate() {
        let is_summary_text = entry.get("type").and_then(|v| v.as_str()) == Some("summary_text");
        let text = entry.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if is_summary_text && !text.is_empty() {
            let key = reasoning_summary_key_for_item(item_id, output_index, summary_index as u64);
            out.push((text.to_string(), key));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::chat_types::{ChatContent, ChatMessage};

    fn default_settings() -> AdapterSettings {
        AdapterSettings {
            api_key: "test-key".to_string(),
            auth_token: String::new(),
            endpoint: "https://api.openai.com/v1/responses".to_string(),
            extra_headers: Default::default(),
            model_name: "gpt-4.1".to_string(),
            supports_tools: true,
            supports_reasoning: true,
            reasoning_type: Some("openai".to_string()),
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: true,
        }
    }

    mod feed_media {
        use super::*;
        use crate::adapter::WireImages;
        use crate::adapters::render_extra::feed_fixtures::*;
        use crate::adapters::render_extra::render_event_message;
        use crate::canonical::AttachmentImage;
        use refact_core::chat_types::MultimodalElement;

        fn history() -> Vec<ChatMessage> {
            serde_json::from_value(json!([
                {"role":"system", "content":"Be brief"},
                {"role":"user", "content":"Watch checkout"},
                {"role":"assistant", "content":"", "tool_calls":[
                    {"id":"call_py", "type":"function", "function":{"name":"python", "arguments":"{}"}}
                ]},
                {"role":"tool", "content":"Feed s7 registered", "tool_call_id":"call_py"}
            ]))
            .unwrap()
        }

        fn wire(messages: Vec<ChatMessage>, append_only: bool) -> Value {
            let mut request = LlmRequest::new("gpt-4.1".into(), messages);
            request.append_only_history = append_only;
            OpenAiResponsesAdapter
                .build_http(&request, &default_settings())
                .unwrap()
                .body
        }

        fn feed_turn(envelope: &str) -> Value {
            json!({"type":"message", "role":"user", "content":[
                {"type":"input_text", "text":envelope},
                {"type":"input_image", "image_url":format!("data:image/png;base64,{STILL}")},
                {"type":"input_image", "image_url":format!("data:image/jpeg;base64,{CROP}")}
            ]})
        }

        #[test]
        fn feed_images_follow_the_event_envelope_after_the_function_output() {
            let feed = feed_wake_with_images();
            let envelope = render_event_message(&feed);
            let mut messages = history();
            messages.push(feed);
            let body = wire(messages, false);
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 4);
            assert_eq!(input[1]["type"], "function_call");
            assert_eq!(
                input[2],
                json!({"type":"function_call_output", "call_id":"call_py", "output":"Feed s7 registered"})
            );
            assert_eq!(input[3], feed_turn(&envelope));
            assert_eq!(occurrences(&body, STILL), 1);
            assert_eq!(occurrences(&body, CROP), 1);
        }

        #[test]
        fn append_only_feed_event_adds_one_item_and_keeps_the_sent_prefix() {
            let feed = feed_wake_with_images();
            let envelope = render_event_message(&feed);
            let prior = wire(history(), true)["input"].as_array().unwrap().clone();
            let mut messages = history();
            messages.push(feed);
            let body = wire(messages, true);
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), prior.len() + 1);
            assert_eq!(input[..prior.len()], prior[..]);
            assert_eq!(input[prior.len()], feed_turn(&envelope));
        }

        #[test]
        fn ordinary_malformed_and_text_only_events_stay_text_only() {
            let image = [("image/png", STILL)];
            for event in [
                feed_event("tool.set_plan", None, &image),
                feed_event("feeds.wake", Some("context"), &image),
                feed_event("feeds.context", Some("context"), &[]),
            ] {
                let envelope = render_event_message(&event);
                for append_only in [false, true] {
                    let messages = vec![
                        ChatMessage::new("user".into(), "Watch".into()),
                        event.clone(),
                    ];
                    let body = wire(messages, append_only);
                    assert_eq!(
                        body["input"][1],
                        json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":envelope}]})
                    );
                    assert_eq!(occurrences(&body, STILL), 0);
                }
            }
        }

        #[test]
        fn feed_images_keep_a_later_user_attachment_on_its_wire_occurrence() {
            let mut user = ChatMessage::new("user".into(), String::new());
            user.message_id = "with-attachment".into();
            user.content = ChatContent::Multimodal(vec![
                MultimodalElement {
                    m_type: "text".into(),
                    m_content: "Compare with this".into(),
                },
                MultimodalElement {
                    m_type: "image/png".into(),
                    m_content: "dXNlci1hdHRhY2htZW50".into(),
                },
            ]);
            let mut request = LlmRequest::new(
                "gpt-4.1".into(),
                vec![
                    ChatMessage::new("user".into(), "Watch".into()),
                    feed_wake_with_images(),
                    user,
                ],
            );
            let attachment = AttachmentImage {
                digest: [7; 32],
                message_id: "with-attachment".into(),
                slot: Some(0),
                may_upload: true,
            };
            request
                .attachment_images
                .insert("with-attachment".into(), vec![attachment.clone()]);
            let mut images = WireImages::take_from(&mut request);
            let http = OpenAiResponsesAdapter
                .build_http_with_images(&request, &default_settings(), &mut images)
                .unwrap();
            let content = http.body["input"][1]["content"].as_array().unwrap();
            assert_eq!(content.len(), 5);
            assert_eq!(
                content[4]["image_url"],
                "data:image/png;base64,dXNlci1hdHRhY2htZW50"
            );
            // Feed images are wire occurrences 0 and 1, so the attachment stays at 2.
            assert_eq!(
                images.attachments,
                std::collections::HashMap::from([(2, attachment)])
            );
        }
    }

    #[test]
    fn responses_serialize_user_media_without_rendering_other_elements_as_text() {
        let mut message = ChatMessage::new("user".into(), String::new());
        let mut elements = vec![];
        let mut expected = vec![];
        for mime in [
            "audio/wav",
            "audio/mpeg",
            "audio/mp4",
            "audio/ogg",
            "audio/webm",
        ] {
            elements.push(json!({"m_type": mime, "m_content": "YQ=="}));
            expected.push(
                json!({"type": "input_audio", "audio_url": format!("data:{mime};base64,YQ==")}),
            );
        }
        elements.extend([
            json!({"m_type": "attachment", "m_content": r#"{"blob":"private"}"#}),
            json!({"m_type": "audio/pcm", "m_content": "private-pcm"}),
            json!({"m_type": "video/webm", "m_content": "private-video"}),
            json!({"m_type": "text", "m_content": "Review"}),
            json!({"m_type": "application/pdf", "m_content": "Yg=="}),
            json!({"m_type": "image/png", "m_content": "Yw=="}),
        ]);
        expected.extend([
            json!({"type": "input_text", "text": "Review"}),
            json!({"type": "input_file", "filename": "attachment.pdf", "file_data": "data:application/pdf;base64,Yg=="}),
            json!({"type": "input_image", "image_url": "data:image/png;base64,Yw=="}),
        ]);
        message.content = serde_json::from_value(Value::Array(elements)).unwrap();
        let request = LlmRequest::new("test".into(), vec![message]);
        for settings in [default_settings(), chatgpt_backend_settings()] {
            let http = OpenAiResponsesAdapter
                .build_http(&request, &settings)
                .unwrap();
            assert_eq!(http.body["input"][0]["content"], json!(expected));
        }
    }

    #[test]
    fn build_http_omits_privacy_metadata() {
        let mut message = ChatMessage::new("user".to_string(), "hello".to_string());
        message
            .extra
            .insert("privacy".to_string(), json!({"files": []}));
        let request = LlmRequest::new("gpt-4.1".to_string(), vec![message]);

        let http = OpenAiResponsesAdapter
            .build_http(&request, &default_settings())
            .unwrap();

        assert!(!http.body.to_string().contains("\"privacy\""));
    }

    fn chatgpt_backend_settings() -> AdapterSettings {
        AdapterSettings {
            endpoint: "https://chatgpt.com/backend-api/codex/responses".to_string(),
            ..default_settings()
        }
    }

    fn xai_responses_settings() -> AdapterSettings {
        AdapterSettings {
            endpoint: "https://api.x.ai/v1/responses".to_string(),
            model_name: "grok-4.20-0309-non-reasoning".to_string(),
            ..default_settings()
        }
    }

    fn goal_message(mode: &str, version: u32, content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "goal".to_string(),
            json!({"mode": mode, "version": version}),
        );
        ChatMessage {
            role: "goal".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    fn plan_message(mode: &str, version: u32, content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "plan".to_string(),
            json!({"mode": mode, "version": version}),
        );
        ChatMessage {
            role: "plan".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    #[test]
    fn convert_goal_and_plan_to_user_wrapped_xml_in_order() {
        let messages = vec![
            goal_message("agent", 1, "Reach the goal"),
            plan_message("agent", 1, "Do the thing"),
        ];

        let (input, instructions) =
            convert_to_responses_format(&messages, false, false, &mut Default::default());
        let serialized = json!({"input": input, "instructions": instructions}).to_string();

        assert!(instructions.is_none());
        assert_eq!(serialized.matches("<goal mode=").count(), 1);
        assert_eq!(serialized.matches("<plan mode=").count(), 1);
        assert!(serialized.find("<goal mode=").unwrap() < serialized.find("<plan mode=").unwrap());
        assert!(!serialized.contains("\"role\":\"goal\""));
    }

    #[test]
    fn convert_multiple_plan_versions_chronologically() {
        let messages = vec![
            ChatMessage::new("user".to_string(), "first user".to_string()),
            plan_message("agent", 1, "first plan"),
            ChatMessage::new("user".to_string(), "second user".to_string()),
            plan_message("agent", 2, "second plan"),
            ChatMessage::new("user".to_string(), "third user".to_string()),
        ];

        let (input, instructions) =
            convert_to_responses_format(&messages, false, false, &mut Default::default());
        let input = input.as_array().unwrap();
        let serialized = json!({"input": input, "instructions": instructions}).to_string();

        assert!(instructions.is_none());
        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["text"], "first user");
        assert!(input[1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("version=\"1\""));
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"][0]["text"], "second user");
        assert!(input[3]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("version=\"2\""));
        assert_eq!(input[4]["role"], "user");
        assert_eq!(input[4]["content"][0]["text"], "third user");
        assert_eq!(serialized.matches("<plan mode=").count(), 2);
        assert!(!serialized.contains("<plan-history>"));
    }

    #[test]
    fn max_effort_is_distinct_from_xhigh_on_first_party_responses() {
        use crate::params::ReasoningIntent;

        let mut req = LlmRequest::new("gpt-6.3-astra".into(), vec![]);
        for (settings, expected) in [
            (chatgpt_backend_settings(), "max"),
            (default_settings(), "max"),
            (xai_responses_settings(), "xhigh"),
        ] {
            req.reasoning = ReasoningIntent::Max;
            let http = OpenAiResponsesAdapter.build_http(&req, &settings).unwrap();
            assert_eq!(http.body["reasoning"]["effort"], expected);
            req.reasoning = ReasoningIntent::XHigh;
            let http = OpenAiResponsesAdapter.build_http(&req, &settings).unwrap();
            assert_eq!(http.body["reasoning"]["effort"], "xhigh");
        }
    }

    #[test]
    fn test_chatgpt_backend_omits_rejected_params() {
        let adapter = OpenAiResponsesAdapter;
        let mut req = LlmRequest::new(
            "gpt-5.3-codex".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
        );
        req.params.temperature = Some(0.5);
        req.params.top_p = Some(0.9);
        req.params.frequency_penalty = Some(0.3);
        req.params.stop = vec!["STOP".to_string()];

        let http = adapter
            .build_http(&req, &chatgpt_backend_settings())
            .unwrap();

        assert!(
            http.body.get("max_output_tokens").is_none(),
            "ChatGPT backend must not have max_output_tokens"
        );
        assert!(
            http.body.get("temperature").is_none(),
            "ChatGPT backend must not have temperature"
        );
        assert!(
            http.body.get("top_p").is_none(),
            "ChatGPT backend must not have top_p"
        );
        assert!(
            http.body.get("frequency_penalty").is_none(),
            "ChatGPT backend must not have frequency_penalty"
        );
        assert!(
            http.body.get("stop").is_none(),
            "ChatGPT backend must not have stop"
        );
        assert_eq!(
            http.body["store"], false,
            "ChatGPT backend must have store=false"
        );
    }

    #[test]
    fn test_chatgpt_backend_extra_body_blocked() {
        let adapter = OpenAiResponsesAdapter;
        let mut req = LlmRequest::new(
            "gpt-5.3-codex".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
        );
        let mut extra = serde_json::Map::new();
        extra.insert("temperature".to_string(), json!(0.7));
        extra.insert("max_output_tokens".to_string(), json!(1000));
        extra.insert(
            "stream_options".to_string(),
            json!({"reasoning_summary_delivery": "invalid"}),
        );
        extra.insert("custom_field".to_string(), json!("allowed"));
        req.extra_body = Some(extra);

        let http = adapter
            .build_http(&req, &chatgpt_backend_settings())
            .unwrap();

        assert!(
            http.body.get("temperature").is_none(),
            "extra_body temperature should be blocked on ChatGPT backend"
        );
        assert!(
            http.body.get("max_output_tokens").is_none(),
            "extra_body max_output_tokens should be blocked on ChatGPT backend"
        );
        assert!(http.body.get("stream_options").is_none());
        assert_eq!(
            http.body["custom_field"], "allowed",
            "non-rejected extra_body fields should still be passed"
        );
    }

    #[test]
    fn test_chatgpt_backend_http_request_omits_internal_websocket_header() {
        let adapter = OpenAiResponsesAdapter;
        let req = LlmRequest::new(
            "gpt-5.3-codex".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
        );
        let mut settings = chatgpt_backend_settings();
        settings.extra_headers.insert(
            "x-refact-internal-openai-codex-websocket-endpoint".to_string(),
            "wss://chatgpt.com/backend-api/codex/responses".to_string(),
        );

        let http = adapter.build_http(&req, &settings).unwrap();

        assert!(http
            .headers
            .get("x-refact-internal-openai-codex-websocket-endpoint")
            .is_none());
        assert_eq!(
            http.headers
                .get(reqwest::header::ACCEPT)
                .map(|v| v.to_str().unwrap()),
            None
        );
    }

    #[test]
    fn test_standard_api_includes_params() {
        let adapter = OpenAiResponsesAdapter;
        let mut req = LlmRequest::new(
            "gpt-4.1".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
        );
        req.params.temperature = Some(0.5);
        req.params.top_p = Some(0.9);

        let http = adapter.build_http(&req, &default_settings()).unwrap();

        assert!(
            http.body.get("max_output_tokens").is_some(),
            "Standard API should have max_output_tokens"
        );
        assert!(
            http.body.get("temperature").is_none(),
            "Responses requests for reasoning-capable models must omit temperature"
        );
        assert!(
            http.body.get("top_p").is_none(),
            "Responses requests for reasoning-capable models must omit top_p"
        );
    }

    #[test]
    fn opencode_responses_send_prior_output_without_remote_state() {
        let request = LlmRequest::new(
            "subq-savant-1.4-free".to_string(),
            vec![
                ChatMessage::new("user".to_string(), "Remember pebble".to_string()),
                ChatMessage::new(
                    "assistant".to_string(),
                    "I will remember pebble".to_string(),
                ),
                ChatMessage::new("user".to_string(), "What did I ask?".to_string()),
            ],
        )
        .with_previous_response_id(Some("resp_prior".to_string()));

        for (endpoint, storage_supported) in [
            ("https://opencode.ai/inference/openai/v1/responses", false),
            (
                "https://opencode.ai/inference/go/openai/v1/responses",
                false,
            ),
            ("https://api.openai.com/v1/responses", true),
            ("https://api.x.ai/v1/responses", true),
        ] {
            let settings = AdapterSettings {
                endpoint: endpoint.to_string(),
                ..default_settings()
            };
            let http = OpenAiResponsesAdapter
                .build_http(&request, &settings)
                .unwrap();

            assert_eq!(http.body["store"], storage_supported, "{endpoint}");
            assert_eq!(
                http.body.get("previous_response_id"),
                storage_supported.then_some(&json!("resp_prior")),
                "{endpoint}"
            );
            assert_eq!(
                http.body["input"].as_array().unwrap().len(),
                3,
                "{endpoint}"
            );
            assert_eq!(
                http.body["input"][1],
                json!({"type": "message", "role": "assistant", "content": "I will remember pebble"}),
                "{endpoint}"
            );
        }
    }

    #[test]
    fn xai_responses_omits_openai_only_include_extensions() {
        let adapter = OpenAiResponsesAdapter;
        let request = LlmRequest::new(
            "grok-4.20-0309-non-reasoning".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
        );

        let http = adapter
            .build_http(&request, &xai_responses_settings())
            .unwrap();

        assert!(http.body.get("include").is_none());
    }

    #[test]
    fn test_parse_stream_chunk_text_delta() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.output_text.delta","delta":"Hello"}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert_eq!(deltas.len(), 1);
        match &deltas[0] {
            LlmStreamDelta::AppendResponsesText {
                text,
            } => assert_eq!(text, "Hello"),
            _ => panic!("expected a Responses text delta"),
        }
    }

    #[test]
    fn test_responsesapi_websocket_timing_is_silent_but_unknown_events_are_preserved() {
        let adapter = OpenAiResponsesAdapter;
        let unknown = json!({
            "type": "responsesapi.websocket_timing_unknown",
            "sequence_number": 7,
            "timing_metrics": {"duration_ms": 12}
        });
        let deltas = adapter.parse_stream_chunk(&unknown.to_string()).unwrap();

        assert!(
            matches!(deltas.as_slice(), [LlmStreamDelta::MergeExtra { extra }]
            if extra["codex_metadata_events"][0]["payload"] == unknown)
        );
        let unknown = r#"{"type":"response.future_event","payload":"diagnostic"}"#;
        let deltas = adapter.parse_stream_chunk(unknown).unwrap();
        assert!(matches!(
            deltas.as_slice(),
            [
                LlmStreamDelta::MergeExtra { .. },
                LlmStreamDelta::AddServerContentBlock { .. }
            ]
        ));

        let timing =
            r#"{"type":"responsesapi.websocket_timing","timing_metrics":{"duration_ms":12}}"#;
        let deltas = adapter.parse_stream_chunk(timing).unwrap();
        assert!(
            deltas.is_empty(),
            "websocket timing must emit no deltas: {deltas:?}"
        );
    }

    #[test]
    fn test_flattened_lifecycle_event_persists_response_id() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.in_progress","id":"resp_flat_lifecycle"}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(deltas.iter().any(|delta| matches!(
            delta,
            LlmStreamDelta::MergeExtra { extra }
                if extra.get("openai_response_id") == Some(&json!("resp_flat_lifecycle"))
        )));
    }

    #[test]
    fn test_incomplete_response_persists_response_id() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.incomplete","response":{"id":"resp_incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"id":"rs_incomplete","type":"reasoning","summary":[{"type":"summary_text","text":"Incomplete visible summary"}],"encrypted_content":"encrypted"},{"id":"fc_incomplete","type":"function_call","call_id":"call_incomplete","name":"inspect","arguments":"{}"}]}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(deltas.iter().any(|delta| matches!(
            delta,
            LlmStreamDelta::MergeExtra { extra }
                if extra.get("openai_response_id") == Some(&json!("resp_incomplete"))
        )));
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            LlmStreamDelta::SetFinishReason { reason } if reason == "length"
        )));
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            LlmStreamDelta::FinalizeKeyedReasoning { text, .. }
                if text == "Incomplete visible summary"
        )));
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            LlmStreamDelta::FinalizeToolCalls { tool_calls }
                if tool_calls.iter().any(|tool_call| tool_call.get("id") == Some(&json!("call_incomplete")))
        )));
    }

    #[test]
    fn test_parse_stream_chunk_failed() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.failed","error":{"message":"rate limit"}}"#;

        let result = adapter.parse_stream_chunk(chunk);

        assert!(matches!(result, Err(StreamParseError::FatalError(_))));
    }

    #[test]
    fn test_convert_tool_loop_history() {
        use refact_core::chat_types::{ChatToolCall, ChatToolFunction};

        let messages = vec![
            ChatMessage::new("user".to_string(), "Get the weather".to_string()),
            ChatMessage {
                role: "assistant".to_string(),
                content: refact_core::chat_types::ChatContent::SimpleText("".to_string()),
                tool_calls: Some(vec![ChatToolCall {
                    id: "call_123".to_string(),
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                    function: ChatToolFunction {
                        name: "get_weather".to_string(),
                        arguments: r#"{"location":"NYC"}"#.to_string(),
                    },
                    index: None,
                }]),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                content: refact_core::chat_types::ChatContent::SimpleText("Sunny, 72F".to_string()),
                tool_call_id: "call_123".to_string(),
                ..Default::default()
            },
        ];

        let (input, _) =
            convert_to_responses_format(&messages, false, false, &mut Default::default());
        let input_arr = input.as_array().unwrap();

        assert_eq!(input_arr.len(), 3);
        assert_eq!(input_arr[0]["role"], "user");
        assert_eq!(input_arr[1]["type"], "function_call");
        assert_eq!(input_arr[1]["call_id"], "call_123");
        assert_eq!(input_arr[1]["name"], "get_weather");
        assert_eq!(input_arr[2]["type"], "function_call_output");
        assert_eq!(input_arr[2]["call_id"], "call_123");
    }

    #[test]
    fn test_parse_stream_function_call_arguments_done() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.function_call_arguments.done","item_id":"fc_123","output_index":0,"name":"get_weather","arguments":"{\"location\":\"Paris\"}"}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, LlmStreamDelta::FinalizeToolCalls { .. })),
            "arguments.done should emit FinalizeToolCalls"
        );
        if let Some(LlmStreamDelta::FinalizeToolCalls {
            tool_calls,
        }) = deltas
            .iter()
            .find(|d| matches!(d, LlmStreamDelta::FinalizeToolCalls { .. }))
        {
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0]["function"]["name"], "get_weather");
            assert_eq!(
                tool_calls[0]["function"]["arguments"],
                "{\"location\":\"Paris\"}"
            );
        }
    }

    #[test]
    fn test_parse_stream_output_item_done_function_call() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_123","call_id":"call_abc123","name":"get_weather","arguments":"{\"location\":\"Paris\"}"}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, LlmStreamDelta::FinalizeToolCalls { .. })),
            "output_item.done (function_call) should emit FinalizeToolCalls"
        );
        if let Some(LlmStreamDelta::FinalizeToolCalls {
            tool_calls,
        }) = deltas
            .iter()
            .find(|d| matches!(d, LlmStreamDelta::FinalizeToolCalls { .. }))
        {
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0]["id"], "call_abc123");
            assert_eq!(tool_calls[0]["function"]["name"], "get_weather");
            assert_eq!(
                tool_calls[0]["function"]["arguments"],
                "{\"location\":\"Paris\"}"
            );
        }
    }

    #[test]
    fn test_usage_extracts_openai_cached_input_tokens() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.completed","usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":100,"total_tokens":1100}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        let usage_delta = deltas
            .iter()
            .find(|d| matches!(d, LlmStreamDelta::SetUsage { .. }));
        assert!(usage_delta.is_some());
        match usage_delta.unwrap() {
            LlmStreamDelta::SetUsage {
                usage,
            } => {
                assert_eq!(usage.prompt_tokens, 200);
                assert_eq!(usage.completion_tokens, 100);
                assert_eq!(usage.total_tokens, 1100);
                assert_eq!(usage.cache_creation_tokens, None);
                assert_eq!(usage.cache_read_tokens, Some(800));
            }
            _ => panic!("expected SetUsage"),
        }
    }

    #[test]
    fn test_usage_extracts_cached_tokens_from_response_wrapper() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.completed","response":{"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":750},"output_tokens":100}}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        let usage_delta = deltas
            .iter()
            .find(|d| matches!(d, LlmStreamDelta::SetUsage { .. }));
        assert!(usage_delta.is_some());
        match usage_delta.unwrap() {
            LlmStreamDelta::SetUsage {
                usage,
            } => {
                assert_eq!(usage.prompt_tokens, 250);
                assert_eq!(usage.completion_tokens, 100);
                assert_eq!(usage.total_tokens, 1100);
                assert_eq!(usage.cache_read_tokens, Some(750));
            }
            _ => panic!("expected SetUsage"),
        }
    }

    #[test]
    fn test_reasoning_item_captured_from_output_item_done() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.output_item.done","item":{"id":"rs_abc123","type":"reasoning","summary":[],"status":null}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        let has_thinking = deltas
            .iter()
            .any(|d| matches!(d, LlmStreamDelta::SetThinkingBlocks { .. }));
        assert!(
            has_thinking,
            "Should capture reasoning item as SetThinkingBlocks"
        );

        if let Some(LlmStreamDelta::SetThinkingBlocks {
            blocks,
        }) = deltas
            .iter()
            .find(|d| matches!(d, LlmStreamDelta::SetThinkingBlocks { .. }))
        {
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["type"], "reasoning");
            assert_eq!(blocks[0]["id"], "rs_abc123");
        }
    }

    #[test]
    fn test_reasoning_items_resent_in_multi_turn() {
        use refact_core::chat_types::{ChatToolCall, ChatToolFunction};

        let messages = vec![
            ChatMessage::new("user".to_string(), "What's the weather?".to_string()),
            ChatMessage {
                role: "assistant".to_string(),
                content: refact_core::chat_types::ChatContent::SimpleText("".to_string()),
                thinking_blocks: Some(vec![json!({
                    "id": "rs_abc123",
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": "gAAAAABo...encrypted..."
                })]),
                tool_calls: Some(vec![ChatToolCall {
                    id: "call_weather".to_string(),
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                    function: ChatToolFunction {
                        name: "get_weather".to_string(),
                        arguments: r#"{"city":"Paris"}"#.to_string(),
                    },
                    index: None,
                }]),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                content: refact_core::chat_types::ChatContent::SimpleText("20°C sunny".to_string()),
                tool_call_id: "call_weather".to_string(),
                ..Default::default()
            },
        ];

        let (input, _) =
            convert_to_responses_format(&messages, false, false, &mut Default::default());
        let items = input.as_array().unwrap();

        // Should be: user message, reasoning item, function_call, function_call_output
        assert_eq!(items.len(), 4);

        // First item: user message
        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[0]["role"], "user");

        // Second item: reasoning item (re-sent from prior assistant turn)
        assert_eq!(items[1]["type"], "reasoning");
        assert_eq!(items[1]["id"], "rs_abc123");
        assert_eq!(items[1]["encrypted_content"], "gAAAAABo...encrypted...");

        // Third item: function call
        assert_eq!(items[2]["type"], "function_call");
        assert_eq!(items[2]["name"], "get_weather");

        // Fourth item: function call output
        assert_eq!(items[3]["type"], "function_call_output");
        assert_eq!(items[3]["output"], "20°C sunny");
    }

    #[test]
    fn test_non_reasoning_thinking_blocks_not_resent() {
        // Thinking blocks from Anthropic (type="thinking") should NOT be included
        // in Responses API input — only type="reasoning" items are valid
        let messages = vec![
            ChatMessage::new("user".to_string(), "Hello".to_string()),
            ChatMessage {
                role: "assistant".to_string(),
                content: refact_core::chat_types::ChatContent::SimpleText("Hi".to_string()),
                thinking_blocks: Some(vec![json!({
                    "type": "thinking",
                    "thinking": "Let me think...",
                    "signature": "sig_abc"
                })]),
                ..Default::default()
            },
        ];

        let (input, _) =
            convert_to_responses_format(&messages, false, false, &mut Default::default());
        let items = input.as_array().unwrap();

        // Should only have user message + assistant message, no thinking blocks
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[1]["type"], "message");
        assert_eq!(items[1]["role"], "assistant");
    }

    #[test]
    fn test_include_encrypted_reasoning_in_request() {
        let adapter = OpenAiResponsesAdapter;
        let req = LlmRequest::new(
            "o4-mini".to_string(),
            vec![ChatMessage::new("user".to_string(), "Hi".to_string())],
        )
        .with_reasoning(crate::params::ReasoningIntent::Medium);

        let http = adapter.build_http(&req, &default_settings()).unwrap();

        // Should include reasoning.encrypted_content for multi-turn support
        let include = http.body["include"].as_array().unwrap();
        assert!(
            include.contains(&json!("reasoning.encrypted_content")),
            "Should request encrypted reasoning content"
        );
    }

    #[test]
    fn test_reasoning_summary_text_delta_streams_partial_summary() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_abc","output_index":0,"summary_index":0,"delta":"Thinking about"}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(matches!(
            deltas.as_slice(),
            [LlmStreamDelta::AppendKeyedReasoning {
                text,
                reasoning_key,
            }] if text == "Thinking about" && reasoning_key == "item:rs_abc#s0"
        ));
    }

    #[test]
    fn test_reasoning_summary_text_done_emits_complete_summary() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.reasoning_summary_text.done","item_id":"rs_abc","output_index":0,"summary_index":0,"text":"**Checking parser**\n\nThe completed reasoning body."}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(matches!(
            deltas.as_slice(),
            [LlmStreamDelta::FinalizeKeyedReasoning {
                text,
                reasoning_key,
            }]
                if text == "**Checking parser**\n\nThe completed reasoning body."
                    && reasoning_key == "item:rs_abc#s0"
        ));
    }

    #[test]
    fn test_raw_reasoning_deltas_are_not_displayed() {
        let adapter = OpenAiResponsesAdapter;
        for event_type in ["response.reasoning.delta", "response.reasoning_text.delta"] {
            let chunk = json!({
                "type": event_type,
                "item_id": "rs_abc",
                "output_index": 0,
                "content_index": 0,
                "delta": "Let me reason"
            });

            let deltas = adapter.parse_stream_chunk(&chunk.to_string()).unwrap();

            assert!(matches!(deltas.as_slice(), [LlmStreamDelta::Activity]));
            assert!(!format!("{deltas:?}").contains("Let me reason"));
        }
    }

    #[test]
    fn test_refusal_delta() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.refusal.delta","item_id":"msg_abc","output_index":0,"content_index":0,"delta":"I cannot help with"}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, LlmStreamDelta::AppendResponsesText { text } if text == "I cannot help with")),
            "refusal.delta should produce the refusal text"
        );
    }

    #[test]
    fn test_error_event() {
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"error","code":"server_error","message":"Internal server error"}"#;

        let result = adapter.parse_stream_chunk(chunk);
        assert!(matches!(result, Err(StreamParseError::FatalError(_))));
    }

    #[test]
    fn test_convert_tools_to_responses_preserves_schema() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "search",
                "description": "Search the web",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Search query"},
                        "limit": {"type": "integer"},
                        "tags": {
                            "type": "array",
                            "items": {"type": "string"}
                        }
                    },
                    "required": ["query"]
                }
            }
        })];

        let result = convert_tools_to_responses(&tools);
        let converted = result.as_array().unwrap();
        assert_eq!(converted.len(), 1);

        let tool = &converted[0];
        assert_eq!(tool["type"], json!("function"));
        assert_eq!(tool["name"], json!("search"));
        assert_eq!(tool["description"], json!("Search the web"));
        assert_eq!(tool["strict"], json!(false), "strict must default to false to prevent optional params being filled with empty strings");

        let params = &tool["parameters"];
        assert_eq!(params["type"], json!("object"));
        assert_eq!(params["properties"]["query"]["type"], json!("string"));
        assert_eq!(params["properties"]["limit"]["type"], json!("integer"));
        assert_eq!(params["properties"]["tags"]["type"], json!("array"));
        assert_eq!(
            params["properties"]["tags"]["items"]["type"],
            json!("string")
        );
        assert_eq!(params["required"], json!(["query"]));
        assert!(
            tool.get("function").is_none(),
            "function wrapper must not be present in responses format"
        );
    }

    #[test]
    fn test_safe_reasoning_summaries_only_uses_summary_text() {
        // Must extract summary_text entries only, and NEVER encrypted_content
        // or content[].reasoning_text.
        let item = json!({
            "id": "rs_final",
            "type": "reasoning",
            "encrypted_content": "gAAAA...secret",
            "content": [{"type": "reasoning_text", "text": "raw private chain"}],
            "summary": [
                {"type": "summary_text", "text": "Safe summary one"},
                {"type": "summary_text", "text": "Safe summary two"},
                {"type": "other", "text": "ignored"}
            ]
        });
        let summaries = safe_reasoning_summaries(&item, Some("rs_final"), Some(0));
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].0, "Safe summary one");
        assert_eq!(summaries[0].1, "item:rs_final#s0");
        assert_eq!(summaries[1].0, "Safe summary two");
        assert_eq!(summaries[1].1, "item:rs_final#s1");
        // Nothing leaks the private/raw fields.
        for (text, _) in &summaries {
            assert!(!text.contains("secret"));
            assert!(!text.contains("raw private chain"));
        }
    }

    #[test]
    fn test_completed_reasoning_item_finalizes_only_safe_summary() {
        // When no reasoning_summary_text events arrived, the final reasoning item's
        // safe summary is used as the authoritative display text.
        let adapter = OpenAiResponsesAdapter;
        let chunk = r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"id":"rs_final","type":"reasoning","encrypted_content":"gAAAA","content":[{"type":"reasoning_text","text":"private"}],"summary":[{"type":"summary_text","text":"Final visible summary"}]}]}}"#;

        let deltas = adapter.parse_stream_chunk(chunk).unwrap();

        // Full item preserved for continuation.
        assert!(deltas
            .iter()
            .any(|d| matches!(d, LlmStreamDelta::SetThinkingBlocks { .. })));
        // Safe summary finalized, keyed by item id.
        let finalized: Vec<_> = deltas
            .iter()
            .filter_map(|d| match d {
                LlmStreamDelta::FinalizeKeyedReasoning {
                    text,
                    reasoning_key,
                } => Some((text.clone(), reasoning_key.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].0, "Final visible summary");
        assert_eq!(finalized[0].1, "item:rs_final#s0");
        // Private/raw fields never surface as finalized reasoning.
        for (text, _) in &finalized {
            assert!(!text.contains("private"));
            assert!(!text.contains("gAAAA"));
        }
    }
}

#[cfg(test)]
mod edit_projection_wire_tests {
    use super::*;
    #[test]
    fn diff_wire_projection_and_legacy_fallback() {
        use refact_core::chat_types::ChatMessage;
        let call: ChatMessage = serde_json::from_value(serde_json::json!({"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"edit","arguments":"{}"}}]})).unwrap();
        for metadata in [
            Some(serde_json::json!({"version":1,"model_content":"SAFE_EXCERPT"})),
            None,
            Some(serde_json::json!({"version":2,"model_content":"BAD"})),
        ] {
            let mut diff: ChatMessage = serde_json::from_value(serde_json::json!({"role":"diff","content":"{\"lines_remove\":\"REMOVED_SENTINEL\"}","tool_call_id":"call_1","tool_failed":true})).unwrap();
            if let Some(value) = metadata {
                diff.extra.insert("edit_result".into(), value);
            }
            let expected = if diff
                .extra
                .get("edit_result")
                .and_then(|v| v.get("version"))
                .and_then(|v| v.as_u64())
                == Some(1)
            {
                "SAFE_EXCERPT"
            } else {
                "excerpt unavailable"
            };
            let before = serde_json::to_vec(&diff).unwrap();
            let messages = vec![call.clone(), diff];
            let wire = serde_json::to_value(convert_to_responses_format(
                &messages,
                false,
                false,
                &mut Default::default(),
            ))
            .unwrap()
            .to_string();
            assert!(wire.contains(expected), "{wire}");
            assert!(!wire.contains("REMOVED_SENTINEL"), "{wire}");
            assert!(!wire.contains("lines_remove"), "{wire}");
            assert!(wire.contains("call_1"), "{wire}");
            assert_eq!(serde_json::to_vec(&messages[1]).unwrap(), before);
        }
    }
}
