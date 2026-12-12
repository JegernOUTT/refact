use super::*;
use crate::chat::{author, trajectories::parse_stored_messages, types::ChatSession};
use refact_core::chat_types::MultimodalElement;
use refact_llm::adapter::{get_adapter, AdapterSettings};
use serde_json::json;

fn signed(name: &str, text: &str) -> ChatMessage {
    let mut message = ChatMessage::new("user".into(), text.into());
    message.extra.insert(
        "author".into(),
        json!({"name":name,"id":format!("private-{name}"),"at_ms":42}),
    );
    message
}

#[test]
fn saved_notice_and_distinct_authors_survive_reload_and_edits() {
    let mut live = ChatSession::new("authors".into());
    live.add_message(ChatMessage::new("system".into(), "frozen".into()));
    live.add_message(ChatMessage::new("user".into(), "unsigned".into()));
    let original = serde_json::to_vec(&live.messages).unwrap();
    assert_eq!(live.messages.len(), 2);
    live.append_admitted_input(signed("Alice", "one"));
    assert_eq!(serde_json::to_vec(&live.messages[..2]).unwrap(), original);
    assert!(author::is_notice(&live.messages[2]));
    assert_eq!(live.messages[3].content.content_text_only(), "one");
    let saved = serde_json::to_value(&live.messages).unwrap();
    let mut restored = ChatSession::new_with_trajectory(
        live.chat_id.clone(),
        parse_stored_messages(saved).unwrap(),
        live.thread.clone(),
        live.created_at.clone(),
        None,
        vec![],
        None,
    );
    restored.append_admitted_input(signed("Ben", "two"));
    restored.append_admitted_input(signed("Alice", "three"));
    assert_eq!(restored.messages.len(), 6);
    assert_eq!(
        serde_json::to_value(&restored.authors).unwrap(),
        json!([
            {"name":"Alice","id":"private-Alice"}, {"name":"Ben","id":"private-Ben"}
        ])
    );
    let ben_id = restored.messages[4].message_id.clone();
    assert_eq!(restored.remove_message(&ben_id), Some(4));
    assert_eq!(restored.authors.len(), 1);
    assert_eq!(restored.authors[0].name, "Alice");
    restored.truncate_messages(3);
    assert!(restored.authors.is_empty());
    restored.append_admitted_input(signed("Ben", "replacement"));
    assert_eq!(restored.messages.len(), 4);
    assert!(author::is_notice(&restored.messages[2]));
    assert_eq!(restored.messages[3].extra["author"]["name"], "Ben");
}

#[test]
fn projection_uses_first_text_part_and_never_rewrites_images_or_signatures() {
    let part = |kind: &str, data: &str| MultimodalElement {
        m_type: kind.into(),
        m_content: data.into(),
    };
    let image = part("image/png", "encoded-image");
    let mut message = signed("Alice", "");
    message.content = ChatContent::Multimodal(vec![
        image.clone(),
        part("text", "hello"),
        part("text", "later"),
    ]);
    project_author(&mut message);
    project_author(&mut message);
    assert_eq!(
        message.content,
        ChatContent::Multimodal(vec![
            image.clone(),
            part("text", "[Alice] hello"),
            part("text", "later")
        ])
    );
    let mut only_image = signed("Ben", "");
    only_image.content = ChatContent::Multimodal(vec![image.clone()]);
    project_author(&mut only_image);
    assert_eq!(
        only_image.content,
        ChatContent::Multimodal(vec![part("text", "[Ben] "), image])
    );
    let mut assistant = signed("ignored", "answer");
    assistant.role = "assistant".into();
    assistant.thinking_blocks = Some(vec![
        json!({"type":"thinking","signature":"opaque-signature","thinking":"text"}),
    ]);
    let mut unsigned = [
        assistant,
        ChatMessage::new("user".into(), "[literal] raw".into()),
    ];
    let bytes = serde_json::to_vec(&unsigned).unwrap();
    unsigned.iter_mut().for_each(project_author);
    assert_eq!(serde_json::to_vec(&unsigned).unwrap(), bytes);
}

#[tokio::test]
async fn adjacent_people_produce_stable_provider_bytes_without_sending_account_ids() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let id = "test/author-projection";
    let wire = WireFormat::AnthropicMessages;
    let model = ChatModelRecord {
        base: crate::caps::BaseModelRecord {
            id: id.into(),
            n_ctx: 32_000,
            wire_format: wire,
            ..Default::default()
        },
        ..Default::default()
    };
    let thread = ThreadParams {
        model: id.into(),
        ..Default::default()
    };
    let meta = ChatMeta {
        chat_id: "signed".into(),
        ..Default::default()
    };
    let settings = AdapterSettings {
        api_key: String::new(),
        auth_token: String::new(),
        endpoint: "https://example.invalid/v1/messages".into(),
        extra_headers: Default::default(),
        model_name: id.into(),
        supports_tools: false,
        supports_reasoning: false,
        reasoning_type: None,
        supports_temperature: true,
        supports_max_completion_tokens: false,
        eof_is_done: false,
        native_web_search_enabled: false,
        supports_cache_control: false,
    };
    let options = ChatPrepareOptions {
        prepend_system_prompt: false,
        allow_at_commands: false,
        allow_tool_prerun: false,
        append_only_history: true,
        ..Default::default()
    };
    let history = vec![signed("Alice", "hello"), signed("Ben", "world")];
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let ccx = AtCommandsContext::new_from_app(
            app.clone(),
            32_000,
            1,
            false,
            history.clone(),
            meta.chat_id.clone(),
            None,
            id.into(),
            None,
            None,
        )
        .await;
        let PrepareOutcome::Ready(prepared) = prepare_chat_passthrough_with_model(
            gcx.clone(),
            Arc::new(AMutex::new(ccx)),
            &HasTokenizerAndEot::new(None),
            history.clone(),
            &thread,
            id,
            &model,
            "agent",
            vec![],
            &meta,
            &mut SamplingParameters {
                max_new_tokens: 4096,
                ..Default::default()
            },
            &options,
        )
        .await
        .unwrap() else {
            panic!("expected a ready request")
        };
        let body = get_adapter(wire)
            .build_http(&prepared.llm_request, &settings)
            .unwrap()
            .body;
        let text = body.to_string();
        assert_eq!(text.matches("[Alice] hello").count(), 1);
        assert_eq!(text.matches("[Ben] world").count(), 1);
        assert!(!text.contains("private-") && !text.contains("at_ms"));
        bodies.push(text);
    }
    assert_eq!(bodies[0], bodies[1]);
}
