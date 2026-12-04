use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::call_validation::ChatMessage;
use crate::chat::internal_roles::{event, EventSubkind};
use similar::{Algorithm, TextDiff};
use tokio::sync::{Mutex as AMutex};

use crate::app_state::AppState;
use crate::caps::ChatModelRecord;
use crate::chat::types::{ChatSession, TaskMeta, ThreadParams};
use crate::tokens::{cached_tokenizer, count_text_tokens_with_fallback};

const CACHE_GUARD_TOOL_NAME: &str = "cache_guard";
const CACHE_GUARD_TOOL_CALL_ID: &str = "cacheguard_force";
const CACHE_GUARD_RULE: &str = "Prompt cache prefix violation";
const CACHE_GUARD_PREVIEW_STRING_MAX_CHARS: usize = 240;
const CACHE_GUARD_PREVIEW_ARRAY_MAX_ITEMS: usize = 24;
const CACHE_GUARD_DIFF_MAX_CHARS: usize = 32 * 1024;
const CACHE_GUARD_DIFF_TRUNCATION_NOTICE: &str = concat!(
    "\n...[cache guard diff truncated: omitted {omitted} chars; ",
    "sanitized provider request body preview exceeded limit]\n"
);
const CACHE_GUARD_DIFF_PREVIEW_NOTICE: &str = concat!(
    "\n[cache guard diff generated from bounded structural preview: ",
    "large arrays use count summaries and text payloads are redacted/truncated]\n"
);

const RECURSIVELY_IGNORED_KEYS: &[&str] = &[
    "cache_control",
    "request_attempt_id",
    "usage",
    "finish_reason",
    "checkpoints",
];

const TOP_LEVEL_IGNORED_KEYS: &[&str] = &[
    "temperature",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "frequency_penalty",
    "presence_penalty",
    "stop",
    "stop_sequences",
    "n",
];

static CACHE_GUARD_REDACTION_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(r"(?i)Bearer\s+[A-Za-z0-9._~+/=-]+")
                .expect("cache guard bearer redaction regex must compile"),
            "Bearer [REDACTED]",
        ),
        (
            Regex::new(r"sk-[A-Za-z0-9_-]{6,}")
                .expect("cache guard secret redaction regex must compile"),
            "[REDACTED_SECRET]",
        ),
        (
            Regex::new(r#"(?i)([A-Za-z0-9_-]*api[_-]?key\s*[:=]\s*["']?)[^\s&"'`]+"#)
                .expect("cache guard API key redaction regex must compile"),
            "${1}[REDACTED]",
        ),
    ]
});

pub enum CacheGuardOutcome {
    Pass(Option<CacheGuardSnapshot>),
    Paused { reason: String },
    Error(String),
}

#[derive(Clone)]
pub struct CacheGuardSnapshot {
    pub(crate) body: Arc<Value>,
    request_generation: u64,
    reset_generation: u64,
}

type GuardSession = Arc<AMutex<ChatSession>>;
type EstimateKey = (usize, u64, u64);
struct PrefixEstimate {
    owner: std::sync::Weak<AMutex<ChatSession>>,
    model_id: String,
    caps: u64,
    provider_revision: u64,
    cost: f64,
}
static PREFIX_ESTIMATES: LazyLock<
    std::sync::Mutex<std::collections::VecDeque<(EstimateKey, PrefixEstimate)>>,
> = LazyLock::new(Default::default);
static PREFIX_ESTIMATE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn cached_prefix_estimate(
    app: &AppState,
    session: &GuardSession,
    generation: u64,
    reset: u64,
    model_id: &str,
) -> Option<f64> {
    let key = (Arc::as_ptr(session) as usize, generation, reset);
    let caps = app.gcx.client_state_refresh.caps_generation();
    let providers = app.model.providers.try_read().ok()?;
    let cache = PREFIX_ESTIMATES.lock().ok()?;
    cache
        .iter()
        .rev()
        .find(|(k, estimate)| {
            *k == key
                && estimate.owner.ptr_eq(&Arc::downgrade(session))
                && estimate.model_id == model_id
                && estimate.caps == caps
                && estimate.provider_revision == providers.revision()
        })
        .map(|(_, estimate)| estimate.cost)
}

fn schedule_prefix_estimate(
    app: AppState,
    session: &GuardSession,
    generation: u64,
    reset: u64,
    model_id: String,
    body: Arc<Value>,
    permit: tokio::sync::SemaphorePermit<'static>,
) -> tokio::task::JoinHandle<()> {
    let key = (Arc::as_ptr(session) as usize, generation, reset);
    let owner = Arc::downgrade(session);
    tokio::spawn(async move {
        let _permit = permit;
        let caps = app.gcx.client_state_refresh.caps_generation();
        let revision = app.model.providers.read().await.revision();
        let Some(cost) = estimate_extra_cache_miss_usd(app.clone(), &model_id, body).await else {
            return;
        };
        if app.gcx.client_state_refresh.caps_generation() != caps
            || app.model.providers.read().await.revision() != revision
        {
            return;
        }
        let mut cache = PREFIX_ESTIMATES.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(k, estimate)| estimate.owner.strong_count() != 0 && *k != key);
        if cache.len() >= 256 {
            cache.pop_front();
        }
        cache.push_back((
            key,
            PrefixEstimate {
                owner,
                model_id,
                caps,
                provider_revision: revision,
                cost,
            },
        ));
    })
}

const SENT_HISTORY_PAUSE_PREFIX: &str = "cacheguard_history_";

pub(super) struct SentHistoryConfirmation {
    pub(super) id: String,
    pub(super) previous: refact_chat_api::SentProviderHistory,
    pub(super) candidate: refact_chat_api::SentProviderHistory,
    pub(super) request_digest: [u8; 32],
    pub(super) dispatch: DispatchStamp,
    pub(super) oauth_epoch: Option<u64>,
    pub(super) approved: bool,
    pub(super) draft_id: Option<String>,
}

/// The provider authority a sent-history approval is bound to: the selected model's own
/// authority when the request has one, otherwise the provider's structural revision.
/// Edits elsewhere on the provider keep a pinned approval valid.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DispatchStamp {
    Model(refact_providers::ModelAuthority),
    Revision(Option<u64>),
}

pub(super) fn is_sent_history_pause_id(id: &str) -> bool {
    id.starts_with(SENT_HISTORY_PAUSE_PREFIX)
}

pub(super) fn can_confirm_sent_history(session: &ChatSession) -> bool {
    !session.closed
        && session.runtime.interruption.is_none()
        && !session.planner_paused()
        && session.runner_lease.is_none()
        && !is_non_interactive_thread(&session.thread)
}

