//! Questions of the agent: as a form, or as text for clients without forms.

use std::fmt::Write as _;

use serde_json::{json, Value};

use crate::chat::QuestionSet;
use crate::client::{Form, FormAnswer, Question, QuestionKind};
use crate::ids::SessionId;

/// The engine's limit for a comment.
const MAX_COMMENT: usize = 32_768;

pub(super) fn form(session: &SessionId, set: &QuestionSet) -> Form {
    Form {
        session: session.clone(),
        tool_id: set.tool_call_id.clone(),
        message: match set.questions.as_slice() {
            [only] => only.text.clone(),
            _ => "Please answer these questions.".into(),
        },
        questions: set.questions.clone(),
        decides: set.is_approval(),
    }
}

/// The questions for a client without forms, which prompts answer.
pub(super) fn as_text(set: &QuestionSet) -> String {
    let mut text = String::from("\n\n");
    let numbered = set.questions.len() > 1;
    for (index, question) in set.questions.iter().enumerate() {
        if numbered {
            let _ = write!(text, "{}. ", index + 1);
        }
        let _ = match set.is_approval() {
            // It has paragraphs, and the command as a block.
            true => writeln!(text, "{}\n", question.text.trim()),
            false => writeln!(text, "**{}**", question.text.trim()),
        };
        match &question.kind {
            QuestionKind::YesNo => text.push_str("   - Yes\n   - No\n"),
            QuestionKind::Single(options) | QuestionKind::Multi(options) => {
                for option in options {
                    let _ = writeln!(text, "   - {option}");
                }
            }
            QuestionKind::Text => {}
        }
        text.push('\n');
    }
    text.push_str(match set.questions.as_slice() {
        _ if set.is_approval() => {
            "_Reply with `approve` or `reject` to decide, or directly after this question with `yes` or `no`. Any other message goes to the agent and decides nothing: the question stays open._\n"
        }
        [only] if only.kind != QuestionKind::Text => {
            "_Reply with your next message. Type one of these options to choose it. Any other text is a comment and chooses nothing._\n"
        }
        _ => "_Reply with your next message._\n",
    });
    text
}

fn command(request_id: &str, set: &QuestionSet, answers: Vec<Value>, comment: &str) -> Value {
    let mut response = json!({"answers": answers});
    if !comment.is_empty() {
        response["overall_comments"] = json!(comment);
    }
    json!({
        "type": "submit_question_response",
        "client_request_id": request_id,
        "tool_call_id": set.tool_call_id,
        "asked_at_ms": set.asked_at_ms,
        "response": response,
    })
}

fn skipped(question: &Question) -> Value {
    json!({"id": question.id, "disposition": "skipped"})
}

pub(super) fn submit(request_id: &str, set: &QuestionSet, answers: &[FormAnswer]) -> Value {
    let answers = set
        .questions
        .iter()
        .map(|question| {
            answers
                .iter()
                .find(|answer| answer.question_id == question.id)
                .map_or_else(|| skipped(question), |answer| item(question, answer))
        })
        .collect();
    command(request_id, set, answers, "")
}

/// What a text is to questions that are open. The greatest gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Fit {
    Comment,
    /// About the command of a child agent, which nothing else answers.
    Decision,
    Choice,
}

/// `yes` and `no` decide only if nobody said anything since the question, because otherwise they
/// answer that.
pub(super) fn fit(set: &QuestionSet, text: &str, is_last: bool) -> Option<Fit> {
    let chosen = choice(set, text);
    if !set.is_approval() {
        return Some(chosen.map_or(Fit::Comment, |_| Fit::Choice));
    }
    let is_plain = matches!(word(text).as_str(), "yes" | "no");
    chosen
        .filter(|_| is_last || !is_plain)
        .map(|_| Fit::Decision)
}

fn word(text: &str) -> String {
    let text = text.trim().to_lowercase();
    text.strip_suffix('.')
        .unwrap_or(&text)
        .trim_end()
        .to_owned()
}

/// The option of the only question that this text names.
fn choice(set: &QuestionSet, text: &str) -> Option<Value> {
    let [only] = set.questions.as_slice() else {
        return None;
    };
    if !set.is_approval() {
        return chosen(&only.kind, text);
    }
    match word(text).as_str() {
        "yes" => chosen(&only.kind, "approve"),
        "no" => chosen(&only.kind, "reject"),
        word => chosen(&only.kind, word),
    }
}

