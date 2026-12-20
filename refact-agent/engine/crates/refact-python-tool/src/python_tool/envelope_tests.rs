use super::*;
use serde_json::json;

#[test]
fn structured_data_and_failed_tools() {
    let mut message = ChatMessage {
        role: "tool".into(),
        content: ChatContent::SimpleText("failed\ndetail".into()),
        tool_failed: Some(true),
        ..Default::default()
    };
    message
        .extra
        .insert("tool_output".into(), json!({"answer":42}));
    let result = build_envelope(&[message], &AtomicUsize::new(0));
    assert_eq!(result.envelope["ok"], false);
    assert_eq!(result.envelope["data"]["answer"], 42);
    assert_eq!(result.envelope["error"], "failed\ndetail");
}

#[test]
fn multibyte_text_is_preserved_before_transport() {
    let message = ChatMessage {
        role: "tool".into(),
        content: ChatContent::SimpleText("é".repeat(4000)),
        ..Default::default()
    };
    let result = build_envelope(&[message], &AtomicUsize::new(0));
    assert_eq!(result.envelope["truncated"], false);
    assert_eq!(result.envelope["text"], "é".repeat(4000));
}

#[test]
fn structured_data_and_files_are_preserved_before_transport() {
    let mut message = ChatMessage {
        role: "tool".into(),
        ..Default::default()
    };
    message
        .extra
        .insert("tool_output".into(), json!({"large":"x".repeat(5000)}));
    let files = ChatMessage {
        role: "context_file".into(),
        content: ChatContent::ContextFiles(vec![crate::call_validation::ContextFile {
            file_name: "x".into(),
            line1: 1,
            line2: 2,
            file_content: "large".repeat(400),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let result = build_envelope(&[message, files], &AtomicUsize::new(0));
    assert_eq!(result.envelope["truncated"], false);
    assert_eq!(result.envelope["data"]["large"], "x".repeat(5000));
    assert_eq!(result.envelope["files"][0]["content"], "large".repeat(400));
}

#[test]
fn diffs_and_images_are_collected() {
    let mut message = ChatMessage {
        role: "tool".into(),
        content: ChatContent::Multimodal(vec![MultimodalElement {
            m_type: "image/png".into(),
            m_content: "abc".into(),
        }]),
        ..Default::default()
    };
    message
        .extra
        .insert("privacy".into(), json!({"kind":"guarded"}));
    let diff = ChatMessage {
        role: "diff".into(),
        content: ChatContent::SimpleText(json!([{"file_name":"x"}]).to_string()),
        ..Default::default()
    };
    let capture = capture_envelope(std::slice::from_ref(&message));
    assert!(capture.images.is_empty());
    assert_eq!(capture.envelope["images_dropped"], 0);
    assert_eq!(
        capture.envelope["images"][0],
        json!({"image":"image/png","m_content":"abc","index":null})
    );
    let result = build_envelope(&[message, diff], &AtomicUsize::new(3));
    assert_eq!(result.images.len(), 1);
    assert_eq!(
        result.envelope["images"][0],
        json!({"image":"image/png", "index":3, "m_content":"abc"})
    );
    assert_eq!(result.envelope["diffs"][0]["file_name"], "x");
}

#[test]
fn failure_and_text_survive_non_json_diffs_and_context_notes_without_gui_content() {
    let mut hidden = ChatMessage {
        role: "plain_text".into(),
        content: ChatContent::SimpleText("private".into()),
        ..Default::default()
    };
    hidden.extra.insert("_ui_only".into(), json!(true));
    hidden.extra.insert("tool_output".into(), json!("private"));
    let note = ChatMessage {
        role: "context_file".into(),
        content: ChatContent::SimpleText("note".into()),
        ..Default::default()
    };
    let diff = ChatMessage {
        role: "diff".into(),
        content: ChatContent::SimpleText("edit refused".into()),
        tool_failed: Some(true),
        ..Default::default()
    };
    let built = build_envelope(&[hidden, note, diff], &AtomicUsize::new(0));
    assert_eq!(built.envelope["ok"], false);
    assert_eq!(built.envelope["error"], "note\n\nedit refused");
    assert_eq!(built.envelope["data"], Value::Null);
}

#[test]
fn data_is_read_from_diff_message_for_edit_tools() {
    let mut message = ChatMessage {
        role: "diff".into(),
        content: ChatContent::SimpleText("[]".into()),
        ..Default::default()
    };
    message
        .extra
        .insert("tool_output".into(), json!({"edited":true}));
    message.extra.insert(
        "edit_result".into(),
        json!({"version":1,"model_content":"Edit complete\ncontents"}),
    );
    let result = build_envelope(&[message], &AtomicUsize::new(0));
    assert_eq!(result.envelope["data"], json!({"edited":true}));
    assert_eq!(result.envelope["text"], "Edit complete\ncontents");
}

#[test]
fn image_forwarding_limits_do_not_cut_script_data() {
    let message = |count, bytes| ChatMessage {
        role: "tool".into(),
        content: ChatContent::Multimodal(vec![
            MultimodalElement {
                m_type: "image/png".into(),
                m_content: "a".repeat(bytes)
            };
            count
        ]),
        ..Default::default()
    };
    let index = AtomicUsize::new(0);
    let first = build_envelope(&[message(12, 8)], &index);
    assert_eq!(first.images.len(), 8);
    assert_eq!(first.envelope["images_dropped"], 4);
    assert_eq!(first.envelope["images"].as_array().unwrap().len(), 12);
    assert_eq!(
        first.envelope["images"][11],
        json!({"image":"image/png", "index":null, "m_content":"aaaaaaaa"})
    );
    let second = build_envelope(&[message(12, 8)], &index);
    assert_eq!(second.images.len(), 8);
    let third = build_envelope(&[message(1, 8)], &index);
    assert_eq!(third.images.len(), 0);
    assert_eq!(third.envelope["images"][0]["m_content"], "aaaaaaaa");
    let large = build_envelope(&[message(1, 8 * 1024 * 1024)], &AtomicUsize::new(0));
    assert_eq!(large.images.len(), 0);
    assert_eq!(large.envelope["images_dropped"], 1);
    assert_eq!(
        large.envelope["images"][0]["m_content"]
            .as_str()
            .unwrap()
            .len(),
        8 * 1024 * 1024
    );
}

#[test]
fn complete_diffs_reach_script_before_record_budget() {
    let message = ChatMessage {
        role: "diff".into(),
        content: ChatContent::SimpleText(json!([{"lines_add":"x".repeat(20000)}]).to_string()),
        ..Default::default()
    };
    let built = build_envelope(&[message], &AtomicUsize::new(0));
    assert_eq!(built.diffs[0]["lines_add"], "x".repeat(20000));
    assert_eq!(built.envelope["diffs"], json!(built.diffs));
}

#[test]
fn runtime_envelope_keys_match_catalog_tool_result() {
    let result = build_envelope(&[], &AtomicUsize::new(0));
    let catalog = crate::python_tool::catalog_binding::catalog(&[], false, 100000).description;
    let declared = catalog
        .lines()
        .find(|line| line.starts_with("# ToolResult = {"))
        .unwrap();
    let keys: Vec<_> = result.envelope.as_object().unwrap().keys().collect();
    for key in keys {
        assert!(
            declared.contains(&format!("{{{key}: ")) || declared.contains(&format!(", {key}: ")),
            "undeclared runtime field: {key}"
        );
    }
}