pub(super) fn pause_for_sent_history(
    session: &mut ChatSession,
    previous: refact_chat_api::SentProviderHistory,
    candidate: refact_chat_api::SentProviderHistory,
    request_digest: [u8; 32],
    dispatch: DispatchStamp,
    oauth_epoch: Option<u64>,
) {
    let id = format!("{SENT_HISTORY_PAUSE_PREFIX}{}", uuid::Uuid::new_v4());
    let command = format!(
        "The next reply would send a different version of previously sent history to the same provider. No reply has been sent. The provider may not reuse its prompt cache, which can increase input cost.\n\nPreviously sent history items: {}. Prepared history items: {}.\n\nForce and Continue approves this prepared request once. Stop keeps the previous checkpoint. Neither option changes saved messages.",
        previous.len, candidate.len,
    );
    session.sent_history_confirmation = Some(SentHistoryConfirmation {
        id: id.clone(),
        previous,
        candidate,
        request_digest,
        dispatch,
        oauth_epoch,
        approved: false,
        draft_id: None,
    });
    session.discard_draft_for_pause();
    session
        .abort_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    session.set_paused_with_reasons_and_auto_approved(
        vec![crate::chat::types::PauseReason {
            reason_type: "confirmation".into(),
            tool_name: CACHE_GUARD_TOOL_NAME.into(),
            command,
            rule: "Previously sent provider history changed".into(),
            tool_call_id: id,
            integr_config_path: None,
        }],
        Vec::new(),
        None,
    );
}

pub fn is_cache_guard_pause_id(tool_call_id: &str) -> bool {
    tool_call_id.starts_with("cacheguard_")
}

pub fn is_cache_guard_pause_reason(reason: &crate::chat::types::PauseReason) -> bool {
    reason.tool_name == CACHE_GUARD_TOOL_NAME || is_cache_guard_pause_id(&reason.tool_call_id)
}

pub fn cache_guard_event_message(payload: Value, summary: impl Into<String>) -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        "chat.cache_guard",
        payload,
        summary,
    )
}

pub async fn is_guard_enabled(app: AppState, model_id: &str, session: &ChatSession) -> bool {
    if is_non_interactive_thread(&session.thread) {
        return false;
    }

    is_guard_enabled_for_task_meta(app, model_id, session.thread.task_meta.as_ref()).await
}

async fn is_guard_enabled_for_task_meta(
    app: AppState,
    model_id: &str,
    task_meta: Option<&TaskMeta>,
) -> bool {
    if task_meta.is_some_and(|meta| is_task_management_role(&meta.role)) {
        return false;
    }

    model_supports_cache_guard(app, model_id).await
}

fn is_task_management_role(role: &str) -> bool {
    matches!(
        role,
        "planner" | "agent" | "agents" | "task_agent" | "subchats"
    )
}

pub fn is_non_interactive_thread(thread: &ThreadParams) -> bool {
    if thread
        .task_meta
        .as_ref()
        .is_some_and(|meta| is_task_management_role(&meta.role))
    {
        return true;
    }

    if thread.buddy_meta.is_some() {
        return true;
    }

    thread
        .link_type
        .as_deref()
        .is_some_and(is_subagentic_link_type)
}

fn is_subagentic_link_type(link_type: &str) -> bool {
    !matches!(link_type, "handoff" | "mode_transition" | "branch")
}

async fn model_supports_cache_guard(app: AppState, model_id: &str) -> bool {
    crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
        .await
        .ok()
        .and_then(|caps| crate::caps::resolve_chat_model(caps, model_id).ok())
        .is_some_and(|record| chat_model_supports_cache_guard(&record))
}

fn chat_model_supports_cache_guard(record: &ChatModelRecord) -> bool {
    record.base.supports_cache_control
}

pub fn sanitize_body_for_cache_guard(value: &Value) -> Value {
    sanitize_value_with_parent(value, true, None)
}

#[cfg(test)]
fn body_for_cache_guard(value: &Value) -> Value {
    body_for_cache_guard_with_boundary(value, anthropic_cache_prefix_boundary(value))
}

fn body_for_cache_guard_with_boundary(
    value: &Value,
    boundary: Option<AnthropicCachePrefixBoundary>,
) -> Value {
    match boundary {
        Some(boundary) => sanitize_anthropic_cache_prefix(value, boundary),
        None => sanitize_body_for_cache_guard(value),
    }
}

pub fn is_append_only_prefix(prev: &Value, next: &Value) -> bool {
    is_append_only_prefix_inner(prev, next, None, true)
}

fn has_anthropic_explicit_cache_markers(value: &Value) -> bool {
    count_anthropic_cache_control_markers(value) > 0
}

fn count_anthropic_cache_control_markers(value: &Value) -> usize {
    count_cache_control_markers(value.get("system"))
        + count_cache_control_markers(value.get("messages"))
        + count_cache_control_markers(value.get("tools"))
}

fn count_cache_control_markers(value: Option<&Value>) -> usize {
    let Some(value) = value else {
        return 0;
    };
    match value {
        Value::Array(values) => values
            .iter()
            .map(|item| {
                item.get("cache_control").map_or(0, |_| 1)
                    + count_cache_control_markers(item.get("content"))
            })
            .sum(),
        _ => 0,
    }
}

#[derive(Clone, Copy)]
enum AnthropicCachePrefixBoundary {
    Messages {
        message_index: usize,
        content_index: usize,
    },
    System(usize),
    Tools(usize),
}

fn anthropic_cache_prefix_boundary(value: &Value) -> Option<AnthropicCachePrefixBoundary> {
    if let Some((message_index, content_index)) = value
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| last_message_cache_marker_index(messages))
    {
        return Some(AnthropicCachePrefixBoundary::Messages {
            message_index,
            content_index,
        });
    }

    if let Some(index) = value
        .get("system")
        .and_then(Value::as_array)
        .and_then(|values| last_direct_cache_marker_index(values))
    {
        return Some(AnthropicCachePrefixBoundary::System(index));
    }

    value
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|values| last_direct_cache_marker_index(values))
        .map(AnthropicCachePrefixBoundary::Tools)
}

fn sanitize_anthropic_cache_prefix(value: &Value, boundary: AnthropicCachePrefixBoundary) -> Value {
    let Some(object) = value.as_object() else {
        return sanitize_body_for_cache_guard(value);
    };

    let mut out = Map::new();
    for (key, value) in object {
        if is_ignored_key(key, true, None) {
            continue;
        }
        let sanitized = match boundary {
            AnthropicCachePrefixBoundary::Messages {
                message_index,
                content_index,
            } => {
                if key == "messages" {
                    Some(sanitize_messages_through_cache_marker(
                        value,
                        message_index,
                        content_index,
                    ))
                } else {
                    Some(sanitize_value_with_parent(value, false, Some(key)))
                }
            }
            AnthropicCachePrefixBoundary::System(index) => match key.as_str() {
                "messages" => None,
                "system" => Some(sanitize_array_through_cache_marker(value, index, "system")),
                _ => Some(sanitize_value_with_parent(value, false, Some(key))),
            },
            AnthropicCachePrefixBoundary::Tools(index) => match key.as_str() {
                "messages" | "system" => None,
                "tools" => Some(sanitize_array_through_cache_marker(value, index, "tools")),
                _ => Some(sanitize_value_with_parent(value, false, Some(key))),
            },
        };
        if let Some(sanitized) = sanitized {
            out.insert(key.clone(), sanitized);
        }
    }
    Value::Object(out)
}

fn sanitize_array_through_cache_marker(value: &Value, index: usize, parent_key: &str) -> Value {
    let Some(values) = value.as_array() else {
        return sanitize_value_with_parent(value, false, Some(parent_key));
    };
    let truncated = Value::Array(
        values
            .iter()
            .take(index + 1)
            .map(|value| sanitize_value_with_parent(value, false, Some(parent_key)))
            .collect(),
    );
    canonicalize_content_shape(truncated, Some(parent_key))
}