/// A text that names an option of the only question chooses it. Any other is a comment.
pub(super) fn reply(request_id: &str, set: &QuestionSet, text: &str) -> Value {
    if let [only] = set.questions.as_slice() {
        if let Some(value) = choice(set, text) {
            let answer = json!({"id": only.id, "disposition": "answered", "answer": value});
            return command(request_id, set, vec![answer], "");
        }
    }
    skip_all(request_id, set, text)
}

fn chosen(kind: &QuestionKind, text: &str) -> Option<Value> {
    let typed = text.trim().to_lowercase();
    let option = |options: &[String]| {
        let is_meant = |option: &&String| option.trim().to_lowercase() == typed;
        let mut meant = options.iter().filter(is_meant);
        let first = meant.next()?.clone();
        meant.next().is_none().then_some(first)
    };
    match kind {
        QuestionKind::YesNo => match typed.as_str() {
            "yes" => Some(json!(true)),
            "no" => Some(json!(false)),
            _ => None,
        },
        QuestionKind::Single(options) => option(options).map(Value::from),
        QuestionKind::Multi(options) => option(options).map(|option| json!([option])),
        QuestionKind::Text => None,
    }
}

pub(super) fn skip_all(request_id: &str, set: &QuestionSet, comment: &str) -> Value {
    command(
        request_id,
        set,
        set.questions.iter().map(skipped).collect(),
        comment,
    )
}

pub(super) fn fits_comment(text: &str) -> bool {
    text.len() <= MAX_COMMENT
}

/// The engine accepts a typed answer or free text, and refuses the whole set for one bad answer.
fn item(question: &Question, answer: &FormAnswer) -> Value {
    let custom = answer
        .custom
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let typed = answer
        .answer
        .as_ref()
        .filter(|value| fits(&question.kind, value));
    let stray = answer
        .answer
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| typed.is_none() && !text.is_empty());
    match (typed, custom.or(stray)) {
        (Some(value), None) => {
            json!({"id": question.id, "disposition": "answered", "answer": value})
        }
        (Some(value), Some(note)) => {
            json!({"id": question.id, "disposition": "answered", "answer": value, "explanation": note})
        }
        (None, Some(text)) => json!({"id": question.id, "disposition": "custom", "answer": text}),
        (None, None) => skipped(question),
    }
}

/// Whether every question got one of the answers that it offers.
pub(super) fn is_chosen(set: &QuestionSet, answers: &[FormAnswer]) -> bool {
    set.questions.iter().all(|question| {
        let mut given = answers
            .iter()
            .filter(|answer| answer.question_id == question.id);
        given.any(|given| {
            given
                .answer
                .as_ref()
                .is_some_and(|value| fits(&question.kind, value))
        })
    })
}

