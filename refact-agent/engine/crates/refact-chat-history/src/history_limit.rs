use std::collections::{HashMap, HashSet};
use serde_json::Value;
use refact_core::chat_types::{ChatContent, ChatMessage, SamplingParameters};
use refact_core::custom_error::first_n_chars;
use refact_core::provider_types::ImageTokenMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextPressure {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone)]
pub struct ContextBudgetReport {
    pub used_tokens_estimate: usize,
    pub effective_n_ctx: usize,
    pub remaining_estimate: isize,
    pub pressure: ContextPressure,
}

pub fn pressure_for_used_tokens(used_tokens: usize, effective_n_ctx: usize) -> ContextPressure {
    if effective_n_ctx == 0 {
        return ContextPressure::Low;
    }

    let pct_used = used_tokens.saturating_mul(100) / effective_n_ctx;
    if pct_used < 70 {
        ContextPressure::Low
    } else if pct_used < 85 {
        ContextPressure::Medium
    } else if pct_used < 95 {
        ContextPressure::High
    } else {
        ContextPressure::Critical
    }
}

pub fn compute_context_budget(
    messages: &[ChatMessage],
    effective_n_ctx: usize,
) -> ContextBudgetReport {
    compute_context_budget_for_image_mode(messages, effective_n_ctx, ImageTokenMode::Provider)
}

pub fn compute_context_budget_for_image_mode(
    messages: &[ChatMessage],
    effective_n_ctx: usize,
    image_token_mode: ImageTokenMode,
) -> ContextBudgetReport {
    let used_tokens_estimate =
        crate::trajectory_ops::approx_token_count_for_image_mode(messages, image_token_mode);
    let remaining_estimate = (effective_n_ctx as isize) - (used_tokens_estimate as isize);
    let pressure = pressure_for_used_tokens(used_tokens_estimate, effective_n_ctx);
    ContextBudgetReport {
        used_tokens_estimate,
        effective_n_ctx,
        remaining_estimate,
        pressure,
    }
}

pub fn remove_invalid_tool_calls_and_tool_calls_results(messages: &mut Vec<ChatMessage>) {
    let tool_call_ids: HashSet<_> = messages
        .iter()
        .filter(|m| {
            (m.role == "tool" || m.role == "diff" || m.role == "context_file")
                && !m.tool_call_id.is_empty()
        })
        .map(|m| &m.tool_call_id)
        .cloned()
        .collect();
    messages.retain(|m| {
        if let Some(tool_calls) = &m.tool_calls {
            let should_retain = tool_calls.iter().all(|tc| tool_call_ids.contains(&tc.id));
            if !should_retain {
                tracing::warn!(
                    "removing assistant message with unanswered tool tool_calls: {:?}",
                    tool_calls
                );
            }
            should_retain
        } else {
            true
        }
    });

    let tool_call_ids: HashSet<_> = messages
        .iter()
        .filter_map(|x| x.tool_calls.clone())
        .flatten()
        .map(|x| x.id)
        .collect();
    messages.retain(|m| {
        let is_tool_result = m.role == "tool" || m.role == "diff" || m.role == "context_file";
        if is_tool_result && !m.tool_call_id.is_empty() && !tool_call_ids.contains(&m.tool_call_id)
        {
            tracing::warn!("removing tool result with no tool_call: {:?}", m);
            false
        } else {
            true
        }
    });

    let mut last_occurrence: HashMap<String, usize> = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        if crate::trajectory_ops::is_ui_only_message(m) {
            continue;
        }
        let is_tool_result = m.role == "tool" || m.role == "diff";
        if is_tool_result && !m.tool_call_id.is_empty() {
            last_occurrence.insert(m.tool_call_id.clone(), i);
        }
    }
    let indices_to_keep: HashSet<usize> = last_occurrence.values().cloned().collect();
    let mut current_idx = 0usize;
    messages.retain(|m| {
        let idx = current_idx;
        current_idx += 1;
        let is_tool_result = m.role == "tool" || m.role == "diff";
        if m.tool_call_id.is_empty()
            || !is_tool_result
            || crate::trajectory_ops::is_ui_only_message(m)
        {
            true
        } else if indices_to_keep.contains(&idx) {
            true
        } else {
            tracing::warn!(
                "removing duplicate tool result (role={}) for tool_call_id: {}",
                m.role,
                m.tool_call_id
            );
            false
        }
    });
}

