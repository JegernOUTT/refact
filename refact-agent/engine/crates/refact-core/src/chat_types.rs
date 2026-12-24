use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use base64::Engine;
use image::ImageReader;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokenizers::Tokenizer;

pub const ERROR_ROLE: &str = "error";

/// Source of the transcript event an accepted keyed start leaves behind. It keeps the key
/// durable in the history and is bookkeeping only, never shown to a model.
pub const KEYED_START_EVENT_SOURCE: &str = "engine.chats.keyed_start";

pub fn is_never_model_visible(message: &ChatMessage) -> bool {
    is_never_model_visible_parts(&message.role, &message.extra)
}

pub fn is_never_model_visible_parts(role: &str, extra: &serde_json::Map<String, Value>) -> bool {
    role == ERROR_ROLE
        || extra.get("_ui_only").and_then(Value::as_bool) == Some(true)
        || extra
            .get("event")
            .is_some_and(|event| match event["source"].as_str() {
                Some(KEYED_START_EVENT_SOURCE) => true,
                Some("chat.reconciliation") => {
                    role == "event" && event["subkind"] == "system_notice"
                }
                Some("chat.recovery") => {
                    role == "event"
                        && event["subkind"] == "system_notice"
                        && event["payload"]["code"] == "delivery_unknown"
                }
                _ => false,
            })
}

pub fn serialize_path<S: serde::Serializer>(
    path: &PathBuf,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

pub fn deserialize_path<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PathBuf, D::Error> {
    Ok(PathBuf::from(String::deserialize(deserializer)?))
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct MultimodalElement {
    pub m_type: String,
    pub m_content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AttachmentFile {
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    pub path: String,
}

pub fn is_attachment_path(path: &str) -> bool {
    let Some((hash, extension)) = path
        .strip_prefix("attachment-")
        .and_then(|s| s.split_once('.'))
    else {
        return false;
    };
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && (1..=12).contains(&extension.len())
        && extension
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

impl AttachmentFile {
    fn valid(&self) -> bool {
        is_attachment_path(&self.path)
            && self.bytes <= 512 * 1024 * 1024
            && !self.name.is_empty()
            && self.name.len() <= 1024
            && !matches!(self.name.as_str(), "." | "..")
            && !self.name.contains(['/', '\\'])
            && !self.name.chars().any(char::is_control)
            && self.mime.len() <= 255
            && !self.mime.chars().any(char::is_control)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename = "attachment")]
pub struct ChatAttachment {
    #[serde(flatten)]
    pub file: AttachmentFile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited: Option<AttachmentFile>,
    #[serde(default, skip_serializing)]
    pub upload_model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub link_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub as_message: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub as_context: bool,
}

impl ChatAttachment {
    pub fn parse(value: &Value) -> Result<Self, String> {
        if value.get("type").and_then(Value::as_str) != Some("attachment") {
            return Err("Expected a chat attachment".into());
        }
        let attachment: Self = serde_json::from_value(value.clone())
            .map_err(|e| format!("Invalid file attachment: {e}"))?;
        if !attachment.file.valid()
            || attachment.edited.as_ref().is_some_and(|file| !file.valid())
            || attachment.upload_model.as_ref().is_some_and(|model| {
                attachment.link_only
                    || model.is_empty()
                    || model.len() > 512
                    || model.chars().any(char::is_control)
            })
            || (attachment.as_context
                && (attachment.as_message
                    || attachment.file.name != "composer-context.md"
                    || attachment.file.mime != "text/markdown"))
            || ((attachment.as_message || attachment.as_context)
                && (attachment.edited.is_some()
                    || attachment.upload_model.is_some()
                    || attachment.link_only))
        {
            return Err("Invalid file attachment metadata".into());
        }
        Ok(attachment)
    }

    pub fn to_element(&self) -> Result<MultimodalElement, String> {
        Ok(MultimodalElement {
            m_type: "attachment".into(),
            m_content: serde_json::to_string(self).map_err(|e| e.to_string())?,
        })
    }
}

const MAX_IMAGE_BASE64_LEN: usize = 40 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;

pub fn image_reader_from_b64string(b64: &str) -> Result<ImageReader<Cursor<Vec<u8>>>, String> {
    if b64.len() > MAX_IMAGE_BASE64_LEN {
        return Err(format!("image base64 too large: {} bytes", b64.len()));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| "base64 decode failed".to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!("image too large: {} bytes", bytes.len()));
    }
    let (width, height) = probe_image_dimensions(&bytes)?;
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        return Err(format!(
            "image dimensions too large: {width}x{height} ({pixels} pixels, max {MAX_IMAGE_PIXELS})"
        ));
    }
    let cursor = Cursor::new(bytes);
    ImageReader::new(cursor)
        .with_guessed_format()
        .map_err(|e| e.to_string())
}

pub fn probe_image_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        return dimensions(
            u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
            u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
        );
    }
    if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) && bytes.len() >= 10 {
        return dimensions(
            u16::from_le_bytes(bytes[6..8].try_into().unwrap()).into(),
            u16::from_le_bytes(bytes[8..10].try_into().unwrap()).into(),
        );
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return probe_webp_dimensions(bytes);
    }
    if bytes.starts_with(b"\xff\xd8") {
        return probe_jpeg_dimensions(bytes);
    }
    Err("unsupported image header: expected PNG, JPEG, WebP, or GIF".to_string())
}

fn dimensions(width: u32, height: u32) -> Result<(u32, u32), String> {
    if width == 0 || height == 0 {
        Err("image dimensions must be non-zero".to_string())
    } else {
        Ok((width, height))
    }
}

fn probe_webp_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    match bytes.get(12..16) {
        Some(b"VP8X") if bytes.len() >= 30 => dimensions(
            1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]),
            1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]),
        ),
        Some(b"VP8 ") if bytes.len() >= 30 && bytes.get(23..26) == Some(b"\x9d\x01\x2a") => {
            dimensions(
                u16::from_le_bytes(bytes[26..28].try_into().unwrap()) as u32 & 0x3fff,
                u16::from_le_bytes(bytes[28..30].try_into().unwrap()) as u32 & 0x3fff,
            )
        }
        Some(b"VP8L") if bytes.len() >= 25 && bytes[20] == 0x2f => {
            let width = 1 + u32::from(bytes[21]) + (u32::from(bytes[22] & 0x3f) << 8);
            let height = 1
                + u32::from(bytes[22] >> 6)
                + (u32::from(bytes[23]) << 2)
                + (u32::from(bytes[24] & 0x0f) << 10);
            dimensions(width, height)
        }
        _ => Err("unsupported or truncated WebP header".to_string()),
    }
}

fn probe_jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let mut offset = 2;
    while offset + 3 < bytes.len() {
        while offset < bytes.len() && bytes[offset] == 0xff {
            offset += 1;
        }
        if offset >= bytes.len() {
            break;
        }
        let marker = bytes[offset];
        offset += 1;
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if offset + 2 > bytes.len() {
            break;
        }
        let segment_len = usize::from(u16::from_be_bytes(
            bytes[offset..offset + 2].try_into().unwrap(),
        ));
        if segment_len < 2 || offset + segment_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) && segment_len >= 7
        {
            return dimensions(
                u16::from_be_bytes(bytes[offset + 5..offset + 7].try_into().unwrap()).into(),
                u16::from_be_bytes(bytes[offset + 3..offset + 5].try_into().unwrap()).into(),
            );
        }
        offset += segment_len;
    }
    Err("JPEG dimensions not found".to_string())
}