fn fits(kind: &QuestionKind, value: &Value) -> bool {
    let offered = |options: &[String], value: &Value| {
        value
            .as_str()
            .is_some_and(|text| options.iter().any(|option| option == text))
    };
    match kind {
        QuestionKind::YesNo => value.is_boolean(),
        QuestionKind::Single(options) => offered(options, value),
        QuestionKind::Multi(options) => value.as_array().is_some_and(|values| {
            !values.is_empty() && values.iter().all(|value| offered(options, value))
        }),
        QuestionKind::Text => value.as_str().is_some_and(|text| !text.trim().is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set() -> QuestionSet {
        let question = |id: &str, kind| Question {
            id: id.into(),
            text: format!("{id}?"),
            kind,
        };
        let options = || vec!["a".to_owned(), "b".to_owned()];
        QuestionSet {
            tool_call_id: "ask".into(),
            asked_at_ms: 7,
            questions: vec![
                question("go", QuestionKind::YesNo),
                question("one", QuestionKind::Single(options())),
                question("many", QuestionKind::Multi(options())),
                question("why", QuestionKind::Text),
            ],
        }
    }

    fn answer(id: &str, answer: Option<Value>, custom: Option<&str>) -> FormAnswer {
        FormAnswer {
            question_id: id.into(),
            answer,
            custom: custom.map(str::to_owned),
        }
    }

    #[test]
    fn answers_name_the_exact_question_set_and_cover_every_question() {
        let command = submit(
            "r",
            &set(),
            &[
                answer("go", Some(json!(false)), None),
                answer("one", Some(json!("a")), Some(" because ")),
                answer("many", Some(json!([])), Some("neither")),
            ],
        );
        assert_eq!(
            command,
            json!({
                "type": "submit_question_response",
                "client_request_id": "r",
                "tool_call_id": "ask",
                "asked_at_ms": 7,
                "response": {"answers": [
                    {"id": "go", "disposition": "answered", "answer": false},
                    {"id": "one", "disposition": "answered", "answer": "a", "explanation": "because"},
                    {"id": "many", "disposition": "custom", "answer": "neither"},
                    {"id": "why", "disposition": "skipped"},
                ]},
            })
        );
    }

    #[test]
    fn a_value_that_was_not_offered_is_not_passed_as_a_choice() {
        let command = submit(
            "r",
            &set(),
            &[
                answer("go", Some(json!("yes, but later")), None),
                answer("one", Some(json!("c")), None),
                answer("many", Some(json!(["a", "c"])), None),
                answer("why", Some(json!("  ")), None),
            ],
        );
        assert_eq!(
            command["response"]["answers"],
            json!([
                {"id": "go", "disposition": "custom", "answer": "yes, but later"},
                {"id": "one", "disposition": "custom", "answer": "c"},
                {"id": "many", "disposition": "skipped"},
                {"id": "why", "disposition": "skipped"},
            ])
        );
    }

    #[test]
    fn a_text_reply_skips_every_question() {
        let command = skip_all("r", &set(), "do both");
        assert_eq!(command["response"]["overall_comments"], "do both");
        let answers = command["response"]["answers"].as_array().unwrap();
        assert_eq!(answers.len(), 4);
        assert!(answers.iter().all(|item| item["disposition"] == "skipped"));
        let text = as_text(&set());
        assert!(text.contains("2. **one?**\n   - a\n   - b\n"), "{text}");
        assert!(!text.contains("choose"), "{text}");
    }

    #[test]
    fn a_text_that_names_an_option_of_the_only_question_chooses_it() {
        let only = |kind: QuestionKind| QuestionSet {
            questions: vec![Question {
                id: "only".into(),
                text: "Run it?".into(),
                kind,
            }],
            ..set()
        };
        let options = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let approve = || QuestionKind::Single(options(&["approve", "reject"]));
        let either = QuestionKind::Multi(options(&["Left", "Right"]));
        for (kind, text, chosen) in [
            (approve(), " Approve\n", json!("approve")),
            (approve(), "reject", json!("reject")),
            (QuestionKind::YesNo, "YES", json!(true)),
            (QuestionKind::YesNo, "no", json!(false)),
            (either, "right", json!(["Right"])),
        ] {
            let set = only(kind);
            assert!(as_text(&set).contains("Type one of these options"));
            let command = reply("r", &set, text);
            let answer = json!({"id": "only", "disposition": "answered", "answer": chosen});
            assert_eq!(command["response"], json!({"answers": [answer]}), "{text}");
        }
        let same = QuestionKind::Single(options(&["a", "A"]));
        for (kind, text) in [
            (approve(), "approve it"),
            (approve(), "yes"),
            (QuestionKind::YesNo, "yes, but later"),
            (QuestionKind::Text, "yes"),
            (same, "a"),
        ] {
            let set = only(kind);
            assert_eq!(reply("r", &set, text), skip_all("r", &set, text), "{text}");
        }
        assert_eq!(reply("r", &set(), "a"), skip_all("r", &set(), "a"));
    }

    #[test]
    fn only_the_words_that_the_question_names_decide_about_a_command() {
        let options = vec!["approve".to_owned(), "reject".to_owned()];
        let set = QuestionSet {
            tool_call_id: "agent-approval:run-1".into(),
            asked_at_ms: 7,
            questions: vec![Question {
                id: "run-1".into(),
                text: "Run `make`?".into(),
                kind: QuestionKind::Single(options),
            }],
        };
        for (text, chosen, only_directly) in [
            ("approve", "approve", false),
            (" Approve.\n", "approve", false),
            ("REJECT", "reject", false),
            ("Yes", "approve", true),
            ("no.", "reject", true),
        ] {
            assert_eq!(fit(&set, text, true), Some(Fit::Decision), "{text}");
            let later = fit(&set, text, false);
            assert_eq!(later, (!only_directly).then_some(Fit::Decision), "{text}");
            let command = reply("r", &set, text);
            let answer = json!({"id": "run-1", "disposition": "answered", "answer": chosen});
            assert_eq!(command["response"], json!({"answers": [answer]}), "{text}");
        }
        for text in [
            "",
            ".",
            "approve it",
            "yes, but later",
            "ok",
            "approve..",
            "not yet",
        ] {
            assert_eq!(fit(&set, text, true), None, "{text}");
        }
    }
}
