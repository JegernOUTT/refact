use tracing::warn;

use crate::config::limits;
use refact_core::chat_types::{
    ChatAttachment, ChatContent, ContextFile, MultimodalElement,
    parse_image_b64_from_image_url_openai,
};

pub fn validate_content_with_attachments(
    content: &serde_json::Value,
    attachments: &[serde_json::Value],
) -> Result<ChatContent, String> {
    let mut elements: Vec<MultimodalElement> = Vec::new();
    let mut image_count = 0;

    if let Some(s) = content.as_str() {
        if !s.is_empty() {
            elements.push(
                MultimodalElement::new("text".to_string(), s.to_string())
                    .map_err(|e| format!("Invalid text content: {}", e))?,
            );
        }
    } else if let Some(arr) = content.as_array() {
        for (idx, item) in arr.iter().enumerate() {
            let item_type = item
                .get("type")
                .and_then(|t| t.as_str())
                .ok_or_else(|| format!("Content element {} missing 'type' field", idx))?;
            match item_type {
                "text" => {
                    let text = item
                        .get("text")
                        .and_then(|t| t.as_str())
                        .ok_or_else(|| format!("Content element {} missing 'text' field", idx))?;
                    elements.push(
                        MultimodalElement::new("text".to_string(), text.to_string())
                            .map_err(|e| format!("Invalid text content at {}: {}", idx, e))?,
                    );
                }
                "image_url" => {
                    image_count += 1;
                    if image_count > limits().max_images_per_message {
                        return Err(format!(
                            "Too many images: max {} allowed",
                            limits().max_images_per_message
                        ));
                    }
                    let url = item
                        .get("image_url")
                        .and_then(|u| u.get("url"))
                        .and_then(|u| u.as_str())
                        .ok_or_else(|| format!("Content element {} missing image_url.url", idx))?;
                    let (image_type, _, image_content) = parse_image_b64_from_image_url_openai(url)
                        .ok_or_else(|| format!("Invalid image URL format at element {}", idx))?;
                    elements.push(
                        MultimodalElement::new(image_type, image_content)
                            .map_err(|e| format!("Invalid image at {}: {}", idx, e))?,
                    );
                }
                other => {
                    return Err(format!(
                        "Unknown content type '{}' at element {}",
                        other, idx
                    ));
                }
            }
        }
    } else if !content.is_null() {
        return Err(format!("Content must be string or array, got {}", content));
    }

    let mut files = 0;
    let mut has_message = false;
    let mut has_context = false;
    for (idx, attachment) in attachments.iter().enumerate() {
        if attachment.get("type").and_then(|v| v.as_str()) == Some("attachment") {
            let item = ChatAttachment::parse(attachment)?;
            if item.as_message {
                if has_message
                    || elements
                        .iter()
                        .any(|p| p.is_text() && !p.m_content.is_empty())
                {
                    return Err("A message may only have one original text source".into());
                }
                has_message = true;
            } else if item.as_context {
                if has_context {
                    return Err("Only one generated composer context is allowed".into());
                }
                has_context = true;
            } else {
                files += 1;
                if files > 50 {
                    return Err("Too many file attachments: max 50 allowed".into());
                }
            }
            elements.push(item.to_element()?);
            continue;
        }
        let url = attachment
            .get("image_url")
            .and_then(|u| u.get("url"))
            .and_then(|u| u.as_str())
            .ok_or_else(|| format!("Attachment {} missing image_url.url", idx))?;
        image_count += 1;
        if image_count > limits().max_images_per_message {
            return Err(format!(
                "Too many images: max {} allowed",
                limits().max_images_per_message
            ));
        }
        let (image_type, _, image_content) = parse_image_b64_from_image_url_openai(url)
            .ok_or_else(|| format!("Invalid attachment image URL at {}", idx))?;
        elements.push(
            MultimodalElement::new(image_type, image_content)
                .map_err(|e| format!("Invalid attachment image at {}: {}", idx, e))?,
        );
    }

    if elements.is_empty() {
        Ok(ChatContent::SimpleText(String::new()))
    } else if elements.len() == 1 && elements[0].m_type == "text" {
        Ok(ChatContent::SimpleText(elements.remove(0).m_content))
    } else {
        Ok(ChatContent::Multimodal(elements))
    }
}