#[cfg(test)]
mod image_header_tests {
    use super::*;

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    #[test]
    fn pixel_guard_rejects_oversized_dimensions_before_decode() {
        let bytes = png_header(9000, 9000);
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let error = image_reader_from_b64string(&encoded)
            .err()
            .expect("expected pixel-guard rejection");
        assert!(error.contains("81000000 pixels"));
    }
}

fn calculate_image_tokens_by_dimensions_openai(mut width: u32, mut height: u32) -> i32 {
    const SMALL_CHUNK_SIZE: u32 = 512;
    const COST_PER_SMALL_CHUNK: i32 = 170;
    const BIG_CHUNK_SIZE: u32 = 2048;
    const CONST_COST: i32 = 85;
    let shrink_factor = (width.max(height) as f64) / (BIG_CHUNK_SIZE as f64);
    if shrink_factor > 1.0 {
        width = (width as f64 / shrink_factor) as u32;
        height = (height as f64 / shrink_factor) as u32;
    }
    let width_chunks = (width as f64 / SMALL_CHUNK_SIZE as f64).ceil() as u32;
    let height_chunks = (height as f64 / SMALL_CHUNK_SIZE as f64).ceil() as u32;
    (width_chunks * height_chunks) as i32 * COST_PER_SMALL_CHUNK + CONST_COST
}

pub fn calculate_image_tokens_openai(image_string: &str, detail: &str) -> Result<i32, String> {
    let reader = image_reader_from_b64string(image_string)
        .map_err(|_| "Failed to read image".to_string())?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|_| "Failed to get dimensions".to_string())?;
    match detail {
        "high" => Ok(calculate_image_tokens_by_dimensions_openai(width, height)),
        "low" => Ok(85),
        _ => Err("detail must be one of high or low".to_string()),
    }
}

pub fn count_text_tokens(tokenizer: Option<Arc<Tokenizer>>, text: &str) -> Result<usize, String> {
    if let Some(tok) = tokenizer {
        Ok(tok.encode(text, false).map_err(|e| e.to_string())?.len())
    } else {
        Ok(text.len() / 3 + 1)
    }
}

impl MultimodalElement {
    pub fn new(m_type: String, m_content: String) -> Result<Self, String> {
        if m_type != "text" && !m_type.starts_with("image/") {
            return Err(format!(
                "MultimodalElement::new() received invalid type: {}",
                m_type
            ));
        }
        if m_type.starts_with("image/") {
            image_reader_from_b64string(&m_content)
                .map_err(|e| format!("MultimodalElement::new() failed to parse image: {}", e))?;
        }
        Ok(MultimodalElement {
            m_type,
            m_content,
        })
    }

    pub fn is_text(&self) -> bool {
        self.m_type == "text"
    }

    pub fn is_image(&self) -> bool {
        self.m_type.starts_with("image/")
    }

    pub fn count_tokens(
        &self,
        tokenizer: Option<Arc<Tokenizer>>,
        style: &Option<String>,
    ) -> Result<i32, String> {
        if self.is_text() {
            Ok(count_text_tokens(tokenizer, &self.m_content)? as i32)
        } else if self.is_image() {
            let style = style.clone().unwrap_or("openai".to_string());
            match style.as_str() {
                "openai" => calculate_image_tokens_openai(&self.m_content, "high"),
                _ => unreachable!(),
            }
        } else if self.is_attachment() {
            Ok(count_text_tokens(tokenizer, &self.m_content)? as i32)
        } else if let Some(tokens) = self.media_token_estimate() {
            Ok(tokens.min(i32::MAX as usize) as i32)
        } else {
            Err(format!("Unsupported message element: {}", self.m_type))
        }
    }

    pub fn is_attachment(&self) -> bool {
        self.m_type == "attachment"
    }

    pub fn attachment(&self) -> Result<ChatAttachment, String> {
        let value = serde_json::from_str(&self.m_content)
            .map_err(|e| format!("Invalid attachment: {e}"))?;
        ChatAttachment::parse(&value)
    }

    pub fn media_token_estimate(&self) -> Option<usize> {
        let bytes = self.m_content.len().saturating_mul(3) / 4;
        let estimate = match self.m_type.as_str() {
            "application/pdf" => 1024 + bytes / 64,
            mime if mime.starts_with("audio/") => 128 + bytes / 256,
            mime if mime.starts_with("video/") => 512 + bytes / 128,
            _ => return None,
        };
        Some(estimate)
    }
}

pub fn parse_image_b64_from_image_url_openai(image_url: &str) -> Option<(String, String, String)> {
    let re = Regex::new(r"data:(image/(png|jpeg|jpg|webp|gif));base64,([A-Za-z0-9+/=]+)").unwrap();
    re.captures(image_url).and_then(|captures| {
        let image_type = captures.get(1)?.as_str().to_string();
        let encoding = "base64".to_string();
        let value = captures.get(3)?.as_str().to_string();
        Some((image_type, encoding, value))
    })
}

impl MultimodalElement {
    pub fn from_openai_image(openai_image: MultimodalElementImageOpenAI) -> Result<Self, String> {
        let (image_type, _, image_content) =
            parse_image_b64_from_image_url_openai(&openai_image.image_url.url).ok_or(format!(
                "Failed to parse image URL: {}",
                openai_image.image_url.url
            ))?;
        MultimodalElement::new(image_type, image_content)
    }

    pub fn from_openai_text(openai_text: MultimodalElementTextOpenAI) -> Result<Self, String> {
        MultimodalElement::new("text".to_string(), openai_text.text)
    }
}

