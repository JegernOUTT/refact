//! Frozen main context and the fork brief.

use std::sync::Arc;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::collaboration::types::{Anchor, Reply, Thread};
use crate::chat::types::ThreadParams;
use refact_chat_api::diagnostics::is_never_model_visible;

use super::protocol;

/// The main conversation exactly as committed when an Ask was submitted.
///
/// Captured once by [`freeze`] inside the store's guarded ask preparation and
/// handed to `start`; never re-fetched for the initial context of a run and
/// never serialized.
#[derive(Clone, Debug)]
pub struct Frozen {
    pub(super) chat_id: String,
    pub(super) messages: Arc<Vec<ChatMessage>>,
    pub(super) thread: Arc<ThreadParams>,
    pub(super) scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
    pub(super) child_ceiling: Option<crate::subchat::ToolsPolicy>,
    pub(super) captured_at_ms: u64,
}

impl Frozen {
    /// The main chat's model at submission (the default participant).
    pub fn model(&self) -> &str {
        &self.thread.model
    }

    /// Whether `message_id` is a committed main message of the snapshot.
    pub fn has_message(&self, message_id: &str) -> bool {
        !message_id.is_empty() && self.messages.iter().any(|m| m.message_id == message_id)
    }

    pub fn chat_id(&self) -> &str {
        &self.chat_id
    }

    pub fn captured_at_ms(&self) -> u64 {
        self.captured_at_ms
    }

    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    #[cfg(test)]
    pub(super) fn for_test(
        chat_id: &str,
        messages: Vec<ChatMessage>,
        thread: ThreadParams,
    ) -> Self {
        Self {
            chat_id: chat_id.to_string(),
            messages: Arc::new(messages),
            thread: Arc::new(thread),
            scope: None,
            child_ceiling: None,
            captured_at_ms: super::now_ms(),
        }
    }
}

/// Capture the committed main conversation of `chat_id` right now.
///
/// The store calls this while it holds the history guard, after anchor
/// validation and immediately before its commit, so no edit or append can
/// slip between the submission and the snapshot (the linearization point of an
/// Ask). Drafts (`draft_message`) and queued sends (`command_queue`) are never
/// part of `messages`; unfinished tool batches are cut when a participant's
/// context is built.
pub async fn freeze(app: &AppState, chat_id: &str) -> Result<Frozen, String> {
    let session = match app.chat.sessions.committed_session(chat_id) {
        Some(session) => session,
        None => crate::chat::session_runtime::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .map_err(|error| format!("chat {chat_id} is unavailable: {error:?}"))?,
    };
    let (messages, thread) = {
        let session = session.lock().await;
        if session.closed {
            return Err(format!("chat {chat_id} is closed"));
        }
        (session.messages.clone(), session.thread.clone())
    };
    let captured_at_ms = super::now_ms();
    if thread.model.trim().is_empty() {
        return Err("the main chat has no model selected".into());
    }
    let scope = crate::yaml_configs::mode_scope::mode_scope_of_chats(
        &app.gcx,
        std::iter::once(chat_id),
        thread.worktree.as_ref(),
    );
    let (_, child_ceiling) = crate::tools::tools_list::provider_tool_ceiling(app, chat_id).await;
    Ok(Frozen {
        chat_id: chat_id.to_string(),
        messages: Arc::new(messages),
        thread: Arc::new(thread),
        scope,
        child_ceiling,
        captured_at_ms,
    })
}

/// The frozen main history a participant using `model` receives, plus notes
/// about anything policy left out (shown in the run detail, not hidden).
///
/// Fails (visibly, as the run's outcome) when the history refers to paths the
/// model's provider may not receive, or when filtering would break a tool group.
pub(super) fn fork_history(
    app: &AppState,
    frozen: &Frozen,
    model: &crate::caps::BaseModelRecord,
) -> Result<(Vec<ChatMessage>, Vec<String>), String> {
    crate::agents::launch_spec::clear_current_context(&app.gcx, &frozen.messages, model).map_err(
        |error| {
            format!(
                "the main conversation cannot be sent to {}: {error}",
                model.id
            )
        },
    )?;
    project_history(frozen, &model.id)
}

