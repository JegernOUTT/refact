use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use refact_core::llm_types::WireFormat;
use refact_llm::canonical::AttachmentImage;
use reqwest::header::{HeaderMap, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::llm::adapter::HttpParts;
use crate::python_tool::workspace::{atomic_write, PythonWorkspace};

use super::image_files::ImageFiles;
use super::stream_core::LlmStreamError;

static UPLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();

#[derive(Deserialize, Serialize)]
struct FileReference {
    reference: String,
    expires_at_unix: Option<u64>,
}

struct ImagePart {
    pointer: String,
    mime: String,
    base64: String,
}

fn data_url(url: &str) -> Option<(&str, &str)> {
    let (media, content) = url.strip_prefix("data:")?.split_once(";base64,")?;
    media.starts_with("image/").then_some((media, content))
}

fn inline_image(block: &Value, wire: WireFormat) -> Option<(&str, &str)> {
    match wire {
        WireFormat::OpenaiResponses if block["type"] == "input_image" => {
            data_url(block["image_url"].as_str()?)
        }
        WireFormat::OpenaiChatCompletions if block["type"] == "image_url" => {
            data_url(block.pointer("/image_url/url")?.as_str()?)
        }
        WireFormat::AnthropicMessages if block["type"] == "image" => {
            let source = block.get("source")?;
            if source["type"] != "base64" {
                return None;
            }
            Some((source["media_type"].as_str()?, source["data"].as_str()?))
        }
        WireFormat::GoogleCloudCode => {
            let source = block.get("inlineData")?;
            let mime = source["mimeType"].as_str()?;
            mime.starts_with("image/")
                .then_some((mime, source["data"].as_str()?))
        }
        _ => None,
    }
}

fn image_parts(item: &Value, wire: WireFormat) -> Vec<ImagePart> {
    let mut found = Vec::new();
    let mut push = |pointer, mime: &str, data: &str| {
        found.push(ImagePart {
            pointer,
            mime: mime.to_owned(),
            base64: data.to_owned(),
        });
    };
    if wire == WireFormat::OllamaNative {
        if let Some(images) = item["images"].as_array() {
            for (index, image) in images.iter().enumerate() {
                if let Some(data) = image.as_str() {
                    push(format!("/images/{index}"), "", data);
                }
            }
        }
        return found;
    }
    let key = if wire == WireFormat::GoogleCloudCode {
        "parts"
    } else {
        "content"
    };
    let Some(parts) = item[key].as_array() else {
        return found;
    };
    for (index, part) in parts.iter().enumerate() {
        if let Some((mime, data)) = inline_image(part, wire) {
            push(format!("/{key}/{index}"), mime, data);
        }
        if wire == WireFormat::AnthropicMessages && part["type"] == "tool_result" {
            if let Some(blocks) = part["content"].as_array() {
                for (child, block) in blocks.iter().enumerate() {
                    if let Some((mime, data)) = inline_image(block, wire) {
                        push(format!("/{key}/{index}/content/{child}"), mime, data);
                    }
                }
            }
        }
    }
    found
}

pub(super) fn path_notice(path: &str) -> String {
    format!("Local image artifact: {path} (relative to ARTIFACTS_DIR in Python; copy to a new file before editing)")
}

pub(super) fn max_path_notice_chars() -> usize {
    path_notice("").len() + super::image_artifacts::MAX_NAME_LEN + "\n\n".len()
}

fn add_path(item: &mut Value, wire: WireFormat, pointer: &str, path: &str) {
    let text = path_notice(path);
    if wire == WireFormat::OllamaNative {
        let prior = item["content"].as_str().unwrap_or_default();
        item["content"] = json!(format!("{prior}\n\n{text}"));
        return;
    }
    let (list, _) = pointer
        .rsplit_once('/')
        .expect("image part has a parent array");
    let value = match wire {
        WireFormat::OpenaiResponses => json!({"type":"input_text", "text":text}),
        WireFormat::GoogleCloudCode => json!({"text":text}),
        _ => json!({"type":"text", "text":text}),
    };
    item.pointer_mut(list)
        .and_then(Value::as_array_mut)
        .expect("image part array")
        .push(value);
}

fn apply_reference(block: &mut Value, kind: ImageFiles, mime: &str, reference: &str) {
    match kind {
        ImageFiles::OpenAi => {
            block
                .as_object_mut()
                .expect("image part object")
                .remove("image_url");
            block["file_id"] = json!(reference);
        }
        ImageFiles::Anthropic => block["source"] = json!({"type":"file", "file_id":reference}),
        ImageFiles::Gemini => {
            block
                .as_object_mut()
                .expect("image part object")
                .remove("inlineData");
            block["fileData"] = json!({"mimeType":mime, "fileUri":reference});
        }
    }
}

fn item_list(body: &mut Value, wire: WireFormat) -> Option<&mut Vec<Value>> {
    let pointer = match wire {
        WireFormat::OpenaiResponses => "/input",
        WireFormat::GoogleCloudCode if body.get("request").is_some() => "/request/contents",
        WireFormat::GoogleCloudCode => "/contents",
        _ => "/messages",
    };
    body.pointer_mut(pointer)?.as_array_mut()
}

fn cache_key(
    url: &str,
    headers: &HeaderMap,
    mime: &str,
    bytes: &[u8],
    message_id: &str,
    slot: usize,
) -> String {
    let mut digest = Sha256::new();
    for part in [
        url.as_bytes(),
        mime.as_bytes(),
        bytes,
        message_id.as_bytes(),
        &(slot as u64).to_le_bytes(),
    ] {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part);
    }
    for name in [
        AUTHORIZATION.as_str(),
        "x-api-key",
        "x-goog-api-key",
        "openai-organization",
        "openai-project",
        "anthropic-workspace-id",
    ] {
        let values = headers.get_all(name);
        digest.update((values.iter().count() as u64).to_le_bytes());
        for value in values.iter() {
            digest.update((value.as_bytes().len() as u64).to_le_bytes());
            digest.update(value.as_bytes());
        }
    }
    hex::encode(digest.finalize())
}

