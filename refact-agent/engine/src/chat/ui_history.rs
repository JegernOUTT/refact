use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::Arc;

use axum::extract::{rejection::QueryRejection, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_chat_api::{ChatEvent, ChatMessage};
use crate::call_validation::{ChatUsage, MeteringUsd};
use refact_core::active_context::{active_context_mutable_start, ActiveContextError};
use refact_core::string_utils::{bounded_redaction_window, redact_sensitive};
use refact_runtime_api::event_bus::MAX_RECORD_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Map, Value};
use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::event_bus_core::is_visible;
use crate::files_correction::get_unscoped_project_dirs;
use crate::daemon_auth::authorize;

use super::types::ChatSession;

const WINDOW_ROWS: usize = 256;
const LARGE_HISTORY_BYTES: usize = 1024 * 1024;
const RECENT_HISTORY_ROWS: usize = 32;
const OLD_TOOL_ROW_BYTES: usize = 16 * 1024;
const PAGE_BYTES: usize = LIVE_PAYLOAD_BYTES;
const SUMMARY_FIELD_BYTES: usize = 1024;
const PYTHON_SUMMARY_BYTES: usize = 10 * 1024;
const PYTHON_PREVIEW_BYTES: usize = 256;
const PYTHON_SUMMARY_CALLS: usize = 3;
const PYTHON_CALL_HEADER_BYTES: usize = 512;
const PYTHON_DIALOG_SCAN_CALLS: usize = 200;
const PYTHON_NATIVE_INPUT_BYTES: usize = 64 * 1024;
const DIALOG_TEXT_BYTES: usize = 768;
const MESSAGE_ID_BYTES: usize = 1024;
const LIVE_PAYLOAD_BYTES: usize = MAX_RECORD_BYTES - 2048;
const CHECKPOINT_METADATA_BYTES: usize = 1024 * 1024;
const MIN_CHECKPOINT_HISTORY_BYTES: usize = 64 * 1024;

struct Remaining(usize);

impl Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WriteZero,
                "chat history wire budget exceeded",
            )
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn wire_size(value: &impl Serialize, limit: usize) -> Option<usize> {
    let mut budget = Remaining(limit);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(limit - budget.0)
}

fn bounded_message(message: &ChatMessage, limit: usize) -> (usize, Cow<'_, ChatMessage>) {
    if message.message_id.len() <= MESSAGE_ID_BYTES {
        if let Some(size) = wire_size(message, limit) {
            return (size, Cow::Borrowed(message));
        }
    }
    let (size, summary) = summarize_message(message);
    (size, Cow::Owned(summary))
}

