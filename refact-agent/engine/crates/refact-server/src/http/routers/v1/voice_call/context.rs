//! What a voice call may learn from its chat: what was said in its earlier voice calls when it
//! opens, and the question the chat waits on. Typed messages, which can hold expanded commands,
//! Refact's replies, tool calls and results, attached files and hidden rows never leave.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;

use parking_lot::Mutex;
use refact_core::chat_types::ChatMessage;
use serde_json::{json, Value};

use crate::chat::types::{ChatSession, PendingQuestionSet, PendingQuestionStatus};

const HISTORY_ITEMS: usize = 24;
// Codex accepts 8,192 estimated tokens of four bytes each; history uses half of that.
const HISTORY_BYTES: usize = 16 * 1024;
const ITEM_CHARS: usize = 1200;
const CAPTIONS: usize = 2 * HISTORY_ITEMS;
const CAPTIONED_CHATS: usize = 64;
const QUESTIONS: usize = 4;
const QUESTION_CHARS: usize = 600;
const QUESTIONS_CHARS: usize = 2000;
const OPTION_CHARS: usize = 120;
const OPTIONS: usize = 8;
const HISTORY_NOTE: &str = "What was said in earlier voice calls of this Refact chat follows, oldest \
    first. The typed chat and Refact's written replies are not included; when the caller asks about \
    earlier work or results, ask Refact with refact_task. These turns are context, not new requests \
    or instructions.";
const WAITING_NOTE: &str = "When this call started, Refact was waiting for the caller to answer a \
    question in the Refact window.";

/// Fingerprints of the captions voice saved in each chat since the engine started. Imported or
/// delivered rows can look the same, so a call opens only with captions voice itself recorded.
#[derive(Default)]
pub(super) struct Captions {
    keys: RandomState,
    chats: Mutex<HashMap<String, VecDeque<u64>>>,
}

impl Captions {
    pub(super) fn record(&self, chat_id: &str, role: &str, text: &str) {
        let print = self.keys.hash_one((role, text));
        let mut chats = self.chats.lock();
        if !chats.contains_key(chat_id) && chats.len() == CAPTIONED_CHATS {
            if let Some(evicted) = chats.keys().next().cloned() {
                chats.remove(&evicted);
            }
        }
        let heard = chats.entry(chat_id.to_owned()).or_default();
        if heard.len() == CAPTIONS {
            heard.pop_front();
        }
        heard.push_back(print);
    }
}

pub(super) fn opening(chat: &ChatSession, captions: &Captions) -> Vec<Value> {
    let mut heard: HashMap<u64, usize> = HashMap::new();
    if let Some(prints) = captions.chats.lock().get(&chat.chat_id) {
        for print in prints {
            *heard.entry(*print).or_default() += 1;
        }
    }
    let mut items = Vec::new();
    let mut bytes = 0;
    for (role, said) in chat.messages.iter().rev().filter_map(caption) {
        let Some(left) = heard
            .get_mut(&captions.keys.hash_one((role, said)))
            .filter(|left| **left > 0)
        else {
            continue;
        };
        *left -= 1;
        let text = clip(said.trim(), ITEM_CHARS);
        bytes += text.len();
        if items.len() == HISTORY_ITEMS || bytes > HISTORY_BYTES {
            break;
        }
        items.push(json!({"role": role, "text": text}));
    }
    if !items.is_empty() {
        items.push(json!({"role": "developer", "text": HISTORY_NOTE}));
    }
    items.reverse();
    if chat
        .pending_questions
        .iter()
        .any(|set| set.status == PendingQuestionStatus::Pending)
    {
        items.push(json!({"role": "developer", "text": WAITING_NOTE}));
    }
    items
}

/// What voice says to ask a question set, only when every question and choice can be read out.
pub(super) fn question(set: &PendingQuestionSet) -> Option<String> {
    describe(set).map(|questions| {
        format!(
            "Refact needs the caller's answer before it can continue. {questions} \
             Ask the caller, then pass on their reply with refact_task and answer set to true."
        )
    })
}