fn default_detail() -> String {
    "auto".to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct MultimodalElementTextOpenAI {
    #[serde(rename = "type")]
    pub content_type: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct MultimodalElementImageOpenAI {
    #[serde(rename = "type")]
    pub content_type: String,
    pub image_url: MultimodalElementImageOpenAIImageURL,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct MultimodalElementImageOpenAIImageURL {
    pub url: String,
    #[serde(default = "default_detail")]
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ChatMultimodalElement {
    MultimodalElementTextOpenAI(MultimodalElementTextOpenAI),
    MultimodalElementImageOpenAI(MultimodalElementImageOpenAI),
    MultimodalElement(MultimodalElement),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatContentRaw {
    SimpleText(String),
    Multimodal(Vec<ChatMultimodalElement>),
    ContextFiles(Vec<ContextFile>),
}

impl ChatContentRaw {
    pub fn to_internal_format(&self) -> Result<ChatContent, String> {
        match self {
            ChatContentRaw::SimpleText(text) => Ok(ChatContent::SimpleText(text.clone())),
            ChatContentRaw::Multimodal(elements) => {
                let internal: Result<Vec<MultimodalElement>, String> = elements
                    .iter()
                    .map(|el| match el {
                        ChatMultimodalElement::MultimodalElementTextOpenAI(text_el) => {
                            MultimodalElement::from_openai_text(text_el.clone())
                        }
                        ChatMultimodalElement::MultimodalElementImageOpenAI(image_el) => {
                            MultimodalElement::from_openai_image(image_el.clone())
                        }
                        ChatMultimodalElement::MultimodalElement(el) => Ok(el.clone()),
                    })
                    .collect();
                internal.map(ChatContent::Multimodal)
            }
            ChatContentRaw::ContextFiles(files) => Ok(ChatContent::ContextFiles(files.clone())),
        }
    }
}

pub fn chat_content_raw_from_value(value: Value) -> Result<ChatContentRaw, String> {
    fn validate_multimodal_element(element: &ChatMultimodalElement) -> Result<(), String> {
        match element {
            ChatMultimodalElement::MultimodalElementTextOpenAI(el) => {
                if el.content_type != "text" {
                    return Err("Invalid multimodal element: type must be `text`".to_string());
                }
            }
            ChatMultimodalElement::MultimodalElementImageOpenAI(el) => {
                if el.content_type != "image_url" {
                    return Err("Invalid multimodal element: type must be `image_url`".to_string());
                }
                if parse_image_b64_from_image_url_openai(&el.image_url.url).is_none() {
                    return Err("Invalid image URL in MultimodalElementImageOpenAI".to_string());
                }
            }
            ChatMultimodalElement::MultimodalElement(_el) => {}
        };
        Ok(())
    }

    match value {
        Value::Null => Ok(ChatContentRaw::SimpleText(String::new())),
        Value::String(s) => Ok(ChatContentRaw::SimpleText(s)),
        Value::Array(array) => {
            if let Some(first) = array.first() {
                if first.get("file_name").is_some() {
                    let files: Result<Vec<ContextFile>, _> = array
                        .iter()
                        .map(|item| serde_json::from_value(item.clone()))
                        .collect();
                    if let Ok(context_files) = files {
                        return Ok(ChatContentRaw::ContextFiles(context_files));
                    }
                }
            }
            let mut elements = vec![];
            for (idx, item) in array.into_iter().enumerate() {
                let element: ChatMultimodalElement = serde_json::from_value(item)
                    .map_err(|e| format!("Error deserializing element at index {}: {}", idx, e))?;
                validate_multimodal_element(&element)
                    .map_err(|e| format!("Validation error for element at index {}: {}", idx, e))?;
                elements.push(element);
            }
            Ok(ChatContentRaw::Multimodal(elements))
        }
        Value::Object(obj) => {
            if let Some(content_val) = obj.get("content") {
                match chat_content_raw_from_value(content_val.clone()) {
                    Ok(inner) => return Ok(inner),
                    Err(_) => {
                        if let Some(s) = content_val.as_str() {
                            return Ok(ChatContentRaw::SimpleText(s.to_string()));
                        }
                    }
                }
            }
            Ok(ChatContentRaw::SimpleText(
                serde_json::to_string(&Value::Object(obj)).unwrap_or_default(),
            ))
        }
        other => {
            let type_name = match &other {
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                _ => "unknown",
            };
            tracing::error!(
                "deserialize_chat_content() can't parse content type: {}",
                type_name
            );
            Err("deserialize_chat_content() can't parse content".to_string())
        }
    }
}

impl<'de> Deserialize<'de> for ChatMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value: Value = Deserialize::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("expected object"))?;

        let role = obj
            .get("role")
            .and_then(|s| s.as_str())
            .ok_or_else(|| serde::de::Error::missing_field("role"))?
            .to_string();

        let content = match obj.get("content") {
            Some(content_value) => {
                let content_raw = chat_content_raw_from_value(content_value.clone())
                    .map_err(serde::de::Error::custom)?;
                content_raw
                    .to_internal_format()
                    .map_err(serde::de::Error::custom)?
            }
            None => ChatContent::SimpleText(String::new()),
        };

        let message_id = obj
            .get("message_id")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let finish_reason = obj
            .get("finish_reason")
            .and_then(|x| x.as_str().map(|x| x.to_string()));
        let reasoning_content = obj
            .get("reasoning_content")
            .and_then(|x| x.as_str().map(|x| x.to_string()));
        let tool_call_id = obj
            .get("tool_call_id")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string();
        let tool_failed = obj.get("tool_failed").and_then(|x| x.as_bool());
        let preserve = obj.get("preserve").and_then(|x| x.as_bool());

        let tool_calls: Option<Vec<ChatToolCall>> = obj
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .map(|v| {
                v.iter()
                    .map(|v| serde_json::from_value(v.clone()).map_err(serde::de::Error::custom))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;

        let thinking_blocks: Option<Vec<Value>> = obj
            .get("thinking_blocks")
            .and_then(|v| v.as_array())
            .map(|v| v.iter().cloned().collect());

        let citations: Vec<Value> = obj
            .get("citations")
            .and_then(|v| v.as_array())
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();

        let server_content_blocks: Vec<Value> = obj
            .get("server_content_blocks")
            .and_then(|v| v.as_array())
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();

        let summarized_range: Option<(usize, usize)> = obj
            .get("summarized_range")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let summarization_tier: Option<String> = obj
            .get("summarization_tier")
            .and_then(|v| v.as_str().map(|s| s.to_string()));
        let summarized_token_estimate: Option<usize> = obj
            .get("summarized_token_estimate")
            .and_then(|v| v.as_u64().map(|n| n as usize));

        let usage: Option<ChatUsage> = obj
            .get("usage")
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        const KNOWN_FIELDS: &[&str] = &[
            "role",
            "content",
            "message_id",
            "finish_reason",
            "reasoning_content",
            "tool_calls",
            "tool_call_id",
            "tool_failed",
            "preserve",
            "usage",
            "checkpoints",
            "thinking_blocks",
            "citations",
            "server_content_blocks",
            "summarized_range",
            "summarization_tier",
            "summarized_token_estimate",
        ];
        let extra: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(k, _)| !KNOWN_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Ok(ChatMessage {
            message_id,
            role,
            content,
            finish_reason,
            reasoning_content,
            tool_calls,
            tool_call_id,
            tool_failed,
            preserve,
            usage,
            thinking_blocks,
            citations,
            server_content_blocks,
            summarized_range,
            summarization_tier,
            summarized_token_estimate,
            extra,
            output_filter: None,
            pending_reads: Vec::new(),
        })
    }
}

impl ChatMessage {
    pub fn is_runtime_context_attachment(&self) -> bool {
        self.role == "context_file"
            && matches!(self.content, ChatContent::ContextFiles(_))
            && self.tool_calls.is_none()
            && self.tool_failed.is_none()
            && matches!(
                self.tool_call_id.as_str(),
                "project_context" | "memories_context" | "buddy_project_memory_pulse"
            )
    }

    pub fn new(role: String, content: String) -> Self {
        ChatMessage {
            role,
            content: ChatContent::SimpleText(content),
            ..Default::default()
        }
    }
}

fn default_gradient_type_value() -> i32 {
    -1
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ContextFile {
    pub file_name: String,
    pub file_content: String,
    pub line1: usize,
    pub line2: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_rev: Option<String>,
    #[serde(default, skip_serializing)]
    pub symbols: Vec<String>,
    #[serde(default = "default_gradient_type_value", skip_serializing)]
    pub gradient_type: i32,
    #[serde(default, skip_serializing)]
    pub usefulness: f32,
    #[serde(default, skip_serializing)]
    pub skip_pp: bool,
}

/// Normalize path separators to forward slashes for cross-platform consistency.
/// All ContextFile.file_name values use forward slashes regardless of OS.
/// This is unconditional (not cfg-gated) so serialized paths are always portable.
pub fn normalize_file_name(name: String) -> String {
    name.replace('\\', "/")
}

impl<'de> Deserialize<'de> for ContextFile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            file_name: String,
            file_content: String,
            #[serde(default)]
            line1: usize,
            #[serde(default)]
            line2: usize,
            #[serde(default)]
            file_rev: Option<String>,
            #[serde(default)]
            symbols: Vec<String>,
            #[serde(default = "default_gradient_type_value")]
            gradient_type: i32,
            #[serde(default)]
            usefulness: f32,
            #[serde(default)]
            skip_pp: bool,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(ContextFile {
            file_name: normalize_file_name(raw.file_name),
            file_content: raw.file_content,
            line1: raw.line1,
            line2: raw.line2,
            file_rev: raw.file_rev,
            symbols: raw.symbols,
            gradient_type: raw.gradient_type,
            usefulness: raw.usefulness,
            skip_pp: raw.skip_pp,
        })
    }
}

impl ContextFile {
    /// Set file_name with cross-platform normalization (backslash → forward slash).
    pub fn set_file_name(&mut self, name: String) {
        self.file_name = normalize_file_name(name);
    }
}

impl Default for ContextFile {
    fn default() -> Self {
        Self {
            file_name: String::new(),
            file_content: String::new(),
            line1: 0,
            line2: 0,
            file_rev: None,
            symbols: Vec::new(),
            gradient_type: -1,
            usefulness: 0.0,
            skip_pp: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ContextEnum {
    ContextFile(ContextFile),
    ChatMessage(ChatMessage),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatToolFunction {
    pub arguments: String,
    pub name: String,
}

impl ChatToolFunction {
    pub fn parse_args(
        &self,
    ) -> Result<std::collections::HashMap<String, serde_json::Value>, serde_json::Error> {
        let trimmed = self.arguments.trim();
        let args_str = if trimmed.starts_with('{') {
            trimmed
        } else {
            "{}"
        };
        serde_json::from_str(args_str)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatToolCall {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub function: ChatToolFunction,
    #[serde(rename = "type")]
    pub tool_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ChatContent {
    SimpleText(String),
    Multimodal(Vec<MultimodalElement>),
    ContextFiles(Vec<ContextFile>),
}

impl Default for ChatContent {
    fn default() -> Self {
        ChatContent::SimpleText(String::new())
    }
}

impl ChatContent {
    pub fn content_text_only(&self) -> String {
        match self {
            ChatContent::SimpleText(text) => text.clone(),
            ChatContent::Multimodal(elements) => elements
                .iter()
                .filter(|el| el.m_type == "text")
                .map(|el| el.m_content.clone())
                .collect::<Vec<_>>()
                .join("\n\n"),
            ChatContent::ContextFiles(files) => files
                .iter()
                .map(|f| {
                    format!(
                        "{}:{}-{}\n{}",
                        f.file_name, f.line1, f.line2, f.file_content
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }

    pub fn to_text_with_image_placeholders(&self) -> String {
        match self {
            ChatContent::SimpleText(_) | ChatContent::ContextFiles(_) => self.content_text_only(),
            ChatContent::Multimodal(elements) => {
                let parts: Vec<String> = elements
                    .iter()
                    .map(|el| {
                        if el.is_text() {
                            el.m_content.clone()
                        } else if el.is_image() {
                            "[image]".to_string()
                        } else if el.is_attachment() {
                            "[attachment]".to_string()
                        } else {
                            format!("[unsupported:{}]", el.m_type)
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                parts.join("\n\n")
            }
        }
    }

    pub fn size_estimate(
        &self,
        tokenizer: Option<Arc<Tokenizer>>,
        style: &Option<String>,
    ) -> usize {
        match self {
            ChatContent::SimpleText(text) => text.len(),
            ChatContent::Multimodal(_elements) => {
                let tcnt = self.count_tokens(tokenizer, style).unwrap_or(0);
                (tcnt as f32 * 2.618) as usize
            }
            ChatContent::ContextFiles(files) => files
                .iter()
                .map(|f| f.file_content.len() + f.file_name.len())
                .sum(),
        }
    }

    pub fn count_tokens(
        &self,
        tokenizer: Option<Arc<Tokenizer>>,
        style: &Option<String>,
    ) -> Result<i32, String> {
        match self {
            ChatContent::SimpleText(text) => Ok(count_text_tokens(tokenizer, text)? as i32),
            ChatContent::Multimodal(elements) => elements
                .iter()
                .map(|e| e.count_tokens(tokenizer.clone(), style))
                .collect::<Result<Vec<_>, _>>()
                .map(|counts| counts.iter().sum()),
            ChatContent::ContextFiles(files) => {
                let total: i32 = files
                    .iter()
                    .map(|f| {
                        count_text_tokens(tokenizer.clone(), &f.file_content).unwrap_or(0) as i32
                    })
                    .sum();
                Ok(total)
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct MeteringUsd {
    pub prompt_usd: f64,
    pub generated_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_usd: Option<f64>,
    pub total_usd: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ChatUsage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "cache_creation_input_tokens",
        alias = "cache_creation_tokens"
    )]
    pub cache_creation_tokens: Option<usize>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "cache_read_input_tokens",
        alias = "cache_read_tokens"
    )]
    pub cache_read_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metering_usd: Option<MeteringUsd>,
}

fn default_limit_lines() -> usize {
    usize::MAX
}
fn default_limit_chars() -> usize {
    usize::MAX
}
fn default_valuable_top_or_bottom() -> String {
    "top".to_string()
}
fn default_grep() -> String {
    String::new()
}
fn default_grep_context_lines() -> usize {
    3
}
fn default_remove_from_output() -> String {
    String::new()
}
fn default_limit_tokens() -> Option<usize> {
    None
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OutputFilter {
    #[serde(default = "default_limit_lines")]
    pub limit_lines: usize,
    #[serde(default = "default_limit_chars")]
    pub limit_chars: usize,
    #[serde(default = "default_valuable_top_or_bottom")]
    pub valuable_top_or_bottom: String,
    #[serde(default = "default_grep")]
    pub grep: String,
    #[serde(default = "default_grep_context_lines")]
    pub grep_context_lines: usize,
    #[serde(default = "default_remove_from_output")]
    pub remove_from_output: String,
    #[serde(default = "default_limit_tokens")]
    pub limit_tokens: Option<usize>,
    #[serde(default)]
    pub skip: bool,
}

impl Default for OutputFilter {
    fn default() -> Self {
        OutputFilter {
            limit_lines: default_limit_lines(),
            limit_chars: default_limit_chars(),
            valuable_top_or_bottom: default_valuable_top_or_bottom(),
            grep: default_grep(),
            grep_context_lines: default_grep_context_lines(),
            remove_from_output: default_remove_from_output(),
            limit_tokens: default_limit_tokens(),
            skip: false,
        }
    }
}

impl OutputFilter {
    pub fn no_limits() -> Self {
        OutputFilter {
            limit_lines: usize::MAX,
            limit_chars: usize::MAX,
            limit_tokens: None,
            grep: String::new(),
            remove_from_output: String::new(),
            skip: true,
            ..Default::default()
        }
    }
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct ChatMessage {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_id: String,
    pub role: String,
    pub content: ChatContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_failed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ChatUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_blocks: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_content_blocks: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_range: Option<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_token_estimate: Option<usize>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty", flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    #[serde(skip)]
    pub output_filter: Option<OutputFilter>,
    #[serde(skip)]
    pub pending_reads: Vec<ReadObservation>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReadObservation {
    pub actor: String,
    pub key: String,
    pub path: String,
    pub alias: Option<String>,
    pub line1: usize,
    pub line2: usize,
    pub total_lines: usize,
    pub whole: bool,
    pub partial_reason: Option<String>,
    pub bytes: u64,
    pub digest: String,
    pub at_ms: u64,
    /// The read counts only if the model gets this text, word for word.
    #[serde(skip)]
    pub required_text: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
}

const WEB_SEARCH_TRAILER_PREFIX: &str = "Today is ";
const WEB_SEARCH_CITATION_REMINDER: &str =
    " (UTC). Cite the source URLs when using these search results.";

pub fn web_search_trailer(date: &str) -> String {
    format!("\n{WEB_SEARCH_TRAILER_PREFIX}{date}{WEB_SEARCH_CITATION_REMINDER}")
}

pub fn web_search_trailer_start(text: &str) -> Option<usize> {
    text.rmatch_indices(WEB_SEARCH_TRAILER_PREFIX)
        .find_map(|(index, _)| {
            let line_start = index == 0 || text.as_bytes()[index - 1] == b'\n';
            let line = text[index..].lines().next().unwrap_or_default();
            (line_start && line.ends_with(WEB_SEARCH_CITATION_REMINDER)).then_some(if index == 0 {
                0
            } else {
                index - 1
            })
        })
}

#[cfg(test)]
#[test]
fn legacy_workspace_checkpoints_are_ignored_without_losing_message_data() {
    let message: ChatMessage = serde_json::from_value(serde_json::json!({
        "message_id": "legacy-user",
        "role": "user",
        "content": "Keep this message",
        "checkpoints": [{"workspace_folder": "/old/project", "commit_hash": "123abc"}],
        "future_metadata": {"keep": true}
    }))
    .unwrap();

    assert_eq!(message.message_id, "legacy-user");
    assert_eq!(message.content.content_text_only(), "Keep this message");
    assert!(!message.extra.contains_key("checkpoints"));
    let saved = serde_json::to_value(&message).unwrap();
    assert!(saved.get("checkpoints").is_none());
    assert_eq!(saved["future_metadata"], serde_json::json!({"keep": true}));
}

#[cfg(test)]
mod web_search_trailer_tests {
    #[test]
    fn trailer_detection_uses_last_line_start() {
        let first = super::web_search_trailer("2025-01-01");
        let last = super::web_search_trailer("2026-01-01");
        let text = format!(
            "{first}\nsnippet Today is fake{}\n{last}",
            super::WEB_SEARCH_CITATION_REMINDER
        );
        let index = super::web_search_trailer_start(&text).unwrap();
        assert_eq!(&text[index..], last);
        assert!(
            super::web_search_trailer_start(&format!("inline{last}").replace('\n', "")).is_none()
        );
    }
}

pub fn format_search_results(query: &str, results: &[SearchResult]) -> String {
    if results.is_empty() {
        return format!("No web search results found for \"{}\".", query);
    }
    let mut output = format!("Web search results for \"{}\":\n\n", query);
    for (i, result) in results.iter().enumerate() {
        output.push_str(&format!("{}. [{}]({})\n", i + 1, result.title, result.url));
        if !result.snippet.is_empty() {
            output.push_str(&format!("   {}\n", result.snippet));
        }
        let mut metadata = Vec::new();
        if let Some(date) = &result.published_date {
            metadata.push(format!("Published: {}", date));
        }
        if !result.sources.is_empty() {
            metadata.push(format!("Sources: {}", result.sources.join(", ")));
        }
        if !metadata.is_empty() {
            output.push_str(&format!("   {}\n", metadata.join(" · ")));
        }
        output.push('\n');
    }
    output
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
pub struct PostprocessSettings {
    pub use_ast_based_pp: bool,
    pub useful_background: f32,
    pub useful_symbol_default: f32,
    pub downgrade_parent_coef: f32,
    pub downgrade_body_coef: f32,
    pub comments_propagate_up_coef: f32,
    pub close_small_gaps: bool,
    pub take_floor: f32,
    pub max_files_n: usize,
}

impl Default for PostprocessSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl PostprocessSettings {
    pub fn new() -> Self {
        PostprocessSettings {
            use_ast_based_pp: true,
            downgrade_body_coef: 0.8,
            downgrade_parent_coef: 0.6,
            useful_background: 5.0,
            useful_symbol_default: 10.0,
            close_small_gaps: true,
            comments_propagate_up_coef: 0.99,
            take_floor: 0.0,
            max_files_n: 0,
        }
    }
}

pub fn normalize_mode_id(mode: &str) -> Result<String, String> {
    let trimmed = mode.trim();

    if trimmed.is_empty() {
        return Ok("agent".to_string());
    }

    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        let normalized = trimmed.to_lowercase();
        if !normalized
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err(format!(
                "Invalid mode ID: '{}' contains invalid characters",
                trimmed
            ));
        }
        return Ok(normalized);
    }

    Ok(trimmed.to_string())
}

pub fn canonical_mode_id(mode: &str) -> Result<String, String> {
    let trimmed = mode.trim();

    if trimmed.is_empty() {
        return Ok("agent".to_string());
    }

    if trimmed.len() > 128 {
        return Err(format!(
            "Mode ID too long: {} chars (max 128)",
            trimmed.len()
        ));
    }

    let normalized = normalize_mode_id(trimmed)?;

    let canonical = match normalized.to_uppercase().as_str() {
        "NO_TOOLS" => "explore".to_string(),
        "EXPLORE" => "explore".to_string(),
        "AGENT" => "agent".to_string(),
        "CONFIGURE" | "CONFIGURATOR" => "configurator".to_string(),
        "BRAINSTORM" => "brainstorming".to_string(),
        "PLAN" => "plan".to_string(),
        "TASK_PLANNER" => "task_planner".to_string(),
        "TASK_AGENT" => "task_agent".to_string(),
        _ => normalized,
    };

    Ok(canonical)
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    #[serde(alias = "none")]
    NoReasoning,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn to_string(&self) -> String {
        match self {
            Self::NoReasoning => "none".to_string(),
            other => format!("{:?}", other).to_lowercase(),
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "none" => Some(Self::NoReasoning),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct SamplingParameters {
    #[serde(default)]
    pub max_new_tokens: usize,
    pub temperature: Option<f32>,
    pub frequency_penalty: Option<f32>,
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop: Vec<String>,
    pub n: Option<usize>,
    #[serde(default)]
    pub boost_reasoning: bool,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub thinking_budget: Option<usize>,
    #[serde(default)]
    pub thinking: Option<Value>,
    #[serde(default)]
    pub enable_thinking: Option<bool>,
}

/// How a delivered batch of messages should land in a chat that may be busy.
///
/// * `Preempt` (A) — urgent: abort the in-flight draft and land immediately.
/// * `Append` (B, default) — land at the next safe message boundary (no draft,
///   closed assistant + tool-result window), before the next generation.
/// * `WhenIdle` (C) — hold until the whole turn (including the assistant/tool
///   multi-step loop) has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PushMode {
    Preempt,
    #[default]
    Append,
    WhenIdle,
}

impl PushMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preempt => "preempt",
            Self::Append => "append",
            Self::WhenIdle => "when_idle",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "preempt" => Ok(Self::Preempt),
            "append" => Ok(Self::Append),
            "when_idle" => Ok(Self::WhenIdle),
            other => Err(format!(
                "invalid push mode '{other}', expected one of: preempt, append, when_idle"
            )),
        }
    }

    /// Shared tool-argument parsing so every producer validates `push` identically.
    /// A missing or null `push` yields the default (`Append`); anything else must be
    /// one of the three known strings.
    pub fn from_args(args: &HashMap<String, Value>) -> Result<Self, String> {
        match args.get("push") {
            None | Some(Value::Null) => Ok(Self::default()),
            Some(Value::String(value)) => Self::parse(value),
            Some(other) => Err(format!("argument `push` must be a string, got {other}")),
        }
    }

    /// Shared JSON schema fragment for the `push` tool argument.
    pub fn schema() -> Value {
        serde_json::json!({
            "type": "string",
            "enum": ["preempt", "append", "when_idle"],
            "default": "append",
            "description": "When the delivered messages should land: preempt (interrupt the current answer), append (default, at the next safe message boundary), when_idle (after the whole turn finishes).",
        })
    }
}

/// Terminal outcome of a delivery attempt, as reported back to producers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// Accepted and waiting for its boundary.
    Queued,
    /// Already appended to the chat history.
    Delivered,
    /// A delivery with the same id was already accepted or delivered.
    Duplicate,
    /// Its TTL elapsed before any boundary opened; nothing was appended.
    Expired,
    /// A later delivery with the same supersede key replaced it while it was
    /// still pending; nothing from it was appended.
    Superseded,
    Sealed,
}

/// Lifecycle of one delivery id as far as the recipient session knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    Delivered,
    Consumed,
    Expired,
    Superseded,
    Sealed,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStatusRecord {
    pub id: String,
    pub status: DeliveryStatus,
}

/// The consent a cross-root peer delivery was authorized under. Carried on the
/// envelope so the same directional grant is re-checked when the delivery is
/// drained: a grant revoked or expired after enqueue stops it before it lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerMailStamp {
    pub project: String,
    pub sender_root: String,
    pub recipient_root: String,
}

/// Why this delivery exists: the causal event it is recorded as, and the events
/// that caused it. An envelope without a stamp, and a stamp with no
/// `caused_by`, both read as an unknown cause — never as an uncaused event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalStamp {
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caused_by: Vec<String>,
}

impl CausalStamp {
    pub fn new(event_id: impl Into<String>, caused_by: Vec<String>) -> Self {
        Self {
            event_id: event_id.into(),
            caused_by,
        }
    }
}

/// A batch of messages waiting to be appended to a chat at a boundary chosen by
/// `push`. `id` is stable across the pending queue, SSE, and the delivered
/// messages (stamped into `extra.delivery`), so dedupe works after a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredJobRef {
    pub job_id: String,
    pub revision: u64,
    pub chat_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub model: String,
    pub turn_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalWakeOrigin {
    pub incarnation: String,
    pub goal_message_id: String,
    pub goal_version: u32,
    pub goal_body_digest: [u8; 32],
}

/// Engine-authored transcript metadata, never an authority to send or accept mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRoute {
    pub kind: String,
    pub from: AgentEndpoint,
    pub to: AgentEndpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEndpoint {
    pub chat_id: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

impl AgentRoute {
    pub fn stamp(&self, message: &mut ChatMessage) {
        message
            .extra
            .insert("route".into(), serde_json::json!(self));
    }

    pub fn receipt(&self, mut receipt: Value) -> Value {
        receipt["route"] = serde_json::json!(self);
        receipt["to"] = serde_json::json!(self.to);
        receipt
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDelivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<AgentRoute>,
    /// Only the live agent notice producer can mark progress deferrable. An
    /// untrusted or restored envelope with the same source must still wake waits.
    #[serde(skip)]
    pub informational_progress: bool,
    // Restored or client-supplied delivery JSON does not confer wake authority.
    #[serde(skip)]
    pub goal_wake_origin: Option<GoalWakeOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_recipient: Option<RunnerDeliveryRecipient>,
    /// Source-free identity only. Native payload must never enter a pending queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_job: Option<DeferredJobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_tool_call_id: Option<String>,
    /// Parameter changes committed atomically with this delivery at its boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_patch: Option<serde_json::Value>,
    pub id: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub push: PushMode,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub wake: bool,
    #[serde(default)]
    pub enqueued_at_ms: u64,
    /// Absolute deadline; a pending delivery whose deadline passes before its
    /// boundary opens is dropped and reported `Expired`, never appended late.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Newer deliveries with the same key replace older still-pending ones
    /// (for example repeated steering of one agent); replaced deliveries are
    /// reported `Superseded` instead of landing out of date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersede_key: Option<String>,
    /// Set only for consented cross-root peer mail; absent for every delivery
    /// inside one agent tree, which needs no peer authority at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_mail: Option<PeerMailStamp>,
    /// Causal identity of this delivery. Absent on every envelope written
    /// before causality existed, which reads as an unknown cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal: Option<CausalStamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerDeliveryRecipient {
    pub incarnation: uuid::Uuid,
    pub run_generation: u64,
}

/// Narrow equality: compares metadata directly and messages by their JSON
/// form, since `ChatMessage` intentionally does not implement `PartialEq`.
impl PartialEq for PendingDelivery {
    fn eq(&self, other: &Self) -> bool {
        self.route == other.route
            && self.informational_progress == other.informational_progress
            && self.runner_recipient == other.runner_recipient
            && self.deferred_job == other.deferred_job
            && self.after_tool_call_id == other.after_tool_call_id
            && self.thread_patch == other.thread_patch
            && self.expires_at_ms == other.expires_at_ms
            && self.supersede_key == other.supersede_key
            && self.peer_mail == other.peer_mail
            && self.causal == other.causal
            && self.id == other.id
            && self.push == other.push
            && self.source == other.source
            && self.wake == other.wake
            && self.enqueued_at_ms == other.enqueued_at_ms
            && self.messages.len() == other.messages.len()
            && serde_json::to_value(&self.messages).ok()
                == serde_json::to_value(&other.messages).ok()
    }
}

pub const DELIVERY_EXTRA_KEY: &str = "delivery";

/// On what the @-commands of a message brought, so that they do not run again.
pub const AT_COMMAND_RESULT_EXTRA_KEY: &str = "at_command_result";

/// On the user messages that a rebuild of the context writes. The commands in them are quoted.
pub const REBUILT_SUMMARY_EXTRA_KEY: &str = "reconstruction_summary";

/// Deliveries cannot predate the delivery queue itself, so a persisted
/// `enqueued_at_ms` below this instant is a synthetic or corrupted value rather
/// than a wall-clock reading.
pub const MIN_PLAUSIBLE_DELIVERY_ENQUEUE_MS: u64 = 1_700_000_000_000;

fn delivery_epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

impl PendingDelivery {
    pub fn new(
        messages: Vec<ChatMessage>,
        push: PushMode,
        source: impl Into<String>,
        wake: bool,
    ) -> Self {
        Self::with_id(
            uuid::Uuid::new_v4().to_string(),
            messages,
            push,
            source,
            wake,
        )
    }

    /// Same as `new` but with a producer-chosen id, for producers that need a
    /// deterministic dedupe key (e.g. one delivery per cron fire).
    pub fn with_id(
        id: impl Into<String>,
        messages: Vec<ChatMessage>,
        push: PushMode,
        source: impl Into<String>,
        wake: bool,
    ) -> Self {
        Self {
            id: id.into(),
            messages,
            push,
            source: source.into(),
            wake,
            enqueued_at_ms: delivery_epoch_ms_now(),
            expires_at_ms: None,
            supersede_key: None,
            route: None,
            peer_mail: None,
            causal: None,
            thread_patch: None,
            after_tool_call_id: None,
            deferred_job: None,
            informational_progress: false,
            goal_wake_origin: None,
            runner_recipient: None,
        }
    }

    /// Absolute deadline `base_ms + ttl_secs * 1000`. Saturating in both steps,
    /// so a caller-supplied ttl can never wrap the epoch into the past and turn
    /// a long-lived delivery into an instantly expired one.
    pub fn deadline_ms(base_ms: u64, ttl_secs: u64) -> u64 {
        base_ms.saturating_add(ttl_secs.saturating_mul(1000))
    }

    /// Stamp the deadline from this delivery's own enqueue time, so a delivery
    /// that sat on disk across a restart keeps its original lifetime.
    pub fn set_ttl_secs(&mut self, ttl_secs: u64) {
        self.expires_at_ms = Some(Self::deadline_ms(self.enqueued_at_ms, ttl_secs));
    }

    /// Fill a missing deadline with the configured default ttl. An unknown
    /// enqueue time (legacy record) is treated as `now_ms` rather than 1970.
    pub fn ensure_ttl_secs(&mut self, now_ms: u64, ttl_secs: u64) {
        if self.enqueued_at_ms == 0 {
            self.enqueued_at_ms = now_ms;
        }
        if self.expires_at_ms.is_none() {
            self.set_ttl_secs(ttl_secs);
        }
    }

    /// True when `enqueued_at_ms` can be a real wall-clock reading. A persisted
    /// value below the floor never came from a clock, so measuring a ttl from it
    /// would report a queued delivery as decades overdue.
    pub fn has_plausible_enqueue_time(&self) -> bool {
        self.enqueued_at_ms >= MIN_PLAUSIBLE_DELIVERY_ENQUEUE_MS
    }

    /// Restore-time ttl stamping. Identical to `ensure_ttl_secs` for a record
    /// with a real enqueue time, so a delivery that sat on disk keeps its
    /// original lifetime. A record with no persisted deadline and no usable
    /// enqueue time measures its lifetime from `now_ms` instead, so reloading
    /// never silently expires a delivery that was never actually old. A
    /// persisted deadline always wins over both.
    pub fn ensure_restored_ttl_secs(&mut self, now_ms: u64, ttl_secs: u64) {
        if self.expires_at_ms.is_none() && !self.has_plausible_enqueue_time() {
            self.expires_at_ms = Some(Self::deadline_ms(now_ms, ttl_secs));
        }
        self.ensure_ttl_secs(now_ms, ttl_secs);
    }

    pub fn is_expired_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|deadline| deadline <= now_ms)
    }

    /// Two deliveries belong to the same logical stream only when both carry
    /// the same non-empty supersede key.
    pub fn supersedes(&self, other: &Self) -> bool {
        self.id != other.id
            && self
                .supersede_key
                .as_deref()
                .is_some_and(|key| other.supersede_key.as_deref() == Some(key))
    }

    /// Short human-readable text used for queue previews and UI rows.
    pub fn preview_text(&self) -> String {
        self.messages
            .iter()
            .map(|message| message.content.content_text_only())
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default()
    }

    /// Stamp delivery provenance onto each message right before it is appended,
    /// so dedupe and the UI survive restarts without the pending queue.
    pub fn stamp_messages(&self) -> Vec<ChatMessage> {
        let stamp = serde_json::json!({
            "id": self.id,
            "source": self.source,
            "push": self.push,
            "at_ms": self.enqueued_at_ms,
        });
        self.messages
            .iter()
            .cloned()
            .map(|mut message| {
                message
                    .extra
                    .insert(DELIVERY_EXTRA_KEY.to_string(), stamp.clone());
                if let Some(route) = &self.route {
                    route.stamp(&mut message);
                }
                message
            })
            .collect()
    }
}

/// Read back the delivery id stamped by `PendingDelivery::stamp_messages`.
pub fn delivery_id_of_message(message: &ChatMessage) -> Option<&str> {
    message
        .extra
        .get(DELIVERY_EXTRA_KEY)
        .and_then(|value| value.get("id"))
        .and_then(|value| value.as_str())
}

#[cfg(test)]
mod delivery_tests {
    use super::*;

    #[test]
    fn delivery_status_serializes_every_distinct_lifecycle_state() {
        for (status, wire) in [
            (DeliveryStatus::Pending, "pending"),
            (DeliveryStatus::Delivered, "delivered"),
            (DeliveryStatus::Consumed, "consumed"),
            (DeliveryStatus::Expired, "expired"),
            (DeliveryStatus::Superseded, "superseded"),
            (DeliveryStatus::Sealed, "sealed"),
            (DeliveryStatus::Failed, "failed"),
            (DeliveryStatus::Unknown, "unknown"),
        ] {
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::json!(wire)
            );
            assert_eq!(
                serde_json::from_value::<DeliveryStatus>(serde_json::json!(wire)).unwrap(),
                status
            );
        }
    }

    #[test]
    fn push_mode_from_args_rejects_unknown_and_non_string() {
        let mut args = HashMap::new();
        assert_eq!(PushMode::from_args(&args).unwrap(), PushMode::Append);
        args.insert("push".to_string(), Value::Null);
        assert_eq!(PushMode::from_args(&args).unwrap(), PushMode::Append);
        args.insert("push".to_string(), serde_json::json!("when_idle"));
        assert_eq!(PushMode::from_args(&args).unwrap(), PushMode::WhenIdle);
        args.insert("push".to_string(), serde_json::json!("service"));
        assert!(PushMode::from_args(&args).is_err());
        args.insert("push".to_string(), serde_json::json!(3));
        assert!(PushMode::from_args(&args).is_err());
    }

    #[test]
    fn pending_delivery_roundtrips_and_tolerates_minimal_json() {
        let delivery =
            PendingDelivery::with_id("fixed-id", Vec::new(), PushMode::WhenIdle, "cron", true);
        let encoded = serde_json::to_string(&delivery).unwrap();
        let decoded: PendingDelivery = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, delivery);

        let minimal: PendingDelivery =
            serde_json::from_value(serde_json::json!({"id": "x"})).unwrap();
        assert_eq!(minimal.push, PushMode::Append);
        assert!(!minimal.wake);
        assert!(minimal.messages.is_empty());
        assert!(minimal.expires_at_ms.is_none());
        assert!(minimal.supersede_key.is_none());
        assert!(
            minimal.peer_mail.is_none(),
            "a record written before peer mail existed carries no consent"
        );

        let mut peer =
            PendingDelivery::with_id("peer", Vec::new(), PushMode::Append, "mail", false);
        peer.peer_mail = Some(PeerMailStamp {
            project: "project".to_string(),
            sender_root: "root-a".to_string(),
            recipient_root: "root-b".to_string(),
        });
        let restored: PendingDelivery =
            serde_json::from_str(&serde_json::to_string(&peer).unwrap()).unwrap();
        assert_eq!(restored, peer);
        assert_ne!(
            restored, minimal,
            "consent is part of the envelope's identity"
        );
        assert!(
            !serde_json::to_string(&minimal)
                .unwrap()
                .contains("peer_mail"),
            "an ordinary delivery serializes byte-for-byte as before"
        );
    }

    #[test]
    fn route_survives_queue_and_transcript_roundtrips_without_changing_the_delivery_stamp() {
        let route = serde_json::json!({
            "kind":"subagent_question", "question_id":"q-9",
            "from":{"chat_id":"child","alias":"ash-61","agent_id":"a1"},
            "to":{"chat_id":"parent","alias":"rook-40"}
        });
        let mut delivery = PendingDelivery::with_id(
            "d1",
            vec![
                ChatMessage::new("event".into(), "question".into()),
                ChatMessage::new("event".into(), "context".into()),
            ],
            PushMode::Append,
            "agents.notice",
            true,
        );
        let legacy = delivery.clone();
        assert!(serde_json::to_value(&legacy)
            .unwrap()
            .get("route")
            .is_none());
        delivery.route = Some(serde_json::from_value(route.clone()).unwrap());
        let saved: PendingDelivery =
            serde_json::from_slice(&serde_json::to_vec(&delivery).unwrap()).unwrap();
        assert_eq!(saved, delivery);
        assert_ne!(saved, legacy);
        let messages: Vec<ChatMessage> =
            serde_json::from_slice(&serde_json::to_vec(&saved.stamp_messages()).unwrap()).unwrap();
        assert_eq!(messages.len(), 2);
        for message in messages {
            assert_eq!(message.extra["route"], route);
            assert_eq!(delivery_id_of_message(&message), Some("d1"));
            assert_eq!(
                message.extra["delivery"],
                legacy.stamp_messages()[0].extra["delivery"]
            );
        }
        assert!(!saved.messages[0].extra.contains_key("route"));
    }

    #[test]
    fn delivery_deadline_saturates_instead_of_wrapping_into_the_past() {
        assert_eq!(PendingDelivery::deadline_ms(1_000, 2), 3_000);
        assert_eq!(PendingDelivery::deadline_ms(1_000, u64::MAX), u64::MAX);
        assert_eq!(PendingDelivery::deadline_ms(u64::MAX, 1), u64::MAX);

        let mut delivery =
            PendingDelivery::with_id("huge", Vec::new(), PushMode::Append, "test", false);
        delivery.enqueued_at_ms = 5_000;
        delivery.set_ttl_secs(u64::MAX);
        assert_eq!(delivery.expires_at_ms, Some(u64::MAX));
        assert!(!delivery.is_expired_at(u64::MAX - 1));
    }

    #[test]
    fn restore_ttl_never_expires_a_delivery_with_a_synthetic_enqueue_time() {
        let now = MIN_PLAUSIBLE_DELIVERY_ENQUEUE_MS + 10_000_000;

        let mut synthetic =
            PendingDelivery::with_id("synthetic", Vec::new(), PushMode::Append, "test", false);
        synthetic.enqueued_at_ms = 42;
        synthetic.expires_at_ms = None;
        synthetic.ensure_restored_ttl_secs(now, 60);
        assert_eq!(synthetic.enqueued_at_ms, 42);
        assert_eq!(synthetic.expires_at_ms, Some(now + 60_000));
        assert!(!synthetic.is_expired_at(now));

        let mut unknown: PendingDelivery =
            serde_json::from_value(serde_json::json!({"id": "unknown"})).unwrap();
        unknown.ensure_restored_ttl_secs(now, 60);
        assert_eq!(unknown.enqueued_at_ms, now);
        assert_eq!(unknown.expires_at_ms, Some(now + 60_000));
        assert!(!unknown.is_expired_at(now));

        let mut aged =
            PendingDelivery::with_id("aged", Vec::new(), PushMode::Append, "test", false);
        aged.enqueued_at_ms = now - 61_000;
        aged.expires_at_ms = None;
        aged.ensure_restored_ttl_secs(now, 60);
        assert_eq!(aged.expires_at_ms, Some(now - 1_000));
        assert!(aged.is_expired_at(now));

        let mut pinned =
            PendingDelivery::with_id("pinned", Vec::new(), PushMode::Append, "test", false);
        pinned.enqueued_at_ms = 42;
        pinned.expires_at_ms = Some(now - 1);
        pinned.ensure_restored_ttl_secs(now, 60);
        assert_eq!(pinned.expires_at_ms, Some(now - 1));
        assert!(pinned.is_expired_at(now));
    }

    #[test]
    fn supersession_only_matches_the_same_non_empty_key() {
        let keyed = |id: &str, key: Option<&str>| {
            let mut delivery =
                PendingDelivery::with_id(id, Vec::new(), PushMode::Append, "test", false);
            delivery.supersede_key = key.map(str::to_string);
            delivery
        };
        let newer = keyed("b", Some("steer:card-1"));
        assert!(newer.supersedes(&keyed("a", Some("steer:card-1"))));
        assert!(!newer.supersedes(&keyed("a", Some("steer:card-2"))));
        assert!(!newer.supersedes(&keyed("a", None)));
        assert!(!newer.supersedes(&newer));
        assert!(!keyed("c", None).supersedes(&keyed("a", None)));
    }
}
