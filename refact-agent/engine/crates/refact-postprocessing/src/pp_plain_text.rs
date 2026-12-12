use std::sync::Arc;
use tokenizers::Tokenizer;

use refact_core::chat_types::{ChatContent, ChatMessage};
use refact_core::chunk_utils::count_text_tokens_with_fallback;
use crate::pp_command_output::output_mini_postprocessing;

fn parse_structured_report(text: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let serde_json::Value::Object(map) = serde_json::from_str(trimmed).ok()? else {
        return None;
    };
    (map.get("tool").is_some_and(serde_json::Value::is_string)
        && (map
            .get("completion")
            .is_some_and(serde_json::Value::is_object)
            || (map
                .get("incomplete")
                .is_some_and(serde_json::Value::is_boolean)
                && map
                    .get("effect_unknown")
                    .is_some_and(serde_json::Value::is_boolean)
                && map.get("omitted").is_some_and(serde_json::Value::is_object))))
    .then_some(map)
}

pub fn is_structured_report(text: &str) -> bool {
    parse_structured_report(text).is_some()
}

pub async fn postprocess_plain_text(
    mut plain_text_messages: Vec<ChatMessage>,
    tokenizer: Option<Arc<Tokenizer>>,
    tokens_limit: usize,
    _style: &Option<String>,
) -> (Vec<ChatMessage>, usize) {
    for msg in &mut plain_text_messages {
        apply_output_filter(msg);
    }
    let remaining = plain_text_messages
        .iter()
        .fold(tokens_limit, |remaining, msg| {
            remaining.saturating_sub(count_text_tokens_with_fallback(
                tokenizer.clone(),
                &msg.content.content_text_only(),
            ))
        });
    (plain_text_messages, remaining)
}

pub(crate) fn apply_output_filter(msg: &mut ChatMessage) {
    let Some(mut filter) = msg.output_filter.take() else {
        return;
    };
    filter.limit_tokens = None;
    filter.limit_chars = usize::MAX;
    if filter.skip
        || (filter.limit_lines == usize::MAX
            && filter.grep.is_empty()
            && filter.remove_from_output.is_empty())
    {
        return;
    }
    let carries_structured_report = match &msg.content {
        ChatContent::SimpleText(text) => is_structured_report(text),
        ChatContent::Multimodal(elements) => elements
            .iter()
            .any(|el| el.is_text() && is_structured_report(&el.m_content)),
        ChatContent::ContextFiles(_) => false,
    };
    if carries_structured_report {
        if !filter.remove_from_output.is_empty()
            && regex::Regex::new(&filter.remove_from_output)
                .is_ok_and(|pattern| pattern.is_match(&msg.content.content_text_only()))
        {
            msg.content = ChatContent::SimpleText(
                serde_json::json!({
                    "tool": "chrome",
                    "ok": false,
                    "completion": {"incomplete": true},
                    "error": "report_withheld_by_output_filter"
                })
                .to_string(),
            );
            msg.tool_failed = Some(true);
        }
        return;
    }
    match &mut msg.content {
        ChatContent::SimpleText(text) => *text = output_mini_postprocessing(&filter, text),
        ChatContent::Multimodal(elements) => {
            for el in elements.iter_mut().filter(|el| el.is_text()) {
                el.m_content = output_mini_postprocessing(&filter, &el.m_content);
            }
        }
        ChatContent::ContextFiles(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::chat_types::{MultimodalElement, OutputFilter};

    #[tokio::test]
    async fn exhausted_budget_keeps_multimodal_reports_and_plain_json_verbatim() {
        let payload = "β🦀".repeat(12_000);
        let report = serde_json::json!({
            "tool":"chrome", "completion":{"incomplete":false},
            "steps":[{"summary":payload, "effect_unknown":true}]
        })
        .to_string();
        let plain = serde_json::json!({"data":payload}).to_string();
        let messages = vec![
            ChatMessage {
                content: ChatContent::Multimodal(vec![
                    MultimodalElement {
                        m_type: "text".into(),
                        m_content: report.clone(),
                    },
                    MultimodalElement {
                        m_type: "image/png".into(),
                        m_content: "data:image/png;base64,QUJD".into(),
                    },
                ]),
                ..Default::default()
            },
            ChatMessage {
                content: ChatContent::SimpleText(plain.clone()),
                ..Default::default()
            },
        ];
        let (result, remaining) = postprocess_plain_text(messages, None, 0, &None).await;
        assert_eq!(remaining, 0);
        assert_eq!(result.len(), 2);
        let ChatContent::Multimodal(parts) = &result[0].content else {
            panic!("lost rich output")
        };
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].m_content, report);
        assert_eq!(parts[1].m_type, "image/png");
        assert_eq!(parts[1].m_content, "data:image/png;base64,QUJD");
        assert_eq!(result[1].content.content_text_only(), plain);
    }

    #[tokio::test]
    async fn explicit_removal_does_not_clip_retained_text() {
        let keep = "keep".repeat(5000);
        let message = ChatMessage {
            content: ChatContent::SimpleText(format!("{keep}\nhide this")),
            output_filter: Some(OutputFilter {
                remove_from_output: "hide this".into(),
                limit_tokens: Some(1),
                limit_chars: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (result, _) = postprocess_plain_text(vec![message], None, 0, &None).await;
        let text = result[0].content.content_text_only();
        assert_eq!(text.lines().next(), Some(keep.as_str()));
        assert!(!text.contains("hide this"));
    }

    #[tokio::test]
    async fn explicit_removal_withholds_matching_reports_as_failure() {
        let message = ChatMessage {
            content: ChatContent::SimpleText(
                r#"{"tool":"chrome","completion":{},"body":"redacted"}"#.into(),
            ),
            output_filter: Some(OutputFilter {
                remove_from_output: "redacted".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (result, _) = postprocess_plain_text(vec![message], None, 1, &None).await;
        let text = result[0].content.content_text_only();
        let report: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["error"], "report_withheld_by_output_filter");
        assert_eq!(result[0].tool_failed, Some(true));
        assert!(!text.contains("redacted"));
    }
}