fn sanitize_messages_through_cache_marker(
    value: &Value,
    message_index: usize,
    content_index: usize,
) -> Value {
    let Some(messages) = value.as_array() else {
        return sanitize_value_with_parent(value, false, Some("messages"));
    };
    Value::Array(
        messages
            .iter()
            .enumerate()
            .take(message_index + 1)
            .map(|(index, message)| {
                if index == message_index {
                    sanitize_message_through_cache_marker(message, content_index)
                } else {
                    sanitize_value_with_parent(message, false, Some("messages"))
                }
            })
            .collect(),
    )
}

fn sanitize_message_through_cache_marker(value: &Value, content_index: usize) -> Value {
    let Some(message) = value.as_object() else {
        return sanitize_value_with_parent(value, false, Some("messages"));
    };
    let mut out = Map::new();
    for (key, value) in message {
        if is_ignored_key(key, false, None) {
            continue;
        }
        let sanitized = if key == "content" {
            sanitize_array_through_cache_marker(value, content_index, "content")
        } else {
            sanitize_value_with_parent(value, false, Some(key))
        };
        out.insert(key.clone(), sanitized);
    }
    Value::Object(out)
}

fn last_direct_cache_marker_index(values: &[Value]) -> Option<usize> {
    values
        .iter()
        .rposition(|value| value.get("cache_control").is_some())
}

fn last_message_cache_marker_index(messages: &[Value]) -> Option<(usize, usize)> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            let content_index = message
                .get("content")
                .and_then(Value::as_array)
                .and_then(|content| last_direct_cache_marker_index(content))?;
            Some((index, content_index))
        })
}

fn is_append_only_prefix_inner(
    prev: &Value,
    next: &Value,
    parent_key: Option<&str>,
    top_level: bool,
) -> bool {
    match (prev, next) {
        (Value::Null, Value::Null)
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Number(_), Value::Number(_))
        | (Value::String(_), Value::String(_)) => prev == next,
        (Value::Array(a), Value::Array(b)) => {
            if matches!(parent_key, Some("messages" | "input")) {
                return a.len() <= b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(old_item, new_item)| old_item == new_item);
            }
            a == b
        }
        (Value::Object(a), Value::Object(b)) => {
            let a_keys = a
                .keys()
                .filter(|key| !is_ignored_key(key, top_level, parent_key))
                .count();
            let b_keys = b
                .keys()
                .filter(|key| !is_ignored_key(key, top_level, parent_key))
                .count();
            if a_keys != b_keys {
                return false;
            }
            a.iter()
                .filter(|(key, _)| !is_ignored_key(key, top_level, parent_key))
                .all(|(key, old_v)| {
                    b.get(key)
                        .map(|new_v| is_append_only_prefix_inner(old_v, new_v, Some(key), false))
                        .unwrap_or(false)
                })
        }
        _ => false,
    }
}

fn is_anthropic_cache_prefix_compatible(prev: &Value, next: &Value) -> bool {
    is_anthropic_cache_prefix_inner(prev, next, None, true, false)
}

fn is_anthropic_cache_prefix_inner(
    prev: &Value,
    next: &Value,
    parent_key: Option<&str>,
    top_level: bool,
    content_append_ok: bool,
) -> bool {
    match (prev, next) {
        (Value::Null, Value::Null)
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Number(_), Value::Number(_))
        | (Value::String(_), Value::String(_)) => prev == next,
        (Value::Array(a), Value::Array(b)) => {
            if matches!(parent_key, Some("messages")) || content_append_ok {
                return a.len() <= b.len()
                    && a.iter().zip(b.iter()).all(|(old_item, new_item)| {
                        is_anthropic_cache_prefix_inner(old_item, new_item, None, false, false)
                    });
            }
            a == b
        }
        (Value::Object(a), Value::Object(b)) => {
            let a_keys = a
                .keys()
                .filter(|key| !is_ignored_key(key, top_level, parent_key))
                .count();
            let b_keys = b
                .keys()
                .filter(|key| !is_ignored_key(key, top_level, parent_key))
                .count();
            if a_keys != b_keys {
                return false;
            }
            a.iter()
                .filter(|(key, _)| !is_ignored_key(key, top_level, parent_key))
                .all(|(key, old_v)| {
                    let allow_content_append = key == "content" && a.get("role") == b.get("role");
                    b.get(key)
                        .map(|new_v| {
                            if top_level && key == "messages" {
                                return is_anthropic_messages_prefix(old_v, new_v);
                            }
                            is_anthropic_cache_prefix_inner(
                                old_v,
                                new_v,
                                Some(key),
                                false,
                                allow_content_append,
                            )
                        })
                        .unwrap_or(false)
                })
        }
        _ => false,
    }
}

// The previous request's last message may be cut at its cache marker; a lone text block left
// there is collapsed to its text, and the next request may carry the blocks that followed it.
fn is_anthropic_messages_prefix(prev: &Value, next: &Value) -> bool {
    let (Value::Array(a), Value::Array(b)) = (prev, next) else {
        return is_anthropic_cache_prefix_inner(prev, next, Some("messages"), false, false);
    };
    a.len() <= b.len()
        && a.iter()
            .zip(b.iter())
            .enumerate()
            .all(|(index, (old_item, new_item))| {
                let expanded = (index + 1 == a.len())
                    .then(|| expand_collapsed_content(old_item, new_item))
                    .flatten();
                is_anthropic_cache_prefix_inner(
                    expanded.as_ref().unwrap_or(old_item),
                    new_item,
                    None,
                    false,
                    false,
                )
            })
}

fn expand_collapsed_content(prev: &Value, next: &Value) -> Option<Value> {
    let Value::String(text) = prev.get("content")? else {
        return None;
    };
    next.get("content")?.as_array()?;
    let mut expanded = prev.clone();
    expanded["content"] = serde_json::json!([{"type": "text", "text": text}]);
    Some(expanded)
}

pub fn unified_json_diff(prev: &Value, next: &Value) -> String {
    let prev_pretty = serde_json::to_string_pretty(prev).unwrap_or_else(|_| prev.to_string());
    let next_pretty = serde_json::to_string_pretty(next).unwrap_or_else(|_| next.to_string());

    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .diff_lines(&prev_pretty, &next_pretty);

    diff.unified_diff()
        .context_radius(6)
        .header("previous", "current")
        .to_string()
}

fn cap_cache_guard_diff(diff: &str) -> String {
    let char_count = diff.chars().count();
    if char_count <= CACHE_GUARD_DIFF_MAX_CHARS {
        return diff.to_string();
    }

    let kept: String = diff.chars().take(CACHE_GUARD_DIFF_MAX_CHARS).collect();
    let omitted = char_count - CACHE_GUARD_DIFF_MAX_CHARS;
    let notice = CACHE_GUARD_DIFF_TRUNCATION_NOTICE.replace("{omitted}", &omitted.to_string());
    format!("{kept}{notice}")
}

fn preview_body_for_cache_guard_diff(value: &Value) -> Value {
    preview_value_for_cache_guard_diff(value, None)
}

