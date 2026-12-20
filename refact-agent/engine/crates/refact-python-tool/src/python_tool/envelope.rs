use std::{
    collections::HashSet,
    io::{self, Write},
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::call_validation::{ChatContent, ChatMessage, ChatToolCall, MultimodalElement};
use serde_json::{json, Value};
use refact_chat_api::PythonChangedFile;

pub const GUI_NATIVE_RESULT_TOOLS: &[&str] = &[
    "subagent",
    "agent_message",
    "agent_list",
    "agents_overview",
    "agent_status",
    "agent_result",
    "agent_approval",
    "agent_lifecycle",
    "agent_mailbox",
    "agent_peer_grant",
    "agent_cancel",
    "team_seat",
    "team_role_grant",
    "spawn_agent",
    "spawn_ab",
    "spawn_agents_batch",
    "check_agents",
    "wait_agents",
    "restart_agent",
    "resume_agent",
    "pause_agent",
    "cancel_agent",
    "assign_agent",
    "merge_agent",
    "merge_ready_in_order",
    "pick_ab_winner",
    "task_broadcast",
    "agent_steer",
    "agent_ask_planner",
    "planner_reply",
    "agent_update",
    "agent_complete",
    "agent_fail",
    "agent_chat_summary",
    "task_overview",
    "task_questions_list",
    "task_start",
    "task_verify_card",
    "board_get",
    "board_create",
    "board_create_batch",
    "board_update",
    "board_move",
    "board_delete",
    "ready_cards",
    "board_claim",
    "board_discover",
    "finalize_card",
    "task_board_authority",
    "mark_done",
    "mark_done_batch",
    "mark_failed",
    "mark_failed_batch",
    "doc_create",
    "doc_update",
    "doc_append",
    "doc_delete",
    "doc_pin",
    "doc_history",
    "task_mem_save",
    "task_mem_get",
    "task_mem_search",
    "task_mem_inbox",
    "task_mem_pin",
    "task_mem_archive",
    "task_mem_unarchive",
    "task_mem_triage_done",
    "agent_pulse",
    "agent_diff",
    "doc_list",
    "doc_get",
    "knowledge",
    "create_knowledge",
    "search_trajectories",
    "get_trajectory_context",
    "search_pattern",
    "search_symbol_definition",
    "glob",
    "web_search",
    "web",
];

const GUI_NATIVE_CALL_MAX_BYTES: usize = 64 * 1024;
const GUI_NATIVE_ENVELOPE_MAX_BYTES: usize = 512 * 1024;

#[derive(serde::Serialize)]
struct NativeResult<'a> {
    tool_call_id: &'a str,
    name: &'a str,
    arguments: &'a str,
    content: &'a ChatContent,
    extra: Option<&'a serde_json::Map<String, Value>>,
    tool_failed: Option<bool>,
}

#[derive(Default)]
struct CappedNativeJson(Vec<u8>);