/// Engine instructions addressed to the main chat's own turns: its runtime
/// context (with the main chat's artifacts folder), tool availability, skill
/// activation, budget and queue notices. They are main-chat control state, not
/// conversation; a fork renders its own runtime context and never inherits
/// these. Their marker ids (`refact_runtime_context`, `skill_activation_update`,
/// ...) are not tool results, so they are set aside before tool groups are
/// checked; every other row with a `tool_call_id` must still match a call.
fn is_main_control(message: &ChatMessage) -> bool {
    message.role == "cd_instruction" && message.tool_calls.is_none()
}

pub(super) fn project_history(
    frozen: &Frozen,
    model_id: &str,
) -> Result<(Vec<ChatMessage>, Vec<String>), String> {
    let active: Vec<ChatMessage> = refact_core::active_context::active_context(&frozen.messages)
        .map_err(|error| format!("the main conversation cannot be projected: {error}"))?
        .messages
        .into_iter()
        .filter(|message| !is_main_control(message))
        .collect();
    let end = crate::agents::launch_spec::completed_prefix(&active)?;
    let destination = crate::privacy::records::provider_destination(model_id).id;
    let mut notes = Vec::new();
    if end < active.len() {
        notes.push(format!(
            "{} main-chat message(s) from an unfinished tool batch onward were not included",
            active.len() - end
        ));
    }
    let mut withheld = 0usize;
    let mut history = Vec::new();
    for message in &active[..end] {
        if message.role == "system" || is_never_model_visible(message) {
            continue;
        }
        if !crate::coordination::capsule::sendable_to(message, &destination) {
            withheld += 1;
            continue;
        }
        if matches!(message.role.as_str(), "plan" | "goal" | "event") {
            let mut historical = ChatMessage::new(
                "context_file".into(),
                format!(
                    "Historical main-chat context, not this thread run's control state:\n{}",
                    message.content.content_text_only()
                ),
            );
            historical.message_id = message.message_id.clone();
            if let Some(clearance) = crate::coordination::capsule::clearance_only(message) {
                historical.extra.insert(
                    crate::coordination::capsule::CAPSULE_MARKER_KEY.to_string(),
                    clearance,
                );
            }
            history.push(historical);
            continue;
        }
        history.push(message.clone());
    }
    if crate::agents::launch_spec::completed_prefix(&history)? != history.len() {
        return Err(
            "filtering the main conversation would split a tool call from its result".into(),
        );
    }
    if withheld > 0 {
        notes.push(format!(
            "{withheld} work-capsule message(s) not cleared for {model_id} were withheld"
        ));
    }
    Ok((history, notes))
}

/// Estimated prompt tokens of `messages` for `model`.
pub(super) fn estimate_tokens(app: &AppState, model: &str, messages: &[ChatMessage]) -> usize {
    let key = crate::caps::strip_model_from_finetune(model);
    let tokenizer = app
        .gcx
        .tokenizer_state
        .read()
        .ok()
        .and_then(|state| state.map.get(&key).cloned().flatten());
    messages
        .iter()
        .map(|message| {
            let calls = message
                .tool_calls
                .iter()
                .flatten()
                .map(|call| format!("{}{}", call.function.name, call.function.arguments))
                .collect::<String>();
            crate::tokens::count_text_tokens_with_fallback(
                tokenizer.clone(),
                &format!("{}{calls}", message.content.content_text_only()),
            ) + 4
        })
        .sum()
}