fn wire_text_prefix(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    while wire_size(&&text[..end], bytes + 2).is_none() {
        end -= 1;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    &text[..end]
}

fn dialog_text_preview(text: &str) -> Option<String> {
    let (window, omitted) = bounded_redaction_window(text, 4 * 1024);
    let safe = redact_sensitive(window);
    let prefix = wire_text_prefix(&safe, DIALOG_TEXT_BYTES - '…'.len_utf8());
    if prefix.trim().is_empty() {
        return None;
    }
    let mut text = prefix.to_owned();
    if omitted || prefix.len() < safe.len() {
        text.push('…');
    }
    Some(text)
}

// Preserve identity and refusal fields verbatim, or omit the projection. In
// particular, never trim a call ID or drop a mismatching receipt destination.
fn dialog_fields(source: &Map<String, Value>, keys: &[&str]) -> Option<Map<String, Value>> {
    let mut projected = Map::new();
    for &key in keys {
        if let Some(value) = source.get(key) {
            wire_size(value, SUMMARY_FIELD_BYTES)?;
            projected.insert(key.into(), value.clone());
        }
    }
    Some(projected)
}

fn correlated_receipt(receipt: &Value, call: &Value) -> bool {
    // The GUI compares JSON numbers, so a malformed duplicate written as 1.0
    // must still make a receipt written as 1 ambiguous.
    call["seq"]
        .as_f64()
        .is_some_and(|seq| receipt["seq"].as_f64() == Some(seq))
        && call["call_id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty() && receipt["call_id"].as_str() == Some(id))
}

fn native_dialog_summary(call: &Value) -> Option<Value> {
    let tool = call["tool"].as_str()?;
    let (identity_keys, body_key): (&[&str], Option<&str>) = match tool {
        "subagent" => (&["action"], Some("task")),
        "agent_message" => (&["to", "expects_reply", "reply_to"], Some("text")),
        "agent_result" => (&["agent_id"], None),
        _ => return None,
    };
    let native = call.get("native")?.as_object()?;
    let failed = native.get("tool_failed")?;
    if native.get("name")?.as_str()? != tool
        || native.get("tool_call_id")?.as_str()? != call["call_id"].as_str()?
        || !(failed.is_null() || failed.as_bool() == Some(false))
    {
        return None;
    }
    let arguments = native.get("arguments")?.as_str()?;
    if arguments.len() > PYTHON_NATIVE_INPUT_BYTES {
        return None;
    }
    let arguments: Value = serde_json::from_str(arguments).ok()?;
    let mut args = dialog_fields(arguments.as_object()?, identity_keys)?;
    let extra = native.get("extra")?;
    if (!extra.is_null() && !extra.is_object()) || extra.get("delivery_receipts").is_some() {
        return None;
    }
    let content = native.get("content")?.as_str()?;
    let (content, projected_extra) = if let Some(body_key) = body_key {
        let receipt = extra.get("delivery_receipt")?;
        if receipt["kind"].as_str()? != tool || !correlated_receipt(receipt, call) {
            return None;
        }
        let mut projected_extra = if tool == "subagent" {
            if arguments["action"] == "preview" || extra["preview"] == true {
                return None;
            }
            dialog_fields(
                extra.as_object()?,
                &[
                    "background_agent_id",
                    "background_agent_parent_chat_id",
                    "background_agent_kind",
                    "background_agent_status",
                    "child_chat_id",
                    "preview",
                ],
            )?
        } else {
            Map::new()
        };
        projected_extra.insert(
            "delivery_receipt".into(),
            Value::Object(dialog_fields(
                receipt.as_object()?,
                &[
                    "call_id",
                    "seq",
                    "kind",
                    "outcome",
                    "route",
                    "to",
                    "question_id",
                    "accepted",
                    "delivery_id",
                    "followup_stored",
                    "ttl_secs",
                ],
            )?),
        );
        let body = dialog_text_preview(arguments.get(body_key)?.as_str()?)?;
        args.insert(body_key.into(), Value::String(body));
        (String::new(), projected_extra)
    } else {
        // agent_result has no receipt; its dedicated native response is already
        // the GUI's result evidence. Keep its intact metadata header and a body
        // preview, never script stdout or an arbitrary tool's output.
        if extra.get("delivery_receipt").is_some() || content.len() > PYTHON_NATIVE_INPUT_BYTES {
            return None;
        }
        let (header, body) = content.split_once("\n\n")?;
        if !header.starts_with("# Agent Result: ") {
            return None;
        }
        wire_size(&header, SUMMARY_FIELD_BYTES)?;
        let agent_id = args.get("agent_id")?.as_str()?.trim();
        if agent_id.is_empty()
            || header
                .lines()
                .find_map(|line| line.strip_prefix("- Agent ID: "))
                .map(str::trim)
                != Some(agent_id)
        {
            return None;
        }
        // Keep the GUI's identity/status evidence intact, or defer this result.
        if redact_sensitive(header) != header {
            return None;
        }
        let body = dialog_text_preview(body)?;
        (format!("{header}\n\n{body}"), Map::new())
    };
    Some(json!({
        "tool_call_id": call["call_id"], "name": tool,
        "arguments": Value::Object(args).to_string(), "content": content,
        "extra": projected_extra, "tool_failed": failed,
    }))
}

fn outer_mail_summary(call: &Value, receipts: &[Value]) -> Option<Value> {
    let mut matched = receipts
        .iter()
        .filter(|receipt| correlated_receipt(receipt, call));
    let receipt = matched.next()?;
    if matched.next().is_some() || receipt["kind"] != "chat_mail" {
        return None;
    }
    match (call["tool"].as_str()?, receipt["mail_kind"].as_str()?) {
        ("engine.chats.mail", "assignment" | "request" | "note")
        | ("engine.chats.reply", "reply")
        | ("engine.chats.withdraw", "withdrawn")
        | ("engine.chats.goal_control", "branch") => {}
        _ => return None,
    }
    let mut projection = dialog_fields(
        receipt.as_object()?,
        &[
            "call_id",
            "seq",
            "kind",
            "mail_kind",
            "outcome",
            "delivery_id",
            "route",
            "to",
        ],
    )?;
    let text = dialog_text_preview(receipt.get("text")?.as_str()?)?;
    projection.insert("text".into(), Value::String(text));
    Some(Value::Object(projection))
}

fn python_call_summary(value: &Value) -> Option<Value> {
    let mut summary = serde_json::Map::new();
    for field in [
        "seq",
        "call_id",
        "tool",
        "status",
        "started_at_ms",
        "duration_ms",
        "approval",
    ] {
        let value = value.get(field)?;
        wire_size(value, 128)?;
        summary.insert(field.into(), value.clone());
    }
    for field in ["line", "col", "model", "tokens_in", "tokens_out"] {
        if let Some(value) = value
            .get(field)
            .filter(|value| wire_size(value, 128).is_some())
        {
            summary.insert(field.into(), value.clone());
        }
    }
    summary.insert("args_preview".into(), Value::String(String::new()));
    summary.insert("summary".into(), Value::String(String::new()));
    summary.insert("diffs".into(), Value::Array(Vec::new()));
    let summary = Value::Object(summary);
    wire_size(&summary, PYTHON_CALL_HEADER_BYTES)?;
    Some(summary)
}

fn python_mail_receipts(extra: &Map<String, Value>) -> &[Value] {
    match (
        extra.get("delivery_receipt"),
        extra.get("delivery_receipts"),
    ) {
        (Some(one), None) => std::slice::from_ref(one),
        (None, Some(Value::Array(many))) if many.len() <= PYTHON_DIALOG_SCAN_CALLS => many,
        _ => &[],
    }
}

// Return only the receipts for selected calls; their bytes share the run budget.
fn python_run_summary(extra: &Map<String, Value>) -> Option<(Value, Vec<Value>)> {
    let source = extra.get("python")?.as_object()?;
    if source.get("schema")?.as_u64()? != 1 {
        return None;
    }
    let mut summary = serde_json::Map::new();
    for field in [
        "schema",
        "status",
        "background",
        "started_at_ms",
        "finished_at_ms",
        "calls_total",
        "stdout_bytes",
        "result_bytes",
        "read_only",
        "result_truncated",
    ] {
        if let Some(value) = source
            .get(field)
            .filter(|value| wire_size(value, 64).is_some())
        {
            summary.insert(field.into(), value.clone());
        }
    }
    for field in [
        "run_id",
        "run_dir",
        "workspace_dir",
        "description",
        "code_preview",
    ] {
        if let Some(value) = source
            .get(field)
            .filter(|value| wire_size(value, SUMMARY_FIELD_BYTES).is_some())
        {
            summary.insert(field.into(), value.clone());
        }
    }
    for field in ["stdout_preview", "result_preview"] {
        let text = source.get(field)?.as_str().unwrap_or_default();
        summary.insert(
            field.into(),
            json!(wire_text_prefix(text, PYTHON_PREVIEW_BYTES)),
        );
    }
    for field in ["files_read", "files_written", "artifacts"] {
        summary.insert(field.into(), Value::Array(Vec::new()));
    }
    let state = source.get("state")?.as_object()?;
    summary.insert(
        "state".into(),
        json!({
            "restored": state.get("restored")?.as_bool()?,
            "persisted": state.get("persisted")?.as_bool()?,
            "bytes": state.get("bytes")?.as_u64()?,
            "reset_reason": state.get("reset_reason").and_then(Value::as_str)
                .map(|text| crate::python_tool::render::cut(text, 128)),
        }),
    );
    let error = source.get("error")?;
    let error = if error.is_null() {
        Value::Null
    } else {
        json!({
            "type": crate::python_tool::render::cut(error.get("type")?.as_str()?, 32),
            "message": crate::python_tool::render::cut(error.get("message")?.as_str()?, 128),
            "traceback": "",
        })
    };
    summary.insert("error".into(), error);

    let records = source.get("calls")?.as_array()?;
    let mail = python_mail_receipts(extra);
    let mut calls = Vec::new();
    let mut receipts = Vec::new();
    // Keep the existing three slots. Prefer visible dialogs to generic headers;
    // reserve room for all three base calls, their enclosing keys and separators.
    let mut remaining = PYTHON_SUMMARY_BYTES
        .saturating_sub(wire_size(&summary, PYTHON_SUMMARY_BYTES)?)
        .saturating_sub(PYTHON_SUMMARY_CALLS * (PYTHON_CALL_HEADER_BYTES + 1) + 80);
    for (index, call) in records.iter().enumerate().take(PYTHON_DIALOG_SCAN_CALLS) {
        if call["status"] != "ok"
            || matches!(call["approval"].as_str(), Some("denied" | "cancelled"))
        {
            continue;
        }
        let Some(mut header) = python_call_summary(call) else {
            continue;
        };
        let outer = call["tool"]
            .as_str()
            .is_some_and(|tool| tool.starts_with("engine.chats."));
        let projection = if outer {
            outer_mail_summary(call, mail)
        } else {
            native_dialog_summary(call)
        };
        let Some(projection) = projection else {
            continue;
        };
        let Some(size) = wire_size(&projection, remaining.saturating_sub(16)) else {
            continue;
        };
        remaining -= size + 16;
        if outer {
            receipts.push(projection);
        } else {
            header["native"] = projection;
        }
        calls.push((index, header));
        if calls.len() == PYTHON_SUMMARY_CALLS {
            break;
        }
    }
    for (index, call) in records.iter().enumerate().take(PYTHON_SUMMARY_CALLS) {
        if calls.len() == PYTHON_SUMMARY_CALLS {
            break;
        }
        if !calls.iter().any(|(existing, _)| *existing == index) {
            if let Some(header) = python_call_summary(call) {
                calls.push((index, header));
            }
        }
    }
    calls.sort_unstable_by_key(|(index, _)| *index);
    summary.insert(
        "calls_truncated".into(),
        json!(
            source
                .get("calls_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || records.len() > calls.len()
                || source
                    .get("calls_total")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > calls.len() as u64
        ),
    );
    summary.insert(
        "calls".into(),
        Value::Array(calls.into_iter().map(|(_, call)| call).collect()),
    );
    let summary = Value::Object(summary);
    wire_size(&summary, PYTHON_SUMMARY_BYTES)?;
    Some((summary, receipts))
}

fn summarize_message(message: &ChatMessage) -> (usize, ChatMessage) {
    if message.message_id.len() > MESSAGE_ID_BYTES
        || message.role.len() > PAGE_BYTES
        || message.tool_call_id.len() > PAGE_BYTES
    {
        return deferred_history_row();
    }
    let mut summary = ChatMessage {
        message_id: message.message_id.clone(),
        role: message.role.clone(),
        tool_call_id: message.tool_call_id.clone(),
        tool_failed: message.tool_failed,
        finish_reason: message
            .finish_reason
            .as_ref()
            .filter(|s| s.len() <= 128)
            .cloned(),
        summarized_range: message.summarized_range,
        usage: message.usage.clone(),
        ..Default::default()
    };
    summary
        .extra
        .insert("deferred_output".into(), Value::Bool(true));
    for field in [
        "tool_job_result",
        "delivery",
        "_ui_only",
        "goal_completion",
        "author",
        "client_message_id",
    ] {
        if let Some(value) = message.extra.get(field) {
            if wire_size(value, SUMMARY_FIELD_BYTES).is_some() {
                summary.extra.insert(field.into(), value.clone());
            }
        }
    }
    if message.role == "tool" {
        if let Some((python, mut receipts)) = python_run_summary(&message.extra) {
            summary.extra.insert("python".into(), python);
            if receipts.len() == 1 {
                summary
                    .extra
                    .insert("delivery_receipt".into(), receipts.pop().unwrap());
            } else if !receipts.is_empty() {
                summary
                    .extra
                    .insert("delivery_receipts".into(), Value::Array(receipts));
            }
        }
    }
    if matches!(message.role.as_str(), "event" | "user") {
        if let Some(route) = message
            .extra
            .get("route")
            .filter(|route| wire_size(route, SUMMARY_FIELD_BYTES).is_some())
        {
            summary.extra.insert("route".into(), route.clone());
        }
    } else if message.role == "assistant" {
        if let Some(receipt) = message.extra.get("delivery_receipt").filter(|receipt| {
            receipt["kind"] == "subagent_finished"
                && receipt["outcome"] == "recorded"
                && receipt["route"]["kind"] == "subagent_finished"
                && wire_size(receipt, SUMMARY_FIELD_BYTES).is_some()
        }) {
            summary
                .extra
                .insert("delivery_receipt".into(), receipt.clone());
        }
    }
    if let Some(calls) = &message.tool_calls {
        summary.tool_calls = Some(
            calls
                .iter()
                .take(32)
                .map(|call| refact_core::chat_types::ChatToolCall {
                    id: call.id.clone(),
                    index: call.index,
                    function: refact_core::chat_types::ChatToolFunction {
                        name: call.function.name.clone(),
                        arguments: "{}".into(),
                    },
                    tool_type: call.tool_type.clone(),
                    extra_content: None,
                    started_at_ms: call.started_at_ms,
                    completed_at_ms: call.completed_at_ms,
                })
                .collect(),
        );
        if wire_size(&summary, PAGE_BYTES).is_none() {
            summary.tool_calls = None;
        }
    }
    match wire_size(&summary, PAGE_BYTES) {
        Some(size) => (size, summary),
        None => deferred_history_row(),
    }
}

fn deferred_history_row() -> (usize, ChatMessage) {
    let mut row = ChatMessage::new("plain_text".into(), String::new());
    row.extra
        .insert("deferred_history_row".into(), Value::Bool(true));
    (
        wire_size(&row, PAGE_BYTES).expect("placeholder fits history window"),
        row,
    )
}

fn old_history_end(messages: &[ChatMessage]) -> usize {
    if messages.len() > WINDOW_ROWS || wire_size(&messages, LARGE_HISTORY_BYTES).is_none() {
        messages.len().saturating_sub(RECENT_HISTORY_ROWS)
    } else {
        0
    }
}

fn collect_window<'a>(
    end: usize,
    messages: &'a [ChatMessage],
    draft: Option<&'a ChatMessage>,
    limit: usize,
    old_end: usize,
) -> (usize, Vec<Cow<'a, ChatMessage>>) {
    collect_window_with(
        end,
        messages,
        draft,
        limit,
        old_end,
        |message, limit| wire_size(message, limit).map(|size| (size, Cow::Borrowed(message))),
        |message| {
            let (size, summary) = summarize_message(message);
            (size, Cow::Owned(summary))
        },
    )
}

fn collect_window_with<'a, Row>(
    end: usize,
    messages: &'a [ChatMessage],
    draft: Option<&'a ChatMessage>,
    limit: usize,
    old_end: usize,
    full_row: impl Fn(&'a ChatMessage, usize) -> Option<(usize, Row)>,
    summary: impl Fn(&'a ChatMessage) -> (usize, Row),
) -> (usize, Vec<Row>) {
    let row = |index: usize| {
        if index == messages.len() {
            draft.unwrap()
        } else {
            &messages[index]
        }
    };
    let mut remaining = limit;
    let mut window = Vec::new();
    let mut start = end;
    while start > 0 && window.len() < WINDOW_ROWS {
        let mut first = start - 1;
        if row(first).role == "tool" {
            while first > 0 && row(first - 1).role == "tool" {
                first -= 1;
            }
            if first > 0
                && row(first - 1).role == "assistant"
                && row(first - 1).tool_calls.is_some()
            {
                first -= 1;
            }
        }
        if !window.is_empty() && window.len() + start - first > WINDOW_ROWS {
            break;
        }
        let collect_group = |compact: bool| {
            let mut budget = remaining;
            let mut group = Vec::new();
            for index in (first..start).rev() {
                let message = row(index);
                let row_limit = if index < old_end && message.role == "tool" {
                    limit.min(OLD_TOOL_ROW_BYTES + 1)
                } else {
                    limit
                };
                let full = if !compact && message.message_id.len() <= MESSAGE_ID_BYTES {
                    full_row(message, row_limit.saturating_sub(1))
                } else {
                    None
                };
                let (size, projected) = full.unwrap_or_else(|| summary(message));
                let Some(next) = budget.checked_sub(size + 1) else {
                    return (budget, group, false);
                };
                budget = next;
                group.push((size, projected));
            }
            (budget, group, true)
        };
        let (budget, mut group, complete) = collect_group(false);
        if complete {
            remaining = budget;
            window.extend(group.drain(..).map(|(_, message)| message));
        } else if window.is_empty() {
            let (mut budget, mut compact_group, complete) = collect_group(true);
            for (index, (summary_size, summary)) in
                (first..start).rev().zip(compact_group.iter_mut())
            {
                let message = row(index);
                if message.message_id.len() > MESSAGE_ID_BYTES
                    || (index < old_end && message.role == "tool")
                {
                    continue;
                }
                if let Some((size, full)) = full_row(message, budget + *summary_size) {
                    *summary = full;
                    budget = budget + *summary_size - size;
                } else {
                    break;
                }
            }
            remaining = budget;
            window.extend(compact_group.drain(..).map(|(_, message)| message));
            if !complete {
                break;
            }
        } else {
            break;
        }
        start = first;
    }
    window.reverse();
    (end - window.len(), window)
}

#[derive(Serialize)]
struct Cursor<'a> {
    start: usize,
    revision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_before: Option<ChatUsage>,
}

struct BoundedRow {
    remaining: Remaining,
    bytes: Vec<u8>,
}

impl Write for BoundedRow {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining.write(bytes)?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn archive_message(message: &ChatMessage) -> Cow<'_, ChatMessage> {
    let blocks = message.thinking_blocks.as_deref().unwrap_or_default();
    let has_replay_data =
        |block: &Value| block["type"] == "reasoning" && block.get("encrypted_content").is_some();
    if message.role != "assistant" || !blocks.iter().any(has_replay_data) {
        return Cow::Borrowed(message);
    }

    let mut row = message.clone();
    for block in row.thinking_blocks.iter_mut().flatten() {
        if block["type"] != "reasoning" {
            continue;
        }
        if let Some(fields) = block.as_object_mut() {
            fields.shift_remove("encrypted_content");
        }
    }
    Cow::Owned(row)
}

fn encode_row(message: &ChatMessage, limit: usize) -> Option<(usize, Box<RawValue>)> {
    let mut row = BoundedRow {
        remaining: Remaining(limit),
        bytes: Vec::new(),
    };
    serde_json::to_writer(&mut row, &archive_message(message)).ok()?;
    let size = row.bytes.len();
    let text = String::from_utf8(row.bytes).ok()?;
    Some((size, RawValue::from_string(text).ok()?))
}

#[derive(Serialize)]
struct Page {
    start: usize,
    revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_before: Option<ChatUsage>,
    messages: Vec<Box<RawValue>>,
}

fn encode_page_rows(
    before: usize,
    prefix: &[ChatMessage],
    old_end: usize,
) -> (usize, Vec<Box<RawValue>>) {
    collect_window_with(
        before,
        prefix,
        None,
        PAGE_BYTES,
        old_end,
        encode_row,
        |message| {
            let (size, summary) = summarize_message(message);
            let row = serde_json::value::to_raw_value(&summary)
                .expect("measured history summary serializes");
            (size, row)
        },
    )
}

/// Clients total usage over loaded rows, so they need the usage of rows outside the window.
fn usage_before(messages: &[ChatMessage]) -> Option<ChatUsage> {
    let mut total: Option<ChatUsage> = None;
    for usage in messages
        .iter()
        .filter(|m| m.role == "assistant")
        .filter_map(|m| m.usage.as_ref())
    {
        let total = total.get_or_insert_with(ChatUsage::default);
        total.prompt_tokens = total.prompt_tokens.saturating_add(usage.prompt_tokens);
        total.completion_tokens = total
            .completion_tokens
            .saturating_add(usage.completion_tokens);
        total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
        if let Some(value) = usage.cache_creation_tokens {
            let field = total.cache_creation_tokens.get_or_insert(0);
            *field = field.saturating_add(value);
        }
        if let Some(value) = usage.cache_read_tokens {
            let field = total.cache_read_tokens.get_or_insert(0);
            *field = field.saturating_add(value);
        }
        if let Some(cost) = &usage.metering_usd {
            let sum = total.metering_usd.get_or_insert_with(MeteringUsd::default);
            sum.prompt_usd += cost.prompt_usd;
            sum.generated_usd += cost.generated_usd;
            sum.total_usd += cost.total_usd;
            if let Some(value) = cost.cache_read_usd {
                *sum.cache_read_usd.get_or_insert(0.0) += value;
            }
            if let Some(value) = cost.cache_creation_usd {
                *sum.cache_creation_usd.get_or_insert(0.0) += value;
            }
        }
    }
    total
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    before: usize,
    revision: String,
}

#[derive(Deserialize)]
pub struct HistoryMessageQuery {
    index: usize,
    revision: String,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Change {
    pub index: Option<usize>,
    pub structural: bool,
}

pub(super) fn same_row(old: &ChatMessage, new: &ChatMessage) -> bool {
    // The comparison is for runner mirrors, which resend the whole prefix. Do not
    // serialize every matching multi-megabyte tool result just to detect appends.
    old.message_id == new.message_id
        && old.role == new.role
        && old.content == new.content
        && old.reasoning_content == new.reasoning_content
        && old.tool_call_id == new.tool_call_id
        && old.tool_failed == new.tool_failed
        && old.extra == new.extra
        && old.summarized_range == new.summarized_range
        && old.finish_reason == new.finish_reason
        && old.thinking_blocks == new.thinking_blocks
        && old.citations == new.citations
        && old.server_content_blocks == new.server_content_blocks
        && old.preserve == new.preserve
        && old.summarization_tier == new.summarization_tier
        && old.summarized_token_estimate == new.summarized_token_estimate
        && serde_json::to_value(&old.tool_calls).ok() == serde_json::to_value(&new.tool_calls).ok()
        && serde_json::to_value(&old.usage).ok() == serde_json::to_value(&new.usage).ok()
}

fn context_rebuild_reason(messages: &[ChatMessage]) -> Option<&'static str> {
    match active_context_mutable_start(messages) {
        Ok(_) => None,
        Err(ActiveContextError::NeedsExplicitRebuild) => Some("legacy_rebuild_required"),
        Err(ActiveContextError::UnsupportedVersion(_)) => Some("unsupported_schema_version"),
        Err(_) => Some("malformed_payload"),
    }
}

pub(super) fn event_payload(
    session: &ChatSession,
    seq: u64,
    source: &mut ChatEvent,
    change: Change,
) -> serde_json::Result<Value> {
    let truncated = matches!(source, ChatEvent::MessagesTruncated { .. });
    let live_message_event = matches!(
        source,
        ChatEvent::MessageAdded { .. }
            | ChatEvent::MessageUpdated { .. }
            | ChatEvent::MessageRemoved { .. }
            | ChatEvent::StreamStarted { .. }
            | ChatEvent::StreamDelta { .. }
            | ChatEvent::StreamFinished { .. }
    );
    let mut payload = match source {
        ChatEvent::Snapshot {
            ..
        } => return project_checkpoint(session, seq, source),
        ChatEvent::MessageAdded {
            message,
            index,
        } => {
            let (_, message) = bounded_message(message, LIVE_PAYLOAD_BYTES - SUMMARY_FIELD_BYTES);
            if message.extra.get("deferred_history_row") == Some(&Value::Bool(true)) {
                return checkpoint(session, seq);
            }
            let mut payload = json!({
                "chat_id": session.chat_id, "seq": seq.to_string(), "type": "message_added",
                "message": null, "index": *index,
            });
            payload["message"] = serde_json::to_value(message)?;
            payload
        }
        ChatEvent::MessageUpdated {
            message_id,
            message,
        } => {
            let (_, message) = bounded_message(message, LIVE_PAYLOAD_BYTES - 2 * MESSAGE_ID_BYTES);
            if message_id.len() > MESSAGE_ID_BYTES
                || message.extra.get("deferred_history_row") == Some(&Value::Bool(true))
            {
                return checkpoint(session, seq);
            }
            let mut payload = json!({
                "chat_id": session.chat_id, "seq": seq.to_string(), "type": "message_updated",
                "message_id": message_id, "message": null,
            });
            payload["message"] = serde_json::to_value(message)?;
            payload
        }
        ChatEvent::MessageRemoved {
            message_id,
        }
        | ChatEvent::StreamStarted {
            message_id,
        }
        | ChatEvent::StreamDelta {
            message_id, ..
        }
        | ChatEvent::StreamFinished {
            message_id, ..
        } if message_id.len() > MESSAGE_ID_BYTES => return checkpoint(session, seq),
        event => serialize_event(session, seq, event)?,
    };
    if change.structural {
        payload["history_revision"] = json!(session.ui_history_revision);
        payload["context_rebuild_reason"] = json!(context_rebuild_reason(&session.messages));
    }
    if let Some(index) = change.index {
        payload["index"] = json!(index);
    }
    if truncated {
        if let Some(usage) = usage_before(&session.messages) {
            payload["usage_before"] = json!(usage);
        }
    }
    if live_message_event && wire_size(&payload, LIVE_PAYLOAD_BYTES).is_none() {
        return checkpoint(session, seq);
    }
    Ok(payload)
}

#[derive(Serialize)]
struct Event<'a> {
    chat_id: &'a str,
    seq: String,
    #[serde(flatten)]
    event: &'a ChatEvent,
}

fn serialize_event(
    session: &ChatSession,
    seq: u64,
    event: &ChatEvent,
) -> serde_json::Result<Value> {
    serde_json::to_value(Event {
        chat_id: &session.chat_id,
        seq: seq.to_string(),
        event,
    })
}

pub(super) fn checkpoint(session: &ChatSession, seq: u64) -> serde_json::Result<Value> {
    project_checkpoint(session, seq, &mut session.snapshot_without_messages())
}

fn project_checkpoint(
    session: &ChatSession,
    seq: u64,
    snapshot: &mut ChatEvent,
) -> serde_json::Result<Value> {
    let draft = session.visible_history_draft();
    let end = session.messages.len() + usize::from(draft.is_some());
    let ChatEvent::Snapshot {
        messages: rows,
        background_agents,
        ..
    } = snapshot
    else {
        unreachable!("checkpoint projection requires a snapshot event");
    };
    let original = std::mem::take(rows);
    let agents = std::mem::take(background_agents);
    let projected = serialize_event(session, seq, snapshot);
    let ChatEvent::Snapshot {
        messages: rows,
        background_agents,
        ..
    } = snapshot
    else {
        unreachable!("checkpoint projection requires a snapshot event");
    };
    *rows = original;
    *background_agents = agents;
    let mut payload = projected?;
    payload["history"] = json!(Cursor {
        start: end,
        revision: &session.ui_history_revision,
        usage_before: usage_before(&session.messages),
    });
    payload["context_rebuild_reason"] = json!(context_rebuild_reason(&session.messages));
    let Some(base_size) = wire_size(&payload, CHECKPOINT_METADATA_BYTES) else {
        return Err(serde_json::Error::io(io::Error::new(
            io::ErrorKind::InvalidData,
            "chat checkpoint metadata exceeds wire budget",
        )));
    };
    let mut agent_budget = CHECKPOINT_METADATA_BYTES - base_size;
    let mut inline_agents = Vec::new();
    for agent in background_agents {
        let Some(limit) = agent_budget.checked_sub(1) else {
            break;
        };
        let Some(size) = wire_size(agent, limit) else {
            continue;
        };
        agent_budget -= size + 1;
        inline_agents.push(agent);
    }
    payload["background_agents"] = serde_json::to_value(inline_agents)?;
    // Checkpoints may span event-bus records; keep history bounded independently of large rosters.
    let metadata_size = CHECKPOINT_METADATA_BYTES - agent_budget;
    let history_budget = LIVE_PAYLOAD_BYTES
        .saturating_sub(metadata_size)
        .max(MIN_CHECKPOINT_HISTORY_BYTES);
    let (start, messages) = collect_window(end, &session.messages, draft, history_budget, 0);
    payload["history"] = json!(Cursor {
        start,
        revision: &session.ui_history_revision,
        usage_before: usage_before(&session.messages[..start.min(session.messages.len())]),
    });
    payload["messages"] = serde_json::to_value(messages)?;
    Ok(payload)
}

async fn visible_session(
    app: &AppState,
    headers: &HeaderMap,
    chat_id: &str,
) -> Result<tokio::sync::OwnedMutexGuard<ChatSession>, Response> {
    authorize(app, headers).map_err(|err| no_store(err.into_response()))?;
    let session: Arc<Mutex<ChatSession>> = app
        .gcx
        .chat_sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or_else(not_found)?;
    let roots = get_unscoped_project_dirs(app.gcx.clone()).await;
    let live = session.clone().lock_owned().await;
    let sessions = app
        .gcx
        .chat_sessions
        .try_read()
        .map_err(|_| no_store(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    if !is_visible(&live, &roots)
        || !sessions
            .get(chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
    {
        return Err(not_found());
    }
    Ok(live)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn not_found() -> Response {
    no_store(StatusCode::NOT_FOUND.into_response())
}

pub async fn get_history(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    Query(query): Query<HistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let live = match visible_session(&app, &headers, &chat_id).await {
        Ok(live) => live,
        Err(response) => return response,
    };
    if query.revision != live.ui_history_revision {
        return no_store(StatusCode::CONFLICT.into_response());
    }
    let Some(prefix) = live.messages.get(..query.before) else {
        return no_store(StatusCode::BAD_REQUEST.into_response());
    };
    let (start, messages) = encode_page_rows(query.before, prefix, old_history_end(&live.messages));
    let usage_before = usage_before(&prefix[..start]);
    let revision = live.ui_history_revision.clone();
    drop(live);
    no_store(
        Json(Page {
            start,
            revision,
            usage_before,
            messages,
        })
        .into_response(),
    )
}

pub async fn get_history_message(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    query: Result<Query<HistoryMessageQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let live = match visible_session(&app, &headers, &chat_id).await {
        Ok(live) => live,
        Err(response) => return response,
    };
    let Query(query) = match query {
        Ok(query) => query,
        Err(err) => return no_store(err.into_response()),
    };
    if query.revision != live.ui_history_revision {
        return no_store(StatusCode::CONFLICT.into_response());
    }
    let message = if query.index == live.messages.len() {
        live.visible_history_draft()
    } else {
        live.messages.get(query.index)
    }
    .cloned();
    drop(live);
    match message {
        Some(message) => no_store(Json(message).into_response()),
        None => not_found(),
    }
}

pub async fn get_message(
    State(app): State<AppState>,
    Path((chat_id, message_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let live = match visible_session(&app, &headers, &chat_id).await {
        Ok(live) => live,
        Err(response) => return response,
    };
    let message = live
        .messages
        .iter()
        .rfind(|message| message.message_id == message_id)
        .or_else(|| {
            live.visible_history_draft()
                .filter(|draft| draft.message_id == message_id)
        })
        .cloned();
    drop(live);
    match message {
        Some(message) => no_store(Json(message).into_response()),
        None => not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, Router};
    use tower::ServiceExt;

    async fn get(router: &Router, path: &str, authorized: bool) -> (StatusCode, Value) {
        let mut request = Request::builder().uri(path);
        if authorized {
            request = request.header(header::AUTHORIZATION, "Bearer fixture-token");
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[test]
    fn window_borrows_full_rows_and_owns_summaries_without_changing_wire_data() {
        let small = ChatMessage::new("user".into(), "hello \"world\"".into());
        let large = ChatMessage::new("tool".into(), "x".repeat(OLD_TOOL_ROW_BYTES * 2));
        let messages = vec![small, large];
        let (start, window) = collect_window(2, &messages, None, PAGE_BYTES, 2);
        assert_eq!(start, 0);
        assert!(matches!(&window[0], Cow::Borrowed(_)));
        assert!(matches!(&window[1], Cow::Owned(_)));
        assert_eq!(
            serde_json::to_value(&window[0]).unwrap(),
            serde_json::to_value(&messages[0]).unwrap()
        );
        let (summary_size, summary) = summarize_message(&messages[1]);
        assert_eq!(
            serde_json::to_value(&window[1]).unwrap(),
            serde_json::to_value(&summary).unwrap()
        );
        assert_eq!(summary_size, wire_size(&window[1], PAGE_BYTES).unwrap());
    }

    #[test]
    fn encoded_page_reuses_exact_bounded_rows() {
        let messages = vec![
            ChatMessage::new("user".into(), "quotes \" and unicode Ω\n".into()),
            ChatMessage::new("tool".into(), "\n".repeat(OLD_TOOL_ROW_BYTES)),
        ];
        let (start, raw) = encode_page_rows(2, &messages, 2);
        let (plain_start, plain) = collect_window(2, &messages, None, PAGE_BYTES, 2);
        assert_eq!(start, 0);
        assert_eq!(start, plain_start);
        assert_eq!(
            serde_json::to_vec(&raw).unwrap(),
            serde_json::to_vec(&plain).unwrap()
        );
        assert!(
            serde_json::from_str::<Value>(raw[1].get()).unwrap()["deferred_output"]
                .as_bool()
                .unwrap()
        );
        let full_size = wire_size(&messages[0], PAGE_BYTES).unwrap();
        assert!(encode_row(&messages[0], full_size - 1).is_none());
        assert_eq!(encode_row(&messages[0], full_size).unwrap().0, full_size);
    }

    #[test]
    fn archive_fits_tool_pairs_without_charging_for_encrypted_reasoning() {
        let mut messages = Vec::new();
        let encrypted = "z".repeat(64 * 1024);
        let summary = json!([{"type": "summary_text", "text": "Checking results"}]);
        let signed = json!({
            "type": "thinking", "thinking": "Keep this", "signature": "sig=",
            "encrypted_content": "not a Responses reasoning block",
        });
        for i in 0..16 {
            let id = format!("call-{i}");
            let mut reply = ChatMessage::new("assistant".into(), String::new());
            reply.thinking_blocks = Some(vec![
                signed.clone(),
                json!({
                    "type": "reasoning", "id": i.to_string(),
                    "summary": summary, "encrypted_content": encrypted,
                }),
            ]);
            reply.tool_calls = Some(
                serde_json::from_value(json!([{
                    "id": id, "type": "function",
                    "function": {"name": "search", "arguments": "{}"},
                }]))
                .unwrap(),
            );
            let mut result = ChatMessage::new("tool".into(), format!("result {i}"));
            result.tool_call_id = id;
            messages.extend([reply, result]);
        }

        let (start, rows) = encode_page_rows(messages.len(), &messages, messages.len());
        assert_eq!(start, 0);
        assert_eq!(rows.len(), messages.len());
        assert!(wire_size(&rows, PAGE_BYTES).is_some());
        for (i, pair) in rows.chunks_exact(2).enumerate() {
            let reply: Value = serde_json::from_str(pair[0].get()).unwrap();
            let result: Value = serde_json::from_str(pair[1].get()).unwrap();
            let id = format!("call-{i}");
            assert_eq!(reply["tool_calls"][0]["id"], id);
            assert_eq!(result["tool_call_id"], id);
            assert_eq!(result["content"], format!("result {i}"));
            assert_eq!(reply["thinking_blocks"][0], signed);
            let reasoning = &reply["thinking_blocks"][1];
            assert_eq!(reasoning["summary"], summary);
            assert_eq!(reasoning["id"], i.to_string());
            assert!(reasoning.get("encrypted_content").is_none());
            let original = messages[i * 2].thinking_blocks.as_ref().unwrap();
            assert_eq!(original[1]["encrypted_content"], encrypted);
        }
    }

    #[test]
    fn archive_preserves_unrelated_payloads_and_bounds_visible_data() {
        let mut message = ChatMessage::new("tool".into(), "tool output".into());
        message.thinking_blocks = Some(vec![json!({
            "type": "reasoning", "encrypted_content": "not an assistant message",
        })]);
        let (_, row) = encode_row(&message, PAGE_BYTES).unwrap();
        assert_eq!(row.get(), serde_json::to_string(&message).unwrap());

        message.role = "assistant".into();
        message.reasoning_content = Some("x".repeat(PAGE_BYTES));
        assert!(encode_row(&message, PAGE_BYTES).is_none());
    }

    #[test]
    fn deferred_rows_keep_usage() {
        let mut reply = ChatMessage::new("assistant".into(), "x".repeat(PAGE_BYTES));
        reply.message_id = "large-reply".into();
        reply.usage = Some(ChatUsage {
            prompt_tokens: 7,
            completion_tokens: 3,
            total_tokens: 1_010,
            cache_read_tokens: Some(1_000),
            ..Default::default()
        });
        let (_, row) = bounded_message(&reply, PAGE_BYTES - 1);
        assert_eq!(row.extra.get("deferred_output"), Some(&Value::Bool(true)));
        assert_eq!(json!(row.usage), json!(reply.usage));
    }

    #[tokio::test]
    async fn checkpoints_and_pages_carry_usage_before_their_window() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("fixture-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route("/chats/:chat_id/history", axum::routing::get(get_history))
            .with_state(app);
        let root = crate::test_paths::tempdir();
        let root_path = root.path().to_path_buf();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut chat = ChatSession::new("chat".into());
        chat.work_project_root = Some(root_path);
        let usage = |i: usize| ChatUsage {
            prompt_tokens: i,
            completion_tokens: 2,
            total_tokens: i + 1_002,
            cache_read_tokens: Some(1_000),
            cache_creation_tokens: (i % 4 == 3).then_some(10),
            metering_usd: (i % 4 == 1).then(|| MeteringUsd {
                prompt_usd: 0.5,
                generated_usd: 0.25,
                cache_read_usd: Some(0.125),
                total_usd: 0.875,
                ..Default::default()
            }),
        };
        for i in 0..(WINDOW_ROWS * 2 + 5) {
            let role = if i % 2 == 1 { "assistant" } else { "user" };
            let mut message = ChatMessage::new(role.into(), format!("message {i}"));
            message.message_id = format!("row-{i}");
            message.usage = Some(usage(i));
            chat.add_message(message);
        }
        let expected = |end: usize| {
            let rows: Vec<_> = (1..end).step_by(2).collect();
            if rows.is_empty() {
                return Value::Null;
            }
            let priced = rows.iter().filter(|i| *i % 4 == 1).count() as f64;
            let mut usage = json!({
                "prompt_tokens": rows.iter().sum::<usize>(),
                "completion_tokens": 2 * rows.len(),
                "total_tokens": rows.iter().map(|i| i + 1_002).sum::<usize>(),
                "cache_read_input_tokens": 1_000 * rows.len(),
                "metering_usd": {
                    "prompt_usd": 0.5 * priced,
                    "generated_usd": 0.25 * priced,
                    "cache_read_usd": 0.125 * priced,
                    "total_usd": 0.875 * priced,
                },
            });
            let created = rows.iter().filter(|i| *i % 4 == 3).count();
            if created > 0 {
                usage["cache_creation_input_tokens"] = json!(10 * created);
            }
            usage
        };
        let snapshot = chat.ui_checkpoint().unwrap();
        let revision = snapshot["history"]["revision"].as_str().unwrap().to_owned();
        let mut before = snapshot["history"]["start"].as_u64().unwrap() as usize;
        assert_eq!(before, WINDOW_ROWS + 5);
        assert_eq!(snapshot["history"]["usage_before"], expected(before));
        gcx.chat_sessions
            .write()
            .await
            .insert("chat".into(), Arc::new(Mutex::new(chat)));
        while before > 0 {
            let (status, page) = get(
                &router,
                &format!("/chats/chat/history?before={before}&revision={revision}"),
                true,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let start = page["start"].as_u64().unwrap() as usize;
            assert!(start < before);
            assert_eq!(
                page.get("usage_before").cloned().unwrap_or(Value::Null),
                expected(start)
            );
            before = start;
        }
        let session = gcx.chat_sessions.read().await.get("chat").cloned().unwrap();
        let mut live = session.lock().await;
        let mut stream = live.subscribe_ui_thread();
        live.truncate_messages(41);
        let truncated = std::iter::from_fn(|| stream.try_recv().ok())
            .find(|event| event["type"] == "messages_truncated")
            .unwrap();
        assert_eq!(truncated["usage_before"], expected(41));
    }

    #[tokio::test]
    async fn pages_are_contiguous_and_detail_requires_visible_authorized_session() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("fixture-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route("/chats/:chat_id/history", axum::routing::get(get_history))
            .route(
                "/chats/:chat_id/messages/:message_id",
                axum::routing::get(get_message),
            )
            .with_state(app);
        let root = crate::test_paths::tempdir();
        let root_path = root.path().to_path_buf();
        let outside = crate::test_paths::tempdir();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut chat = ChatSession::new("chat".into());
        chat.work_project_root = Some(root_path.clone());
        let giant_user = "ordinary user content\n".repeat(20_000);
        let tool_output = "tool output\n".repeat(10_000);
        for i in 0..(WINDOW_ROWS * 2 + 5) {
            let mut message = match i {
                0 => ChatMessage::new("user".into(), giant_user.clone()),
                1 => ChatMessage::new("tool".into(), tool_output.clone()),
                _ => ChatMessage::new("user".into(), format!("message {i}")),
            };
            message.message_id = format!("row-{i}");
            if i == 1 {
                message.tool_call_id = "deferrable-call".into();
                message.tool_failed = Some(false);
                message
                    .extra
                    .insert("tool_job_result".into(), json!({"job_id": "fixture-job"}));
            }
            chat.add_message(message);
        }
        let snapshot = chat.ui_checkpoint().unwrap();
        let revision = snapshot["history"]["revision"].as_str().unwrap();
        let mut before = snapshot["history"]["start"].as_u64().unwrap() as usize;
        assert_eq!(before, WINDOW_ROWS + 5);
        let visible = Arc::new(Mutex::new(chat));
        let mut hidden = ChatSession::new("hidden".into());
        hidden.work_project_root = Some(outside.path().to_path_buf());
        let hidden_revision = hidden.ui_history_revision.clone();
        hidden.add_message(ChatMessage {
            message_id: "row-1".into(),
            role: "tool".into(),
            ..Default::default()
        });
        {
            let mut sessions = gcx.chat_sessions.write().await;
            sessions.insert("chat".into(), visible.clone());
            sessions.insert("hidden".into(), Arc::new(Mutex::new(hidden)));
        }
        let page_url =
            |before, rev: &str| format!("/chats/chat/history?before={before}&revision={rev}");
        assert_eq!(
            get(&router, &page_url(before, revision), false).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get(&router, &page_url(WINDOW_ROWS * 2 + 6, revision), true)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&router, "/chats/hidden/messages/row-1", true).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(
                &router,
                &format!("/chats/hidden/history?before=1&revision={hidden_revision}"),
                true
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/chats/chat/messages/row-1", false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let mut pages = 0;
        loop {
            let (status, page) = get(&router, &page_url(before, revision), true).await;
            assert_eq!(status, StatusCode::OK);
            let start = page["start"].as_u64().unwrap() as usize;
            assert_eq!(page["revision"], revision);
            let rows = page["messages"].as_array().unwrap();
            assert_eq!(rows.len(), before - start);
            for (i, row) in (start..before).zip(rows) {
                assert_eq!(row["message_id"], format!("row-{i}"));
                if i < 2 {
                    assert_eq!(row["deferred_output"], true);
                    assert_eq!(row["content"], "");
                }
                if i == 1 {
                    assert_eq!(row["tool_call_id"], "deferrable-call");
                    assert_eq!(row["tool_failed"], false);
                    assert_eq!(row["tool_job_result"]["job_id"], "fixture-job");
                }
            }
            if before == 0 {
                break;
            }
            assert!(start < before);
            before = start;
            pages += 1;
        }
        assert_eq!(pages, 2);
        for (id, expected) in [("row-0", giant_user), ("row-1", tool_output)] {
            let (status, detail) = get(&router, &format!("/chats/chat/messages/{id}"), true).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(detail["content"], expected);
            assert!(detail.get("deferred_output").is_none());
        }
        let mut live = visible.lock().await;
        let mut stream = live.subscribe_ui_thread();
        live.add_message(ChatMessage::new("user".into(), "no cursor change".into()));
        assert!(stream.try_recv().unwrap().get("history_revision").is_none());
        assert_eq!(live.ui_history_revision, revision);
        let mut edited = live.messages[1].clone();
        edited.content = crate::call_validation::ChatContent::SimpleText("changed ".repeat(10_000));
        assert_eq!(live.update_message("row-1", edited), Some(1));
        let update = stream.try_recv().unwrap();
        assert_eq!(update["type"], "message_updated");
        assert!(update["message"].get("deferred_output").is_none());
        assert_eq!(update["message"]["content"], "changed ".repeat(10_000));
        assert_ne!(update["history_revision"], revision);
        assert_eq!(live.remove_message("row-1"), Some(1));
        let remove = stream.try_recv().unwrap();
        assert_eq!(remove["type"], "message_removed");
        assert_eq!(remove["index"], 1);
        assert_ne!(remove["history_revision"], update["history_revision"]);
        let last_revision = live.ui_history_revision.clone();
        drop(live);
        assert_eq!(
            get(&router, &page_url(5, revision), true).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            get(&router, "/chats/chat/messages/row-1", true).await.0,
            StatusCode::NOT_FOUND
        );
        let mut reopened = ChatSession::new("chat".into());
        reopened.work_project_root = Some(root_path);
        gcx.chat_sessions
            .write()
            .await
            .insert("chat".into(), Arc::new(Mutex::new(reopened)));
        assert_eq!(
            get(&router, &page_url(0, &last_revision), true).await.0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn oversized_imported_identity_uses_a_positional_detail_and_live_checkpoints() {
        use refact_chat_api::{ChatCommand, CommandRequest, DeltaOp};

        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("fixture-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route(
                "/v1/chats/:chat_id/history",
                axum::routing::get(get_history),
            )
            .route(
                "/v1/chats/:chat_id/history/message",
                axum::routing::get(get_history_message),
            )
            .with_state(app);
        let root = crate::test_paths::tempdir();
        let root_path = root.path().to_path_buf();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut chat = ChatSession::new("chat".into());
        chat.work_project_root = Some(root_path);
        chat.add_message(ChatMessage::new("user".into(), "previous".into()));
        chat.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "queued-fixture".into(),
            priority: false,
            command: ChatCommand::UserMessage {
                content: json!("still queued"),
                attachments: vec![],
                context_files: vec![],
                suppress_auto_enrichment: false,
                client_message_id: None,
                app_context_ids: vec![],
            },
        });
        let mut stream = chat.subscribe_ui_thread();
        let mut message = ChatMessage::new("user".into(), "imported fixture".into());
        message.message_id = "/".repeat(MAX_RECORD_BYTES + 1);
        message
            .extra
            .insert("fixture_metadata".into(), json!({"preserve": [1, 2]}));
        let expected = serde_json::to_value(&message).unwrap();
        let id = message.message_id.clone();
        chat.add_message(message.clone());
        let snapshot = stream.try_recv().unwrap();
        let assert_checkpoint = |snapshot: &Value, seq: u64| {
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(snapshot["seq"], seq.to_string());
            assert_eq!(snapshot["runtime"]["queue_size"], 1);
            assert_eq!(
                snapshot["runtime"]["queued_items"][0]["client_request_id"],
                "queued-fixture"
            );
            assert!(wire_size(snapshot, LIVE_PAYLOAD_BYTES).is_some());
        };
        assert_checkpoint(&snapshot, chat.event_seq);
        let placeholder =
            json!({"role": "plain_text", "content": "", "deferred_history_row": true});
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["messages"][1], placeholder);
        let revision = chat.ui_history_revision.clone();
        let visible = Arc::new(Mutex::new(chat));
        gcx.chat_sessions
            .write()
            .await
            .insert("chat".into(), visible.clone());
        let detail_url = |index: usize, rev: &str| {
            format!("/v1/chats/chat/history/message?index={index}&revision={rev}")
        };
        let page_url = format!("/v1/chats/chat/history?before=2&revision={revision}");
        let (status, page) = get(&router, &page_url, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["start"], 0);
        assert_eq!(page["messages"][1], placeholder);
        assert_eq!(
            get(&router, &detail_url(1, &revision), false).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get(&router, &detail_url(1, &revision), true).await,
            (StatusCode::OK, expected)
        );
        assert_eq!(
            get(&router, &detail_url(2, &revision), true).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/v1/chats/chat/history/message?index=bad", true)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );

        let draft_id = {
            let mut chat = visible.lock().await;
            message.content = crate::call_validation::ChatContent::SimpleText("edited".into());
            let next = chat.event_seq + 1;
            assert_eq!(chat.update_message(&id, message), Some(1));
            let update = stream.try_recv().unwrap();
            assert_checkpoint(&update, next);
            assert_eq!(update["messages"][1], placeholder);
            while stream.try_recv().is_ok() {}
            let next = chat.event_seq + 1;
            assert_eq!(chat.remove_message(&id), Some(1));
            let removal = stream.try_recv().unwrap();
            assert_checkpoint(&removal, next);
            assert_eq!(removal["messages"].as_array().unwrap().len(), 1);
            chat.command_queue.clear();
            let (draft_id, _) = chat.start_stream().unwrap();
            chat.emit_stream_delta(vec![DeltaOp::AppendContent {
                text: "visible draft".into(),
            }]);
            draft_id
        };
        assert_eq!(
            get(&router, &detail_url(1, &revision), true).await.0,
            StatusCode::CONFLICT
        );
        let current_revision = visible.lock().await.ui_history_revision.clone();
        let (status, draft) = get(&router, &detail_url(1, &current_revision), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(draft["message_id"], draft_id);
        assert_eq!(draft["content"], "visible draft");
    }

    #[test]
    fn oversized_agent_roster_preserves_chat_checkpoint_and_recent_history() {
        use refact_chat_api::BackgroundAgentSummary;

        let mut chat = ChatSession::new("chat".into());
        chat.add_message(ChatMessage::new("assistant".into(), "recent reply".into()));
        let result = "x".repeat(16 * 1024);
        for i in 0..20 {
            chat.upsert_background_agent(BackgroundAgentSummary {
                agent_id: format!("agent-{i}"),
                change_seq: i,
                status: "completed".into(),
                result_summary: Some(result.clone()),
                ..Default::default()
            });
        }

        let snapshot = chat.ui_checkpoint().unwrap();
        assert!(wire_size(&snapshot, LIVE_PAYLOAD_BYTES).is_none());
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["messages"][0]["content"], "recent reply");
        let inline = snapshot["background_agents"].as_array().unwrap();
        assert_eq!(inline.len(), 20);
        assert_eq!(inline[0]["agentId"], "agent-19");
        assert_eq!(inline[0]["resultSummary"], result);
        assert_eq!(inline[19]["agentId"], "agent-0");
        assert_eq!(inline[19]["resultSummary"], result);

        chat.upsert_background_agent(BackgroundAgentSummary {
            agent_id: "too-large".into(),
            change_seq: 20,
            result_summary: Some("\n".repeat(CHECKPOINT_METADATA_BYTES / 2)),
            ..Default::default()
        });
        let bounded = chat.ui_checkpoint().unwrap();
        assert_eq!(bounded, snapshot);
        assert_eq!(chat.background_agents.len(), 21);
        assert!(chat.background_agents.contains_key("too-large"));
        assert_eq!(
            chat.background_agents["agent-0"].result_summary.as_deref(),
            Some(result.as_str())
        );
    }

    #[test]
    fn ordinary_results_are_complete_live_in_checkpoints_and_in_small_chat_pages() {
        let mut chat = ChatSession::new("chat".into());
        let mut stream = chat.subscribe_ui_thread();
        let output = "x".repeat(24 * 1024);
        let mut tool_result = ChatMessage::new("tool".into(), output.clone());
        tool_result.tool_call_id = "python-call".into();
        chat.add_message(tool_result.clone());
        let live = stream.try_recv().unwrap();
        assert_eq!(live["type"], "message_added");
        assert_eq!(live["message"]["content"], output);
        assert!(live["message"].get("deferred_output").is_none());
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["messages"][0]["content"], output);

        for _ in 0..29 {
            chat.messages
                .push(ChatMessage::new("user".into(), "run Python".into()));
            chat.messages.push(tool_result.clone());
        }
        let snapshot = chat.ui_checkpoint().unwrap();
        let before = snapshot["history"]["start"].as_u64().unwrap() as usize;
        assert!(before > 0);
        assert!(wire_size(&snapshot, LIVE_PAYLOAD_BYTES).is_some());
        assert_eq!(old_history_end(&chat.messages), 0);
        let (_, page) = collect_window(before, &chat.messages[..before], None, PAGE_BYTES, 0);
        assert!(page.iter().any(|message| message.role == "tool"));
        for message in page.iter().filter(|message| message.role == "tool") {
            assert!(message.extra.get("deferred_output").is_none());
            assert_eq!(serde_json::to_value(message).unwrap()["content"], output);
        }
    }

    #[test]
    fn old_large_chat_python_rows_keep_card_metadata_and_pair_with_the_invocation() {
        let mut chat = ChatSession::new("chat".into());
        let mut invocation = ChatMessage::new("assistant".into(), String::new());
        invocation.tool_calls = Some(serde_json::from_value(json!([{
            "id": "python-call", "type": "function", "function": {"name": "python", "arguments": "{}"},
        }])).unwrap());
        let mut result = ChatMessage::new("tool".into(), "x".repeat(32 * 1024));
        result.tool_call_id = "python-call".into();
        result.tool_failed = Some(false);
        result.extra.insert("python".into(), json!({
            "schema": 1, "run_id": "run-1", "status": "completed", "background": false,
            "started_at_ms": 1, "finished_at_ms": 2, "workspace_dir": "/project",
            "run_dir": "/project/run-1", "description": "Build a report",
            "calls": [{"seq": 1, "call_id": "nested", "tool": "fixture", "status": "ok",
                "started_at_ms": 1, "duration_ms": 1, "approval": "not_needed",
                "args_preview": "inner args", "summary": "inner details", "diffs": [{"fixture": true}]}],
            "calls_total": 1, "calls_truncated": false,
            "stdout_preview": "x".repeat(32 * 1024), "stdout_bytes": 32 * 1024,
            "result_preview": "", "result_bytes": 0, "error": null,
            "files_read": [], "files_written": [], "artifacts": [],
            "state": {"restored": false, "persisted": true, "bytes": 0, "reset_reason": null},
        }));
        chat.messages.push(invocation);
        chat.messages.push(result);
        chat.messages
            .extend((0..WINDOW_ROWS - 1).map(|_| ChatMessage::new("user".into(), "later".into())));
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 2);
        let old_end = old_history_end(&chat.messages);
        assert!(old_end > 1);
        let (start, page) = collect_window(2, &chat.messages[..2], None, PAGE_BYTES, old_end);
        assert_eq!(start, 0);
        assert_eq!(
            page[0].tool_calls.as_ref().unwrap()[0].id,
            page[1].tool_call_id
        );
        let extras = &page[1].extra;
        assert_eq!(extras["deferred_output"], true);
        let python = &extras["python"];
        assert_eq!(python["run_id"], "run-1");
        assert_eq!(python["status"], "completed");
        assert_eq!(python["description"], "Build a report");
        assert_eq!(python["stdout_bytes"], 32 * 1024);
        assert_eq!(
            python["stdout_preview"].as_str().unwrap().len(),
            PYTHON_PREVIEW_BYTES
        );
        assert_eq!(python["calls"][0]["tool"], "fixture");
        assert_eq!(python["calls"][0]["summary"], "");
        assert_eq!(python["calls"][0]["diffs"], json!([]));
        assert!(wire_size(python, PYTHON_SUMMARY_BYTES).is_some());
        assert_eq!(
            chat.messages[1].extra["python"]["stdout_preview"]
                .as_str()
                .unwrap()
                .len(),
            32 * 1024
        );
    }

    fn dialog_call(seq: u32, tool: &str) -> Value {
        json!({
            "seq": seq, "call_id": format!("py_run-1_{seq}"), "tool": tool,
            "status": "ok", "started_at_ms": 2, "duration_ms": 1, "approval": "not_needed",
            "args_preview": "private nested arguments", "summary": "raw nested summary",
            "diffs": [{"file_name": "private-file"}],
        })
    }

    fn attach_native(call: &mut Value, args: Value, content: &str, extra: Value) {
        call["native"] = json!({
            "tool_call_id": call["call_id"], "name": call["tool"],
            "arguments": args.to_string(), "content": content, "extra": extra, "tool_failed": false,
        });
    }

    fn compact_dialog_page(calls: Vec<Value>, receipts: Map<String, Value>) -> Value {
        let mut invocation = ChatMessage::new("assistant".into(), String::new());
        invocation.tool_calls = Some(serde_json::from_value(json!([{
            "id": "python-call", "type": "function", "function": {"name": "python", "arguments": "{}"},
        }])).unwrap());
        let raw = "private raw output ".repeat(2048);
        let mut result = ChatMessage::new("tool".into(), raw);
        result.tool_call_id = "python-call".into();
        result.extra = receipts;
        result.extra.insert(
            "python".into(),
            json!({
                "schema": 1, "run_id": "run-1", "status": "completed", "background": false,
                "started_at_ms": 1, "finished_at_ms": 2, "workspace_dir": "/project",
                "run_dir": "/project/run-1", "description": "Palette review",
                "calls_total": calls.len(), "calls": calls, "calls_truncated": false,
                "stdout_preview": "shown preview", "stdout_bytes": 20,
                "result_preview": "", "result_bytes": 0, "error": null,
                "files_read": [], "files_written": [], "artifacts": [],
                "state": {"restored": false, "persisted": true, "bytes": 0, "reset_reason": null},
            }),
        );
        let mut history = vec![invocation, result];
        history
            .extend((0..WINDOW_ROWS - 1).map(|_| ChatMessage::new("user".into(), "later".into())));
        let old_end = old_history_end(&history);
        assert!(old_end > 1);
        assert!(wire_size(&history[1], OLD_TOOL_ROW_BYTES).is_none());

        let (start, messages) = encode_page_rows(2, &history[..2], old_end);
        assert_eq!(start, 0);
        assert_eq!(messages.len(), 2);
        assert!(messages[1].get().len() <= OLD_TOOL_ROW_BYTES);
        let page = serde_json::to_value(Page {
            start,
            messages,
            revision: "rev".into(),
            usage_before: None,
        })
        .unwrap();
        assert!(wire_size(&page, PAGE_BYTES).is_some());
        let rows = page["messages"].as_array().unwrap();
        assert_eq!(rows[0]["tool_calls"][0]["id"], rows[1]["tool_call_id"]);
        assert_eq!(rows[1]["deferred_output"], true);
        assert_eq!(rows[1]["content"], "");
        rows[1].clone()
    }

    #[test]
    fn compact_python_dialog_page_preserves_assignment_question_and_answer() {
        let parent = json!({"chat_id": "parent", "alias": "Coordinator"});
        let child = json!({"chat_id": "child", "alias": "Palette", "agent_id": "bgagent-palette"});
        let mut launch = dialog_call(4, "subagent");
        let assignment = json!({"kind": "subagent_brief", "from": parent, "to": child});
        let launch_receipt = json!({
            "kind": "subagent", "route": assignment, "to": child, "outcome": "queued", "accepted": true,
            "seq": 4, "call_id": "py_run-1_4",
        });
        attach_native(
            &mut launch,
            json!({"task": "Check the palette.", "expected_result": "private launch parameters"}),
            "raw spawn response",
            json!({
                "delivery_receipt": launch_receipt, "background_agent_id": "bgagent-palette",
                "background_agent_parent_chat_id": "parent", "background_agent_kind": "subagent",
                "background_agent_status": "queued", "child_chat_id": "child",
            }),
        );
        let mut question = dialog_call(5, "agent_message");
        let question_receipt = json!({
            "kind": "agent_message", "outcome": "queued", "accepted": true, "ttl_secs": 60,
            "delivery_id": "question-delivery", "question_id": "q1", "seq": 5, "call_id": "py_run-1_5",
            "route": {"kind": "subagent_question", "from": child, "to": parent, "question_id": "q1"}, "to": parent,
        });
        attach_native(
            &mut question,
            json!({"to": "parent", "expects_reply": true, "text": "Which swatch should I use?"}),
            "Question q1 sent to parent.",
            json!({"delivery_receipt": question_receipt}),
        );
        let mut answer = dialog_call(6, "agent_message");
        let answer_receipt = json!({
            "kind": "agent_message", "outcome": "delivered", "accepted": true, "ttl_secs": 60,
            "delivery_id": "answer-delivery", "seq": 6, "call_id": "py_run-1_6",
            "route": {"kind": "agent_answer", "from": parent, "to": child, "question_id": "q1"}, "to": child,
        });
        let long_answer = format!(
            "Use the cobalt swatch. password=do-not-inline {} end-of-answer",
            "🎨\n".repeat(700)
        );
        attach_native(
            &mut answer,
            json!({"to": "bgagent-palette", "reply_to": "q1", "text": long_answer}),
            "Message landed at the recipient's boundary.",
            json!({"delivery_receipt": answer_receipt}),
        );

        let mut records = (1..=3)
            .map(|seq| dialog_call(seq, "grep"))
            .collect::<Vec<_>>();
        records.extend([launch, question, answer]);
        let compact = compact_dialog_page(records, Map::new());
        let run = &compact["python"];
        assert_eq!(run["calls_total"], 6);
        assert_eq!(run["calls_truncated"], true);
        let calls = run["calls"].as_array().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call["seq"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [4, 5, 6]
        );
        for (call, expected) in calls
            .iter()
            .zip([launch_receipt, question_receipt, answer_receipt])
        {
            let native = &call["native"];
            assert_eq!(native["tool_call_id"], call["call_id"]);
            assert_eq!(native["name"], call["tool"]);
            assert_eq!(native["extra"]["delivery_receipt"], expected);
            assert_eq!(native["content"], "");
            assert_eq!(call["args_preview"], "");
            assert_eq!(call["diffs"], json!([]));
        }
        let args = |i: usize| {
            serde_json::from_str::<Value>(calls[i]["native"]["arguments"].as_str().unwrap())
                .unwrap()
        };
        assert_eq!(args(0), json!({"task": "Check the palette."}));
        assert_eq!(
            args(1),
            json!({"to": "parent", "expects_reply": true, "text": "Which swatch should I use?"})
        );
        let answer = args(2);
        assert_eq!(answer["to"], "bgagent-palette");
        assert_eq!(answer["reply_to"], "q1");
        let preview = answer["text"].as_str().unwrap();
        assert!(preview.starts_with("Use the cobalt swatch. password=[REDACTED]"));
        assert!(preview.ends_with('…'));
        assert!(wire_size(&preview, DIALOG_TEXT_BYTES + 2).is_some());
        let serialized = compact.to_string();
        for omitted in [
            "private launch parameters",
            "do-not-inline",
            "end-of-answer",
            "raw spawn response",
            "private raw output",
        ] {
            assert!(!serialized.contains(omitted), "leaked {omitted}");
        }
    }

    #[test]
    fn compact_python_dialog_page_keeps_only_unambiguous_mail_and_native_results() {
        let parent = json!({"chat_id": "parent", "alias": "Coordinator"});
        let peer = json!({"chat_id": "peer", "alias": "Palette"});
        let request = json!({
            "kind": "chat_mail", "mail_kind": "request", "text": "Which swatch?", "delivery_id": "mail-2",
            "outcome": "queued", "call_id": "py_run-1_2", "seq": 2, "to": peer,
            "route": {"kind": "chat_mail", "from": parent, "to": peer, "question_id": "request-1", "status": "request"},
        });
        let reply = json!({
            "kind": "chat_mail", "mail_kind": "reply", "text": "Use cobalt.", "delivery_id": "mail-3",
            "outcome": "delivered", "call_id": "py_run-1_3", "seq": 3, "to": peer,
            "route": {"kind": "chat_mail", "from": parent, "to": peer, "question_id": "request-2", "status": "answered"},
        });
        let mut forged = request.clone();
        forged["call_id"] = json!("py_run-1_1");
        forged["seq"] = json!(1);
        let mut duplicate = forged.clone();
        duplicate["seq"] = json!(1.0);
        let mail_calls = || {
            vec![
                dialog_call(1, "engine.chats.mail"),
                dialog_call(2, "engine.chats.mail"),
                dialog_call(3, "engine.chats.reply"),
            ]
        };
        let mut result = dialog_call(4, "agent_result");
        let result_content = format!("# Agent Result: Palette check\n- Status: ✅ completed\n- Agent ID: bgagent-palette\n\nCobalt confirmed. {} hidden detail", "detail ".repeat(1000));
        attach_native(
            &mut result,
            json!({"agent_id": "bgagent-palette", "include_details": true}),
            &result_content,
            Value::Null,
        );

        let mut calls = mail_calls();
        calls.push(result.clone());
        let receipts = Map::from_iter([(
            "delivery_receipts".into(),
            json!([forged, request, duplicate, reply]),
        )]);
        let compact = compact_dialog_page(calls, receipts);
        assert_eq!(compact["delivery_receipts"], json!([request, reply]));
        assert!(compact.get("delivery_receipt").is_none());
        let calls = compact["python"]["calls"].as_array().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call["seq"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert_eq!(
            calls[2]["native"]["arguments"],
            r#"{"agent_id":"bgagent-palette"}"#
        );
        let body = calls[2]["native"]["content"].as_str().unwrap();
        assert!(body.starts_with("# Agent Result: Palette check\n- Status: ✅ completed\n- Agent ID: bgagent-palette\n\nCobalt confirmed."));
        assert!(!body.contains("hidden detail"));

        let one = Map::from_iter([("delivery_receipt".into(), request.clone())]);
        let single = compact_dialog_page(vec![dialog_call(2, "engine.chats.mail")], one);
        assert_eq!(single["delivery_receipt"], request);
        assert!(single.get("delivery_receipts").is_none());

        // A wrong native ID and competing outer shapes must not become successful previews.
        result["native"]["tool_call_id"] = json!("some-other-call");
        let conflicting = Map::from_iter([
            ("delivery_receipt".into(), request.clone()),
            ("delivery_receipts".into(), json!([request])),
        ]);
        let rejected = compact_dialog_page(
            vec![dialog_call(2, "engine.chats.mail"), result],
            conflicting,
        );
        assert_eq!(rejected["python"]["calls"][1]["seq"], 4);
        assert!(rejected["python"]["calls"][1].get("native").is_none());
        assert!(rejected.get("delivery_receipt").is_none());
        assert!(rejected.get("delivery_receipts").is_none());
    }

    #[test]
    fn hard_limit_defers_unsendable_live_and_newest_output() {
        let mut chat = ChatSession::new("chat".into());
        let mut stream = chat.subscribe_ui_thread();
        let output = "\n".repeat(LIVE_PAYLOAD_BYTES);
        let mut result = ChatMessage::new("tool".into(), output);
        result.tool_call_id = "python-call".into();
        chat.add_message(result);
        let live = stream.try_recv().unwrap();
        assert_eq!(live["message"]["deferred_output"], true);
        assert_eq!(live["message"]["tool_call_id"], "python-call");
        assert!(wire_size(&live, LIVE_PAYLOAD_BYTES).is_some());
        let checkpoint = chat.ui_checkpoint().unwrap();
        assert_eq!(checkpoint["history"]["start"], 0);
        assert_eq!(checkpoint["messages"][0]["deferred_output"], true);
        assert_eq!(checkpoint["messages"][0]["tool_call_id"], "python-call");
        assert!(wire_size(&checkpoint, LIVE_PAYLOAD_BYTES).is_some());
        assert!(wire_size(&chat.messages[0], LIVE_PAYLOAD_BYTES).is_none());
    }

    /// By this id clients recognize their own message, however large it is.
    #[test]
    fn a_large_message_still_names_the_client_message_it_came_from() {
        let mut chat = ChatSession::new("chat".into());
        let mut stream = chat.subscribe_ui_thread();
        let mut sent = ChatMessage::new("user".into(), "x".repeat(LIVE_PAYLOAD_BYTES));
        let id = json!("from-the-editor");
        sent.extra.insert("client_message_id".into(), id.clone());
        chat.add_message(sent);
        let live = stream.try_recv().unwrap();
        let checkpoint = chat.ui_checkpoint().unwrap();
        for row in [&live["message"], &checkpoint["messages"][0]] {
            assert_eq!(row["deferred_output"], true);
            assert_eq!(row["client_message_id"], id);
        }
    }

    #[test]
    fn checkpoints_allow_repeated_snapshots_but_still_reject_invalid_payloads() {
        use refact_core::active_context::make_reconstruction_report;

        let mut chat = ChatSession::new("chat".into());
        let mut row = ChatMessage::new("user".into(), "snapshot".into());
        row.message_id = "repeated".into();
        let report = make_reconstruction_report(vec![row.clone()], Default::default()).unwrap();
        chat.messages = vec![report, row.clone(), row];
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["context_rebuild_reason"], Value::Null);
        assert_eq!(snapshot["messages"].as_array().unwrap().len(), 3);

        let report = chat.messages[0]
            .extra
            .get_mut("compression_report")
            .unwrap();
        report["payload"]["messages"][0]["message_id"] = json!("");
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["context_rebuild_reason"], "malformed_payload");
    }

    #[test]
    fn old_rebuild_blocker_is_visible_after_windowing_and_drafts_keep_revision() {
        let mut chat = ChatSession::new("chat".into());
        let mut summary = ChatMessage::new("assistant".into(), "Legacy context".into());
        summary.summarized_range = Some((0, 1));
        chat.messages.push(summary);
        for _ in 0..WINDOW_ROWS {
            chat.add_message(ChatMessage::new("user".into(), "later".into()));
        }
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 1);
        assert_eq!(
            snapshot["context_rebuild_reason"],
            "legacy_rebuild_required"
        );
        chat.replace_messages(Vec::new());
        let revision = chat.ui_history_revision.clone();
        let (draft, _) = chat.start_stream().unwrap();
        chat.emit_stream_delta(vec![refact_chat_api::DeltaOp::AppendContent {
            text: "draft text".into(),
        }]);
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["history"]["revision"], revision);
        assert_eq!(snapshot["context_rebuild_reason"], Value::Null);
        assert_eq!(snapshot["messages"][0]["message_id"], draft);
        assert_eq!(snapshot["messages"][0]["content"], "draft text");
    }
}