fn preview_value_for_cache_guard_diff(value: &Value, parent_key: Option<&str>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                out.insert(
                    key.clone(),
                    preview_value_for_cache_guard_diff(value, Some(key.as_str())),
                );
            }
            Value::Object(out)
        }
        Value::Array(values) => {
            let omitted = values
                .len()
                .saturating_sub(CACHE_GUARD_PREVIEW_ARRAY_MAX_ITEMS);
            let mut preview_values: Vec<Value> = values
                .iter()
                .take(CACHE_GUARD_PREVIEW_ARRAY_MAX_ITEMS)
                .map(|value| preview_value_for_cache_guard_diff(value, parent_key))
                .collect();
            if omitted > 0 {
                preview_values.push(json_summary_cache_guard_preview(format!(
                    "[cache guard preview truncated: total_items={} retained_items={} omitted_items={}]",
                    values.len(),
                    values.len() - omitted,
                    omitted
                )));
            }
            Value::Array(preview_values)
        }
        Value::String(text) => {
            Value::String(redact_and_truncate_cache_guard_preview(text, parent_key))
        }
        scalar => scalar.clone(),
    }
}

fn json_summary_cache_guard_preview(summary: String) -> Value {
    let mut out = Map::new();
    out.insert(
        "__cache_guard_preview__".to_string(),
        Value::String(summary),
    );
    Value::Object(out)
}

fn redact_and_truncate_cache_guard_preview(text: &str, parent_key: Option<&str>) -> String {
    let redacted = if parent_key.is_some_and(is_sensitive_key) {
        "[REDACTED]".to_string()
    } else {
        redact_common_secret_patterns(text)
    };
    if parent_key.is_some_and(is_payload_text_key) {
        return fingerprint_cache_guard_payload(&redacted);
    }
    truncate_cache_guard_preview(&redacted)
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase();
    normalized.contains("api_key")
        || normalized.contains("apikey")
        || normalized.contains("auth_token")
        || normalized.contains("authorization")
        || normalized.contains("bearer")
        || normalized.contains("password")
        || normalized.contains("secret")
        || normalized == "token"
        || normalized.ends_with("_token")
}

fn is_payload_text_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "arguments"
            | "content"
            | "description"
            | "instructions"
            | "m_content"
            | "output"
            | "prompt"
            | "system"
            | "text"
    )
}

fn fingerprint_cache_guard_payload(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let digest_hex = hex::encode(digest);
    format!(
        "[redacted text chars={} sha256={}]",
        text.chars().count(),
        &digest_hex[..16]
    )
}

fn redact_common_secret_patterns(text: &str) -> String {
    let mut redacted = text.to_string();
    for (regex, replacement) in CACHE_GUARD_REDACTION_PATTERNS.iter() {
        redacted = regex.replace_all(&redacted, *replacement).to_string();
    }
    redacted
}

fn truncate_cache_guard_preview(text: &str) -> String {
    let char_count = text.chars().count();
    if char_count <= CACHE_GUARD_PREVIEW_STRING_MAX_CHARS {
        return text.to_string();
    }
    let kept: String = text
        .chars()
        .take(CACHE_GUARD_PREVIEW_STRING_MAX_CHARS)
        .collect();
    format!(
        "{kept}…[truncated {} chars]",
        char_count - CACHE_GUARD_PREVIEW_STRING_MAX_CHARS
    )
}

pub async fn estimate_extra_cache_miss_usd(
    app: AppState,
    model_id: &str,
    previous_sanitized: Arc<Value>,
) -> Option<f64> {
    let pricing = crate::providers::pricing::lookup_model_pricing(&app.gcx, model_id).await?;
    let cache_read_rate = pricing.cache_read?;
    if pricing.prompt <= cache_read_rate {
        return Some(0.0);
    }

    let model_rec = {
        let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
            .await
            .ok()?;
        crate::caps::resolve_chat_model(caps, model_id).ok()?
    };
    let tokenizer = cached_tokenizer(app.gcx, &model_rec.base)
        .await
        .ok()
        .flatten();
    let cached_tokens = tokio::task::spawn_blocking(move || {
        let previous_pretty = serde_json::to_string_pretty(previous_sanitized.as_ref()).ok()?;
        Some(count_text_tokens_with_fallback(tokenizer, &previous_pretty))
    })
    .await
    .ok()
    .flatten()?;
    let delta_rate = pricing.prompt - cache_read_rate;
    Some((cached_tokens as f64) * delta_rate / 1_000_000.0)
}

#[cfg(test)]
pub async fn check_or_pause_cache_guard(
    app: AppState,
    session_arc: Arc<AMutex<crate::chat::types::ChatSession>>,
    model_id: &str,
    request_body: &Value,
) -> Result<CacheGuardOutcome, String> {
    check_or_pause_cache_guard_with_history(app, session_arc, model_id, request_body, false, None)
        .await
}

pub(super) async fn check_or_pause_cache_guard_with_history(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    model_id: &str,
    request_body: &Value,
    confirmed_history_change: bool,
    goal_run: Option<&super::generation::GoalStreamExecution>,
) -> Result<CacheGuardOutcome, String> {
    let (task_meta, non_interactive) = {
        let session = session_arc.lock().await;
        (
            session.thread.task_meta.clone(),
            is_non_interactive_thread(&session.thread),
        )
    };
    let has_explicit_markers = has_anthropic_explicit_cache_markers(request_body);
    if !has_explicit_markers {
        return Ok(CacheGuardOutcome::Pass(None));
    }

    if non_interactive {
        return Ok(CacheGuardOutcome::Pass(None));
    }

    if !is_guard_enabled_for_task_meta(app.clone(), model_id, task_meta.as_ref()).await {
        return Ok(CacheGuardOutcome::Pass(None));
    }

    // OpenAI Responses API stateful mode: when previous_response_id is present,
    // the server handles caching via response chaining. The request body intentionally
    // sends only tail items (not the full conversation), so the append-only prefix
    // check does not apply.
    if request_body
        .get("previous_response_id")
        .is_some_and(|v| !v.is_null())
    {
        return Ok(CacheGuardOutcome::Pass(None));
    }

    let sanitized = Arc::new(body_for_cache_guard_with_boundary(
        request_body,
        anthropic_cache_prefix_boundary(request_body),
    ));

    let (request_generation, reset_generation, maybe_violation_prev) = {
        let mut session = session_arc.lock().await;
        if goal_run.is_some_and(|pin| !pin.matches(&session)) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.into());
        }
        session.cache_guard_request_generation = session
            .cache_guard_request_generation
            .checked_add(1)
            .expect("cache guard request generation overflow");
        let request_generation = session.cache_guard_request_generation;
        let reset_generation = session.cache_guard_reset_generation;
        if session.cache_guard_force_next || confirmed_history_change {
            (request_generation, reset_generation, None)
        } else if let Some(prev) = session.cache_guard_snapshot.as_ref() {
            if cache_prefix_compatible(prev, &sanitized, has_explicit_markers) {
                (request_generation, reset_generation, None)
            } else {
                (
                    request_generation,
                    reset_generation,
                    Some((prev.clone(), session.cache_guard_snapshot_generation)),
                )
            }
        } else {
            (request_generation, reset_generation, None)
        }
    };

    let Some((previous, previous_generation)) = maybe_violation_prev else {
        return Ok(CacheGuardOutcome::Pass(Some(CacheGuardSnapshot {
            body: sanitized,
            request_generation,
            reset_generation,
        })));
    };

    let mut diff = unified_json_diff(
        &preview_body_for_cache_guard_diff(&previous),
        &preview_body_for_cache_guard_diff(&sanitized),
    );
    diff.push_str(CACHE_GUARD_DIFF_PREVIEW_NOTICE);
    let diff = cap_cache_guard_diff(&diff);
    let estimated_extra_usd = cached_prefix_estimate(
        &app,
        &session_arc,
        previous_generation,
        reset_generation,
        model_id,
    );

    let reason = {
        let mut session = session_arc.lock().await;
        if goal_run.is_some_and(|pin| !pin.matches(&session)) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.into());
        }
        if session.cache_guard_force_next {
            return Ok(CacheGuardOutcome::Pass(Some(CacheGuardSnapshot {
                body: sanitized,
                request_generation,
                reset_generation,
            })));
        }
        if let Some(outcome) = cache_guard_outcome_if_snapshot_changed(
            session.cache_guard_snapshot.as_ref(),
            &previous,
            &sanitized,
            has_explicit_markers,
            request_generation,
            reset_generation,
        ) {
            return Ok(outcome);
        }
        session.discard_draft_for_pause();
        session
            .abort_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let mut summary =
            format!("Prompt cache append-only prefix check failed for model `{model_id}`.\n\n");
        if let Some(extra) = estimated_extra_usd {
            summary.push_str(&format!(
                "Estimated extra cost if cache miss occurs: `${extra:.6}` USD.\n\n"
            ));
        }
        summary.push_str("Unified diff (sanitized provider request body):\n\n");
        summary.push_str("```diff\n");
        summary.push_str(&diff);
        summary.push_str("\n```\n");

        let reasons = vec![crate::chat::types::PauseReason {
            reason_type: "confirmation".to_string(),
            tool_name: CACHE_GUARD_TOOL_NAME.to_string(),
            command: summary.clone(),
            rule: CACHE_GUARD_RULE.to_string(),
            tool_call_id: CACHE_GUARD_TOOL_CALL_ID.to_string(),
            integr_config_path: None,
        }];
        session.set_paused_with_reasons_and_auto_approved(reasons, Vec::new(), None);
        summary
    };

    Ok(CacheGuardOutcome::Paused {
        reason,
    })
}