async fn read_reference(path: &Path) -> Result<Option<FileReference>, String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta)
            if !meta.is_file()
                || crate::python_tool::run_output::is_reparse_point(&meta)
                || meta.len() > 4096 =>
        {
            Err("Invalid image file reference metadata".into())
        }
        Ok(_) => serde_json::from_slice(&tokio::fs::read(path).await.map_err(|e| e.to_string())?)
            .map(Some)
            .map_err(|_| "Invalid image file reference metadata".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

async fn file_reference<F, Fut>(
    workspace: &PythonWorkspace,
    kind: ImageFiles,
    url: &str,
    headers: &HeaderMap,
    mime: &str,
    bytes: &[u8],
    image: &AttachmentImage,
    previously_sent: bool,
    authorize: &F,
) -> Result<Option<String>, LlmStreamError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), LlmStreamError>>,
{
    let Some(slot) = image.slot else {
        return Ok(None);
    };
    let _lock = UPLOAD_LOCK.lock().await;
    let dir = workspace.dir().join("image-file-refs");
    crate::chat::trajectories::ensure_real_dir_tree(&dir).await?;
    let entry = dir.join(cache_key(
        url,
        headers,
        mime,
        bytes,
        &image.message_id,
        slot,
    ));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    if let Some(cached) = read_reference(&entry).await? {
        if !kind.valid_reference(&cached.reference) {
            return Err("Invalid cached image file reference".to_owned().into());
        }
        if cached.expires_at_unix.is_some_and(|expiry| expiry > now) {
            return Ok(Some(cached.reference));
        }
    }
    if previously_sent || !image.may_upload {
        return Ok(None);
    }
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .build()
        })
        .as_ref()
        .map_err(|_| "Unable to initialize the image file upload client".to_owned())?;
    let uploaded = kind
        .upload(client, headers, mime, bytes.to_vec(), authorize)
        .await?;
    let value = FileReference {
        reference: uploaded.reference,
        expires_at_unix: uploaded.expires_at_unix,
    };
    atomic_write(
        &entry,
        &serde_json::to_vec(&value).map_err(|e| e.to_string())?,
    )
    .await?;
    Ok(Some(value.reference))
}

