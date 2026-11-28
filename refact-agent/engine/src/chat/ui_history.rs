use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::Arc;

use axum::extract::{rejection::QueryRejection, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_chat_api::{ChatEvent, ChatMessage};
use refact_core::active_context::{is_boundary_candidate, is_legacy_summary, parse_reconstruction_report, ActiveContextError};
use refact_runtime_api::event_bus::MAX_RECORD_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::event_bus::adapters::is_visible;
use crate::files_correction::get_unscoped_project_dirs;
use crate::http::routers::v1::work::authorize;

use super::types::ChatSession;

const PAGE_ROWS: usize = 100;
const TOOL_ROW_BYTES: usize = 16 * 1024;
const OTHER_ROW_BYTES: usize = 128 * 1024;
const WINDOW_BYTES: usize = 192 * 1024;
const SUMMARY_FIELD_BYTES: usize = 1024;
const MESSAGE_ID_BYTES: usize = 1024;
const LIVE_PAYLOAD_BYTES: usize = MAX_RECORD_BYTES - 2048;

struct Remaining(usize);

impl Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WriteZero, "chat history wire budget exceeded")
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

fn bounded_message(message: &ChatMessage) -> (usize, ChatMessage) {
    if message.message_id.len() > MESSAGE_ID_BYTES
        || message.role.len() > WINDOW_BYTES
        || message.tool_call_id.len() > WINDOW_BYTES
    {
        return deferred_history_row();
    }
    let threshold = if message.role == "tool" { TOOL_ROW_BYTES } else { OTHER_ROW_BYTES };
    if let Some(size) = wire_size(message, threshold) {
        return (size, message.clone());
    }
    let mut summary = ChatMessage {
        message_id: message.message_id.clone(),
        role: message.role.clone(),
        tool_call_id: message.tool_call_id.clone(),
        tool_failed: message.tool_failed,
        finish_reason: message.finish_reason.as_ref().filter(|s| s.len() <= 128).cloned(),
        summarized_range: message.summarized_range,
        ..Default::default()
    };
    summary.extra.insert("deferred_output".into(), Value::Bool(true));
    for field in ["tool_job_result", "delivery", "_ui_only", "goal_completion"] {
        if let Some(value) = message.extra.get(field) {
            if wire_size(value, SUMMARY_FIELD_BYTES).is_some() {
                summary.extra.insert(field.into(), value.clone());
            }
        }
    }
    if let Some(calls) = &message.tool_calls {
        summary.tool_calls = Some(calls.iter().take(32).map(|call| {
            refact_core::chat_types::ChatToolCall {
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
            }
        }).collect());
        if wire_size(&summary, TOOL_ROW_BYTES).is_none() {
            summary.tool_calls = None;
        }
    }
    match wire_size(&summary, WINDOW_BYTES) {
        Some(size) => (size, summary),
        None => deferred_history_row(),
    }
}

fn deferred_history_row() -> (usize, ChatMessage) {
    let mut row = ChatMessage::new("plain_text".into(), String::new());
    row.extra.insert("deferred_history_row".into(), Value::Bool(true));
    (wire_size(&row, WINDOW_BYTES).expect("placeholder fits history window"), row)
}

fn collect_window<'a>(
    end: usize,
    rows: impl Iterator<Item = &'a ChatMessage>,
) -> (usize, Vec<ChatMessage>) {
    let mut bytes = 0;
    let mut messages = Vec::new();
    for message in rows.take(PAGE_ROWS) {
        let (size, projected) = bounded_message(message);
        if !messages.is_empty() && bytes + size + 1 > WINDOW_BYTES {
            break;
        }
        bytes += size + 1;
        messages.push(projected);
    }
    messages.reverse();
    (end - messages.len(), messages)
}

#[derive(Serialize)]
struct Cursor<'a> {
    start: usize,
    revision: &'a str,
}

#[derive(Serialize)]
struct Page {
    start: usize,
    revision: String,
    messages: Vec<ChatMessage>,
}

#[derive(Deserialize)]
pub(crate) struct HistoryQuery {
    before: usize,
    revision: String,
}

