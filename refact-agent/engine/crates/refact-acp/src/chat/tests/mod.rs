//! Frames as the engine sends them, and what the client is told.

use std::path::Path;

use serde_json::json;

use super::*;
use crate::backend::Closed;
use crate::features::TerminalOutput;
use crate::testing::engine::assignment;
use crate::testing::{workspace, PROJECT};
use crate::update::*;

mod catch_up;
mod commands;
mod conversation;
mod history;
mod random;
mod status;
mod tool_calls;

const CHAT: &str = "c1";

/// An engine with one chat, and the client side of it.
struct Fixture {
    chat: Chat,
    seq: u64,
    revision: u64,
    messages: Vec<Value>,
    state: Value,
}

impl Fixture {
    /// A chat whose history was replayed.
    fn open(messages: &[Value]) -> Self {
        Self::with(messages, TerminalOutput::None)
    }

    fn with(messages: &[Value], terminal_output: TerminalOutput) -> Self {
        let mut fixture = Self::closed(messages, terminal_output);
        fixture.snapshot();
        fixture.chat.replay();
        fixture
    }

    fn closed(messages: &[Value], terminal_output: TerminalOutput) -> Self {
        let features = Features {
            terminal_output,
            ..Features::default()
        };
        Self::for_client(messages, features)
    }

    fn for_client(messages: &[Value], features: Features) -> Self {
        Self {
            chat: Chat::new(
                session(CHAT),
                &workspace(PROJECT, "/work"),
                Arc::new(features),
            ),
            seq: 10,
            revision: 1,
            messages: messages.to_vec(),
            state: json!({
                "thread": {"id": CHAT, "title": "New Chat", "model": "m", "mode": "agent",
                    "context_tokens_cap": null},
                "runtime": {"state": "idle", "paused": false, "error": null, "queue_size": 0,
                    "pause_reasons": [], "queued_items": [], "recovery": null},
                "background_agents": [], "pending_questions": [],
            }),
        }
    }

    fn frame(&self, start: usize) -> Frame {
        let mut snapshot = self.state.clone();
        snapshot["type"] = json!("snapshot");
        snapshot["chat_id"] = json!(CHAT);
        snapshot["seq"] = json!(self.seq.to_string());
        snapshot["messages"] = json!(self.messages[start..]);
        snapshot["history"] = json!({"start": start, "revision": self.revision.to_string()});
        Frame::Snapshot(snapshot)
    }

    fn snapshot(&mut self) -> Applied {
        self.chat.apply(self.frame(0)).unwrap()
    }

    fn event(&mut self, event: Value) -> Applied {
        self.seq += 1;
        let mut event = event;
        event["seq"] = json!(self.seq.to_string());
        event["chat_id"] = json!(CHAT);
        self.chat.apply(Frame::Delta(event)).unwrap()
    }

    fn added(&mut self, message: Value) -> Applied {
        self.messages.push(message.clone());
        let index = self.messages.len() - 1;
        self.event(json!({"type": "message_added", "message": message, "index": index}))
    }

    fn updated(&mut self, message: Value) -> Applied {
        let id = message["message_id"].clone();
        let known = self
            .messages
            .iter_mut()
            .find(|known| known["message_id"] == id);
        *known.unwrap() = message.clone();
        self.event(json!({"type": "message_updated", "message_id": id, "message": message}))
    }

    fn ops(&mut self, id: &str, ops: Value) -> Vec<Update> {
        self.event(json!({"type": "stream_delta", "message_id": id, "ops": ops}))
            .updates
    }

    fn state(&mut self, state: &str) -> Applied {
        self.state["runtime"]["state"] = json!(state);
        self.event(json!({"type": "runtime_updated", "state": state, "is_compressing": false}))
    }

    fn send_event(&mut self, event: Value) -> Applied {
        self.event(json!({"type": "send_event", "topic": "chat.submission",
            "incarnation": "i", "send_seq": self.seq, "event": event}))
    }

    /// Adds an assistant message that made these calls, all of them started.
    fn calls(&mut self, id: &str, calls: &[(&str, &str, Value)]) -> Vec<Update> {
        self.state("executing_tools");
        self.added(assistant_calls(id, calls, true)).updates
    }
}

fn session(chat: &str) -> SessionId {
    SessionId::new(chat, PROJECT).unwrap()
}

fn user(id: &str, text: &str) -> Value {
    json!({"message_id": id, "role": "user", "content": text})
}

fn assistant(id: &str, text: &str) -> Value {
    json!({"message_id": id, "role": "assistant", "content": text, "finish_reason": "stop"})
}

fn assistant_calls(id: &str, calls: &[(&str, &str, Value)], started: bool) -> Value {
    let calls: Vec<_> = calls
        .iter()
        .map(|(id, name, args)| {
            let mut call = json!({"id": id, "type": "function",
                "function": {"name": name, "arguments": args.to_string()}});
            if started {
                call["started_at_ms"] = json!(5);
            }
            call
        })
        .collect();
    json!({"message_id": id, "role": "assistant", "content": "", "tool_calls": calls,
        "finish_reason": "tool_calls"})
}

fn tool_row(id: &str, call: &str, text: &str) -> Value {
    json!({"message_id": id, "role": "tool", "content": text, "tool_call_id": call})
}

fn text(id: &str, text: &str) -> Update {
    Update::Text(TextDelta {
        message_id: id.into(),
        text: text.into(),
    })
}

fn thought(id: &str, text: &str) -> Update {
    Update::Thought(TextDelta {
        message_id: id.into(),
        text: text.into(),
    })
}

fn tools(updates: &[Update]) -> Vec<&ToolUpdate> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect()
}

/// The only report about this call.
fn tool<'a>(updates: &'a [Update], id: &str) -> &'a ToolUpdate {
    let reports: Vec<_> = tools(updates).into_iter().filter(|t| t.id == id).collect();
    assert_eq!(reports.len(), 1, "reports of {id} in {updates:#?}");
    reports[0]
}

fn block(text: &str) -> ToolContent {
    ToolContent::Block(Block::Text(text.into()))
}

fn terminal(updates: &[Update], id: &str) -> Vec<TerminalEvent> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Terminal(terminal) if terminal.tool_id == id => Some(terminal.event.clone()),
            _ => None,
        })
        .collect()
}