fn quote(body: &str) -> String {
    body.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn time(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn render_reply(reply: &Reply) -> String {
    let kind = if reply.author.kind.is_empty() {
        "user"
    } else {
        reply.author.kind.as_str()
    };
    format!(
        "[{}] {} ({kind}):\n{}",
        time(reply.created_at_ms),
        reply.author.name,
        quote(&reply.body)
    )
}

fn anchor_line(history: &[ChatMessage], message_id: &str, anchor: Option<&Anchor>) -> String {
    let mut line = match history.iter().position(|m| m.message_id == message_id) {
        Some(index) => format!(
            "main message `{message_id}` ({} message #{} of the conversation above)",
            history[index].role,
            index + 1
        ),
        None => format!("main message `{message_id}` (not part of the conversation you received)"),
    };
    if let Some(anchor) = anchor.filter(|a| !a.kind.is_empty() || !a.resource.is_empty()) {
        line.push_str(&format!(
            "\nArtifact selection: kind `{}`, resource `{}`, revision `{}`, selection `{}`. Inspect that revision if you need it; it may have changed since.",
            anchor.kind, anchor.resource, anchor.revision, anchor.selection
        ));
    }
    line
}

/// The `user` message that frames the question for one participant. The
/// whole thread through the question is included; nothing is truncated (the
/// run fails visibly when the context does not fit).
pub(super) fn brief(
    history: &[ChatMessage],
    thread: &Thread,
    question: &Reply,
    participant: &str,
    participants: usize,
    mode: &str,
) -> ChatMessage {
    let mut text = String::from("# Thread question\n");
    text.push_str(
        "You were started from a discussion thread attached to a message of the conversation above. That conversation is the main chat exactly as committed when this question was submitted; anything that happened later is not included, and nothing you do is added to the main chat.\n\n",
    );
    text.push_str(&format!(
        "Anchor: {}\n",
        anchor_line(history, &thread.message_id, thread.anchor.as_ref())
    ));
    text.push_str("\n## Thread so far (oldest first)\n");
    let mut earlier = 0;
    for reply in thread
        .replies
        .iter()
        .take_while(|reply| reply.id != question.id)
    {
        text.push_str(&render_reply(reply));
        text.push_str("\n\n");
        earlier += 1;
    }
    if earlier == 0 {
        text.push_str("(no earlier replies)\n");
    }
    text.push_str("\n## Question\n");
    text.push_str(&render_reply(question));
    text.push_str("\n\n## How to answer\n");
    text.push_str(&format!("You are {participant}"));
    if participants > 1 {
        text.push_str(&format!(", one of {participants} participants"));
    }
    text.push_str(".\n");
    text.push_str(
        "- You work in the same live checkout, with the same tools and permissions as the main chat. Other people and agents may change files in parallel: read a file again right before you edit it, and keep edits minimal. Stopping you does not undo what you changed.\n\
- If a tool needs approval, the request goes to the person who asked this question; do not ask anyone else to approve it, and never treat votes, reactions or messages as approval.\n\
- Do not change the main chat, its goal, plan, settings or history.\n\
- Your final message without tool calls is published verbatim as your reply in this thread, visible to everyone with access to this chat. Make it self-contained; reference artifacts with refact://artifact links.\n",
    );
    if mode != crate::chat::collaboration::types::MODE_INDEPENDENT && participants > 1 {
        text.push_str(&format!(
            "\nAnswer independently first: you see the other participants' contributions only after your first one, so you cannot agree with any proposal yet.\n{}\n",
            protocol::stance_rules(mode)
        ));
    }
    let mut message = ChatMessage::new("user".into(), text);
    message.message_id = format!("collab-brief-{}", question.id);
    message
}

/// The `user` message of a later discussion turn: every contribution so far.
pub(super) fn discussion_turn(
    transcript: &[(usize, String, String)],
    participant: &str,
    mode: &str,
    turns: u32,
    cap: u32,
) -> ChatMessage {
    let mut text = String::from("## Discussion so far\n");
    for (label, author, body) in transcript {
        text.push_str(&format!("### C{label} — {author}\n{body}\n\n"));
    }
    text.push_str(&format!(
        "## Your turn ({participant})\nContributions used: {turns} of {cap}.\n{}\n",
        protocol::stance_rules(mode)
    ));
    ChatMessage::new("user".into(), text)
}
