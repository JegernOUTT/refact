use std::collections::{HashMap, HashSet};
use refact_llm::canonical::AttachmentImage;
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use refact_core::chat_types::{
    AttachmentFile, ChatAttachment, ChatContent, ChatMessage, MultimodalElement,
};
use refact_core::image_policy::{fit_image_base64_to_budget, OUTBOUND_IMAGE_BASE64_BUDGET};
use refact_core::llm_types::WireFormat;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::attachment_store::{read_bytes, save_bytes, verify_file};
use crate::app_state::AppState;
use crate::caps::ChatModelRecord;

const MIB: u64 = 1024 * 1024;
const MAX_REQUEST_BYTES: u64 = 30 * MIB;
const MAX_MEDIA_BYTES: u64 = 12 * MIB;

pub(super) async fn verify(
    app: &AppState,
    chat: &str,
    attachments: &[Value],
) -> Result<(), String> {
    if attachments
        .iter()
        .filter(|v| v["type"] == "attachment")
        .count()
        > 52
    {
        return Err("Too many file attachments".into());
    }
    let mut verified = HashSet::new();
    for value in attachments.iter().filter(|v| v["type"] == "attachment") {
        let item = ChatAttachment::parse(value)?;
        for file in std::iter::once(&item.file).chain(item.edited.as_ref()) {
            if !verified.insert((file.path.clone(), file.bytes)) {
                continue;
            }
            verify_file(app, chat, file)
                .await
                .map_err(|error| format!("Cannot attach {} in this chat: {error}", file.name))?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct UploadConsent {
    message_id: String,
    files: Vec<(usize, String, String)>,
}

impl UploadConsent {
    pub(super) fn for_send(
        message_id: &str,
        attachments: &[Value],
    ) -> Option<std::sync::Arc<Self>> {
        let files: Vec<_> = attachments
            .iter()
            .filter(|value| value["type"] == "attachment")
            .enumerate()
            .filter_map(|(slot, value)| {
                let item = ChatAttachment::parse(value).ok()?;
                let target = item.edited.unwrap_or(item.file);
                Some((slot, target.path, item.upload_model?))
            })
            .collect();
        (!files.is_empty() && !message_id.is_empty()).then(|| {
            std::sync::Arc::new(Self {
                message_id: message_id.to_owned(),
                files,
            })
        })
    }

    fn allows(&self, id: &str, slot: usize, path: &str, model: &str) -> bool {
        self.message_id == id
            && self
                .files
                .iter()
                .any(|(i, p, m)| *i == slot && p == path && m == model)
    }
}

fn accepts(model: &ChatModelRecord, mime: &str) -> bool {
    let wire = model.base.wire_format;
    let google = wire == WireFormat::GoogleCloudCode;
    match mime {
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => model.supports_vision,
        "application/pdf" => {
            model.supports_pdf
                && match wire {
                    WireFormat::OpenaiResponses => {
                        model.base.endpoint == "https://api.openai.com/v1/responses"
                            || crate::llm::provider_quirks::is_opencode_responses_endpoint(
                                &model.base.endpoint,
                            )
                    }
                    WireFormat::OpenaiChatCompletions
                    | WireFormat::AnthropicMessages
                    | WireFormat::GoogleCloudCode => true,
                    WireFormat::OllamaNative => false,
                }
        }
        "audio/wav" | "audio/mpeg" | "audio/mp4" | "audio/ogg" | "audio/webm" => {
            model.supports_audio
                && (google
                    || wire == WireFormat::OpenaiResponses
                    || (wire == WireFormat::OpenaiChatCompletions
                        && matches!(mime, "audio/wav" | "audio/mpeg")))
        }
        "audio/flac" | "audio/x-aac" => google && model.supports_audio,
        "video/mp4" | "video/webm" | "video/quicktime" | "video/mpeg" => {
            google && model.supports_video
        }
        _ => false,
    }
}

fn media_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"%PDF-")
        && data[data.len().saturating_sub(1024)..]
            .windows(5)
            .any(|s| s == b"%%EOF")
    {
        return Some("application/pdf");
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.starts_with(b"RIFF") {
        return match data.get(8..12)? {
            b"WEBP" => Some("image/webp"),
            b"WAVE"
                if data.len() >= 44
                    && data.windows(4).any(|s| s == b"fmt ")
                    && data.windows(4).any(|s| s == b"data") =>
            {
                Some("audio/wav")
            }
            _ => None,
        };
    }
    let header = &data[..data.len().min(64 * 1024)];
    let contains = |needle: &[u8]| header.windows(needle.len()).any(|s| s == needle);
    if data.starts_with(b"OggS") {
        return ((contains(b"OpusHead") || contains(b"\x01vorbis") || contains(b"\x7fFLAC"))
            && !contains(b"\x80theora"))
        .then_some("audio/ogg");
    }
    if data.starts_with(b"fLaC") && data.len() >= 42 {
        return Some("audio/flac");
    }
    let frame = if data.starts_with(b"ID3") {
        let tag_size = data.get(6..10)?.iter().try_fold(0usize, |size, &v| {
            (v < 128).then_some(size * 128 + v as usize)
        })?;
        data.get(10 + tag_size..)?
    } else {
        data
    };
    if matches!(frame, [0xff, b, c, _, ..] if matches!(b & 0xfe, 0xfa | 0xf2 | 0xe2) && c & 0xf0 != 0xf0 && c & 0x0c != 0x0c)
    {
        return Some("audio/mpeg");
    }
    if matches!(frame, [0xff, b, _, _, _, _, _, ..] if b & 0xf6 == 0xf0) {
        return Some("audio/x-aac");
    }
    if data.starts_with(b"\0\0\x01\xba") || data.starts_with(b"\0\0\x01\xb3") {
        return Some("video/mpeg");
    }
    if data.get(4..8) == Some(b"ftyp") {
        let brand = data.get(8..12)?;
        if !matches!(
            brand,
            b"M4A " | b"M4B " | b"qt  " | b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"M4V "
        ) {
            return None;
        }
        let mut audio = false;
        for handler in data.windows(16).filter(|s| s.starts_with(b"hdlr")) {
            match &handler[12..] {
                b"vide" => {
                    return Some(if brand == b"qt  " {
                        "video/quicktime"
                    } else {
                        "video/mp4"
                    })
                }
                b"soun" => audio = true,
                _ => {}
            }
        }
        return audio.then_some("audio/mp4");
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") && contains(b"webm") {
        if contains(b"V_VP8") || contains(b"V_VP9") || contains(b"V_AV1") {
            return Some("video/webm");
        }
        if contains(b"A_OPUS") || contains(b"A_VORBIS") {
            return Some("audio/webm");
        }
    }
    None
}

fn text_file(file: &AttachmentFile) -> bool {
    let ext = Path::new(&file.name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    file.mime.starts_with("text/")
        || file.mime.ends_with("+json")
        || file.mime.ends_with("+xml")
        || matches!(
            file.mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/yaml"
                | "application/javascript"
                | "image/svg+xml"
        )
        || matches!(
            ext.as_str(),
            "txt"
                | "log"
                | "md"
                | "mdx"
                | "rst"
                | "csv"
                | "tsv"
                | "json"
                | "jsonl"
                | "yaml"
                | "yml"
                | "xml"
                | "svg"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "sql"
                | "html"
                | "htm"
                | "css"
                | "sass"
                | "scss"
                | "less"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "py"
                | "rs"
                | "go"
                | "c"
                | "cpp"
                | "cc"
                | "h"
                | "hpp"
                | "java"
                | "kt"
                | "cs"
                | "rb"
                | "php"
                | "swift"
                | "sh"
                | "bash"
                | "zsh"
                | "lua"
                | "graphql"
                | "patch"
                | "diff"
                | "srt"
                | "vtt"
        )
        || !file.name.contains('.')
        || file.name.starts_with('.')
}

fn receipt(chat: &str, file: &AttachmentFile, status: &str) -> String {
    let name: String = file.name.chars().take(160).collect();
    format!("\n\nAttachment {name:?} ({} bytes, {status}). Original in ARTIFACTS_DIR: refact://artifact/{chat}/{}",file.bytes,file.path)
}

fn text_element(text: String) -> MultimodalElement {
    MultimodalElement {
        m_type: "text".into(),
        m_content: text,
    }
}

struct Projection<'a> {
    app: &'a AppState,
    chat: &'a str,
    model: &'a ChatModelRecord,
    consent: Option<&'a UploadConsent>,
    chars: usize,
    bytes_left: u64,
    media_tokens: usize,
    images: HashMap<String, Vec<AttachmentImage>>,
    linked: HashMap<(String, u64, bool), &'static str>,
}

enum Delivery {
    Text(String),
    Media(MultimodalElement),
    Link(&'static str),
}

impl Projection<'_> {
    async fn deliver(
        &mut self,
        item: &ChatAttachment,
        images_left: &mut usize,
    ) -> Result<Delivery, String> {
        let file = item.edited.as_ref().unwrap_or(&item.file);
        if item.link_only {
            return Ok(Delivery::Link("link only; upload declined"));
        }
        let text = item.edited.is_none() && text_file(file);
        let key = (file.path.clone(), file.bytes, text);
        if let Some(reason) = self.linked.get(&key) {
            return Ok(Delivery::Link(reason));
        }
        let delivery = self.read_input(item, images_left, text).await?;
        if let Delivery::Link(reason) = delivery {
            if reason != "image count limit" && item.edited.is_none() {
                self.linked.insert(key, reason);
            }
        }
        Ok(delivery)
    }

    async fn read_input(
        &mut self,
        item: &ChatAttachment,
        images_left: &mut usize,
        text: bool,
    ) -> Result<Delivery, String> {
        let file = item.edited.as_ref().unwrap_or(&item.file);
        if file.bytes == 0 {
            return Ok(Delivery::Link("empty file"));
        }
        if file.bytes > MAX_REQUEST_BYTES || (file.bytes > self.bytes_left && !text) {
            return Ok(Delivery::Link("too large to send directly"));
        }
        let data = read_bytes(self.app, self.chat, &file.path, file.bytes)
            .await
            .map_err(|e| format!("Cannot read attached file {:?}: {e}", file.name))?;
        let Some(mime) = media_type(&data) else {
            if text {
                if data.len() > self.chars.saturating_mul(4) {
                    return Ok(Delivery::Link("text exceeds turn limit"));
                }
                if let Ok(text) = String::from_utf8(data) {
                    if !text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
                        return Ok(Delivery::Text(text));
                    }
                }
            }
            return Ok(Delivery::Link("unsupported format; not sent directly"));
        };
        if !accepts(self.model, mime) {
            return Ok(Delivery::Link(
                "model or endpoint does not accept this format",
            ));
        }
        let image = mime.starts_with("image/");
        if image && *images_left == 0 {
            return Ok(Delivery::Link("image count limit"));
        }
        if file.bytes > self.bytes_left
            || (!image && (file.bytes > MAX_MEDIA_BYTES || item.edited.is_some()))
        {
            return Ok(Delivery::Link("not eligible for inline media"));
        }
        let mut part = MultimodalElement {
            m_type: mime.to_string(),
            m_content: STANDARD.encode(&data),
        };
        if image {
            if refact_core::chat_types::image_reader_from_b64string(&part.m_content).is_err() {
                return Ok(Delivery::Link("unsupported image size or format"));
            }
            match fit_image_base64_to_budget(mime, &part.m_content, OUTBOUND_IMAGE_BASE64_BUDGET) {
                Ok(Some((mime, fitted))) => {
                    part.m_type = mime;
                    part.m_content = fitted;
                }
                Ok(None) => {}
                Err(_) => return Ok(Delivery::Link("could not fit image for direct input")),
            }
        }
        let tokens = part.count_tokens(None, &None)? as usize;
        if tokens > self.media_tokens {
            return Ok(Delivery::Link("media exceeds context budget"));
        }
        self.media_tokens -= tokens;
        self.bytes_left -= file.bytes;
        if image {
            *images_left -= 1;
        }
        Ok(Delivery::Media(part))
    }

    async fn project_turn(&mut self, message: &mut ChatMessage) -> Result<(), String> {
        let cap = self.chars.saturating_sub(
            super::author::signed_by(message).map_or(0, |(_, name)| name.chars().count() + 3),
        );
        let (has_files, legacy_images) = match &message.content {
            ChatContent::SimpleText(text) if text.len() <= cap => return Ok(()),
            ChatContent::ContextFiles(_) => return Ok(()),
            ChatContent::Multimodal(parts) => (
                parts.iter().any(|p| p.is_attachment()),
                parts.iter().filter(|p| p.is_image()).count(),
            ),
            ChatContent::SimpleText(_) => (false, 0),
        };
        let mut text = message.content.content_text_only();
        if !has_files {
            // Preserve legacy-only wire layout when its later annotations fit.
            let reserve = if legacy_images == 0 {
                0
            } else if self.model.supports_vision {
                legacy_images * super::image_dispatch::max_path_notice_chars()
            } else {
                legacy_images * (super::prepare::TEXT_ONLY_IMAGE_PLACEHOLDER.len() + 2)
            };
            if text.chars().count() + reserve <= cap {
                return Ok(());
            }
        }
        let mut parts = match std::mem::take(&mut message.content) {
            ChatContent::Multimodal(parts) => parts,
            _ => Vec::new(),
        };
        let mut images_left = crate::runtime_settings::current()
            .max_images_per_message
            .saturating_sub(legacy_images);
        let mut notices = Vec::new();
        for part in parts.iter_mut().filter(|part| part.is_image()) {
            let bytes = STANDARD
                .decode(&part.m_content)
                .map_err(|e| e.to_string())?;
            let path =
                super::image_artifacts::save(self.app, self.chat, &part.m_type, &bytes).await?;
            if !self.model.supports_vision {
                notices.push(format!(
                    "\n\n{} Original in ARTIFACTS_DIR: refact://artifact/{}/{path}",
                    super::prepare::TEXT_ONLY_IMAGE_PLACEHOLDER,
                    self.chat
                ));
                continue;
            }
            notices.push(format!("\n\n{}", super::image_dispatch::path_notice(&path)));
            let digest = if let Some((mime, fitted)) = fit_image_base64_to_budget(
                &part.m_type,
                &part.m_content,
                OUTBOUND_IMAGE_BASE64_BUDGET,
            )? {
                part.m_type = mime;
                part.m_content = fitted;
                Sha256::digest(
                    STANDARD
                        .decode(&part.m_content)
                        .map_err(|e| e.to_string())?,
                )
            } else {
                Sha256::digest(&bytes)
            };
            self.images
                .entry(message.message_id.clone())
                .or_default()
                .push(AttachmentImage {
                    digest: digest.into(),
                    message_id: message.message_id.clone(),
                    slot: None,
                    may_upload: false,
                });
        }
        let mut inline = Vec::new();
        let mut media = Vec::new();
        let mut original = None;
        for (slot, part) in parts.iter().filter(|part| part.is_attachment()).enumerate() {
            let item = part.attachment()?;
            let file = &item.file;
            let sources = message
                .extra
                .entry("result_sources")
                .or_insert_with(|| Value::Array(vec![]))
                .as_array_mut()
                .ok_or("Invalid attachment provenance")?;
            for source in std::iter::once(file).chain(item.edited.as_ref()) {
                crate::privacy::filename_filter::check_path(
                    &self.app.gcx,
                    &self.model.base.id,
                    Path::new(&source.name),
                )?;
                sources.push(Value::String(source.name.clone()));
            }
            if item.as_message {
                if file.bytes <= (self.chars * 4) as u64 {
                    text = String::from_utf8(
                        read_bytes(self.app, self.chat, &file.path, file.bytes).await?,
                    )
                    .map_err(|_| "Invalid UTF-8 message attachment")?;
                }
                original = Some(item.file);
                continue;
            }
            let status = match self.deliver(&item, &mut images_left).await? {
                Delivery::Media(part) => {
                    if part.is_image() {
                        let target = item.edited.as_ref().unwrap_or(file);
                        let id = &message.message_id;
                        let may_upload = self.model.supports_file_upload
                            && self.consent.is_some_and(|consent| {
                                consent.allows(id, slot, &target.path, &self.model.base.id)
                            });
                        self.images
                            .entry(id.clone())
                            .or_default()
                            .push(AttachmentImage {
                                digest: Sha256::digest(
                                    STANDARD
                                        .decode(&part.m_content)
                                        .map_err(|e| e.to_string())?,
                                )
                                .into(),
                                message_id: id.clone(),
                                slot: Some(slot),
                                may_upload,
                            });
                    }
                    media.push(part);
                    if item.edited.is_some() {
                        "edited version attached"
                    } else {
                        "attached directly"
                    }
                }
                Delivery::Text(contents) => {
                    inline.push((
                        notices.len(),
                        receipt(self.chat, file, "text content follows"),
                        contents,
                    ));
                    "link only: text limit"
                }
                Delivery::Link(reason) => reason,
            };
            notices.push(receipt(self.chat, file, status));
        }
        let mut overhead = notices.iter().map(|s| s.chars().count()).sum::<usize>();
        if overhead > cap.saturating_sub(384) {
            let manifest = notices.concat();
            let path = save_bytes(self.app, self.chat, "txt", manifest.as_bytes()).await?;
            notices = vec![format!("\n\nAttachment list and original links in ARTIFACTS_DIR: refact://artifact/{}/{path}", self.chat)];
            overhead = notices[0].chars().count();
            inline.clear();
        }
        let mut space = cap.saturating_sub(overhead);
        let count = text.chars().count();
        if count > space
            || original
                .as_ref()
                .is_some_and(|f| f.bytes > text.len() as u64)
        {
            let path = match original {
                Some(file) => file.path,
                None => save_bytes(self.app, self.chat, "txt", text.as_bytes()).await?,
            };
            let notice = format!("\n\n[Message exceeds the inline limit. Read the complete original in ARTIFACTS_DIR: refact://artifact/{}/{path}]", self.chat);
            text = text
                .chars()
                .take(space.saturating_sub(notice.chars().count()).min(4096))
                .collect();
            text.push_str(&notice);
        }
        space = space.saturating_sub(text.chars().count());
        for (index, label, contents) in inline {
            let notice = &mut notices[index];
            let available = space + notice.chars().count();
            let required = label.chars().count() + contents.chars().count() + 2;
            if required <= available {
                *notice = format!("{label}\n\n{contents}");
                space = available - required;
            }
        }
        for notice in notices {
            text.push_str(&notice);
        }
        parts.retain(|p| self.model.supports_vision && p.is_image());
        parts.extend(media);
        message.content = if parts.is_empty() {
            ChatContent::SimpleText(text)
        } else {
            parts.insert(0, text_element(text));
            ChatContent::Multimodal(parts)
        };
        Ok(())
    }
}

pub(super) async fn project(
    app: &AppState,
    chat: &str,
    model: &ChatModelRecord,
    context_window: usize,
    consent: Option<&UploadConsent>,
    messages: &mut [ChatMessage],
) -> Result<HashMap<String, Vec<AttachmentImage>>, String> {
    let mut projection = Projection {
        app,
        chat,
        model,
        consent,
        chars: crate::runtime_settings::current()
            .max_user_text_chars
            .min(context_window.saturating_mul(3) / 2)
            .max(1024),
        bytes_left: MAX_REQUEST_BYTES,
        media_tokens: context_window / 2,
        images: HashMap::new(),
        linked: HashMap::new(),
    };
    for message in messages {
        if message.role == "user" {
            projection.project_turn(message).await?;
        }
    }
    Ok(projection.images)
}