fn cache_guard_outcome_if_snapshot_changed(
    current: Option<&Value>,
    captured_previous: &Value,
    sanitized: &Arc<Value>,
    has_explicit_markers: bool,
    request_generation: u64,
    reset_generation: u64,
) -> Option<CacheGuardOutcome> {
    if current == Some(captured_previous) {
        return None;
    }
    let Some(current) = current else {
        return Some(CacheGuardOutcome::Pass(Some(CacheGuardSnapshot {
            body: sanitized.clone(),
            request_generation,
            reset_generation,
        })));
    };
    if cache_prefix_compatible(current, sanitized, has_explicit_markers) {
        Some(CacheGuardOutcome::Pass(Some(CacheGuardSnapshot {
            body: sanitized.clone(),
            request_generation,
            reset_generation,
        })))
    } else {
        None
    }
}

fn cache_prefix_compatible(prev: &Value, next: &Value, has_explicit_markers: bool) -> bool {
    is_append_only_prefix(prev, next)
        || has_explicit_markers && is_anthropic_cache_prefix_compatible(prev, next)
}

// `cache_guard_snapshot` is an in-memory-only canonical provider request body for
// cache-prefix comparison; trajectory persistence intentionally omits it.
pub async fn commit_cache_guard_snapshot(
    session_arc: Arc<AMutex<crate::chat::types::ChatSession>>,
    snapshot: CacheGuardSnapshot,
    estimate: Option<(AppState, String)>,
) {
    let CacheGuardSnapshot {
        body,
        request_generation,
        reset_generation,
    } = snapshot;
    let forecast_body = estimate.and_then(|(app, model)| {
        let permit = PREFIX_ESTIMATE_SLOTS.try_acquire().ok()?;
        Some((app, model, body.clone(), permit))
    });
    let body = match Arc::try_unwrap(body) {
        Ok(unique) => unique,
        Err(shared) => {
            let Ok(body) = tokio::task::spawn_blocking(move || Arc::unwrap_or_clone(shared)).await
            else {
                return;
            };
            body
        }
    };
    let mut session = session_arc.lock().await;
    if request_generation <= session.cache_guard_snapshot_generation
        || reset_generation != session.cache_guard_reset_generation
    {
        return;
    }
    session.cache_guard_snapshot = Some(body);
    session.cache_guard_snapshot_generation = request_generation;
    session.cache_guard_force_next = false;
    drop(session);
    if let Some((app, model_id, body, permit)) = forecast_body {
        schedule_prefix_estimate(
            app,
            &session_arc,
            request_generation,
            reset_generation,
            model_id,
            body,
            permit,
        );
    }
}

fn is_ignored_key(key: &str, top_level: bool, parent_key: Option<&str>) -> bool {
    RECURSIVELY_IGNORED_KEYS.contains(&key)
        || (matches!(key, "started_at_ms" | "completed_at_ms") && parent_key == Some("tool_calls"))
        || top_level && TOP_LEVEL_IGNORED_KEYS.contains(&key)
}

fn sanitize_value_with_parent(value: &Value, top_level: bool, parent_key: Option<&str>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                if is_ignored_key(key, top_level, parent_key) {
                    continue;
                }
                out.insert(
                    key.clone(),
                    sanitize_value_with_parent(value, false, Some(key)),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => canonicalize_content_shape(
            Value::Array(
                arr.iter()
                    .map(|value| sanitize_value_with_parent(value, false, parent_key))
                    .collect(),
            ),
            parent_key,
        ),
        _ => value.clone(),
    }
}

