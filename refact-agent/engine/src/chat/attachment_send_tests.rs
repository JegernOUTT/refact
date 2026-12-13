use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMeta, SamplingParameters};
use crate::caps::{BaseModelRecord, ChatModelRecord};
use crate::chat::{attachment_store, attachments, image_dispatch};
use crate::chat::prepare::{prepare_chat_passthrough_with_model, ChatPrepareOptions, PrepareOutcome};
use crate::scratchpad_abstract::HasTokenizerAndEot;
use refact_core::chat_types::{AttachmentFile, MultimodalElement};
use refact_core::llm_types::WireFormat;
use refact_llm::adapter::{get_adapter, AdapterSettings, HttpParts};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CHAT: &str = "paperclip-test";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jF2sAAAAASUVORK5CYII=";
const WAV: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\x12\x34";

#[path = "attachment_live_tests.rs"]
mod live;

struct Fixture {
    _dir: tempfile::TempDir,
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    model: ChatModelRecord,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let app = AppState::from_gcx(gcx).await;
        let mut live = ChatSession::new(CHAT.into());
        live.add_message(ChatMessage::new("user".into(), "previous turn".into()));
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(CHAT.into(), session.clone());
        let model = ChatModelRecord {
            base: BaseModelRecord {
                id: crate::chat::install_test_send_caps(&app).await,
                api_key: "fixture".into(),
                n_ctx: 128_000,
                wire_format: WireFormat::OpenaiResponses,
                endpoint: "https://api.openai.com/v1/responses".into(),
                ..Default::default()
            },
            supports_multimodality: true,
            supports_vision: true,
            supports_file_upload: true,
            ..Default::default()
        };
        Self {
            _dir: dir,
            app,
            session,
            model,
        }
    }

    async fn file(&self, name: &str, mime: &str, data: &[u8]) -> Value {
        let ext = name.rsplit('.').next().unwrap();
        let path = attachment_store::save_bytes(&self.app, CHAT, ext, data)
            .await
            .unwrap();
        json!({"type":"attachment", "name":name,"mime":mime,"path":path,"bytes":data.len()})
    }

    async fn wire(
        &self,
        history: Vec<ChatMessage>,
    ) -> (
        HttpParts,
        std::collections::HashMap<usize, refact_llm::canonical::AttachmentImage>,
    ) {
        let id = self.model.base.id.clone();
        let thread = self.session.lock().await.effective_thread();
        let ccx = AtCommandsContext::new_from_app(
            self.app.clone(),
            self.model.base.n_ctx,
            1,
            false,
            history.clone(),
            CHAT.into(),
            None,
            id.clone(),
            None,
            None,
        )
        .await;
        let options = ChatPrepareOptions {
            project_user_inputs: true,
            prepend_system_prompt: false,
            allow_tool_prerun: false,
            append_only_history: true,
            ..Default::default()
        };
        let meta = ChatMeta {
            chat_id: CHAT.into(),
            ..Default::default()
        };
        let PrepareOutcome::Ready(prepared) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            prepare_chat_passthrough_with_model(
                self.app.gcx.clone(),
                Arc::new(AMutex::new(ccx)),
                &HasTokenizerAndEot::new(None),
                history,
                &thread,
                &id,
                &self.model,
                "agent",
                vec![],
                &meta,
                &mut SamplingParameters {
                    max_new_tokens: 4096,
                    ..Default::default()
                },
                &options,
            ),
        )
        .await
        .expect("attachment projection must not hold the live session lock")
        .unwrap() else {
            panic!("not ready")
        };
        assert!(prepared.rag_results.is_empty());
        let settings = AdapterSettings {
            api_key: self.model.base.api_key.clone(),
            auth_token: String::new(),
            endpoint: self.model.base.endpoint.clone(),
            extra_headers: self.model.base.extra_headers.clone(),
            model_name: if self.model.base.name.is_empty() {
                id
            } else {
                self.model.base.name.clone()
            },
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        };
        let mut request = prepared.llm_request;
        let mut images = refact_llm::adapter::WireImages::take_from(&mut request);
        let http = get_adapter(self.model.base.wire_format)
            .build_http_with_images(&request, &settings, &mut images)
            .unwrap();
        (http, images.attachments)
    }
}

