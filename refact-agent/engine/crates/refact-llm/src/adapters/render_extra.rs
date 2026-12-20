//! Common rendering helpers for supplemental context message roles.
//!
//! The message roles `context_file`, `plain_text`, and `cd_instruction` carry
//! content that must reach the model but that standard LLM APIs do not know
//! about.  Each wire adapter is responsible for folding this content into the
//! appropriate API primitives; the functions here produce the canonical text
//! representation so every adapter formats it the same way.
//!
//! `compression_report` is a visualization-only role: it renders in the GUI
//! and must never reach the provider wire.

use refact_core::chat_types::{ChatContent, ChatMessage, MultimodalElement};

pub const PLAN_META_KEY: &str = "plan";
pub const GOAL_META_KEY: &str = "goal";
pub const FEED_META_KEY: &str = "feed";

/// Event sources used by live feed delivery, paired with the delivery kind the
/// same message records under `extra.feed.kind`.
const FEED_EVENT_KINDS: [(&str, &str); 2] = [("feeds.context", "context"), ("feeds.wake", "wake")];

/// Returns `true` for message roles that carry supplemental context and must
/// be rendered into wire messages by each adapter rather than silently dropped.
pub fn is_context_role(role: &str) -> bool {
    matches!(role, "context_file" | "plain_text" | "cd_instruction")
}