pub fn validate_context_files(files: &[serde_json::Value]) -> Result<(), String> {
    const MAX_ITEMS: usize = 5;
    let max_total_chars = limits().max_file_size;
    if files.len() > MAX_ITEMS {
        return Err(format!(
            "context_files exceeds limit of {} items (got {})",
            MAX_ITEMS,
            files.len()
        ));
    }
    let mut total = 0usize;
    for (i, v) in files.iter().enumerate() {
        if serde_json::from_value::<ContextFile>(v.clone()).is_err() {
            return Err(format!(
                "context_files[{}] is not a valid ContextFile object",
                i
            ));
        }
        let chars = v
            .get("file_content")
            .and_then(|c| c.as_str())
            .map(|s| s.chars().count())
            .unwrap_or(0);
        total += chars;
    }
    if total > max_total_chars {
        return Err(format!(
            "context_files exceeds {} character limit (got {})",
            max_total_chars, total
        ));
    }
    Ok(())
}

pub fn parse_content_with_attachments(
    content: &serde_json::Value,
    attachments: &[serde_json::Value],
) -> ChatContent {
    let base_content = parse_content_from_value(content);

    if attachments.is_empty() {
        return base_content;
    }

    let mut elements: Vec<MultimodalElement> = match base_content {
        ChatContent::SimpleText(s) if !s.is_empty() => {
            vec![MultimodalElement::new("text".to_string(), s).unwrap()]
        }
        ChatContent::Multimodal(v) => v,
        _ => Vec::new(),
    };

    for attachment in attachments {
        if attachment.get("type").and_then(|v| v.as_str()) == Some("attachment") {
            match ChatAttachment::parse(attachment).and_then(|a| a.to_element()) {
                Ok(element) => elements.push(element),
                Err(error) => {
                    warn!("Invalid saved attachment: {error}");
                    elements.push(MultimodalElement {
                        m_type: "text".into(),
                        m_content: "[Invalid file attachment]".into(),
                    });
                }
            }
            continue;
        }
        if let Some(url) = attachment
            .get("image_url")
            .and_then(|u| u.get("url"))
            .and_then(|u| u.as_str())
        {
            if let Some((image_type, _, image_content)) = parse_image_b64_from_image_url_openai(url)
            {
                if let Ok(el) = MultimodalElement::new(image_type, image_content) {
                    elements.push(el);
                }
            }
        }
    }

    if elements.is_empty() {
        ChatContent::SimpleText(String::new())
    } else if elements.len() == 1 && elements[0].m_type == "text" {
        ChatContent::SimpleText(elements.remove(0).m_content)
    } else {
        ChatContent::Multimodal(elements)
    }
}