impl Write for CappedNativeJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > GUI_NATIVE_CALL_MAX_BYTES - self.0.len() {
            return Err(io::Error::other("native result exceeds its byte budget"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn can_capture_gui_native_result(call: &ChatToolCall, used_bytes: &AtomicUsize) -> bool {
    GUI_NATIVE_RESULT_TOOLS.contains(&call.function.name.as_str())
        && call.function.arguments.len() < GUI_NATIVE_CALL_MAX_BYTES
        && used_bytes.load(Ordering::Relaxed) < GUI_NATIVE_ENVELOPE_MAX_BYTES
}

pub(super) fn gui_native_result(
    call: &ChatToolCall,
    message: &ChatMessage,
    seq: u32,
    used_bytes: &AtomicUsize,
) -> Option<Value> {
    if !can_capture_gui_native_result(call, used_bytes)
        || message.role != "tool"
        || message.tool_call_id != call.id
    {
        return None;
    }
    let mut extra = std::borrow::Cow::Borrowed(&message.extra);
    if extra.contains_key("delivery_receipt") || extra.contains_key("delivery_receipts") {
        let correlate = |receipt: &mut Value| {
            if receipt.is_object() {
                receipt["seq"] = json!(seq);
                receipt["call_id"] = json!(call.id);
            }
        };
        if let Some(receipt) = extra.to_mut().get_mut("delivery_receipt") {
            correlate(receipt);
        }
        if let Some(cards) = extra
            .to_mut()
            .get_mut("delivery_receipts")
            .and_then(|receipts| receipts.get_mut("cards"))
            .and_then(Value::as_array_mut)
        {
            cards.iter_mut().for_each(correlate);
        }
    }
    let native = NativeResult {
        tool_call_id: &call.id,
        name: &call.function.name,
        arguments: &call.function.arguments,
        content: &message.content,
        extra: (!extra.is_empty()).then_some(extra.as_ref()),
        tool_failed: message.tool_failed,
    };
    let mut bytes = CappedNativeJson::default();
    serde_json::to_writer(&mut bytes, &native).ok()?;
    let size = bytes.0.len();
    used_bytes
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(size)
                .filter(|&n| n <= GUI_NATIVE_ENVELOPE_MAX_BYTES)
        })
        .ok()?;
    serde_json::from_slice(&bytes.0).ok()
}

const CHANGED_FILES_PER_CALL: usize = 256;
pub(crate) const CHANGED_FILES_PER_RUN: usize = 4096;

fn changed_file_headers(diffs: &[Value]) -> Vec<PythonChangedFile> {
    let mut seen = HashSet::new();
    let mut headers = Vec::new();
    for diff in diffs {
        let (Some(name), Some(action)) = (diff["file_name"].as_str(), diff["file_action"].as_str())
        else {
            continue;
        };
        let rename = diff["file_name_rename"].as_str();
        if seen.insert((name, action, rename)) {
            headers.push(PythonChangedFile {
                file_name: name.into(),
                file_action: action.into(),
                file_name_rename: rename.map(str::to_owned),
            });
            if headers.len() == CHANGED_FILES_PER_CALL {
                break;
            }
        }
    }
    headers
}

pub(super) fn retain_changed_files(
    mut files: Vec<PythonChangedFile>,
    used: &AtomicUsize,
) -> Vec<PythonChangedFile> {
    if files.is_empty() {
        return files;
    }
    let previous = used
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            Some(count.saturating_add(files.len()).min(CHANGED_FILES_PER_RUN))
        })
        .expect("changed files budget update always returns Some");
    files.truncate(CHANGED_FILES_PER_RUN.saturating_sub(previous));
    files
}

pub struct BuiltEnvelope {
    pub envelope: Value,
    pub images: Vec<MultimodalElement>,
    pub summary: String,
    pub diffs: Vec<Value>,
    pub changed_files: Vec<PythonChangedFile>,
}

pub fn preview(text: &str) -> String {
    text.chars().take(200).collect()
}

pub(super) fn reserve_image(part: &MultimodalElement, image_index: &AtomicUsize) -> Option<usize> {
    let encoded = part
        .m_content
        .split_once(',')
        .map_or(part.m_content.as_str(), |(_, data)| data);
    if encoded.len().saturating_mul(3) / 4 > 5 * 1024 * 1024 {
        return None;
    }
    image_index
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < 16).then_some(n + 1)
        })
        .ok()
}

pub fn build_envelope(messages: &[ChatMessage], image_index: &AtomicUsize) -> BuiltEnvelope {
    envelope(messages, Some(image_index))
}

pub(super) fn capture_envelope(messages: &[ChatMessage]) -> BuiltEnvelope {
    envelope(messages, None)
}