#[derive(Deserialize)]
pub(crate) struct HistoryMessageQuery {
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
    let boundary = messages.iter().rposition(is_boundary_candidate);
    let report = match boundary.map(|index| parse_reconstruction_report(&messages[index])) {
        Some(Ok(report)) => Some(report),
        Some(Err(ActiveContextError::UnsupportedVersion(_))) => return Some("unsupported_schema_version"),
        Some(Err(_)) => return Some("malformed_payload"),
        None => None,
    };
    // Match active_context's validation order, without cloning raw transcript bodies.
    let suffix = &messages[boundary.map_or(0, |index| index + 1)..];
    if suffix.iter().any(is_legacy_summary) {
        return Some("legacy_rebuild_required");
    }
    let mut ids = HashSet::new();
    report.iter().flat_map(|report| &report.payload.messages)
        .chain(suffix)
        .any(|message| !message.message_id.is_empty() && !ids.insert(&message.message_id))
        .then_some("malformed_payload")
}

pub(super) fn event_payload(
    session: &ChatSession,
    seq: u64,
    source: &mut ChatEvent,
    change: Change,
) -> serde_json::Result<Value> {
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
        ChatEvent::Snapshot { .. } => return project_checkpoint(session, seq, source),
        ChatEvent::MessageAdded { message, index } => {
            let (_, message) = bounded_message(message);
            if message.extra.get("deferred_history_row") == Some(&Value::Bool(true)) {
                return checkpoint(session, seq);
            }
            serialize_event(session, seq, &ChatEvent::MessageAdded {
                message,
                index: *index,
            })?
        }
        ChatEvent::MessageUpdated { message_id, message } => {
            let (_, message) = bounded_message(message);
            if message_id.len() > MESSAGE_ID_BYTES
                || message.extra.get("deferred_history_row") == Some(&Value::Bool(true))
            {
                return checkpoint(session, seq);
            }
            serialize_event(session, seq, &ChatEvent::MessageUpdated {
                message_id: message_id.clone(),
                message,
            })?
        }
        ChatEvent::MessageRemoved { message_id }
        | ChatEvent::StreamStarted { message_id }
        | ChatEvent::StreamDelta { message_id, .. }
        | ChatEvent::StreamFinished { message_id, .. }
            if message_id.len() > MESSAGE_ID_BYTES => return checkpoint(session, seq),
        event => serialize_event(session, seq, event)?,
    };
    if change.structural {
        payload["history_revision"] = json!(session.ui_history_revision);
        payload["context_rebuild_reason"] = json!(context_rebuild_reason(&session.messages));
    }
    if let Some(index) = change.index {
        payload["index"] = json!(index);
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

fn serialize_event(session: &ChatSession, seq: u64, event: &ChatEvent) -> serde_json::Result<Value> {
    serde_json::to_value(Event { chat_id: &session.chat_id, seq: seq.to_string(), event })
}

pub(super) fn checkpoint(session: &ChatSession, seq: u64) -> serde_json::Result<Value> {
    project_checkpoint(session, seq, &mut session.snapshot_without_messages())
}

fn project_checkpoint(session: &ChatSession, seq: u64, snapshot: &mut ChatEvent) -> serde_json::Result<Value> {
    let draft = session.visible_history_draft();
    let (start, messages) = collect_window(
        session.messages.len() + usize::from(draft.is_some()),
        draft.into_iter().chain(session.messages.iter().rev()),
    );
    let ChatEvent::Snapshot { messages: rows, .. } = snapshot else {
        unreachable!("checkpoint projection requires a snapshot event");
    };
    let original = std::mem::replace(rows, messages);
    let projected = serialize_event(session, seq, snapshot);
    if let ChatEvent::Snapshot { messages: rows, .. } = snapshot {
        *rows = original;
    }
    let mut payload = projected?;
    payload["history"] = json!(Cursor { start, revision: &session.ui_history_revision });
    payload["context_rebuild_reason"] = json!(context_rebuild_reason(&session.messages));
    Ok(payload)
}

async fn visible_session(
    app: &AppState,
    headers: &HeaderMap,
    chat_id: &str,
) -> Result<tokio::sync::OwnedMutexGuard<ChatSession>, Response> {
    authorize(app, headers).map_err(|err| no_store(err.into_response()))?;
    let session: Arc<Mutex<ChatSession>> = app.gcx.chat_sessions.read().await.get(chat_id)
        .cloned().ok_or_else(not_found)?;
    let roots = get_unscoped_project_dirs(app.gcx.clone()).await;
    let live = session.clone().lock_owned().await;
    let sessions = app.gcx.chat_sessions.try_read()
        .map_err(|_| no_store(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    if !is_visible(&live, &roots)
        || !sessions.get(chat_id).is_some_and(|current| Arc::ptr_eq(current, &session))
    {
        return Err(not_found());
    }
    Ok(live)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

fn not_found() -> Response {
    no_store(StatusCode::NOT_FOUND.into_response())
}

pub(crate) async fn get_history(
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
    let (start, messages) = collect_window(query.before, prefix.iter().rev());
    let revision = live.ui_history_revision.clone();
    drop(live);
    no_store(Json(Page { start, revision, messages }).into_response())
}

pub(crate) async fn get_history_message(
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

pub(crate) async fn get_message(
    State(app): State<AppState>,
    Path((chat_id, message_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let live = match visible_session(&app, &headers, &chat_id).await {
        Ok(live) => live,
        Err(response) => return response,
    };
    let message = live.messages.iter().rfind(|message| message.message_id == message_id)
        .or_else(|| live.visible_history_draft().filter(|draft| draft.message_id == message_id))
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
        let response = router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let status = response.status();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn pages_are_contiguous_and_detail_requires_visible_authorized_session() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("fixture-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route("/chats/:chat_id/history", axum::routing::get(get_history))
            .route("/chats/:chat_id/messages/:message_id", axum::routing::get(get_message))
            .with_state(app);
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut chat = ChatSession::new("chat".into());
        chat.work_project_root = Some(root_path.clone());
        let giant_user = "ordinary user content\n".repeat(20_000);
        let tool_output = "tool output\n".repeat(10_000);
        for i in 0..205 {
            let mut message = match i {
                0 => ChatMessage::new("user".into(), giant_user.clone()),
                1 => ChatMessage::new("tool".into(), tool_output.clone()),
                _ => ChatMessage::new("user".into(), format!("message {i}")),
            };
            message.message_id = format!("row-{i}");
            if i == 1 {
                message.tool_call_id = "deferrable-call".into();
                message.tool_failed = Some(false);
                message.extra.insert("tool_job_result".into(), json!({"job_id": "fixture-job"}));
            }
            chat.add_message(message);
        }
        let snapshot = chat.ui_checkpoint().unwrap();
        let revision = snapshot["history"]["revision"].as_str().unwrap();
        let mut before = snapshot["history"]["start"].as_u64().unwrap() as usize;
        assert_eq!(before, 105);
        let visible = Arc::new(Mutex::new(chat));
        let mut hidden = ChatSession::new("hidden".into());
        hidden.work_project_root = Some(outside.path().canonicalize().unwrap());
        let hidden_revision = hidden.ui_history_revision.clone();
        hidden.add_message(ChatMessage { message_id: "row-1".into(), role: "tool".into(), ..Default::default() });
        {
            let mut sessions = gcx.chat_sessions.write().await;
            sessions.insert("chat".into(), visible.clone());
            sessions.insert("hidden".into(), Arc::new(Mutex::new(hidden)));
        }
        let page_url = |before, rev: &str| format!("/chats/chat/history?before={before}&revision={rev}");
        assert_eq!(get(&router, &page_url(before, revision), false).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&router, &page_url(206, revision), true).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(get(&router, "/chats/hidden/messages/row-1", true).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&router, &format!("/chats/hidden/history?before=1&revision={hidden_revision}"), true).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&router, "/chats/chat/messages/row-1", false).await.0, StatusCode::UNAUTHORIZED);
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
            if before == 0 { break; }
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
        assert_eq!(update["message"]["deferred_output"], true);
        assert_ne!(update["history_revision"], revision);
        assert_eq!(live.remove_message("row-1"), Some(1));
        let remove = stream.try_recv().unwrap();
        assert_eq!(remove["type"], "message_removed");
        assert_eq!(remove["index"], 1);
        assert_ne!(remove["history_revision"], update["history_revision"]);
        let last_revision = live.ui_history_revision.clone();
        drop(live);
        assert_eq!(get(&router, &page_url(5, revision), true).await.0, StatusCode::CONFLICT);
        assert_eq!(get(&router, "/chats/chat/messages/row-1", true).await.0, StatusCode::NOT_FOUND);
        let mut reopened = ChatSession::new("chat".into());
        reopened.work_project_root = Some(root_path);
        gcx.chat_sessions.write().await.insert("chat".into(), Arc::new(Mutex::new(reopened)));
        assert_eq!(get(&router, &page_url(0, &last_revision), true).await.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn oversized_imported_identity_uses_a_positional_detail_and_live_checkpoints() {
        use refact_chat_api::{ChatCommand, CommandRequest, DeltaOp};

        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("fixture-token".into());
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = Router::new()
            .route("/v1/chats/:chat_id/history", axum::routing::get(get_history))
            .route("/v1/chats/:chat_id/history/message", axum::routing::get(get_history_message))
            .with_state(app);
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut chat = ChatSession::new("chat".into());
        chat.work_project_root = Some(root_path);
        chat.add_message(ChatMessage::new("user".into(), "previous".into()));
        chat.command_queue.push_back(CommandRequest {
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
        message.extra.insert("fixture_metadata".into(), json!({"preserve": [1, 2]}));
        let expected = serde_json::to_value(&message).unwrap();
        let id = message.message_id.clone();
        chat.add_message(message.clone());
        let snapshot = stream.try_recv().unwrap();
        let assert_checkpoint = |snapshot: &Value, seq: u64| {
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(snapshot["seq"], seq.to_string());
            assert_eq!(snapshot["runtime"]["queue_size"], 1);
            assert_eq!(snapshot["runtime"]["queued_items"][0]["client_request_id"], "queued-fixture");
            assert!(wire_size(snapshot, LIVE_PAYLOAD_BYTES).is_some());
        };
        assert_checkpoint(&snapshot, chat.event_seq);
        let placeholder = json!({"role": "plain_text", "content": "", "deferred_history_row": true});
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["messages"][1], placeholder);
        let revision = chat.ui_history_revision.clone();
        let visible = Arc::new(Mutex::new(chat));
        gcx.chat_sessions.write().await.insert("chat".into(), visible.clone());
        let detail_url = |index: usize, rev: &str| {
            format!("/v1/chats/chat/history/message?index={index}&revision={rev}")
        };
        let page_url = format!("/v1/chats/chat/history?before=2&revision={revision}");
        let (status, page) = get(&router, &page_url, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["start"], 0);
        assert_eq!(page["messages"][1], placeholder);
        assert_eq!(get(&router, &detail_url(1, &revision), false).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&router, &detail_url(1, &revision), true).await, (StatusCode::OK, expected));
        assert_eq!(get(&router, &detail_url(2, &revision), true).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&router, "/v1/chats/chat/history/message?index=bad", true).await.0, StatusCode::BAD_REQUEST);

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
            chat.emit_stream_delta(vec![DeltaOp::AppendContent { text: "visible draft".into() }]);
            draft_id
        };
        assert_eq!(get(&router, &detail_url(1, &revision), true).await.0, StatusCode::CONFLICT);
        let current_revision = visible.lock().await.ui_history_revision.clone();
        let (status, draft) = get(&router, &detail_url(1, &current_revision), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(draft["message_id"], draft_id);
        assert_eq!(draft["content"], "visible draft");
    }

    #[test]
    fn old_rebuild_blocker_is_visible_after_windowing_and_drafts_keep_revision() {
        let mut chat = ChatSession::new("chat".into());
        let mut summary = ChatMessage::new("assistant".into(), "Legacy context".into());
        summary.summarized_range = Some((0, 1));
        chat.messages.push(summary);
        for _ in 0..100 {
            chat.add_message(ChatMessage::new("user".into(), "later".into()));
        }
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 1);
        assert_eq!(snapshot["context_rebuild_reason"], "legacy_rebuild_required");
        chat.replace_messages(Vec::new());
        let revision = chat.ui_history_revision.clone();
        let (draft, _) = chat.start_stream().unwrap();
        chat.emit_stream_delta(vec![refact_chat_api::DeltaOp::AppendContent { text: "draft text".into() }]);
        let snapshot = chat.ui_checkpoint().unwrap();
        assert_eq!(snapshot["history"]["start"], 0);
        assert_eq!(snapshot["history"]["revision"], revision);
        assert_eq!(snapshot["context_rebuild_reason"], Value::Null);
        assert_eq!(snapshot["messages"][0]["message_id"], draft);
        assert_eq!(snapshot["messages"][0]["content"], "draft text");
    }
}