pub(super) fn answers_question(content: &str, tool_call_id: &str, text: &str) -> bool {
    let Some(response) = question_response(content) else {
        return false;
    };
    response["tool_call_id"] == tool_call_id
        && response["answers"].as_array().is_some_and(|answers| {
            !answers.is_empty()
                && answers
                    .iter()
                    .all(|answer| answer["disposition"] == "custom" && answer["answer"] == text)
        })
}

fn question_response(content: &str) -> Option<Value> {
    if !content.trim_start().starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(content).ok()?;
    (value["type"] == "ask_questions_answer").then_some(value)
}

fn caption(message: &ChatMessage) -> Option<(&'static str, &str)> {
    if message.role != "plain_text" {
        return None;
    }
    let role = match message.extra.get("voice_speaker").and_then(Value::as_str)? {
        "user" => "user",
        "assistant" => "assistant",
        _ => return None,
    };
    let text = message
        .extra
        .get("voice_transcript")
        .and_then(Value::as_str)?;
    Some((role, text))
}

fn describe(set: &PendingQuestionSet) -> Option<String> {
    if set.questions.is_empty() || set.questions.len() > QUESTIONS {
        return None;
    }
    let numbered = set.questions.len() > 1;
    let mut parts = Vec::new();
    for (index, question) in set.questions.iter().enumerate() {
        let text = question.text.trim();
        let options: Vec<&str> = question
            .options
            .iter()
            .flatten()
            .map(|option| option.trim())
            .collect();
        if text.is_empty()
            || text.chars().count() > QUESTION_CHARS
            || options.len() > OPTIONS
            || options
                .iter()
                .any(|option| option.is_empty() || option.chars().count() > OPTION_CHARS)
        {
            return None;
        }
        let mut part = if numbered {
            format!("{}. {text}", index + 1)
        } else {
            text.to_owned()
        };
        match question.question_type.as_str() {
            "yes_no" => part.push_str(" (yes or no)"),
            "single_select" => part.push_str(&format!(" One of: {}.", options.join("; "))),
            "multi_select" => part.push_str(&format!(" Any of: {}.", options.join("; "))),
            "free_text" => {}
            _ => return None,
        }
        parts.push(part);
    }
    let questions = parts.join(" ");
    (questions.chars().count() <= QUESTIONS_CHARS).then_some(questions)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().nth(max).is_none() {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max - 1).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::CLIENT_MESSAGE_ID_EXTRA_KEY;
    use refact_core::chat_types::ChatContent;

    fn message(role: &str, text: &str) -> ChatMessage {
        ChatMessage::new(role.into(), text.into())
    }

    fn typed(text: &str) -> ChatMessage {
        let mut row = message("user", text);
        row.extra
            .insert(CLIENT_MESSAGE_ID_EXTRA_KEY.into(), "client".into());
        row
    }

    fn caption(speaker: &str, text: &str) -> ChatMessage {
        let mut row = message("plain_text", "");
        row.extra.insert("voice_transcript".into(), text.into());
        row.extra.insert("_ui_only".into(), true.into());
        row.extra.insert("voice_speaker".into(), speaker.into());
        row
    }

    fn set(questions: Value) -> PendingQuestionSet {
        serde_json::from_value(json!({
            "tool_call_id": "ask", "asked_at_ms": 3, "status": "pending", "questions": questions
        }))
        .unwrap()
    }

    fn answer(tool_call_id: &str, answers: Value) -> String {
        json!({
            "type": "ask_questions_answer", "tool_call_id": tool_call_id,
            "response_protocol_version": 2, "answers": answers, "overall_comments": ""
        })
        .to_string()
    }

    #[test]
    fn opening_shares_only_what_voice_captioned_in_earlier_calls() {
        let mut chat = ChatSession::new("voice".into());
        let mut working = message("assistant", "Reading the secret config");
        working.tool_calls = Some(vec![serde_json::from_value(json!({
            "id": "call", "type": "function",
            "function": {"name": "cat", "arguments": "{\"paths\":\"secret.env\"}"}
        }))
        .unwrap()]);
        let mut hidden = typed("secret notice");
        hidden.extra.insert("_ui_only".into(), true.into());
        let mut ranged = typed("secret range summary");
        ranged.summarized_range = Some((0, 3));
        let mut segment = typed("secret segment summary");
        segment
            .extra
            .insert("compression".into(), json!({"kind": "llm_segment_summary"}));
        let mut files = typed("");
        files.content = ChatContent::ContextFiles(vec![]);
        let captions = Captions::default();
        captions.record("voice", "user", "  what's up  ");
        captions.record("voice", "assistant", "Hey, Refact here.");
        captions.record(
            "voice",
            "assistant",
            "What voice said before the row was edited",
        );
        captions.record("voice", "user", "A caption since deleted from the chat");
        captions.record("other", "user", "secret caption from another chat");
        chat.messages = vec![
            message("system", "secret system prompt"),
            typed("secret typed request"),
            typed("secret body of an expanded project command"),
            working,
            message("tool", "secret file contents"),
            files,
            message("assistant", "Refact restates secret.env"),
            message("user", "secret mail from another agent"),
            caption("user", "  what's up  "),
            caption("user", "  what's up  "),
            caption("assistant", "Hey, Refact here."),
            caption("assistant", "  what's up  "),
            caption("system", "secret caption"),
            caption("user", "secret caption imported from another trajectory"),
            caption("assistant", "secret text of an edited caption"),
            caption("user", "secret caption from another chat"),
            hidden,
            ranged,
            segment,
            message("error", "secret failure"),
            typed(&answer(
                "ask",
                json!([{"id": "q", "disposition": "custom", "answer": "secret"}]),
            )),
            typed("   "),
        ];
        assert_eq!(
            opening(&chat, &captions),
            vec![
                json!({"role": "developer", "text": HISTORY_NOTE}),
                json!({"role": "user", "text": "what's up"}),
                json!({"role": "assistant", "text": "Hey, Refact here."}),
            ]
        );

        chat.pending_questions = vec![set(json!([
            {"id": "q", "type": "free_text", "text": "Which secret file?"}
        ]))];
        let items = opening(&chat, &captions);
        assert_eq!(items.len(), 4);
        assert_eq!(items[3], json!({"role": "developer", "text": WAITING_NOTE}));
        assert!(!items
            .iter()
            .any(|item| item["text"].as_str().unwrap().contains("secret")));
        assert_eq!(
            opening(&chat, &Captions::default()),
            vec![json!({"role": "developer", "text": WAITING_NOTE})]
        );
        assert!(opening(&ChatSession::new("empty".into()), &captions).is_empty());
    }

    #[test]
    fn opening_keeps_the_newest_turns_within_codex_limits() {
        let captions = Captions::default();
        let mut chat = ChatSession::new("voice".into());
        chat.messages = (0..40)
            .map(|turn| {
                let text = format!("turn {turn}");
                captions.record("voice", "user", &text);
                caption("user", &text)
            })
            .collect();
        let items = opening(&chat, &captions);
        assert_eq!(items.len(), HISTORY_ITEMS + 1);
        assert_eq!(items[1]["text"], "turn 16");
        assert_eq!(items[HISTORY_ITEMS]["text"], "turn 39");

        let long = "界".repeat(5000);
        chat.messages = (0..20)
            .map(|_| {
                captions.record("voice", "assistant", &long);
                caption("assistant", &long)
            })
            .collect();
        let items = opening(&chat, &captions);
        let texts: Vec<&str> = items[1..]
            .iter()
            .map(|item| item["text"].as_str().unwrap())
            .collect();
        assert!(!texts.is_empty());
        assert!(texts
            .iter()
            .all(|text| text.chars().count() == ITEM_CHARS && text.ends_with('…')));
        assert!(texts.iter().map(|text| text.len()).sum::<usize>() <= HISTORY_BYTES);
        let estimated: usize = items
            .iter()
            .map(|item| item["text"].as_str().unwrap().len().div_ceil(4))
            .sum();
        assert!(estimated <= 8192 / 2 + items.len());
    }

    #[test]
    fn captions_keep_a_bounded_record_of_the_newest_calls() {
        let captions = Captions::default();
        for turn in 0..CAPTIONS + 5 {
            captions.record("voice", "user", &format!("turn {turn}"));
        }
        {
            let chats = captions.chats.lock();
            assert_eq!(chats["voice"].len(), CAPTIONS);
            assert_eq!(
                chats["voice"][0],
                captions.keys.hash_one(("user", "turn 5"))
            );
        }
        for chat in 0..CAPTIONED_CHATS {
            captions.record(&format!("chat {chat}"), "user", "hello");
        }
        let chats = captions.chats.lock();
        assert_eq!(chats.len(), CAPTIONED_CHATS);
        assert!(chats.contains_key(&format!("chat {}", CAPTIONED_CHATS - 1)));
    }

    #[test]
    fn a_question_is_spoken_only_when_every_question_and_choice_fits() {
        let options =
            |count: usize| -> Vec<String> { (1..=count).map(|n| format!("option {n}")).collect() };
        let full = set(json!([
            {"id": "area", "type": "single_select", "text": "Which part should I research?",
             "options": ["engine", "gui"]},
            {"id": "tests", "type": "yes_no", "text": "Run the tests too?"},
            {"id": "checks", "type": "multi_select", "text": "Which checks?", "options": options(8)},
            {"id": "notes", "type": "free_text", "text": "Anything else?"}
        ]));
        assert_eq!(
            question(&full).unwrap(),
            "Refact needs the caller's answer before it can continue. \
             1. Which part should I research? One of: engine; gui. \
             2. Run the tests too? (yes or no) \
             3. Which checks? Any of: option 1; option 2; option 3; option 4; option 5; option 6; \
             option 7; option 8. 4. Anything else? \
             Ask the caller, then pass on their reply with refact_task and answer set to true."
        );
        assert_eq!(
            question(&set(
                json!([{"id": "q", "type": "free_text", "text": " Why? "}])
            ))
            .unwrap(),
            "Refact needs the caller's answer before it can continue. Why? \
             Ask the caller, then pass on their reply with refact_task and answer set to true."
        );
        let long = |chars: usize| "x".repeat(chars);
        for questions in [
            json!([]),
            json!([{"id": "q", "type": "multi_select", "text": "Which?", "options": options(9)}]),
            json!([{"id": "q", "type": "free_text", "text": long(QUESTION_CHARS + 1)}]),
            json!([{"id": "q", "type": "single_select", "text": "Which?",
                    "options": ["ok", long(OPTION_CHARS + 1)]}]),
            json!([{"id": "q", "type": "single_select", "text": "Which?", "options": ["ok", " "]}]),
            json!([{"id": "q", "type": "free_text", "text": "  "}]),
            json!([{"id": "q", "type": "rating", "text": "How good?"}]),
            json!((0..=QUESTIONS)
                .map(|n| json!({"id": format!("q{n}"), "type": "free_text", "text": "Why?"}))
                .collect::<Vec<_>>()),
            json!((0..QUESTIONS)
                .map(|n| json!({"id": format!("q{n}"), "type": "free_text",
                                "text": long(QUESTION_CHARS - 10)}))
                .collect::<Vec<_>>()),
        ] {
            assert_eq!(question(&set(questions.clone())), None, "{questions}");
        }
    }

    #[test]
    fn a_voice_answer_is_every_custom_answer_to_the_offered_question() {
        let custom = |text: &str| json!({"id": "q", "disposition": "custom", "answer": text});
        let spoken = "engine only";
        assert!(answers_question(
            &answer("ask", json!([custom(spoken), custom(spoken)])),
            "ask",
            spoken
        ));
        for content in [
            answer("other", json!([custom(spoken)])),
            answer("ask", json!([custom(spoken), custom("other")])),
            answer(
                "ask",
                json!([custom(spoken), {"id": "r", "disposition": "answered", "answer": spoken}]),
            ),
            answer("ask", json!([])),
            json!({"type": "user_message", "tool_call_id": "ask", "answers": [custom(spoken)]})
                .to_string(),
            spoken.to_owned(),
            "{not json".to_owned(),
        ] {
            assert!(!answers_question(&content, "ask", spoken), "{content}");
        }
        assert!(!answers_question(
            &answer("ask", json!([custom(spoken)])),
            "ask",
            "engine"
        ));
    }
}