fn envelope(messages: &[ChatMessage], image_index: Option<&AtomicUsize>) -> BuiltEnvelope {
    let mut text = Vec::new();
    let mut files = Vec::new();
    let mut diffs = Vec::new();
    let mut images = Vec::new();
    let mut refs = Vec::new();
    let mut images_dropped = 0usize;
    let mut data = Value::Null;
    let mut ok = true;
    let mut have_data = false;
    for message in messages {
        if message.extra.get("_ui_only") == Some(&Value::Bool(true)) {
            continue;
        }
        if !have_data {
            if let Some(output) = message.extra.get("tool_output") {
                data = output.clone();
                have_data = true;
            }
        }
        if matches!(
            message.role.as_str(),
            "tool" | "diff" | "plain_text" | "context_file"
        ) {
            ok &= message.tool_failed != Some(true);
        }
        if let Some(edit) = message
            .extra
            .get("edit_result")
            .and_then(|v| v["model_content"].as_str())
        {
            text.push(edit.to_owned());
        } else if matches!(message.role.as_str(), "tool" | "plain_text")
            || (message.role == "context_file"
                && !matches!(message.content, ChatContent::ContextFiles(_)))
        {
            let content = message.content.content_text_only();
            if !content.is_empty() {
                text.push(content);
            }
        }
        if message.role == "diff" {
            let content = message.content.content_text_only();
            match serde_json::from_str::<Value>(&content) {
                Ok(Value::Array(chunks)) => diffs.extend(chunks),
                Ok(value) => diffs.push(value),
                Err(_) => text.push(content),
            }
        }
        match &message.content {
            ChatContent::ContextFiles(chunks) => files.extend(chunks.iter().map(|f| {
                json!({"path":f.file_name,"line1":f.line1,"line2":f.line2,"content":f.file_content})
            })),
            ChatContent::Multimodal(parts) => {
                for part in parts.iter().filter(|p| p.is_image()) {
                    let index = image_index
                        .filter(|_| images.len() < 8)
                        .and_then(|counter| reserve_image(part, counter));
                    if index.is_some() {
                        images.push(part.clone());
                    } else if image_index.is_some() {
                        images_dropped += 1;
                    }
                    refs.push(json!({"image":part.m_type,"index":index,"m_content":part.m_content}));
                }
            }
            _ => {}
        }
    }
    let changed_files = changed_file_headers(&diffs);
    let text = text.join("\n\n");
    let summary = preview(text.lines().next().unwrap_or_default());
    let envelope = json!({
        "ok":ok, "data":data, "text":text, "files":files, "diffs":diffs,
        "images":refs, "images_dropped":images_dropped,
        "error": if ok { Value::Null } else { json!(text) }, "truncated":false,
    });
    BuiltEnvelope {
        envelope,
        images,
        summary,
        diffs,
        changed_files,
    }
}