/// Render `context_file` content with per-file filename + line-range headers.
///
/// Each file is formatted as:
/// ```text
/// 📄 path/to/file.py:10-50
/// <file content>
/// ```
/// Multiple files are separated by a blank line.
pub fn render_context_file_content(content: &ChatContent) -> String {
    match content {
        ChatContent::ContextFiles(files) => files
            .iter()
            .map(|f| {
                format!(
                    "📄 {}:{}-{}\n{}",
                    f.file_name, f.line1, f.line2, f.file_content
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => content.content_text_only(),
    }
}

/// Render any supplemental context message to plain text.
/// Returns `None` if the rendered text is empty or whitespace-only.
pub fn render_context_message(msg: &ChatMessage) -> Option<String> {
    let text = match msg.role.as_str() {
        "context_file" => render_context_file_content(&msg.content),
        "plain_text" | "cd_instruction" => msg.content.content_text_only(),
        _ => return None,
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Append `text` to the `"content"` field of a JSON tool message object,
/// separating existing content from the new text with two newlines.
///
/// Handles both string and array-of-blocks content:
/// - String → appends in-place
/// - Array  → extracts existing text, appends, writes back as string
/// - Other  → writes `text` as new string content
pub fn append_text_to_tool_json(msg: &mut serde_json::Value, text: &str) {
    let existing: String = match &msg["content"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    };
    msg["content"] = serde_json::json!(if existing.is_empty() {
        text.to_string()
    } else {
        format!("{}\n\n{}", existing, text)
    });
}

pub fn is_event_role(role: &str) -> bool {
    role == "event"
}

/// Returns `true` only for an `event` message delivered by a live feed: its
/// `extra.event.source` is `feeds.context` or `feeds.wake` and its `extra.feed`
/// object names the same delivery kind. Ordinary and malformed events never match.
pub fn is_feed_event(msg: &ChatMessage) -> bool {
    if !is_event_role(&msg.role) {
        return false;
    }
    let source = msg
        .extra
        .get("event")
        .and_then(|event| event.get("source"))
        .and_then(|source| source.as_str());
    let kind = msg
        .extra
        .get(FEED_META_KEY)
        .and_then(|feed| feed.as_object())
        .and_then(|feed| feed.get("kind"))
        .and_then(|kind| kind.as_str());
    let (Some(source), Some(kind)) = (source, kind) else {
        return false;
    };
    FEED_EVENT_KINDS
        .iter()
        .any(|&(feed_source, feed_kind)| feed_source == source && feed_kind == kind)
}

/// Images a feed event carries for the model, in content order.
///
/// [`render_event_message`] keeps only text elements, so image bytes never enter
/// the event envelope; adapters emit these as typed provider image blocks right
/// after it. Every other message yields none, so ordinary events stay text-only.
pub fn feed_event_images(msg: &ChatMessage) -> Vec<&MultimodalElement> {
    match &msg.content {
        ChatContent::Multimodal(elements) if is_feed_event(msg) => elements
            .iter()
            .filter(|element| element.is_image())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn is_plan_role(role: &str) -> bool {
    role == "plan"
}

pub fn is_goal_role(role: &str) -> bool {
    role == "goal"
}

pub fn render_event_message(msg: &ChatMessage) -> String {
    let meta = msg.extra.get("event");
    let subkind = meta
        .and_then(|m| m.get("subkind"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let content = msg.content.content_text_only();
    let payload = meta.and_then(|m| m.get("payload"));
    if subkind == "goal_delta"
        && payload
            .and_then(|p| p.get("target"))
            .and_then(|v| v.as_str())
            == Some("plan")
    {
        if let Some(plan) = payload.and_then(|p| p.get("plan")) {
            return render_goal_plan(plan);
        }
        let seq = payload
            .and_then(|p| p.get("seq"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        return format!(
            "<goal-plan-update seq=\"{}\">{}</goal-plan-update>",
            seq,
            escape_xml_text(&content)
        );
    }
    if subkind == "plan_delta" || subkind == "goal_delta" {
        let seq = meta
            .and_then(|m| m.get("payload"))
            .and_then(|payload| payload.get("seq"))
            .and_then(|seq| seq.as_u64())
            .unwrap_or(0);
        let tag = if subkind == "goal_delta" {
            "goal-update"
        } else {
            "plan-update"
        };
        return format!(
            "<{} seq=\"{}\">{}</{}>",
            tag,
            seq,
            escape_xml_text(&content),
            tag
        );
    }
    let source = meta
        .and_then(|m| m.get("source"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let payload = meta
        .and_then(|m| m.get("payload"))
        .unwrap_or(&serde_json::Value::Null);
    let payload_json = if source == "agents.spawn" {
        compact_agents_spawn_payload(payload)
    } else {
        serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string())
    };
    format!(
        "<event subkind=\"{}\" source=\"{}\">\n<payload>{}</payload>\n<message>{}</message>\n</event>",
        escape_xml_attr(subkind),
        escape_xml_attr(source),
        escape_xml_text(&payload_json),
        escape_xml_text(&content)
    )
}

fn compact_agents_spawn_payload(payload: &serde_json::Value) -> String {
    let mut compact = serde_json::Map::new();
    for key in ["agent_id", "kind", "status", "title", "child_chat_id"] {
        if let Some(value) = payload.get(key) {
            compact.insert(key.to_string(), value.clone());
        }
    }
    if let Some(count) = payload
        .get("edited_files")
        .and_then(|v| v.as_array())
        .map(|files| files.len())
    {
        compact.insert("edited_files_count".to_string(), serde_json::json!(count));
    }
    serde_json::to_string(&serde_json::Value::Object(compact))
        .unwrap_or_else(|_| "null".to_string())
}

pub fn render_plan_message(msg: &ChatMessage) -> Option<String> {
    if !is_plan_role(&msg.role) {
        return None;
    }
    let meta = msg.extra.get(PLAN_META_KEY);
    let mode = meta
        .and_then(|m| m.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let version = meta
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    Some(format!(
        "<plan mode=\"{}\" version=\"{}\">\n{}\n</plan>",
        escape_xml_attr(mode),
        version,
        render_block_content(&msg.content.content_text_only())
    ))
}

pub fn render_goal_message(msg: &ChatMessage) -> Option<String> {
    if !is_goal_role(&msg.role) {
        return None;
    }
    let meta = msg.extra.get(GOAL_META_KEY);
    let mode = meta
        .and_then(|m| m.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let version = meta
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let plan = meta.and_then(|m| m.get("plan")).filter(|p| p.is_object());
    let plan_frame = plan
        .map(|p| format!("\n{}", render_goal_plan(p)))
        .unwrap_or_default();
    Some(format!(
        "<goal mode=\"{}\" version=\"{}\">\n{}{}\n</goal>",
        escape_xml_attr(mode),
        version,
        render_block_content(&msg.content.content_text_only()),
        plan_frame
    ))
}

fn render_goal_plan(plan: &serde_json::Value) -> String {
    let mode = plan
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let version = plan.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    let content = plan
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    format!(
        "<goal-plan mode=\"{}\" version=\"{}\">\n{}\n</goal-plan>",
        escape_xml_attr(mode),
        version,
        render_block_content(content)
    )
}

fn render_block_content(content: &str) -> String {
    if content.contains('<') || content.contains('>') {
        format!("<![CDATA[{}]]>", content.replace("]]>", "]]]]><![CDATA[>"))
    } else {
        escape_xml_text(content)
    }
}

fn escape_xml_text(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_xml_attr(input: &str) -> String {
    escape_xml_text(input)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Feed event fixtures shared by the adapter wire tests.
#[cfg(test)]
pub(crate) mod feed_fixtures {
    use super::*;
    use serde_json::json;

    /// Distinct base64 payloads, so tests can prove where image bytes land on the wire.
    pub(crate) const STILL: &str = "ZmVlZC1zdGlsbC1mcmFtZQ==";
    pub(crate) const CROP: &str = "ZmVlZC1jaGFydC1jcm9w";
    pub(crate) const FEED_TEXT: &str = "Feed s7 item 12: POST /api/pay -> 503";

    /// An `event` message shaped like feed delivery: one text element, then images.
    /// `kind: None` omits the `extra.feed` marker.
    pub(crate) fn feed_event(
        source: &str,
        kind: Option<&str>,
        images: &[(&str, &str)],
    ) -> ChatMessage {
        let mut elements = vec![MultimodalElement {
            m_type: "text".to_string(),
            m_content: FEED_TEXT.to_string(),
        }];
        elements.extend(images.iter().map(|(mime, data)| MultimodalElement {
            m_type: mime.to_string(),
            m_content: data.to_string(),
        }));
        let mut message = ChatMessage::new("event".to_string(), String::new());
        message.content = ChatContent::Multimodal(elements);
        message.extra.insert(
            "event".to_string(),
            json!({
                "subkind": "system_notice",
                "source": source,
                "payload": {"kind": kind, "feeds": 1, "items": 1, "images": images.len()},
            }),
        );
        if let Some(kind) = kind {
            message.extra.insert(
                FEED_META_KEY.to_string(),
                json!({"kind": kind, "subscription_id": "s7", "seq": 12}),
            );
        }
        message
    }

    /// Feed wake event with a PNG still and a JPEG crop.
    pub(crate) fn feed_wake_with_images() -> ChatMessage {
        feed_event(
            "feeds.wake",
            Some("wake"),
            &[("image/png", STILL), ("image/jpeg", CROP)],
        )
    }

    /// Number of times `needle` occurs anywhere in the serialized request body.
    pub(crate) fn occurrences(body: &serde_json::Value, needle: &str) -> usize {
        body.to_string().matches(needle).count()
    }
}

#[cfg(test)]
mod tests {
    use super::feed_fixtures::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn feed_marker_requires_event_role_feed_source_and_matching_kind() {
        assert!(is_feed_event(&feed_event(
            "feeds.context",
            Some("context"),
            &[]
        )));
        assert!(is_feed_event(&feed_event("feeds.wake", Some("wake"), &[])));

        assert!(!is_feed_event(&feed_event("feeds.wake", None, &[])));
        assert!(!is_feed_event(&feed_event(
            "feeds.wake",
            Some("context"),
            &[]
        )));
        assert!(!is_feed_event(&feed_event(
            "feeds.context",
            Some("wake"),
            &[]
        )));
        assert!(!is_feed_event(&feed_event(
            "agents.spawn",
            Some("wake"),
            &[]
        )));
        let mut scalar_marker = feed_event("feeds.wake", Some("wake"), &[]);
        scalar_marker
            .extra
            .insert(FEED_META_KEY.to_string(), json!("wake"));
        assert!(!is_feed_event(&scalar_marker));
        let mut no_event_meta = feed_event("feeds.wake", Some("wake"), &[]);
        no_event_meta.extra.remove("event");
        assert!(!is_feed_event(&no_event_meta));
        let mut user = feed_event("feeds.wake", Some("wake"), &[]);
        user.role = "user".to_string();
        assert!(!is_feed_event(&user));
    }

    #[test]
    fn feed_event_images_keep_order_and_the_envelope_never_carries_bytes() {
        let message = feed_wake_with_images();
        let images: Vec<_> = feed_event_images(&message)
            .into_iter()
            .map(|el| (el.m_type.as_str(), el.m_content.as_str()))
            .collect();
        assert_eq!(images, vec![("image/png", STILL), ("image/jpeg", CROP)]);

        let envelope = render_event_message(&message);
        assert!(envelope
            .starts_with("<event subkind=\"system_notice\" source=\"feeds.wake\">\n<payload>"));
        assert!(envelope
            .ends_with("<message>Feed s7 item 12: POST /api/pay -&gt; 503</message>\n</event>"));
        assert!(!envelope.contains(STILL) && !envelope.contains(CROP));
    }

    #[test]
    fn feed_event_images_skip_video_and_non_vision_placeholders() {
        let mut message = feed_event(
            "feeds.wake",
            Some("wake"),
            &[("video/webm", "ZmVlZC1jbGlw"), ("image/png", STILL)],
        );
        let ChatContent::Multimodal(elements) = &mut message.content else {
            unreachable!("feed fixtures are multimodal");
        };
        elements.push(MultimodalElement {
            m_type: "text".to_string(),
            m_content: "[image removed: model does not support image input]".to_string(),
        });

        let images: Vec<_> = feed_event_images(&message)
            .into_iter()
            .map(|el| el.m_type.as_str())
            .collect();
        assert_eq!(images, vec!["image/png"]);
        let envelope = render_event_message(&message);
        assert!(envelope.contains("[image removed: model does not support image input]"));
        assert!(!envelope.contains("ZmVlZC1jbGlw") && !envelope.contains(STILL));
    }

    #[test]
    fn ordinary_and_malformed_events_expose_no_model_images() {
        let image = [("image/png", STILL)];
        for message in [
            feed_event("tool.set_plan", None, &image),
            feed_event("agents.spawn", Some("wake"), &image),
            feed_event("feeds.wake", None, &image),
            feed_event("feeds.context", Some("wake"), &image),
        ] {
            assert!(feed_event_images(&message).is_empty());
            assert!(!render_event_message(&message).contains(STILL));
        }
        assert!(feed_event_images(&feed_event("feeds.context", Some("context"), &[])).is_empty());
    }

    fn event(subkind: &str, payload: serde_json::Value, content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "event".to_string(),
            json!({
                "subkind": subkind,
                "source": "tool.set_plan",
                "payload": payload,
            }),
        );
        ChatMessage {
            role: "event".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    fn goal(mode: &str, version: u32, content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            GOAL_META_KEY.to_string(),
            json!({"mode": mode, "version": version}),
        );
        ChatMessage {
            role: "goal".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    #[test]
    fn render_plan_update_event_emits_plan_update_block() {
        let msg = event("plan_delta", json!({"seq": 5}), "use <new> & better plan");

        assert_eq!(
            render_event_message(&msg),
            "<plan-update seq=\"5\">use &lt;new&gt; &amp; better plan</plan-update>"
        );
    }

    #[test]
    fn render_goal_message_emits_goal_block_with_escaped_attrs_and_cdata() {
        let mut msg = goal("agent <mode>", 3, "ship <goal> & split ]]> safely");
        msg.extra.get_mut(GOAL_META_KEY).unwrap()["plan"] =
            json!({"content":"build <plan>","mode":"agent","version":1});

        assert_eq!(
            render_goal_message(&msg).unwrap(),
            "<goal mode=\"agent &lt;mode&gt;\" version=\"3\">\n<![CDATA[ship <goal> & split ]]]]><![CDATA[> safely]]>\n<goal-plan mode=\"agent\" version=\"1\">\n<![CDATA[build <plan>]]>\n</goal-plan>\n</goal>"
        );
    }

    #[test]
    fn render_goal_update_event_emits_goal_update_block() {
        let msg = event(
            "goal_delta",
            json!({"seq": 7, "target":"plan"}),
            "use <new> & better goal",
        );

        assert_eq!(
            render_event_message(&msg),
            "<goal-plan-update seq=\"7\">use &lt;new&gt; &amp; better goal</goal-plan-update>"
        );
    }
}