pub(super) async fn project<F, Fut>(
    app: &AppState,
    chat_id: &str,
    wire: WireFormat,
    http: &mut HttpParts,
    start: usize,
    previous_len: usize,
    attachments: &HashMap<usize, AttachmentImage>,
    allow_uploads: bool,
    authorize: F,
) -> Result<bool, LlmStreamError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), LlmStreamError>>,
{
    let Some(items) = item_list(&mut http.body, wire) else {
        return Ok(false);
    };
    let mut occurrence = 0;
    let kind = allow_uploads
        .then(|| ImageFiles::for_route(wire, &http.url))
        .flatten()
        .filter(|kind| http.headers.contains_key(kind.credential_header()));
    let mut workspace = None;
    let mut paths = HashMap::<String, String>::new();
    let mut changed = false;
    let mut anthropic_file_references = false;
    for (index, item) in items.iter_mut().enumerate() {
        for image in image_parts(item, wire) {
            let bytes = STANDARD
                .decode(&image.base64)
                .map_err(|_| "Invalid outbound image encoding".to_owned())?;
            let mime = if image.mime.is_empty() {
                match image::guess_format(&bytes)
                    .map_err(|_| "Unsupported outbound image format".to_owned())?
                {
                    image::ImageFormat::Jpeg => "image/jpeg",
                    image::ImageFormat::Png => "image/png",
                    image::ImageFormat::Gif => "image/gif",
                    image::ImageFormat::WebP => "image/webp",
                    _ => return Err("Unsupported outbound image format".to_owned().into()),
                }
            } else if image.mime == "image/jpg" {
                "image/jpeg"
            } else {
                &image.mime
            };
            let digest: [u8; 32] = Sha256::digest(&bytes).into();
            let attachment = attachments.get(&occurrence).filter(|a| a.digest == digest);
            occurrence += 1;
            if attachment.is_none() {
                let key = format!("{mime}:{}", hex::encode(digest));
                let path = match paths.get(&key) {
                    Some(path) => path.clone(),
                    None => {
                        let path = super::image_artifacts::save(app, chat_id, mime, &bytes).await?;
                        paths.insert(key, path.clone());
                        path
                    }
                };
                if index >= start {
                    add_path(item, wire, &image.pointer, &path);
                    changed = true;
                }
                continue;
            }
            if index < start {
                continue;
            }
            if let (Some(kind), Some(attachment)) = (
                kind,
                attachment.filter(|a| a.may_upload || index < previous_len),
            ) {
                let workspace = match &workspace {
                    Some(workspace) => workspace,
                    None => workspace.insert(PythonWorkspace::for_chat(app, chat_id).await?),
                };
                let Some(reference) = file_reference(
                    workspace,
                    kind,
                    &http.url,
                    &http.headers,
                    mime,
                    &bytes,
                    attachment,
                    index < previous_len,
                    &authorize,
                )
                .await?
                else {
                    continue;
                };
                apply_reference(
                    item.pointer_mut(&image.pointer).expect("image part"),
                    kind,
                    mime,
                    &reference,
                );
                changed = true;
                anthropic_file_references |= kind == ImageFiles::Anthropic;
            }
        }
    }
    if anthropic_file_references
        && http
            .headers
            .get("anthropic-version")
            .is_some_and(|version| version == "2023-06-01")
    {
        let mut enabled = http
            .headers
            .get_all("anthropic-beta")
            .iter()
            .map(|header| {
                header
                    .to_str()
                    .map_err(|_| "Invalid Anthropic beta header".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(",");
        if !enabled
            .split(',')
            .any(|beta| beta.trim() == "files-api-2025-04-14")
        {
            if !enabled.is_empty() {
                enabled.push(',');
            }
            enabled.push_str("files-api-2025-04-14");
            http.headers.insert(
                "anthropic-beta",
                enabled
                    .parse()
                    .map_err(|_| "Invalid Anthropic beta header".to_owned())?,
            );
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jF2sAAAAASUVORK5CYII=";

    #[tokio::test]
    async fn unsupported_route_keeps_inline_images_and_adds_a_chat_local_path_only_to_unsent_items()
    {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        // Exercise a destination above Windows MAX_PATH regardless of the runner's temp root.
        #[cfg(windows)]
        let id = "image-dispatch-".to_owned() + &"x".repeat(100);
        #[cfg(not(windows))]
        let id = uuid::Uuid::new_v4().to_string();
        let message = json!({"role":"user","content":[{"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG}")}}]});
        let mut http = HttpParts {
            url: "https://example.com/v1/chat/completions".into(),
            headers: HeaderMap::new(),
            body: json!({"messages":[message.clone(),message.clone()]}),
        };
        assert!(project(
            &app,
            &id,
            WireFormat::OpenaiChatCompletions,
            &mut http,
            1,
            1,
            &HashMap::new(),
            true,
            || async { panic!("unsupported route must not upload") }
        )
        .await
        .unwrap());
        assert_eq!(http.body["messages"][0], message);
        assert_eq!(
            http.body["messages"][1]["content"][0],
            message["content"][0]
        );
        let text = http.body["messages"][1]["content"][1]["text"]
            .as_str()
            .unwrap();
        let name = text
            .strip_prefix("Local image artifact: ")
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        let root = PythonWorkspace::for_chat(&app, &id)
            .await
            .unwrap()
            .artifacts_dir();
        let path = root.join(name);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            assert!(path.as_os_str().encode_wide().count() > 260);
        }
        let bytes = STANDARD.decode(PNG).unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes,);
        let different_bytes = vec![0; bytes.len()];
        tokio::fs::write(&path, &different_bytes).await.unwrap();
        assert_eq!(
            super::super::image_artifacts::save(&app, &id, "image/png", &bytes)
                .await
                .unwrap_err(),
            "Image artifact was modified; use a copy to edit model images"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), different_bytes);
        assert_eq!(
            tokio::fs::read_dir(root)
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .unwrap()
                .file_name(),
            name
        );
    }

    #[tokio::test]
    async fn paperclip_approval_for_a_repeat_does_not_try_to_upload_an_earlier_inline_copy() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let url = format!("data:image/png;base64,{PNG}");
        let message = json!({"role":"user","content":[{"type":"input_image","image_url":url}]});
        let mut http = HttpParts {
            url: "https://api.openai.com/v1/responses".into(),
            headers: HeaderMap::new(),
            body: json!({"input":[message.clone(),message]}),
        };
        http.headers
            .insert(AUTHORIZATION, "Bearer fixture".parse().unwrap());
        let bytes = STANDARD.decode(PNG).unwrap();
        let digest = Sha256::digest(&bytes).into();
        let approved = HashMap::from([
            (
                0,
                AttachmentImage {
                    digest,
                    message_id: "old".into(),
                    slot: Some(0),
                    may_upload: false,
                },
            ),
            (
                1,
                AttachmentImage {
                    digest,
                    message_id: "new".into(),
                    slot: Some(0),
                    may_upload: true,
                },
            ),
        ]);
        let result = project(
            &app,
            &id,
            WireFormat::OpenaiResponses,
            &mut http,
            0,
            1,
            &approved,
            true,
            || async { Err("stopped before sending".to_owned().into()) },
        )
        .await;
        assert_eq!(result.unwrap_err().message, "stopped before sending");
        assert_eq!(http.body["input"][0]["content"][0]["image_url"], url);
        let workspace = PythonWorkspace::for_chat(&app, &id).await.unwrap();
        let key = cache_key(&http.url, &http.headers, "image/png", &bytes, "new", 0);
        std::fs::write(
            workspace.dir().join("image-file-refs").join(key),
            json!({"reference":"file-cached", "expires_at_unix":u64::MAX}).to_string(),
        )
        .unwrap();
        let before = http.body.clone();
        for historical in [false, true] {
            http.body = before.clone();
            let mut images = approved.clone();
            images.get_mut(&1).unwrap().may_upload = !historical;
            assert!(project(
                &app,
                &id,
                WireFormat::OpenaiResponses,
                &mut http,
                0,
                if historical { 2 } else { 1 },
                &images,
                true,
                || async { panic!("replay must never upload") }
            )
            .await
            .unwrap());
            assert_eq!(http.body["input"][0], before["input"][0]);
            assert_eq!(
                http.body["input"][1]["content"],
                json!([{"type":"input_image","file_id":"file-cached"}])
            );
        }
    }

    #[tokio::test]
    async fn paperclip_identical_images_in_one_message_replay_their_own_reference_only() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let url = format!("data:image/png;base64,{PNG}");
        let block = json!({"type":"input_image", "image_url":url});
        let mut http = HttpParts {
            url: "https://api.openai.com/v1/responses".into(),
            headers: HeaderMap::new(),
            body: json!({"input":[{"role":"user","content":[block,block]}]}),
        };
        http.headers
            .insert(AUTHORIZATION, "Bearer fixture".parse().unwrap());
        let bytes = STANDARD.decode(PNG).unwrap();
        let digest = Sha256::digest(&bytes).into();
        let images = HashMap::from([0, 1].map(|slot| {
            (
                slot,
                AttachmentImage {
                    digest,
                    message_id: "same".into(),
                    slot: Some(slot),
                    may_upload: false,
                },
            )
        }));
        let workspace = PythonWorkspace::for_chat(&app, &id).await.unwrap();
        let dir = workspace.dir().join("image-file-refs");
        std::fs::create_dir_all(&dir).unwrap();
        let key = cache_key(&http.url, &http.headers, "image/png", &bytes, "same", 1);
        std::fs::write(
            dir.join(key),
            json!({"reference":"file-second", "expires_at_unix":u64::MAX}).to_string(),
        )
        .unwrap();
        assert!(project(
            &app,
            &id,
            WireFormat::OpenaiResponses,
            &mut http,
            0,
            1,
            &images,
            true,
            || async { panic!("replay must never upload") }
        )
        .await
        .unwrap());
        assert_eq!(
            http.body["input"][0]["content"],
            json!([block,{"type":"input_image","file_id":"file-second"}])
        );
    }

    #[tokio::test]
    async fn direct_route_does_not_upload_without_consent_for_these_bytes() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let url = format!("data:image/png;base64,{PNG}");
        let mut http = HttpParts {
            url: "https://api.openai.com/v1/responses".into(),
            headers: HeaderMap::new(),
            body: json!({"input":[{"role":"user","content":[{"type":"input_image", "image_url":url}]}]}),
        };
        http.headers
            .insert(AUTHORIZATION, "Bearer fixture".parse().unwrap());
        let approved = HashMap::from([(
            0,
            AttachmentImage {
                digest: [0; 32],
                message_id: "new".into(),
                slot: Some(0),
                may_upload: true,
            },
        )]);
        project(
            &app,
            &id,
            WireFormat::OpenaiResponses,
            &mut http,
            0,
            0,
            &approved,
            true,
            || async { panic!("no consent for this file") },
        )
        .await
        .unwrap();
        let part = &http.body["input"][0]["content"][0];
        assert_eq!(part["image_url"], url);
        assert!(part.get("file_id").is_none());
    }

    #[test]
    fn replaces_only_the_anthropic_tool_image_and_keeps_cache_markers() {
        let mut item = json!({"role":"user","content":[{"type":"tool_result","content":[
            {"type":"text","text":"tool result"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG},"cache_control":{"type":"ephemeral"}}
        ]}]});
        let image = image_parts(&item, WireFormat::AnthropicMessages)
            .pop()
            .unwrap();
        add_path(
            &mut item,
            WireFormat::AnthropicMessages,
            &image.pointer,
            "model-image.png",
        );
        apply_reference(
            item.pointer_mut(&image.pointer).unwrap(),
            ImageFiles::Anthropic,
            &image.mime,
            "file_image",
        );
        assert_eq!(
            item.pointer("/content/0/content/1/source"),
            Some(&json!({"type":"file","file_id":"file_image"}))
        );
        assert_eq!(
            item.pointer("/content/0/content/1/cache_control/type"),
            Some(&json!("ephemeral"))
        );
        assert_eq!(
            item.pointer("/content/0/content/0/text"),
            Some(&json!("tool result"))
        );
        assert!(item
            .pointer("/content/0/content/2/text")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("model-image.png"));
    }
}