fn user(text: &str, files: &[Value]) -> ChatMessage {
    ChatMessage {
        role: "user".into(),
        message_id: Uuid::new_v4().to_string(),
        content: crate::chat::content::validate_content_with_attachments(&json!(text), files)
            .unwrap(),
        ..Default::default()
    }
}

#[tokio::test]
async fn paperclip_send_approves_only_the_selected_derivative_for_the_live_turn() {
    let mut f = Fixture::new().await;
    let original = b"original bytes kept locally";
    let mut item = f.file("scan.bmp", "image/bmp", original).await;
    let edited = STANDARD.decode(PNG).unwrap();
    item["edited"] = f.file("cropped.png", "image/png", &edited).await;
    item["upload_model"] = json!(f.model.base.id);
    let files = vec![item.clone()];
    let request =
        crate::chat::queued_user_message("send", json!({"content":"inspect", "attachments":files}));
    crate::chat::enqueue_live_test_send(&f.app, &f.session, request).await;
    let selected = crate::chat::queue::select_next_command(&f.session)
        .await
        .unwrap()
        .command
        .unwrap();
    let ChatCommand::UserMessage {
        content,
        attachments,
        ..
    } = selected.command
    else {
        panic!()
    };
    let context = QueueCommandContext::for_test(
        f.app.clone(),
        f.session.clone(),
        &selected.client_request_id,
    );
    let (prepared, _) =
        prepare_user_message(&context, content, attachments, vec![], false, None, vec![])
            .await
            .unwrap();
    assert!(add_user_messages(&context, prepared).await);
    let live = f.session.lock().await;
    let saved = serde_json::to_value(&live.messages).unwrap();
    let history = crate::chat::trajectories::parse_stored_messages(saved.clone()).unwrap();
    drop(live);
    assert!(!saved.to_string().contains("upload_model"));
    assert!(!saved.to_string().contains(PNG));
    let (mut http, allowed) = f.wire(history.clone()).await;
    assert_eq!(allowed.len(), 1);
    assert!(allowed[&0].may_upload);
    assert_eq!(
        allowed[&0].digest,
        <[u8; 32]>::from(Sha256::digest(&edited))
    );
    assert_eq!(allowed[&0].message_id, history.last().unwrap().message_id);
    let parts = &http.body["input"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(
        parts[1],
        json!({"type":"input_image","image_url":format!("data:image/png;base64,{PNG}")})
    );
    assert!(parts[0]["text"]
        .as_str()
        .unwrap()
        .contains(item["path"].as_str().unwrap()));
    assert_eq!(
        attachment_store::read_bytes(
            &f.app,
            CHAT,
            item["path"].as_str().unwrap(),
            original.len() as u64
        )
        .await
        .unwrap(),
        original
    );
    let refusal = image_dispatch::project(
        &f.app,
        CHAT,
        f.model.base.wire_format,
        &mut http,
        0,
        0,
        &allowed,
        true,
        || async { Err("fixture stopped before network".to_owned().into()) },
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.message, "fixture stopped before network");
    assert_eq!(f.wire(history.clone()).await.1, allowed);
    let mut changed = history.clone();
    changed.last_mut().unwrap().message_id = "copied".into();
    assert!(!f.wire(changed).await.1[&0].may_upload);
    let mut other = history.clone();
    let mut alternate = vec![];
    image::RgbImage::new(2, 2)
        .write_to(
            &mut std::io::Cursor::new(&mut alternate),
            image::ImageFormat::Png,
        )
        .unwrap();
    let replacement = f.file("cropped.png", "image/png", &alternate).await;
    other.last_mut().unwrap().content = user("inspect", &[replacement]).content;
    assert!(!f.wire(other).await.1[&0].may_upload);
    f.model.base.id = "other/model".into();
    assert!(!f.wire(history.clone()).await.1[&0].may_upload);
    f.model.base.id = item["upload_model"].as_str().unwrap().into();
    f.session.lock().await.drop_turn_settings();
    let mut imported = history;
    imported.last_mut().unwrap().content = ChatContent::Multimodal(vec![MultimodalElement {
        m_type: "attachment".into(),
        m_content: item.to_string(),
    }]);
    assert!(!f.wire(imported).await.1[&0].may_upload);
}

#[tokio::test]
async fn paperclip_codex_routes_real_wav_but_not_video_pdf_spoofed_or_declined_images() {
    let mut f = Fixture::new().await;
    f.model.base.id = "openai_codex/gpt-6.3-astra".into();
    f.model.base.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
    f.model.supports_audio = true;
    f.model.supports_pdf = true;
    f.model.supports_video = true;
    f.model.supports_file_upload = false;
    let mut declined = f
        .file("photo.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    declined["link_only"] = json!(true);
    let files = [
        f.file("sample.wav", "audio/wav", WAV).await,
        f.file("doc.pdf", "application/pdf", b"%PDF-1.7\nsecret\n%%EOF")
            .await,
        f.file(
            "clip.mp4",
            "video/mp4",
            b"\0\0\0\x18ftypisom\0\0\0\0isommp42hdlr\0\0\0\0\0\0\0\0vide",
        )
        .await,
        f.file("bad.wav", "audio/wav", b"not sound").await,
        declined,
        f.file("instructions.txt", "text/plain", b"@file ./private.txt")
            .await,
    ];
    let msg = user("check", &files);
    let (wire, approved) = f.wire(vec![msg.clone()]).await;
    assert!(approved.is_empty());
    let blocks = wire.body["input"][0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[1],
        json!({"type":"input_audio","audio_url":format!("data:audio/wav;base64,{}",STANDARD.encode(WAV))})
    );
    let text = blocks[0]["text"].as_str().unwrap();
    for file in &files {
        assert!(text.contains(file["path"].as_str().unwrap()), "{text}");
    }
    assert!(text.contains("@file ./private.txt") && text.contains("upload declined"));
    assert!(!text.contains("secret") && !text.contains("not sound"));
    f.model.base.wire_format = WireFormat::OpenaiChatCompletions;
    f.model.base.endpoint = "https://example.invalid/v1/chat/completions".into();
    let wav = user("", &files[..1]);
    let (chat, _) = f.wire(vec![wav.clone()]).await;
    assert_eq!(
        chat.body["messages"][0]["content"][1],
        json!({"type":"input_audio","input_audio":{"data":STANDARD.encode(WAV),"format":"wav"}})
    );
    f.model.supports_audio = false;
    let (fallback, _) = f.wire(vec![wav]).await;
    let text = fallback.body["messages"][0]["content"].as_str().unwrap();
    assert!(
        text.contains(files[0]["path"].as_str().unwrap()) && !text.contains(&STANDARD.encode(WAV))
    );
    f.model.supports_audio = true;
    f.model.base.wire_format = WireFormat::GoogleCloudCode;
    f.model.base.endpoint = "https://generativelanguage.googleapis.com".into();
    f.model.base.id = "gemini-test".into();
    let (google, _) = f.wire(vec![msg]).await;
    let parts = google.body["contents"][0]["parts"].as_array().unwrap();
    let media: Vec<_> = parts
        .iter()
        .filter_map(|block| block["inlineData"]["mimeType"].as_str())
        .collect();
    assert_eq!(media, ["audio/wav", "application/pdf", "video/mp4"]);
    assert_eq!(parts[1]["inlineData"]["data"], STANDARD.encode(WAV));
    f.model.base.wire_format = WireFormat::OpenaiResponses;
    f.model.base.endpoint = "https://api.openai.com/v1/responses".into();
    f.model.supports_vision = false;
    f.model.supports_audio = false;
    let image = f
        .file("photo.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    let (text_only, _) = f.wire(vec![user("", &[image, files[0].clone()])]).await;
    assert_eq!(
        text_only.body["input"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        text_only.body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .matches("does not accept")
            .count(),
        2
    );
}

#[tokio::test]
async fn paperclip_existing_spill_is_reused_at_quota_but_new_bytes_are_refused() {
    use crate::chat::attachment_store::{upload_chunk, Upload};
    let f = Fixture::new().await;
    let first = attachment_store::save_bytes(&f.app, CHAT, "txt", b"saved")
        .await
        .unwrap();
    for _ in 0..64 {
        upload_chunk(
            &f.app,
            CHAT,
            Upload {
                upload_id: Uuid::new_v4(),
                offset: 0,
                total: 2,
                name: "pending.bin".into(),
                mime: String::new(),
            },
            hyper::body::Bytes::from_static(b"x"),
        )
        .await
        .unwrap();
    }
    assert!(attachment_store::save_bytes(&f.app, CHAT, "txt", b"new")
        .await
        .unwrap_err()
        .contains("limit"));
    assert_eq!(
        attachment_store::save_bytes(&f.app, CHAT, "txt", b"saved")
            .await
            .unwrap(),
        first
    );
}

#[tokio::test]
async fn paperclip_expired_sources_are_not_read_after_reconstruction_and_tampering_is_rejected() {
    use refact_core::active_context::{make_reconstruction_report, ReconstructionMetadata};
    let f = Fixture::new().await;
    let file = f.file("sample.txt", "text/plain", b"first").await;
    let archived = user("", std::slice::from_ref(&file));
    let reference: AttachmentFile = serde_json::from_value(file).unwrap();
    let dir = crate::python_tool::workspace::PythonWorkspace::for_chat(&f.app, CHAT)
        .await
        .unwrap()
        .artifacts_dir();
    std::fs::write(dir.join(&reference.path), b"other").unwrap();
    let mut active = vec![archived.clone()];
    assert!(
        attachments::project(&f.app, CHAT, &f.model, 128_000, None, &mut active)
            .await
            .unwrap_err()
            .contains("Cannot read attached file")
    );
    std::fs::remove_file(dir.join(reference.path)).unwrap();
    let boundary = make_reconstruction_report(
        vec![user("summary", &[])],
        ReconstructionMetadata::default(),
    )
    .unwrap();
    let (wire, _) = f.wire(vec![archived, boundary]).await;
    assert_eq!(
        wire.body["input"][0]["content"],
        json!([{"type":"input_text","text":"summary"}])
    );
}

#[tokio::test]
async fn paperclip_image_receipt_is_not_duplicated_after_the_text_budget_is_applied() {
    let mut f = Fixture::new().await;
    f.model.base.n_ctx = 4096;
    let file = f
        .file("tiny.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    let (first, _) = f.wire(vec![user("", std::slice::from_ref(&file))]).await;
    let receipt = first.body["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    let budget = 6144;
    let prompt = "a".repeat(budget - receipt.chars().count());
    let (mut http, images) = f.wire(vec![user(&prompt, &[file])]).await;
    assert!(!image_dispatch::project(
        &f.app,
        CHAT,
        WireFormat::OpenaiResponses,
        &mut http,
        0,
        0,
        &images,
        true,
        || async { panic!("no provider permission") }
    )
    .await
    .unwrap());
    let blocks = http.body["input"][0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["text"], format!("{prompt}{receipt}"));
    assert_eq!(
        blocks[1]["image_url"],
        format!("data:image/png;base64,{PNG}")
    );
}

#[tokio::test]
async fn paperclip_mixed_legacy_user_images_share_the_final_wire_budget() {
    let mut f = Fixture::new().await;
    f.model.base.n_ctx = 4096;
    let file = f
        .file("tiny.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    let (first, _) = f.wire(vec![user("", std::slice::from_ref(&file))]).await;
    let receipt = first.body["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    let budget = 6144;
    let prompt = format!("{}λ🌳", "a".repeat(budget - receipt.chars().count() - 2));
    let legacy =
        json!({"type":"image_url", "image_url":{"url":format!("data:image/png;base64,{PNG}")}});
    let mut message = user("", &[]);
    message.content = crate::chat::content::validate_content_with_attachments(
        &json!([{"type":"text", "text":prompt}, legacy]),
        std::slice::from_ref(&file),
    )
    .unwrap();
    let (mut http, images) = f.wire(vec![message.clone()]).await;
    assert_eq!(images[&0].slot, None);
    assert!(!images[&0].may_upload);
    assert_eq!(images[&1].slot, Some(0));
    image_dispatch::project(
        &f.app,
        CHAT,
        WireFormat::OpenaiResponses,
        &mut http,
        0,
        0,
        &images,
        true,
        || async { panic!("no separate upload was approved") },
    )
    .await
    .unwrap();
    let parts = http.body["input"][0]["content"].as_array().unwrap();
    let text = parts
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<String>();
    assert!(
        text.chars().count() <= budget,
        "{} > {budget}",
        text.chars().count()
    );
    assert_eq!(
        parts.iter().filter(|p| p["type"] == "input_image").count(),
        2
    );
    assert!(text.contains(file["path"].as_str().unwrap()));
    assert_eq!(text.matches("Local image artifact:").count(), 1);
    let path = text
        .split_once(&format!("refact://artifact/{CHAT}/"))
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    assert_eq!(
        attachment_store::read_bytes(&f.app, CHAT, path, prompt.len() as u64)
            .await
            .unwrap(),
        prompt.as_bytes()
    );
    f.model.supports_vision = false;
    message.extra.insert(
        "author".into(),
        json!({"id":"person","name":"Alice","at_ms":42}),
    );
    let (http, images) = f.wire(vec![message]).await;
    assert!(images.is_empty());
    let parts = http.body["input"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.starts_with("[Alice] ") && text.chars().count() <= budget);
    assert!(text.contains("model-image-") && text.contains(file["path"].as_str().unwrap()));
    assert!(text.contains("does not support image input") && !text.contains(PNG));
}

#[tokio::test]
async fn paperclip_upload_consent_is_per_slot_even_for_identical_bytes() {
    let f = Fixture::new().await;
    let file = f
        .file("photo.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    let mut approved = file.clone();
    approved["upload_model"] = json!(f.model.base.id);
    let files = [file, approved];
    let mut message = user("inspect the second image", &files);
    let id = message.message_id.clone();
    let consent = attachments::UploadConsent::for_send(&id, &files).unwrap();
    let images = attachments::project(
        &f.app,
        CHAT,
        &f.model,
        128_000,
        Some(&consent),
        std::slice::from_mut(&mut message),
    )
    .await
    .unwrap();
    let images = &images[&id];
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].digest, images[1].digest);
    assert_eq!((images[0].slot, images[0].may_upload), (Some(0), false));
    assert_eq!((images[1].slot, images[1].may_upload), (Some(1), true));
}

#[tokio::test]
async fn paperclip_budget_survives_an_omitted_cloud_code_tool_image() {
    let mut f = Fixture::new().await;
    f.model.base.n_ctx = 8192;
    f.model.base.wire_format = WireFormat::GoogleCloudCode;
    f.model.base.endpoint = "https://daily-cloudcode-pa.googleapis.com".into();
    f.model.base.extra_headers.insert(
        "x-refact-internal-cloudcode-project".into(),
        "fixture".into(),
    );
    f.model.supports_file_upload = false;
    let file = f
        .file("tiny.png", "image/png", &STANDARD.decode(PNG).unwrap())
        .await;
    let (first, _) = f.wire(vec![user("", std::slice::from_ref(&file))]).await;
    let receipt = first.body["request"]["contents"][0]["parts"][0]["text"]
        .as_str()
        .unwrap();
    let prompt = "a".repeat(12_288 - receipt.chars().count());
    let call: ChatMessage = serde_json::from_value(json!({
        "role":"assistant", "content":"", "tool_calls":[{"id":"shot", "type":"function",
        "function":{"name":"screenshot", "arguments":"{}"}}]
    }))
    .unwrap();
    let mut tool = ChatMessage::new("tool".into(), String::new());
    tool.tool_call_id = "shot".into();
    tool.content = ChatContent::Multimodal(vec![MultimodalElement {
        m_type: "image/png".into(),
        m_content: PNG.into(),
    }]);
    let history = vec![user("look", &[]), call, tool, user(&prompt, &[file])];
    let (mut http, images) = f.wire(history.clone()).await;
    assert_eq!(
        http.body["request"]["contents"][2]["parts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        http.body["request"]["contents"][2]["parts"][0]["functionResponse"]["name"],
        "screenshot"
    );
    image_dispatch::project(
        &f.app,
        CHAT,
        WireFormat::GoogleCloudCode,
        &mut http,
        0,
        0,
        &images,
        false,
        || async { panic!("no provider permission") },
    )
    .await
    .unwrap();
    let parts = http.body["request"]["contents"][3]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(
        parts.len(),
        2,
        "the budgeted receipt is the only text block"
    );
    assert_eq!(parts[0]["text"], format!("{prompt}{receipt}"));
    assert_eq!(parts[1]["inlineData"]["data"], PNG);
    for (wire, endpoint) in [
        (
            WireFormat::OpenaiResponses,
            "https://api.openai.com/v1/responses",
        ),
        (
            WireFormat::OpenaiChatCompletions,
            "https://example.invalid/v1/chat/completions",
        ),
        (
            WireFormat::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
        ),
        (
            WireFormat::GoogleCloudCode,
            "https://generativelanguage.googleapis.com",
        ),
        (WireFormat::OllamaNative, "http://localhost:11434/api/chat"),
    ] {
        f.model.base.wire_format = wire;
        f.model.base.id = "test-model".into();
        f.model.base.endpoint = endpoint.into();
        f.model.base.extra_headers.clear();
        let (mut http, images) = f.wire(history.clone()).await;
        assert_eq!(images.len(), 1, "{wire:?}");
        assert_eq!(images[&1].message_id, history[3].message_id, "{wire:?}");
        image_dispatch::project(
            &f.app,
            CHAT,
            wire,
            &mut http,
            0,
            0,
            &images,
            false,
            || async { panic!("no provider permission") },
        )
        .await
        .unwrap();
        let content = http.body.to_string();
        assert_eq!(content.matches(PNG).count(), 2, "{wire:?}");
        assert_eq!(
            content.matches("Local image artifact:").count(),
            1,
            "{wire:?}"
        );
        assert!(content.contains(&prompt), "{wire:?}");
    }
}

#[tokio::test]
async fn paperclip_aggregate_limit_counts_unicode_text_and_links_without_splitting_files() {
    let f = Fixture::new().await;
    let files = [
        f.file("one.md", "text/markdown", "first λ".as_bytes())
            .await,
        f.file("two.txt", "text/plain", "second 🌳".repeat(24).as_bytes())
            .await,
    ];
    let project = |message: ChatMessage| async {
        let mut input = [message];
        attachments::project(&f.app, CHAT, &f.model, 1024, None, &mut input)
            .await
            .unwrap();
        input[0].content.content_text_only()
    };
    let attachments_only = project(user("", &files)).await;
    assert!(
        attachments_only.contains("first λ") && attachments_only.ends_with(&"second 🌳".repeat(24))
    );
    let budget = 1536;
    let typed = "🐸".repeat(budget - attachments_only.chars().count());
    let exact = project(user(&typed, &files)).await;
    assert_eq!(exact, format!("{typed}{attachments_only}"));
    let over = project(user(&format!("{typed}x"), &files)).await;
    assert!(over.starts_with(&format!("{typed}x")) && over.contains("first λ"));
    assert!(!over.contains("second 🌳") && over.contains("link only"));
    assert!(over.contains(files[1]["path"].as_str().unwrap()) && over.chars().count() <= budget);
    let full = "λ".repeat(budget);
    assert_eq!(project(user(&full, &[])).await, full);
    let over = format!("{full}🌳");
    let spilled = project(user(&over, &[])).await;
    assert!(spilled.chars().count() <= budget);
    let path = spilled
        .split_once(&format!("refact://artifact/{CHAT}/"))
        .unwrap()
        .1
        .strip_suffix(']')
        .unwrap();
    assert_eq!(
        attachment_store::read_bytes(&f.app, CHAT, path, over.len() as u64)
            .await
            .unwrap(),
        over.as_bytes()
    );
    let mut stored = f.file("message.txt", "text/plain", over.as_bytes()).await;
    stored["as_message"] = json!(true);
    assert_eq!(project(user("", &[stored])).await, spilled);
    let mut signed = user(&"a".repeat(budget), &[]);
    signed.extra.insert(
        "author".into(),
        json!({"id":"a1","name":"Alice","at_ms":42}),
    );
    let signed = project(signed).await;
    assert!(
        signed.contains("refact://artifact/")
            && signed.chars().count() + "[Alice] ".len() <= budget
    );
}
