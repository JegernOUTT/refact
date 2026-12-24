use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;

use super::workspace::{artifact_path_checked, PythonWorkspace};
use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};

fn structure(value: &Value, depth: usize) -> Value {
    match value {
        Value::Array(items) => json!({
            "items": items.len(),
            "first": items.first().filter(|_| depth < 3).map(|v| structure(v, depth + 1)),
        }),
        Value::Object(fields) => {
            let keys = fields
                .iter()
                .take(12)
                .map(|(key, val)| {
                    let field = if depth < 2 {
                        structure(val, depth + 1)
                    } else {
                        json!(val_type(val))
                    };
                    (key.chars().take(64).collect(), field)
                })
                .collect::<serde_json::Map<String, Value>>();
            json!({"count":fields.len(), "fields":keys})
        }
        Value::String(s) => json!({"text_bytes":s.len()}),
        v => json!(val_type(v)),
    }
}

fn val_type(val: &Value) -> &'static str {
    match val {
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
    }
}

pub async fn store_json(
    workspace: &PythonWorkspace,
    kind: &str,
    payload: &Value,
) -> Result<Value, String> {
    let bytes = serde_json::to_vec_pretty(payload).map_err(|e| e.to_string())?;
    let shape = structure(payload, 0);
    store_bytes(workspace, kind, "json", bytes, shape).await
}

pub async fn store_bytes(
    workspace: &PythonWorkspace,
    kind: &str,
    format: &str,
    bytes: Vec<u8>,
    shape: Value,
) -> Result<Value, String> {
    workspace.ensure_dirs().await?;
    let root = workspace.artifacts_dir();
    let len = bytes.len();
    let hash = hex::encode(Sha256::digest(&bytes));
    let ext = match format {
        "json" | "txt" | "jsonl" => format,
        _ => "bin",
    };
    let name = format!("result-{hash}.{ext}");
    let path = root.join(&name);
    artifact_path_checked(&root, &path).await?;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&root)?;
        tmp.write_all(&bytes)?;
        tmp.flush()?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("Cannot store complete {kind} result: {e}"))?;
    Ok(json!({
        "uri":format!("refact://artifact/{}/{}",workspace.chat_id(),name),
        "path":name, "kind":kind, "format":format, "bytes":len, "sha256":hash,
        "structure":shape,
    }))
}

fn output(message: &ChatMessage) -> bool {
    matches!(
        message.role.as_str(),
        "tool" | "context_file" | "plain_text" | "diff"
    ) && message.extra.get("_ui_only") != Some(&Value::Bool(true))
        && message.preserve != Some(true)
        && !message.extra.contains_key("result_references")
        && !message.extra.contains_key("result_artifact")
        // Why something is missing has to be read, not looked up.
        && !message.extra.contains_key("error_info")
}

fn payload_bytes(message: &ChatMessage) -> usize {
    if let Some(text) = message
        .extra
        .get("edit_result")
        .and_then(|e| e.get("model_content"))
        .and_then(Value::as_str)
    {
        return text.len();
    }
    match &message.content {
        ChatContent::SimpleText(text) => text.len(),
        ChatContent::ContextFiles(files) => files
            .iter()
            .map(|f| f.file_name.len() + f.file_content.len())
            .sum(),
        ChatContent::Multimodal(parts) => parts.iter().map(|p| p.m_content.len()).sum(),
    }
}

pub(crate) fn over_budget(messages: &[ChatMessage], budget_tokens: usize) -> bool {
    messages
        .iter()
        .filter(|m| output(m))
        .map(payload_bytes)
        .sum::<usize>()
        > budget_tokens.saturating_mul(4)
}

pub(crate) async fn deliver(
    app: &AppState,
    chat: &str,
    model: &str,
    messages: &mut [ChatMessage],
    budget_tokens: usize,
) -> Result<(), String> {
    if !over_budget(messages, budget_tokens) {
        return Ok(());
    }
    crate::privacy::filename_filter::check_messages(&app.gcx, messages, model)
        .map_err(String::from)?;
    let paths = crate::privacy::filename_filter::diff_paths(messages.iter().filter(|m| output(m)));
    crate::privacy::filename_filter::check_paths(
        &app.gcx,
        &crate::privacy::records::provider_destination(model),
        paths.iter().map(std::path::PathBuf::as_path),
    )
    .map_err(String::from)?;
    let workspace = PythonWorkspace::for_chat(app, chat).await?;
    publish(&workspace, messages).await
}