/// Relocate tool/diff/context_file results so each assistant's results follow it
/// contiguously. Operates on wire-preparation copies only; transcripts that are
/// already contiguous come out byte-identical.
pub fn relocate_tool_results_after_their_calls(messages: &mut Vec<ChatMessage>) {
    let declares_call = |message: &ChatMessage, call_id: &str| -> bool {
        message.role == "assistant"
            && message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.id == call_id))
    };
    let has_any_calls = messages
        .iter()
        .any(|message| message.tool_calls.as_ref().is_some_and(|c| !c.is_empty()));
    if !has_any_calls {
        return;
    }
    // Anchor each result to the nearest declaring assistant (preceding preferred, to
    // tolerate reused tool-call ids), falling back to the nearest following one.
    let owner_for = |messages: &[ChatMessage], idx: usize, call_id: &str| -> Option<usize> {
        messages[..idx]
            .iter()
            .rposition(|message| declares_call(message, call_id))
            .or_else(|| {
                messages[idx + 1..]
                    .iter()
                    .position(|message| declares_call(message, call_id))
                    .map(|offset| idx + 1 + offset)
            })
    };
    let mut owners: Vec<Option<usize>> = vec![None; messages.len()];
    for idx in 0..messages.len() {
        let message = &messages[idx];
        if matches!(message.role.as_str(), "tool" | "diff" | "context_file")
            && !message.tool_call_id.is_empty()
        {
            owners[idx] = owner_for(messages, idx, &message.tool_call_id);
        }
    }
    if owners.iter().all(|owner| owner.is_none()) {
        return;
    }
    let mut results_by_owner: HashMap<usize, Vec<ChatMessage>> = HashMap::new();
    let mut kept: Vec<(usize, ChatMessage)> = Vec::with_capacity(messages.len());
    for (idx, message) in messages.drain(..).enumerate() {
        match owners[idx] {
            Some(owner_idx) => {
                results_by_owner.entry(owner_idx).or_default().push(message);
            }
            None => kept.push((idx, message)),
        }
    }
    for (original_idx, message) in kept {
        messages.push(message);
        if let Some(results) = results_by_owner.remove(&original_idx) {
            messages.extend(results);
        }
    }
}

fn replace_broken_tool_call_messages(
    messages: &mut Vec<ChatMessage>,
    sampling_parameters: &mut SamplingParameters,
    new_max_new_tokens: usize,
) {
    let high_budget_tools = vec!["write"];
    let last_index_assistant = messages
        .iter()
        .rposition(|msg| msg.role == "assistant")
        .unwrap_or(0);
    for (i, message) in messages.iter_mut().enumerate() {
        if let Some(tool_calls) = &mut message.tool_calls {
            let incorrect_reasons = tool_calls
                .iter()
                .map(|tc| {
                    match serde_json::from_str::<HashMap<String, Value>>(&tc.function.arguments) {
                        Ok(_) => None,
                        Err(err) => Some(format!(
                            "broken {}({}): {}",
                            tc.function.name,
                            first_n_chars(&tc.function.arguments, 100),
                            err
                        )),
                    }
                })
                .filter_map(|x| x)
                .collect::<Vec<_>>();
            let has_high_budget_tools = tool_calls
                .iter()
                .any(|tc| high_budget_tools.contains(&tc.function.name.as_str()));
            if !incorrect_reasons.is_empty() {
                let extra_message = if i == last_index_assistant
                    && message.finish_reason == Some("length".to_string())
                {
                    tracing::warn!(
                        "increasing `max_new_tokens` from {} to {}",
                        sampling_parameters.max_new_tokens,
                        new_max_new_tokens
                    );
                    let tokens_msg = if sampling_parameters.max_new_tokens < new_max_new_tokens {
                        sampling_parameters.max_new_tokens = new_max_new_tokens;
                        format!("The message was stripped (finish_reason=`length`), the tokens budget was too small for the tool calls. Increasing `max_new_tokens` to {new_max_new_tokens}.")
                    } else {
                        "The message was stripped (finish_reason=`length`), the tokens budget cannot fit those tool calls.".to_string()
                    };
                    if has_high_budget_tools {
                        format!("{tokens_msg} Try to make changes one by one (ie using `patch()`).")
                    } else {
                        format!("{tokens_msg} Change your strategy.")
                    }
                } else {
                    "".to_string()
                };

                let incorrect_reasons_concat = incorrect_reasons.join("\n");
                message.role = "cd_instruction".to_string();
                message.content = ChatContent::SimpleText(format!(" Previous tool calls are not valid: {incorrect_reasons_concat}.\n{extra_message}"));
                message.tool_calls = None;
                tracing::warn!(
                    "tool calls are broken, converting the tool call message to the `cd_instruction`:\n{:?}",
                    message.content.content_text_only()
                );
            }
        }
    }
}