pub(super) fn canonicalize_content_shape(value: Value, parent_key: Option<&str>) -> Value {
    if parent_key != Some("content") {
        return value;
    }
    let Value::Array(items) = &value else {
        return value;
    };
    let [Value::Object(block)] = items.as_slice() else {
        return value;
    };
    if block.len() != 2 || block.get("type").and_then(Value::as_str) != Some("text") {
        return value;
    }
    match block.get("text") {
        Some(Value::String(text)) => Value::String(text.clone()),
        _ => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_schema_timing_fields_remain_semantic() {
        let prev = sanitize_body_for_cache_guard(&json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "name": "schedule",
                "input_schema": {"properties": {"started_at_ms": {"type": "integer"}}}
            }]
        }));
        let next = sanitize_body_for_cache_guard(&json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "name": "schedule",
                "input_schema": {"properties": {"started_at_ms": {"type": "string"}}}
            }]
        }));

        assert!(next["tools"][0]["input_schema"]["properties"]
            .get("started_at_ms")
            .is_some());
        assert!(!is_append_only_prefix(&prev, &next));
    }

    #[test]
    fn canonicalized_content_still_detects_real_text_changes() {
        let prev = sanitize_body_for_cache_guard(&json!({
            "messages": [{"role": "tool", "content": "old output", "tool_call_id": "call_1"}]
        }));
        let next = sanitize_body_for_cache_guard(&json!({
            "messages": [{
                "role": "tool",
                "content": [{"type": "text", "text": "new output", "cache_control": {"type": "ephemeral"}}],
                "tool_call_id": "call_1"
            }]
        }));

        assert!(!is_append_only_prefix(&prev, &next));
    }

    #[test]
    fn canonicalization_only_collapses_a_lone_plain_text_block() {
        let cases = [
            json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]),
            json!([{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]),
            json!([{"type": "text", "text": "a", "extra": true}]),
            json!([{"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}]),
        ];
        for content in cases {
            let sanitized = sanitize_body_for_cache_guard(&json!({
                "messages": [{"role": "user", "content": content.clone()}]
            }));
            assert!(
                sanitized["messages"][0]["content"].is_array(),
                "content must stay an array: {content}"
            );
        }

        let collapsed = sanitize_body_for_cache_guard(&json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}}]
            }]
        }));
        assert_eq!(collapsed["messages"][0]["content"], json!("a"));
    }

    #[test]
    fn test_tools_array_strict_equality() {
        let tool_a =
            json!({"type": "function", "function": {"name": "tool_a", "description": "A"}});
        let tool_b =
            json!({"type": "function", "function": {"name": "tool_b", "description": "B"}});

        // Identical tools → OK
        let prev = json!({"messages": [1], "tools": [tool_a.clone()]});
        let next = json!({"messages": [1, 2], "tools": [tool_a.clone()]});
        assert!(is_append_only_prefix(&prev, &next));

        // New tool appended mid-session → violation (breaks LLM cache prefix)
        let next_extra = json!({"messages": [1, 2], "tools": [tool_a.clone(), tool_b.clone()]});
        assert!(!is_append_only_prefix(&prev, &next_extra));

        // Tool removed mid-session → violation
        let prev2 = json!({"messages": [1], "tools": [tool_a.clone(), tool_b.clone()]});
        let next_removed = json!({"messages": [1, 2], "tools": [tool_a.clone()]});
        assert!(!is_append_only_prefix(&prev2, &next_removed));

        // Tool description changed mid-session → violation
        let tool_a_changed =
            json!({"type": "function", "function": {"name": "tool_a", "description": "Changed"}});
        let next_changed = json!({"messages": [1, 2], "tools": [tool_a_changed]});
        assert!(!is_append_only_prefix(&prev, &next_changed));
    }

    #[tokio::test]
    async fn cache_guard_allows_anthropic_suffix_changes_after_explicit_cache_marker() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));
        let prev_body = json!({
            "model": "test",
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]
            }]
        });
        {
            let mut session = session_arc.lock().await;
            session.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
        }

        let next_body = json!({
            "model": "test",
            "messages": [
                {
                    "role": "user",
                    "content": [{"type": "text", "text": "hello"}]
                },
                {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "changed suffix"}]
                },
                {
                    "role": "user",
                    "content": [{"type": "text", "text": "continue", "cache_control": {"type": "ephemeral"}}]
                }
            ]
        });
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        assert!(matches!(outcome, CacheGuardOutcome::Pass(Some(_))));
        let session = session_arc.lock().await;
        assert!(session.runtime.pause_reasons.is_empty());
    }

    #[tokio::test]
    async fn cache_guard_skips_requests_without_explicit_cache_markers() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));
        let prev_body = json!({
            "model": "test",
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]
            }]
        });
        let previous_snapshot = body_for_cache_guard(&prev_body);
        {
            let mut session = session_arc.lock().await;
            session.cache_guard_snapshot = Some(previous_snapshot.clone());
        }

        let next_body = json!({
            "model": "test",
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_function_test_1",
                    "name": "cat",
                    "input": {"paths": "refact-agent/gui/src/components/Buttons/index.tsx"}
                }]
            }]
        });
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        assert!(matches!(outcome, CacheGuardOutcome::Pass(None)));
        let session = session_arc.lock().await;
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(
            session.cache_guard_snapshot.as_ref(),
            Some(&previous_snapshot)
        );
    }

    #[tokio::test]
    async fn cache_guard_pauses_when_anthropic_explicit_cache_prefix_changes() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));
        let prev_body = json!({
            "model": "test",
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]
            }]
        });
        {
            let mut session = session_arc.lock().await;
            session.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
        }

        let next_body = json!({
            "model": "test",
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "changed", "cache_control": {"type": "ephemeral"}}]
            }]
        });
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        assert!(matches!(outcome, CacheGuardOutcome::Paused { .. }));
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.pause_reasons.len(), 1);
    }

    fn screenshot_message(text: &str) -> Value {
        json!({
            "role": "user",
            "content": [
                {"type": "text", "text": text},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
            ]
        })
    }

    fn with_marker_on_first_block(mut message: Value) -> Value {
        message["content"][0]["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
        message
    }

    fn tool_round_after(first: Value) -> Value {
        json!({
            "model": "test",
            "messages": [
                first,
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "cat", "input": {"paths": "a.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "ok", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}
            ]
        })
    }

    async fn guard_pauses(prev_body: Value, next_body: Value) -> bool {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session_arc = Arc::new(tokio::sync::Mutex::new(session_with_task_role(None)));
        session_arc.lock().await.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();
        let pause_reasons = session_arc.lock().await.runtime.pause_reasons.len();
        match outcome {
            CacheGuardOutcome::Pass(Some(_)) => {
                assert_eq!(pause_reasons, 0);
                false
            }
            CacheGuardOutcome::Paused {
                ..
            } => {
                assert_eq!(pause_reasons, 1);
                true
            }
            _ => panic!("unexpected cache guard outcome"),
        }
    }

    #[tokio::test]
    async fn cache_guard_allows_the_turn_after_a_screenshot_cached_through_its_text() {
        let prev_body = json!({
            "model": "test",
            "messages": [with_marker_on_first_block(screenshot_message("what is wrong here?"))]
        });
        let next_body = tool_round_after(screenshot_message("what is wrong here?"));
        assert!(!guard_pauses(prev_body, next_body).await);
    }

    #[tokio::test]
    async fn cache_guard_allows_a_cached_lone_text_to_gain_blocks() {
        let prev_body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}
            ]}]
        });
        let next_body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hello"},
                {"type": "text", "text": "continue", "cache_control": {"type": "ephemeral"}}
            ]}]
        });
        assert!(!guard_pauses(prev_body, next_body).await);
    }

    #[tokio::test]
    async fn cache_guard_pauses_when_text_cached_before_a_screenshot_changes() {
        let prev_body = json!({
            "model": "test",
            "messages": [with_marker_on_first_block(screenshot_message("what is wrong here?"))]
        });
        let image = screenshot_message("")["content"][1].clone();
        let reordered = json!({
            "role": "user",
            "content": [image, {"type": "text", "text": "what is wrong here?"}]
        });
        let mut reassigned = screenshot_message("what is wrong here?");
        reassigned["role"] = json!("assistant");
        for next_first in [
            screenshot_message("what is wrong there?"),
            reordered,
            reassigned,
        ] {
            let next_body = tool_round_after(next_first.clone());
            assert!(
                guard_pauses(prev_body.clone(), next_body).await,
                "{next_first}"
            );
        }
    }

    #[tokio::test]
    async fn cache_guard_pauses_when_earlier_or_nested_text_gains_blocks() {
        let marker = json!({"type": "ephemeral", "ttl": "1h"});
        let image = screenshot_message("")["content"][1].clone();
        let system_grows = (
            json!({
                "model": "test",
                "system": "rules",
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "hello", "cache_control": marker}
                ]}]
            }),
            json!({
                "model": "test",
                "system": [{"type": "text", "text": "rules"}, {"type": "text", "text": "more rules"}],
                "messages": [
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": "hi"},
                    {"role": "user", "content": [{"type": "text", "text": "next", "cache_control": marker}]}
                ]
            }),
        );
        let earlier_message_grows = (
            json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": "first"},
                    {"role": "assistant", "content": "reply"},
                    {"role": "user", "content": [{"type": "text", "text": "second", "cache_control": marker}]}
                ]
            }),
            json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "first"}, image.clone()]},
                    {"role": "assistant", "content": "reply"},
                    {"role": "user", "content": "second"},
                    {"role": "assistant", "content": "more"},
                    {"role": "user", "content": [{"type": "text", "text": "third", "cache_control": marker}]}
                ]
            }),
        );
        let nested_result_grows = (
            json!({
                "model": "test",
                "messages": [{"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "ok", "cache_control": marker}
                ]}]
            }),
            json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call_1",
                        "content": [{"type": "text", "text": "ok"}, image]
                    }]},
                    {"role": "assistant", "content": "seen"},
                    {"role": "user", "content": [{"type": "text", "text": "next", "cache_control": marker}]}
                ]
            }),
        );
        let tool_input = |content: Value| {
            json!({"role": "assistant", "content": [{
                "type": "tool_use",
                "id": "call_1",
                "name": "delegate",
                "input": {"messages": [{"role": "user", "content": content}]}
            }]})
        };
        let answered_then_marked = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "content": "done"},
            {"type": "text", "text": "next", "cache_control": marker}
        ]});
        let tool_input_messages_grow = (
            json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": "start"},
                    tool_input(json!("prompt")),
                    answered_then_marked.clone()
                ]
            }),
            json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": "start"},
                    tool_input(json!([
                        {"type": "text", "text": "prompt"},
                        {"type": "text", "text": "extra"}
                    ])),
                    answered_then_marked,
                    {"role": "assistant", "content": "more"},
                    {"role": "user", "content": [{"type": "text", "text": "again", "cache_control": marker}]}
                ]
            }),
        );
        for (name, (prev_body, next_body)) in [
            ("system", system_grows),
            ("earlier message", earlier_message_grows),
            ("nested tool result", nested_result_grows),
            ("messages inside tool input", tool_input_messages_grow),
        ] {
            assert!(guard_pauses(prev_body, next_body).await, "{name}");
        }
    }

    #[test]
    fn cache_guard_diff_preview_redacts_secrets_and_truncates_large_strings() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": format!("Bearer sk-secret-123 api_key=abcd {}", "x".repeat(400))
            }],
            "metadata": {
                "auth_token": "raw-token-value",
                "safe_preview": "x".repeat(400)
            }
        });

        let preview = preview_body_for_cache_guard_diff(&body);
        let preview_text = serde_json::to_string(&preview).unwrap();

        assert!(!preview_text.contains("sk-secret-123"));
        assert!(!preview_text.contains("api_key=abcd"));
        assert!(!preview_text.contains("raw-token-value"));
        assert!(preview_text.contains("[redacted text chars="));
        assert!(preview_text.contains("sha256="));
        assert!(preview_text.contains("[truncated"));
    }

    #[test]
    fn cache_guard_redaction_patterns_are_cached_and_preserve_output() {
        assert_eq!(
            redact_common_secret_patterns("Bearer abc.def sk-secret-123 api_key=abcd"),
            "Bearer [REDACTED] [REDACTED_SECRET] api_key=[REDACTED]"
        );
    }

    #[test]
    fn cache_guard_emits_event_not_user_message() {
        let message = cache_guard_event_message(
            json!({"model": "test/model", "reason": "prefix_changed"}),
            "cache guard probe",
        );

        assert_eq!(message.role, "event");
        assert_ne!(message.role, "user");
        let event = message.extra.get("event").unwrap();
        assert_eq!(event["subkind"], "system_notice");
        assert_eq!(event["source"], "chat.cache_guard");
        assert_eq!(event["payload"]["reason"], "prefix_changed");
        assert_eq!(message.content.content_text_only(), "cache guard probe");
    }

    async fn app_with_cache_priced_model(model_id: &str) -> AppState {
        app_with_cache_priced_model_support(model_id, true).await
    }

    async fn app_with_cache_priced_model_support(
        model_id: &str,
        supports_cache_control: bool,
    ) -> AppState {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let pricing = crate::providers::traits::ModelPricing {
            prompt: 2.5,
            generated: 10.0,
            cache_read: Some(1.25),
            cache_creation: None,
            context_over_200k: None,
        };
        let mut model_caps = std::collections::HashMap::new();
        model_caps.insert(
            model_id.to_string(),
            crate::caps::model_caps::ModelCapabilities {
                n_ctx: 128_000,
                max_output_tokens: 16_384,
                supports_cache_control: true,
                pricing: Some(pricing),
                ..Default::default()
            },
        );
        let mut code_caps = crate::caps::CodeAssistantCaps {
            model_caps: std::sync::Arc::new(model_caps),
            ..Default::default()
        };
        code_caps.chat_models.insert(
            model_id.to_string(),
            std::sync::Arc::new(ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.to_string(),
                    name: model_id.to_string(),
                    n_ctx: 128_000,
                    supports_cache_control,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                std::sync::Arc::new(code_caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        app
    }

    fn task_meta(role: &str) -> TaskMeta {
        TaskMeta {
            task_id: "task-1".to_string(),
            role: role.to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: None,
        }
    }

    fn session_with_task_role(role: Option<&str>) -> crate::chat::types::ChatSession {
        let mut session = crate::chat::types::ChatSession::new("test-cache-guard".to_string());
        session.thread.task_meta = role.map(task_meta);
        session
    }

    fn session_with_link_type(link_type: &str) -> crate::chat::types::ChatSession {
        let mut session =
            crate::chat::types::ChatSession::new("test-cache-guard-child".to_string());
        session.thread.parent_id = Some("parent-chat".to_string());
        session.thread.link_type = Some(link_type.to_string());
        session
    }

    #[tokio::test]
    async fn cache_guard_never_pauses_subagent_child_on_prefix_break() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let mut session = session_with_link_type("subagent");
        let prev_body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "seed", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });
        session.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));

        let next_body = json!({
            "messages": [{
                "role": "assistant",
                "content": [{"type": "text", "text": "rewritten prefix", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });

        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        assert!(
            matches!(outcome, CacheGuardOutcome::Pass(None)),
            "a subagent child has no user to force-continue, so it must never pause"
        );
        let session = session_arc.lock().await;
        assert!(session.runtime.pause_reasons.is_empty());
        assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cache_guard_violation_pause_reason_redacts_secret_content() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let prev_body = json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "Bearer sk-secret-123 api_key=abcd",
                    "cache_control": {"type": "ephemeral"}
                }]
            }],
            "model": "test"
        });
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));

        {
            let mut s = session_arc.lock().await;
            s.cache_guard_snapshot = Some(sanitize_body_for_cache_guard(&prev_body));
        }

        let next_body = json!({
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "text",
                    "text": "changed Bearer sk-secret-123 api_key=abcd",
                    "cache_control": {"type": "ephemeral"}
                }]
            }],
            "model": "test"
        });
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        let CacheGuardOutcome::Paused {
            reason,
        } = outcome
        else {
            panic!("cache guard should pause on changed prefix");
        };
        assert!(reason.contains("Prompt cache append-only prefix check failed"));
        assert!(!reason.contains("sk-secret-123"));
        assert!(!reason.contains("api_key=abcd"));
        assert!(reason.contains("[redacted text chars="));
        assert!(reason.contains("sha256="));
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.pause_reasons[0].command, reason);
    }

    #[tokio::test]
    async fn cache_guard_violation_pause_reason_caps_huge_redacted_diff() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let prev_body = json!({
            "messages": (0..900).map(|i| json!({
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": format!("safe-prefix-{i}"),
                    "cache_control": {"type": "ephemeral"}
                }]
            })).collect::<Vec<_>>(),
            "metadata": {"auth_token": "raw-token-value"},
            "model": "test"
        });
        let mut next_body = prev_body.clone();
        for item in next_body["messages"].as_array_mut().unwrap() {
            item["extra"] = json!("Bearer sk-secret-123 api_key=abcd");
        }
        next_body["metadata"]["auth_token"] = json!("changed-raw-token-value");
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));

        {
            let mut s = session_arc.lock().await;
            s.cache_guard_snapshot = Some(sanitize_body_for_cache_guard(&prev_body));
        }

        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        let CacheGuardOutcome::Paused {
            reason,
        } = outcome
        else {
            panic!("cache guard should pause on changed prefix");
        };
        assert!(reason.chars().count() < CACHE_GUARD_DIFF_MAX_CHARS / 2);
        assert!(reason.contains("bounded structural preview"));
        assert!(reason.contains("cache guard preview truncated"));
        assert!(!reason.contains("sk-secret-123"));
        assert!(!reason.contains("api_key=abcd"));
        assert!(!reason.contains("raw-token-value"));
        assert!(reason.contains("[REDACTED]"));
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.pause_reasons[0].command, reason);
    }

    #[tokio::test]
    async fn cache_guard_force_next_allows_one_intentional_reset() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let prev_body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));

        {
            let mut s = session_arc.lock().await;
            s.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
            s.reset_cache_guard_snapshot();
        }

        let next_body = json!({
            "messages": [{
                "role": "assistant",
                "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });
        let outcome = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();

        let CacheGuardOutcome::Pass(Some(snapshot)) = outcome else {
            panic!("cache guard should force a snapshot commit")
        };
        {
            let session = session_arc.lock().await;
            assert!(
                session.cache_guard_force_next,
                "force-next must stay armed until the snapshot commit succeeds"
            );
            assert!(session.runtime.pause_reasons.is_empty());
        }

        let expected = snapshot.body.clone();
        commit_cache_guard_snapshot(session_arc.clone(), snapshot, None).await;
        let session = session_arc.lock().await;
        assert!(!session.cache_guard_force_next);
        assert_eq!(
            session.cache_guard_snapshot.as_ref(),
            Some(expected.as_ref())
        );
    }

    #[tokio::test]
    async fn prefix_estimate_rejects_new_authority_and_another_session() {
        let model = "test/model-with-cache";
        let app = app_with_cache_priced_model(model).await;
        let session = Arc::new(AMutex::new(session_with_task_role(None)));
        let permit = PREFIX_ESTIMATE_SLOTS.acquire().await.unwrap();
        schedule_prefix_estimate(
            app.clone(),
            &session,
            1,
            0,
            model.to_owned(),
            Arc::new(json!({"messages": ["test"]})),
            permit,
        )
        .await
        .unwrap();
        assert!(cached_prefix_estimate(&app, &session, 1, 0, model).is_some());
        assert!(cached_prefix_estimate(&app, &session, 2, 0, model).is_none());
        let other = Arc::new(AMutex::new(session_with_task_role(None)));
        assert!(cached_prefix_estimate(&app, &other, 1, 0, model).is_none());
        app.gcx.client_state_refresh.caps_changed();
        assert!(cached_prefix_estimate(&app, &session, 1, 0, model).is_none());
    }

    #[tokio::test]
    async fn cache_guard_concurrent_commits_keep_newest_snapshot() {
        let session_arc = Arc::new(AMutex::new(session_with_task_role(None)));
        let older = CacheGuardSnapshot {
            body: Arc::new(json!({"messages": [{"role": "user", "content": "older"}]})),
            request_generation: 10,
            reset_generation: 0,
        };
        let newer = CacheGuardSnapshot {
            body: Arc::new(json!({"messages": [{"role": "user", "content": "newer"}]})),
            request_generation: 11,
            reset_generation: 0,
        };

        commit_cache_guard_snapshot(session_arc.clone(), newer.clone(), None).await;
        commit_cache_guard_snapshot(session_arc.clone(), older, None).await;

        let session = session_arc.lock().await;
        assert_eq!(
            session.cache_guard_snapshot.as_ref(),
            Some(newer.body.as_ref())
        );
        assert_eq!(
            session.cache_guard_snapshot_generation,
            newer.request_generation
        );
    }

    #[tokio::test]
    async fn cache_guard_reset_rejects_in_flight_pre_reset_snapshot() {
        let session_arc = Arc::new(AMutex::new(session_with_task_role(None)));
        let snapshot = CacheGuardSnapshot {
            body: Arc::new(json!({"messages": [{"role": "user", "content": "stale"}]})),
            request_generation: 1,
            reset_generation: 0,
        };
        {
            let mut session = session_arc.lock().await;
            session.reset_cache_guard_snapshot();
        }

        commit_cache_guard_snapshot(session_arc.clone(), snapshot, None).await;

        let session = session_arc.lock().await;
        assert!(session.cache_guard_snapshot.is_none());
        assert!(session.cache_guard_force_next);
    }

    #[tokio::test]
    async fn cache_guard_force_next_survives_pass_without_commit() {
        let app = app_with_cache_priced_model("test/model-with-cache").await;
        let session = session_with_task_role(None);
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));
        let prev_body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "pre-compaction", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });
        let next_body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "post-compaction", "cache_control": {"type": "ephemeral"}}]
            }],
            "model": "test"
        });
        {
            let mut session = session_arc.lock().await;
            session.cache_guard_snapshot = Some(body_for_cache_guard(&prev_body));
            session.reset_cache_guard_snapshot();
        }

        let first = check_or_pause_cache_guard(
            app.clone(),
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();
        assert!(matches!(first, CacheGuardOutcome::Pass(Some(_))));
        {
            let session = session_arc.lock().await;
            assert!(session.cache_guard_force_next);
            assert!(session.runtime.pause_reasons.is_empty());
        }

        let retry = check_or_pause_cache_guard(
            app,
            session_arc.clone(),
            "test/model-with-cache",
            &next_body,
        )
        .await
        .unwrap();
        assert!(matches!(retry, CacheGuardOutcome::Pass(Some(_))));
        let session = session_arc.lock().await;
        assert!(session.cache_guard_force_next);
        assert!(session.runtime.pause_reasons.is_empty());
    }
}