pub(crate) fn omit_heaviest_output(messages: &mut [ChatMessage]) -> bool {
    const OMITTED: &str = "[Output omitted after provider context limit]";
    let Some(message) = messages
        .iter_mut()
        .skip_while(|m| !crate::chat::prepare::is_preamble_conversation_start(m))
        .filter(|m| output(m) && matches!(m.role.as_str(), "context_file" | "tool" | "diff"))
        .max_by_key(|m| payload_bytes(m))
    else {
        return false;
    };
    if payload_bytes(message) <= OMITTED.len() {
        return false;
    }
    replace_content(message, OMITTED.into());
    true
}

fn replace_content(message: &mut ChatMessage, text: String) {
    crate::file_activity::withdraw_reads(message);
    if message.role == "diff" || message.extra.contains_key("edit_result") {
        message.extra.insert(
            "edit_result".into(),
            json!({"version":1,"model_content":text}),
        );
    } else {
        message.content = ChatContent::SimpleText(text);
    }
}

// Python renders the whole run into a single text part, optionally followed by
// images. Decide once, after hooks and output filters, before the job can land.
async fn deliver_python(
    app: &AppState,
    chat: &str,
    model: &str,
    message: &mut ChatMessage,
) -> Result<(), String> {
    let max = refact_work_core::CoordinationSettings::PYTHON_INLINE_CHARS;
    let limit = message.extra["python"]["result_chars_max"]
        .as_u64()
        .map_or(max, |n| n.min(max as u64) as usize);
    crate::privacy::filename_filter::check_messages(&app.gcx, std::slice::from_ref(message), model)
        .map_err(String::from)?;
    let text = match &mut message.content {
        ChatContent::SimpleText(text) => text,
        ChatContent::Multimodal(parts) => {
            let Some(part) = parts.first_mut().filter(|part| part.is_text()) else {
                return Ok(());
            };
            &mut part.m_content
        }
        ChatContent::ContextFiles(_) => return Ok(()),
    };
    if text.len() <= limit {
        return Ok(());
    }
    let chars = text.chars().count();
    if chars <= limit {
        return Ok(());
    }
    let workspace = PythonWorkspace::for_chat(app, chat).await?;
    let preview = refact_core::string_utils::redact_sensitive(text);
    let manifest = store_bytes(
        &workspace,
        "python",
        "txt",
        std::mem::take(text).into_bytes(),
        json!({"chars": chars}),
    )
    .await?;
    let name = manifest["path"]
        .as_str()
        .ok_or("Missing Python artifact path")?;
    let notice = format!(
        "\n\n[Python output truncated ({chars} characters). Full output: {}\nRead in chunks with read(ARTIFACTS_DIR + '/{name}', byte_offset=0, byte_count=4096)]",
        manifest["uri"].as_str().unwrap_or_default()
    );
    let preview_limit = limit.saturating_sub(notice.chars().count()).min(4096);
    let mut receipt = super::render::cut(&preview, preview_limit);
    receipt.push_str(&notice);
    *text = receipt;
    message.extra.insert("result_artifact".into(), manifest);
    Ok(())
}

pub(crate) async fn deliver_tools(
    app: &AppState,
    chat: &str,
    model: &str,
    messages: &mut [ChatMessage],
    budget: usize,
) {
    for message in messages
        .iter_mut()
        .filter(|m| output(m) && m.extra.contains_key("python"))
    {
        if let Err(error) = deliver_python(app, chat, model, message).await {
            replace_content(message, format!("Python output unavailable: {error}. Execution may already have changed state; do not replay."));
            message.tool_failed = Some(true);
        }
    }
    if let Err(error) = deliver(app, chat, model, messages, budget).await {
        for message in messages.iter_mut().filter(|m| output(m)) {
            replace_content(message, format!("Tool output unavailable: {error}. Execution may already have changed state; do not replay."));
            message.tool_failed = Some(true);
        }
    }
}

pub(crate) async fn project_attachments(
    app: &AppState,
    chat: &str,
    model: &str,
    messages: &mut Vec<ChatMessage>,
    n_ctx: usize,
) -> Result<(), String> {
    let budget = (n_ctx / 2).min(crate::runtime_settings::current().pp_max_tool_budget_tokens);
    if !over_budget(messages, budget) {
        return Ok(());
    }
    crate::privacy::filename_filter::redact_chat_context(&app.gcx, messages, model)
        .map_err(String::from)?;
    deliver(app, chat, model, messages, budget).await
}

