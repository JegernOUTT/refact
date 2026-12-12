use refact_chat_api::{ChatAuthor, ChatCommand, CommandRequest, MessageAuthor};
use refact_core::chat_types::ChatMessage;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

use super::internal_roles::{event, EventSubkind};

pub(super) fn current() -> Option<MessageAuthor> {
    let account = crate::http::multiuser::current_account()?;
    Some(MessageAuthor {
        id: account.id().as_str().to_owned(),
        name: account.username().as_str().to_owned(),
        at_ms: super::recovery::now_ms(),
    })
}

pub(super) fn stamp(message: &mut ChatMessage, author: Option<&MessageAuthor>) {
    if let Some(author) = author {
        message.extra.insert("author".into(), json!(author));
    }
}

pub(super) fn admit(request: &mut CommandRequest, caller: Option<MessageAuthor>) {
    request.author = match &mut request.command {
        ChatCommand::UserMessage {
            ..
        }
        | ChatCommand::RetryFromIndex {
            ..
        }
        | ChatCommand::AnswerQuestions {
            ..
        }
        | ChatCommand::SubmitQuestionResponse {
            ..
        } => caller,
        ChatCommand::DeliverMessages {
            delivery,
        } => {
            for message in &mut delivery.messages {
                discard_claims(&mut message.extra);
                if message.role == "user" {
                    stamp(message, caller.as_ref());
                }
            }
            None
        }
        ChatCommand::RestoreMessages {
            messages,
        } => {
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                discard_claims(message);
            }
            None
        }
        _ => None,
    };
}

fn discard_claims(fields: &mut Map<String, Value>) {
    super::handlers::strip_agent_route_fields(fields);
    fields.shift_remove("author");
    fields.shift_remove("history_edit_root_id");
    if let Some(nested) = fields
        .get_mut("compression_report")
        .and_then(|report| report.pointer_mut("/payload/messages"))
        .and_then(Value::as_array_mut)
    {
        for message in nested.iter_mut().filter_map(Value::as_object_mut) {
            discard_claims(message);
        }
    }
}

fn by_id<'a>(rows: Option<&'a Value>, key: &str) -> HashMap<&'a str, &'a Map<String, Value>> {
    rows.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|fields| {
            let id = fields.get(key)?.as_str()?;
            (!id.is_empty()).then_some((id, fields))
        })
        .collect()
}

fn restore_message_claims(message: &mut Map<String, Value>, old: &Map<String, Value>) {
    if ["role", "content", "tool_call_id", "tool_calls", "event"]
        .iter()
        .any(|&key| old.get(key) != message.get(key))
    {
        return;
    }
    for key in [
        "author",
        "history_edit_root_id",
        "route",
        "delivery_receipt",
        "delivery_receipts",
    ] {
        if let Some(value) = old.get(key) {
            message.insert(key.into(), value.clone());
        }
    }
    for key in ["python", "compression_report"] {
        if let (Some(original), Some(current)) = (old.get(key), message.get_mut(key)) {
            if original != &*current {
                let mut clean = Map::from_iter([(key.to_owned(), original.clone())]);
                discard_claims(&mut clean);
                if clean.get(key) == Some(&*current) {
                    current.clone_from(original);
                }
            }
        }
    }
}

fn strip_delivery(delivery: &mut Map<String, Value>) {
    delivery.shift_remove("route");
    if let Some(messages) = delivery.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages.iter_mut().filter_map(Value::as_object_mut) {
            discard_claims(message);
        }
    }
}

// Reattach only metadata from the locked, previously saved trajectory, once per matching ID.
pub(super) fn sanitize_save(
    data: &mut super::trajectories::TrajectoryData,
    previous: Option<&Map<String, Value>>,
) {
    data.extra.shift_remove("authors");
    let mut originals = by_id(previous.and_then(|old| old.get("messages")), "message_id");
    for message in data.messages.iter_mut().filter_map(Value::as_object_mut) {
        discard_claims(message);
        if let Some(old) = message
            .get("message_id")
            .and_then(Value::as_str)
            .and_then(|id| originals.remove(id))
        {
            restore_message_claims(message, old);
        }
    }
    if let Some(deliveries) = data
        .extra
        .get_mut("pending_deliveries")
        .and_then(Value::as_array_mut)
    {
        let mut originals = by_id(previous.and_then(|old| old.get("pending_deliveries")), "id");
        for delivery in deliveries.iter_mut().filter_map(Value::as_object_mut) {
            strip_delivery(delivery);
            if let Some(old) = delivery
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| originals.remove(id))
            {
                let mut clean = old.clone();
                strip_delivery(&mut clean);
                if *delivery == clean {
                    delivery.clone_from(old);
                }
            }
        }
    }
}

const NOTICE_SOURCE: &str = "chat.authors";

pub(super) fn notice() -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        NOTICE_SOURCE,
        json!({}),
        "Messages from people start with their username in square brackets.",
    )
}

pub(super) fn is_notice(message: &ChatMessage) -> bool {
    message.role == "event"
        && message.extra.get("event").is_some_and(|event| {
            event["subkind"] == "system_notice" && event["source"] == NOTICE_SOURCE
        })
}

pub(crate) fn signed_by(message: &ChatMessage) -> Option<(&str, &str)> {
    if message.role != "user" {
        return None;
    }
    identity(message.extra.get("author")?)
}

fn identity(author: &Value) -> Option<(&str, &str)> {
    let id = author.get("id")?.as_str()?;
    let name = author.get("name")?.as_str()?;
    author.get("at_ms")?.as_u64()?;
    if id.is_empty() || name.is_empty() || name.contains(['[', ']', '\n', '\r']) {
        return None;
    }
    Some((id, name))
}

pub(super) fn observe(authors: &mut Vec<ChatAuthor>, signer: Option<(&str, &str)>) {
    let Some((id, name)) = signer else {
        return;
    };
    if let Some(known) = authors.iter_mut().find(|person| person.id == id) {
        if known.name != name {
            name.clone_into(&mut known.name);
        }
    } else {
        authors.push(ChatAuthor {
            id: id.into(),
            name: name.into(),
        });
    }
}

pub(super) fn observe_saved(authors: &mut Vec<ChatAuthor>, message: &Value) {
    if message.get("role").and_then(Value::as_str) == Some("user") {
        observe(authors, message.get("author").and_then(identity));
    }
}

pub(super) fn saved_authors(messages: &[Value]) -> Vec<ChatAuthor> {
    let mut authors = Vec::new();
    for message in messages {
        observe_saved(&mut authors, message);
    }
    authors
}

pub(super) fn authors(messages: &[ChatMessage]) -> Vec<ChatAuthor> {
    let mut authors = Vec::new();
    for message in messages {
        observe(&mut authors, signed_by(message));
    }
    authors
}