fn validate_chat_history_slice(messages: &[ChatMessage]) -> Result<(), String> {
    if messages.is_empty() {
        return Err("Invalid chat history: no messages present".to_string());
    }
    let has_prompt_anchor = messages.iter().any(|msg| {
        matches!(
            msg.role.as_str(),
            "system" | "user" | "event" | "plan" | "goal"
        )
    });
    if !has_prompt_anchor {
        return Err(
            "Invalid chat history: must have at least one message of role 'system', 'user', 'event', 'plan', or 'goal'"
                .to_string(),
        );
    }

    if !matches!(
        messages[0].role.as_str(),
        "system" | "user" | "event" | "plan" | "goal"
    ) {
        return Err(format!(
            "Invalid chat history: first message must be 'system', 'user', 'event', 'plan', or 'goal', got '{}'",
            messages[0].role
        ));
    }

    for (msg_idx, msg) in messages.iter().enumerate() {
        if let Some(tool_calls) = &msg.tool_calls {
            for tc in tool_calls {
                if let Err(e) = tc.function.parse_args() {
                    return Err(format!(
                        "Message at index {} has an unparseable tool call arguments for tool '{}': {} (arguments: {})",
                        msg_idx, tc.function.name, e, tc.function.arguments));
                }
            }
        }
    }

    for (idx, msg) in messages.iter().enumerate() {
        if msg.role == "assistant" {
            if let Some(tool_calls) = &msg.tool_calls {
                if !tool_calls.is_empty() {
                    for tc in tool_calls {
                        let mut found = false;
                        for later_msg in messages.iter().skip(idx + 1) {
                            if (later_msg.role == "tool"
                                || later_msg.role == "diff"
                                || later_msg.role == "context_file")
                                && later_msg.tool_call_id == tc.id
                            {
                                found = true;
                                break;
                            }
                            if matches!(later_msg.role.as_str(), "user" | "assistant" | "system") {
                                break;
                            }
                        }
                        if !found {
                            return Err(format!(
                                "Assistant message at index {} has a tool call id '{}' that is unresponded before the next conversation turn (no contiguous tool message with that id)",
                                idx, tc.id
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn validate_chat_history(messages: &Vec<ChatMessage>) -> Result<Vec<ChatMessage>, String> {
    validate_chat_history_slice(messages)?;
    Ok(messages.to_vec())
}

fn validate_chat_history_owned(messages: Vec<ChatMessage>) -> Result<Vec<ChatMessage>, String> {
    validate_chat_history_slice(&messages)?;
    Ok(messages)
}

pub fn fix_and_limit_messages_history(
    messages: &Vec<ChatMessage>,
    sampling_parameters_to_patch: &mut SamplingParameters,
) -> Result<Vec<ChatMessage>, String> {
    let mut mutable_messages = messages.clone();
    replace_broken_tool_call_messages(&mut mutable_messages, sampling_parameters_to_patch, 16000);
    remove_invalid_tool_calls_and_tool_calls_results(&mut mutable_messages);
    relocate_tool_results_after_their_calls(&mut mutable_messages);
    validate_chat_history_owned(mutable_messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::chat_types::{ChatToolCall, ChatToolFunction, ContextFile, MultimodalElement};

    fn make_context_file_msg(filename: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: "context_file".to_string(),
            content: ChatContent::ContextFiles(vec![ContextFile {
                file_name: filename.to_string(),
                file_content: content.to_string(),
                line1: 1,
                line2: 10,
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    fn plain_user_msg(text: &str) -> ChatMessage {
        ChatMessage {
            role: "user".to_string(),
            content: ChatContent::SimpleText(text.to_string()),
            ..Default::default()
        }
    }

    fn assistant_declaring_call(call_id: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText("calling".to_string()),
            tool_calls: Some(vec![ChatToolCall {
                id: call_id.to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: "shell".to_string(),
                    arguments: "{}".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }
    }

    fn assistant_declaring_named_call(call_id: &str, name: &str) -> ChatMessage {
        let mut message = assistant_declaring_call(call_id);
        message.tool_calls.as_mut().unwrap()[0].function.name = name.to_string();
        message
    }

    fn image_tool_result(call_id: &str, image: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            tool_call_id: call_id.to_string(),
            content: ChatContent::Multimodal(vec![MultimodalElement {
                m_type: "image/png".to_string(),
                m_content: image.to_string(),
            }]),
            ..Default::default()
        }
    }

    fn tool_result_msg(call_id: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            tool_call_id: call_id.to_string(),
            content: ChatContent::SimpleText(text.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn orphaned_context_file_results_are_removed() {
        let mut answering_dead_call = make_context_file_msg("src/a.rs", "content a");
        answering_dead_call.tool_call_id = "dead-call".to_string();
        let free_context = make_context_file_msg("src/b.rs", "content b");
        let mut messages = vec![plain_user_msg("q"), answering_dead_call, free_context];

        remove_invalid_tool_calls_and_tool_calls_results(&mut messages);

        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .all(|message| message.tool_call_id.is_empty()));
    }

    #[test]
    fn relocate_keeps_contiguous_transcripts_identical() {
        let original = vec![
            plain_user_msg("q"),
            assistant_declaring_call("tc-1"),
            tool_result_msg("tc-1", "result"),
            plain_user_msg("next"),
        ];
        let mut messages = original.clone();

        relocate_tool_results_after_their_calls(&mut messages);

        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }

    #[test]
    fn validation_rejects_result_separated_by_user_turn() {
        let mut answering = make_context_file_msg("src/a.rs", "content");
        answering.tool_call_id = "tc-1".to_string();
        let messages = vec![
            plain_user_msg("q"),
            assistant_declaring_call("tc-1"),
            plain_user_msg("interleaved"),
            answering,
        ];

        assert!(validate_chat_history(&messages).is_err());
    }

    #[test]
    fn fix_and_limit_repairs_result_separated_by_user_turn() {
        let mut answering = make_context_file_msg("src/a.rs", "content");
        answering.tool_call_id = "tc-1".to_string();
        let messages = vec![
            plain_user_msg("q"),
            assistant_declaring_call("tc-1"),
            plain_user_msg("interleaved"),
            answering,
        ];
        let mut sampling = SamplingParameters::default();

        let fixed = fix_and_limit_messages_history(&messages, &mut sampling)
            .expect("relocation must repair the pair");

        let roles: Vec<&str> = fixed.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "context_file", "user"]);
    }

    #[test]
    fn wire_history_keeps_all_browser_screenshots() {
        let mut messages = vec![plain_user_msg("inspect")];
        for idx in 0..5 {
            let call_id = format!("chrome-{idx}");
            messages.push(assistant_declaring_named_call(&call_id, "chrome"));
            messages.push(image_tool_result(&call_id, &format!("image-{idx}")));
        }
        let mut sampling = SamplingParameters::default();

        let prepared = fix_and_limit_messages_history(&messages, &mut sampling).unwrap();

        assert_eq!(
            serde_json::to_value(&prepared).unwrap(),
            serde_json::to_value(&messages).unwrap(),
        );
    }

    #[test]
    fn wire_history_does_not_prune_non_browser_images() {
        let mut messages = vec![plain_user_msg("inspect")];
        for idx in 0..4 {
            let call_id = format!("cat-{idx}");
            messages.push(assistant_declaring_named_call(&call_id, "cat"));
            messages.push(image_tool_result(&call_id, &format!("image-{idx}")));
        }
        let mut sampling = SamplingParameters::default();

        let prepared = fix_and_limit_messages_history(&messages, &mut sampling).unwrap();

        assert_eq!(
            serde_json::to_value(&prepared).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
    }

    #[test]
    fn wire_history_keeps_both_versions_of_same_range_attachment() {
        let messages = vec![
            plain_user_msg("compare revisions"),
            make_context_file_msg("src/main.rs", "fn main() {}\nfn helper() {}\n"),
            make_context_file_msg("src/main.rs", "fn main() {}\n"),
        ];
        let original = serde_json::to_value(&messages).unwrap();
        let fixed =
            fix_and_limit_messages_history(&messages, &mut SamplingParameters::default()).unwrap();
        assert_eq!(serde_json::to_value(fixed).unwrap(), original);
    }

    fn make_user_msg_basic(content: &str) -> ChatMessage {
        ChatMessage {
            role: "user".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            ..Default::default()
        }
    }

    fn make_event_msg_basic(content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "event".to_string(),
            serde_json::json!({
                "subkind": "system_notice",
                "source": "test.history_limit",
                "payload": {},
            }),
        );
        ChatMessage {
            role: "event".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    fn make_goal_msg_basic(content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "goal".to_string(),
            serde_json::json!({
                "version": 1,
                "active": true,
                "status": "active",
            }),
        );
        ChatMessage {
            role: "goal".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    #[test]
    fn validate_chat_history_allows_event_first_history() {
        let mut sampling = SamplingParameters::default();
        let messages = vec![make_event_msg_basic("synthetic prompt")];

        let result = fix_and_limit_messages_history(&messages, &mut sampling).unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].role, "event");
    }

    #[test]
    fn validate_chat_history_allows_goal_first_history() {
        let mut sampling = SamplingParameters::default();
        let messages = vec![make_goal_msg_basic("finish the task")];

        let result = fix_and_limit_messages_history(&messages, &mut sampling).unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].role, "goal");
    }

    #[test]
    fn test_compute_context_budget_zero_n_ctx() {
        let messages = vec![make_user_msg_basic("hello")];
        let report = compute_context_budget(&messages, 0);
        assert_eq!(report.pressure, ContextPressure::Low);
        assert_eq!(report.effective_n_ctx, 0);
    }

    #[test]
    fn test_remove_invalid_tool_calls_removes_unanswered() {
        let mut messages = vec![ChatMessage {
            role: "assistant".to_string(),
            tool_calls: Some(vec![ChatToolCall {
                id: "call_1".to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: "test".to_string(),
                    arguments: "{}".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }];
        remove_invalid_tool_calls_and_tool_calls_results(&mut messages);
        assert!(messages.is_empty());
    }

    #[test]
    fn test_remove_invalid_tool_calls_removes_orphan_results() {
        let mut messages = vec![ChatMessage {
            role: "tool".to_string(),
            tool_call_id: "nonexistent_call".to_string(),
            content: ChatContent::SimpleText("orphan result".to_string()),
            ..Default::default()
        }];
        remove_invalid_tool_calls_and_tool_calls_results(&mut messages);
        assert!(messages.is_empty());
    }

    #[test]
    fn test_remove_invalid_tool_calls_keeps_last_duplicate() {
        let mut messages = vec![
            ChatMessage {
                role: "assistant".to_string(),
                tool_calls: Some(vec![ChatToolCall {
                    id: "call_1".to_string(),
                    index: Some(0),
                    function: ChatToolFunction {
                        name: "test".to_string(),
                        arguments: "{}".to_string(),
                    },
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                }]),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                tool_call_id: "call_1".to_string(),
                content: ChatContent::SimpleText("first result".to_string()),
                ..Default::default()
            },
            ChatMessage {
                role: "diff".to_string(),
                tool_call_id: "call_1".to_string(),
                content: ChatContent::SimpleText("second result (diff)".to_string()),
                ..Default::default()
            },
        ];
        remove_invalid_tool_calls_and_tool_calls_results(&mut messages);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].role, "diff");
    }

    #[test]
    fn test_validate_accepts_context_file_as_tool_call_response() {
        let messages = vec![
            make_user_msg_basic("question"),
            ChatMessage {
                role: "assistant".to_string(),
                tool_calls: Some(vec![ChatToolCall {
                    id: "call_read".to_string(),
                    index: Some(0),
                    function: ChatToolFunction {
                        name: "cat".to_string(),
                        arguments: "{}".to_string(),
                    },
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                }]),
                ..Default::default()
            },
            ChatMessage {
                role: "context_file".to_string(),
                tool_call_id: "call_read".to_string(),
                content: ChatContent::SimpleText("file content".to_string()),
                ..Default::default()
            },
        ];
        let mut sampling = SamplingParameters::default();
        let result = fix_and_limit_messages_history(&messages, &mut sampling);
        assert!(
            result.is_ok(),
            "context_file should satisfy tool call: {:?}",
            result.err()
        );
        assert_eq!(result.unwrap().len(), 3);
    }

    #[test]
    fn test_replace_broken_tool_call_messages_converts_garbage_args_to_cd_instruction() {
        let mut messages = vec![ChatMessage {
            role: "assistant".to_string(),
            tool_calls: Some(vec![ChatToolCall {
                id: "call_1".to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: "shell".to_string(),
                    arguments: "noise {\"command\":\"pwd\"} tail".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }];
        let mut sampling = SamplingParameters::default();

        replace_broken_tool_call_messages(&mut messages, &mut sampling, 16000);

        assert_eq!(messages[0].role, "cd_instruction");
        assert!(messages[0].tool_calls.is_none());
    }

    #[test]
    fn test_compute_context_budget_counts_tool_call_arguments() {
        let plain = vec![make_user_msg_basic("short")];
        let mut with_args = plain.clone();
        with_args.push(ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(String::new()),
            tool_calls: Some(vec![ChatToolCall {
                id: "call_big".to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: "write".to_string(),
                    arguments: "x".repeat(40_000),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });

        let baseline = compute_context_budget(&plain, 100_000).used_tokens_estimate;
        let with_args_estimate = compute_context_budget(&with_args, 100_000).used_tokens_estimate;

        assert!(with_args_estimate > baseline + 9_000);
    }
}