pub(crate) async fn publish(
    workspace: &PythonWorkspace,
    messages: &mut [ChatMessage],
) -> Result<(), String> {
    let records = messages.iter().filter(|m| output(m)).map(|m| {
        json!({"role":m.role, "call_id":m.tool_call_id, "failed":m.tool_failed, "content":m.content, "edit":m.extra.get("edit_result")})
    }).collect();
    let sources: std::collections::BTreeSet<_> = messages
        .iter()
        .filter(|m| output(m))
        .flat_map(|m| crate::privacy::filename_filter::context_file_paths(std::slice::from_ref(m)))
        .map(std::path::Path::to_owned)
        .chain(crate::privacy::filename_filter::diff_paths(
            messages.iter().filter(|m| output(m)),
        ))
        .collect();
    let manifest = store_json(workspace, "model_output", &Value::Array(records)).await?;
    for (index, message) in messages.iter_mut().filter(|m| output(m)).enumerate() {
        let status = if message.tool_failed == Some(true) {
            "failed"
        } else {
            "complete"
        };
        let receipt = if index == 0 {
            format!("Full output saved ({status}, record 0). Read the JSON array in Python via ARTIFACTS_DIR / manifest['path'].\n{manifest}")
        } else {
            format!(
                "Full output saved ({status}, record {index}): {}",
                manifest["uri"].as_str().unwrap_or_default()
            )
        };
        replace_content(message, receipt);
        if !sources.is_empty() {
            message
                .extra
                .insert("result_sources".into(), json!(sources));
        }
        message
            .extra
            .insert("result_artifact".into(), manifest.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::ContextFile;

    fn workspace(dir: &std::path::Path) -> PythonWorkspace {
        PythonWorkspace::from_trajectory(&dir.join("session.json"), "session", dir.join("key"))
    }

    #[tokio::test]
    async fn python_limit_counts_characters_and_keeps_images_and_failure_status() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let chat = "python-test";
        let at_limit = "🦀".repeat(64_000);
        let mut message = ChatMessage::new("tool".into(), at_limit.clone());
        message
            .extra
            .insert("python".into(), json!({"status":"failed"}));
        message.tool_failed = Some(true);
        let deliver = async |message: &mut ChatMessage| {
            deliver_tools(&app, chat, "model", std::slice::from_mut(message), 131_072).await;
        };
        deliver(&mut message).await;
        assert_eq!(message.content.content_text_only(), at_limit);
        assert!(!message.extra.contains_key("result_artifact"));

        let full = format!("{at_limit}!");
        let image = crate::call_validation::MultimodalElement {
            m_type: "image/png".into(),
            m_content: "YWJj".into(),
        };
        message.content = ChatContent::Multimodal(vec![
            crate::call_validation::MultimodalElement {
                m_type: "text".into(),
                m_content: full.clone(),
            },
            image.clone(),
        ]);
        deliver(&mut message).await;
        let ChatContent::Multimodal(parts) = &message.content else {
            panic!("lost Python image")
        };
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].m_content, image.m_content);
        assert_eq!(message.tool_failed, Some(true));
        let manifest = &message.extra["result_artifact"];
        assert_eq!(manifest["structure"]["chars"], 64_001);
        assert_eq!(manifest["bytes"], full.len());
        assert_eq!(
            manifest["sha256"],
            hex::encode(Sha256::digest(full.as_bytes()))
        );
        assert!(parts[0]
            .m_content
            .contains(manifest["uri"].as_str().unwrap()));
        assert!(parts[0].m_content.chars().count() < 64_000);
        let saved = serde_json::to_value(&message).unwrap();
        deliver(&mut message).await;
        assert_eq!(serde_json::to_value(&message).unwrap(), saved);
    }

    #[tokio::test]
    async fn failed_python_artifact_write_withholds_body_and_does_not_claim_success() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let workspace = PythonWorkspace::for_chat(&app, "python-test")
            .await
            .unwrap();
        std::fs::create_dir_all(workspace.dir()).unwrap();
        std::fs::write(workspace.artifacts_dir(), "occupied").unwrap();
        let mut message = ChatMessage::new("tool".into(), "private body".repeat(6000));
        message
            .extra
            .insert("python".into(), json!({"status":"completed"}));
        deliver_tools(
            &app,
            "python-test",
            "model",
            std::slice::from_mut(&mut message),
            131_072,
        )
        .await;
        let text = message.content.content_text_only();
        assert_eq!(message.tool_failed, Some(true));
        assert!(text.starts_with("Python output unavailable"));
        assert!(!text.contains("private body"));
        assert!(!message.extra.contains_key("result_artifact"));
    }

    #[tokio::test]
    async fn the_reason_why_something_is_missing_stays_next_to_a_stored_attachment() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let mut reason = ChatMessage::new("plain_text".into(), "`@file gone.rs`: no file".into());
        let info = json!({"title": "Not everything in the message could be attached"});
        reason.extra.insert("error_info".into(), info);
        let page = ChatMessage::new("plain_text".into(), "a".repeat(5_000));
        let mut messages = vec![page, reason.clone()];
        project_attachments(&app, "python-test", "model", &mut messages, 2_000)
            .await
            .unwrap();
        assert!(messages[0].extra.contains_key("result_artifact"));
        assert_eq!(json!(messages[1]), json!(reason));
    }

    #[tokio::test]
    async fn complete_aggregate_roundtrips_with_call_ids_failure_and_source_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace(dir.path());
        let body = format!("first{}middle{}end", "🦀".repeat(2500), "a".repeat(5000));
        let mut messages = vec![
            ChatMessage {
                role: "tool".into(),
                tool_call_id: "failed".into(),
                tool_failed: Some(true),
                content: ChatContent::SimpleText(body.clone()),
                ..Default::default()
            },
            ChatMessage {
                role: "context_file".into(),
                tool_call_id: "files".into(),
                content: ChatContent::ContextFiles(vec![ContextFile {
                    file_name: "example.rs".into(),
                    line1: 19,
                    line2: 19,
                    file_content: body.clone(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        ];
        assert!(!over_budget(&messages[..1], 4_000));
        assert!(!over_budget(&messages[1..], 4_000));
        assert!(over_budget(&messages, 4_000));
        publish(&workspace, &mut messages).await.unwrap();
        assert_eq!(messages[0].tool_failed, Some(true));
        assert_eq!(messages[0].tool_call_id, "failed");
        assert_eq!(messages[1].tool_call_id, "files");
        let manifest = &messages[0].extra["result_artifact"];
        assert_eq!(manifest["structure"]["items"], 2);
        let uri = manifest["uri"].as_str().unwrap();
        assert!(uri.starts_with("refact://artifact/session/"));
        assert!(messages
            .iter()
            .all(|m| m.content.content_text_only().contains(uri)));
        let bytes = tokio::fs::read(
            workspace
                .artifacts_dir()
                .join(manifest["path"].as_str().unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(manifest["bytes"], bytes.len());
        assert_eq!(manifest["sha256"], hex::encode(Sha256::digest(&bytes)));
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result[0]["failed"], true);
        assert_eq!(result[0]["content"], body);
        assert_eq!(result[1]["content"][0]["line1"], 19);
        assert_eq!(result[1]["content"][0]["file_content"], body);
        assert!(!over_budget(&messages, 1));
    }

    #[tokio::test]
    async fn compacted_rename_and_unrelated_result_keep_separate_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace(dir.path());
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let before = dir.path().join("before.txt");
        let after = dir.path().join("after.txt");
        let diff = crate::call_validation::DiffChunk {
            file_name: before.to_string_lossy().into_owned(),
            file_name_rename: Some(after.to_string_lossy().into_owned()),
            file_action: "rename".into(),
            ..Default::default()
        };
        let mut messages = vec![
            ChatMessage::new("diff".into(), serde_json::to_string(&[diff]).unwrap()),
            ChatMessage::new("tool".into(), "another result".into()),
        ];
        publish(&workspace, &mut messages[..1]).await.unwrap();
        publish(&workspace, &mut messages).await.unwrap();
        assert!(!messages[1].extra.contains_key("result_sources"));
        let denied = messages[0].extra["result_artifact"]["uri"]
            .as_str()
            .unwrap();
        let allowed = messages[1].extra["result_artifact"]["uri"]
            .as_str()
            .unwrap();
        let notes = crate::chat::context_rebuild::result_references(&messages);
        for name in ["before.txt", "after.txt"] {
            let mut next = crate::chat::context_rebuild::result_references(&notes);
            gcx.privacy_policy_load.write().unwrap().policy =
                std::sync::Arc::new(refact_privacy::PrivacyPolicy {
                    enabled: Some(true),
                    blocked: vec![format!("**/{name}")],
                    ..Default::default()
                });
            crate::privacy::publish_test_filename_inputs(&gcx);
            crate::privacy::filename_filter::redact_chat_context(&gcx, &mut next, "test/model")
                .unwrap();
            let wire = serde_json::to_string(&next).unwrap();
            assert!(!wire.contains(denied), "{name} still shared");
            assert!(wire.contains(allowed));
        }
    }

    #[tokio::test]
    async fn failed_publish_does_not_issue_a_success_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace(dir.path());
        std::fs::create_dir_all(workspace.dir()).unwrap();
        std::fs::write(workspace.artifacts_dir(), b"occupied").unwrap();
        let mut msgs = [ChatMessage::new("tool".into(), "before".into())];
        assert!(publish(&workspace, &mut msgs).await.is_err());
        assert_eq!(msgs[0].content.content_text_only(), "before");
        assert!(!msgs[0].extra.contains_key("result_artifact"));
        assert_eq!(
            std::fs::read(workspace.artifacts_dir()).unwrap(),
            b"occupied"
        );
    }
}