fn parse_content_from_value(content: &serde_json::Value) -> ChatContent {
    if let Some(s) = content.as_str() {
        return ChatContent::SimpleText(s.to_string());
    }

    if let Some(arr) = content.as_array() {
        let mut elements = Vec::new();
        for item in arr {
            let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match item_type {
                "text" => {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        if let Ok(el) = MultimodalElement::new("text".to_string(), text.to_string())
                        {
                            elements.push(el);
                        }
                    }
                }
                "image_url" => {
                    if let Some(url) = item
                        .get("image_url")
                        .and_then(|u| u.get("url"))
                        .and_then(|u| u.as_str())
                    {
                        if let Some((image_type, _, image_content)) =
                            parse_image_b64_from_image_url_openai(url)
                        {
                            if let Ok(el) = MultimodalElement::new(image_type, image_content) {
                                elements.push(el);
                            }
                        }
                    }
                }
                _ => {
                    warn!(
                        "Unknown content type '{}' in message, preserving as text",
                        item_type
                    );
                    if let Ok(el) = MultimodalElement::new("text".to_string(), item.to_string()) {
                        elements.push(el);
                    }
                }
            }
        }
        if !elements.is_empty() {
            return ChatContent::Multimodal(elements);
        }
    }

    ChatContent::SimpleText(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file() -> serde_json::Value {
        json!({"type": "attachment", "name": "files.zip", "mime": "application/zip",
            "bytes": 18, "path": format!("attachment-{}.zip", "a".repeat(64))})
    }

    #[test]
    fn file_only_send_and_replay_preserve_descriptors_not_payloads() {
        let mut file = file();
        file["link_only"] = json!(true);
        let original = std::slice::from_ref(&file);
        let validated = validate_content_with_attachments(&json!(""), original).unwrap();
        let parsed = parse_content_with_attachments(&json!(""), original);
        assert_eq!(validated, parsed);
        let message = refact_core::chat_types::ChatMessage {
            role: "user".into(),
            content: parsed,
            ..Default::default()
        };
        let value = serde_json::to_value(message).unwrap();
        let restored: refact_core::chat_types::ChatMessage = serde_json::from_value(value).unwrap();
        assert_eq!(restored.content, validated);
        let ChatContent::Multimodal(parts) = restored.content else {
            panic!()
        };
        assert_eq!(parts.len(), 1);
        assert!(parts[0].is_attachment());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&parts[0].m_content).unwrap(),
            file
        );
        assert!(parts[0].count_tokens(None, &None).unwrap() > 0);
        assert_eq!(parts[0].attachment().unwrap().file.bytes, 18);
    }

    #[test]
    fn full_tray_reserves_one_context_and_one_message_without_relaxing_the_file_limit() {
        let mut items = vec![file(); 50];
        let mut message = file();
        message["as_message"] = json!(true);
        items.push(message);
        let mut context = file();
        context["name"] = json!("composer-context.md");
        context["mime"] = json!("text/markdown");
        context["as_context"] = json!(true);
        items.push(context.clone());
        let parsed = validate_content_with_attachments(&json!(""), &items).unwrap();
        assert_eq!(parsed, parse_content_with_attachments(&json!(""), &items));
        let ChatContent::Multimodal(parts) = parsed else {
            panic!()
        };
        assert_eq!(parts.len(), 52);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&parts[51].m_content).unwrap(),
            context
        );
        for extra in [file(), context.clone()] {
            items.push(extra);
            assert!(validate_content_with_attachments(&json!(""), &items).is_err());
            items.pop();
        }
        let mut invalid = file();
        invalid["as_context"] = json!(true);
        assert!(validate_content_with_attachments(&json!(""), &[invalid]).is_err());
        context["as_message"] = json!(true);
        assert!(validate_content_with_attachments(&json!(""), &[context]).is_err());
    }

    #[test]
    fn invalid_references_and_ambiguous_consent_are_rejected() {
        for (field, bad) in [
            ("path", json!("../other/file.txt")),
            ("path", json!("attachment-x.txt")),
            ("name", json!("secret\nfile")),
            ("name", json!("x/y")),
            ("bytes", json!(-1)),
            ("bytes", json!(536870913)),
            ("edited", json!({"path":"../etc"})),
        ] {
            let mut item = file();
            item[field] = bad;
            assert!(
                validate_content_with_attachments(&json!(""), &[item]).is_err(),
                "{field}"
            );
        }
        let mut item = file();
        item["upload_model"] = json!("openai/example");
        item["link_only"] = json!(true);
        assert!(validate_content_with_attachments(&json!(""), &[item]).is_err());
        let mut message = file();
        message["as_message"] = json!(true);
        assert!(validate_content_with_attachments(&json!("other"), &[message]).is_err());
        assert!(validate_content_with_attachments(&json!(""), &vec![file(); 51]).is_err());
    }

    #[test]
    fn context_files_use_the_configured_size_limit() {
        let original = crate::config::limits();
        crate::config::apply_live_limits(crate::config::ChatLimits {
            max_file_size: 1_024,
            ..original.clone()
        });
        let files = vec![json!({
            "file_name": "notes.md",
            "file_content": "x".repeat(1_025),
            "line1": 1,
            "line2": 1,
            "symbols": [],
            "gradient_type": -1,
            "usefulness": 0.0,
            "skip_pp": false,
        })];
        assert!(validate_context_files(&files).is_err());
        crate::config::apply_live_limits(original);
    }

    #[test]
    fn test_validate_content_image_missing_url_error() {
        let content = json!([{"type": "image_url"}]);
        let result = validate_content_with_attachments(&content, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("image_url.url"));
    }

    #[test]
    fn test_validate_content_unknown_type_error() {
        let content = json!([{"type": "video", "data": "xyz"}]);
        let result = validate_content_with_attachments(&content, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unknown content type"));
    }

    #[test]
    fn test_validate_content_text_array_ok() {
        let content = json!([{"type": "text", "text": "Hello"}]);
        let result = validate_content_with_attachments(&content, &[]);
        assert!(result.is_ok());
        match result.unwrap() {
            ChatContent::SimpleText(s) => assert_eq!(s, "Hello"),
            _ => panic!("Expected SimpleText for single text element"),
        }
    }

    #[test]
    fn test_parse_content_unknown_type_preserved_as_text() {
        let content = json!([{"type": "custom", "data": "xyz"}]);
        let result = parse_content_with_attachments(&content, &[]);
        match result {
            ChatContent::Multimodal(elements) => {
                assert_eq!(elements.len(), 1);
                assert_eq!(elements[0].m_type, "text");
                assert!(elements[0].m_content.contains("custom"));
            }
            _ => panic!("Expected Multimodal with preserved unknown type"),
        }
    }

    #[test]
    fn test_parse_content_text_array_single_element() {
        let content = json!([{"type": "text", "text": "Hello"}]);
        let result = parse_content_with_attachments(&content, &[]);
        match result {
            ChatContent::Multimodal(elements) => {
                assert_eq!(elements.len(), 1);
                assert_eq!(elements[0].m_content, "Hello");
            }
            _ => panic!("Expected Multimodal"),
        }
    }
}