#[cfg(test)]
#[path = "envelope_tests.rs"]
mod tests;

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn gui_native_result_allowlist_matches_dedicated_card_contract() {
        let expected = "subagent agent_message agent_list agents_overview
            agent_status agent_result agent_approval agent_lifecycle agent_mailbox
            agent_peer_grant agent_cancel team_seat team_role_grant
            spawn_agent spawn_ab spawn_agents_batch check_agents wait_agents
            restart_agent resume_agent pause_agent cancel_agent assign_agent merge_agent
            merge_ready_in_order pick_ab_winner task_broadcast agent_steer agent_ask_planner
            planner_reply agent_update agent_complete agent_fail agent_chat_summary task_overview
            task_questions_list task_start task_verify_card board_get board_create board_create_batch
            board_update board_move board_delete ready_cards board_claim board_discover finalize_card
            task_board_authority mark_done mark_done_batch mark_failed mark_failed_batch doc_create
            doc_update doc_append doc_delete doc_pin doc_history task_mem_save task_mem_get
            task_mem_search task_mem_inbox task_mem_pin task_mem_archive task_mem_unarchive
            task_mem_triage_done agent_pulse agent_diff doc_list doc_get knowledge create_knowledge
            search_trajectories get_trajectory_context search_pattern search_symbol_definition glob
            web_search web";
        assert!(GUI_NATIVE_RESULT_TOOLS
            .iter()
            .copied()
            .eq(expected.split_whitespace()));
    }

    #[test]
    fn nested_changed_files_are_deduped_and_capped_without_losing_diffs() {
        let chunk = |i| json!({"file_name":format!("a/{i}"), "file_action":"edit", "file_name_rename":null, "lines_add":"x".repeat(1000)});
        let mut diffs = vec![
            chunk(0),
            chunk(0),
            json!({"file_name":"a/0","file_action":"rename","file_name_rename":"b/0"}),
        ];
        diffs.extend((1..280).map(chunk));
        let built = build_envelope(
            &[ChatMessage {
                role: "diff".into(),
                content: ChatContent::SimpleText(json!(diffs).to_string()),
                ..Default::default()
            }],
            &AtomicUsize::new(0),
        );
        assert_eq!(built.diffs, diffs);
        assert_eq!(built.envelope["diffs"], json!(diffs));
        assert!(built.envelope.get("changed_files").is_none());
        assert_eq!(built.changed_files.len(), 256);
        assert_eq!(built.changed_files[0].file_name, "a/0");
        assert_eq!(built.changed_files[1].file_action, "rename");
        assert_eq!(
            built.changed_files[1].file_name_rename.as_deref(),
            Some("b/0")
        );
        assert_eq!(built.changed_files[2].file_name, "a/1");
        assert_eq!(built.changed_files[255].file_name, "a/254");
        let used = AtomicUsize::new(7);
        for _ in 0..15 {
            assert_eq!(
                retain_changed_files(built.changed_files.clone(), &used).len(),
                256
            );
        }
        assert_eq!(
            retain_changed_files(built.changed_files.clone(), &used).len(),
            249
        );
        assert!(retain_changed_files(built.changed_files, &used).is_empty());
        assert_eq!(used.load(Ordering::Relaxed), 4096);
    }

    #[test]
    fn literal_old_cut_markers_are_content_not_truncation_signals() {
        let file = |content: &str| ChatMessage {
            role: "context_file".into(),
            content: ChatContent::ContextFiles(vec![crate::call_validation::ContextFile {
                file_name: "a.rs".into(),
                line1: 1,
                line2: 2,
                file_content: content.into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let tool = |text: &str| ChatMessage {
            role: "tool".into(),
            content: ChatContent::SimpleText(text.into()),
            ..Default::default()
        };
        let cut = "fn a() {}\n\n... (truncated: showing 1 of 9 lines, 10 of 90 tokens to fit the token budget; raise pp_max_per_file_budget_tokens in settings)";
        let skipped = "done\n\n📎 `b.rs` already in context (message #3, via `cat`). Skipping to save tokens.";
        let built = build_envelope(&[tool(skipped), file(cut)], &AtomicUsize::new(0));
        assert_eq!(built.envelope["truncated"], false);
        assert_eq!(built.envelope["text"], skipped);
        assert_eq!(built.envelope["files"][0]["content"], cut);
    }

    #[test]
    fn large_list_data_within_the_cap_is_kept_whole() {
        let mut message = ChatMessage {
            role: "tool".into(),
            content: ChatContent::SimpleText("t".repeat(1024 * 1024)),
            ..Default::default()
        };
        let items: Vec<Value> = (0..50_000).map(|i| json!({"i": i})).collect();
        message
            .extra
            .insert("tool_output".into(), json!({"items": items}));
        let built = build_envelope(&[message], &AtomicUsize::new(0));
        assert_eq!(built.envelope["truncated"], false);
        assert_eq!(
            built.envelope["data"]["items"].as_array().unwrap().len(),
            50_000
        );
        assert_eq!(built.envelope["text"].as_str().unwrap().len(), 1024 * 1024);
    }
}
