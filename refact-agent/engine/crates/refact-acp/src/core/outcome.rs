//! How prompts end.

use crate::chat::{ChatView, Outcome, OutcomeKind, Submission, SubmissionState};
use crate::update::TurnEnd;

pub(super) const LOST: &str = "Refact closed this chat or stopped, and cannot tell how far it got with this message. Look at the chat before you send it again.";
pub(super) const UNSURE: &str =
    "Refact did not confirm that it received this message. Look at the chat before you send it again";
pub(super) const NOT_ASKED: &str =
    "This question is not open any more, so nobody got your answer. Send it again if it is meant as a message";
pub(super) const NOT_STOPPED: &str =
    "Refact did not confirm that it stopped. Look at the chat for what it is doing";

/// Joined prompts end together, but only the last of the chain may still be on record.
const MAX_JOINS: usize = 64;

pub(super) fn failed(code: &str, message: impl Into<String>) -> TurnEnd {
    TurnEnd::Failed {
        code: Some(code.to_owned()),
        message: message.into(),
    }
}

/// How the prompt ended, once the engine has said so.
pub(super) fn end_of(view: &ChatView, request_id: &str, cancelled: bool) -> Option<TurnEnd> {
    let mut row = view.submissions.get(request_id)?;
    for _ in 0..MAX_JOINS {
        if let Some(end) = end_of_row(row, cancelled) {
            return Some(end);
        }
        row = view.submissions.get(row.joined_to.as_ref()?)?;
    }
    None
}

fn end_of_row(row: &Submission, cancelled: bool) -> Option<TurnEnd> {
    if let Some(outcome) = &row.outcome {
        return Some(end(outcome, cancelled));
    }
    match row.state {
        SubmissionState::Cancelled => Some(TurnEnd::Cancelled),
        SubmissionState::Rejected => Some(failed(
            "rejected",
            row.reason
                .clone()
                .unwrap_or_else(|| "Refact did not accept the message".into()),
        )),
        _ => None,
    }
}

/// Whether the engine says that the prompt's turn waits for something else than an approval, which
/// the user is asked for in a dialog.
pub(super) fn stands_still(view: &ChatView, request_id: &str) -> bool {
    // The engine says a moment after an answer that it goes on.
    let is_asked = view.questions.iter().any(|set| !set.is_approval());
    let waits = |what: &str| match what {
        "tool_approval" => false,
        "question" => is_asked,
        _ => true,
    };
    let mut row = view.submissions.get(request_id);
    for _ in 0..MAX_JOINS {
        let Some(current) = row else {
            return false;
        };
        if current.outcome.is_none() && current.waiting.as_deref().is_some_and(waits) {
            return true;
        }
        row = current
            .joined_to
            .as_ref()
            .and_then(|later| view.submissions.get(later));
    }
    false
}

/// Whether the prompt is in the conversation, and its turn not over.
pub(super) fn is_under_way(view: &ChatView, request_id: &str) -> bool {
    view.submissions.get(request_id).is_some_and(|row| {
        row.outcome.is_none()
            && matches!(
                row.state,
                SubmissionState::Saved | SubmissionState::Dispatched
            )
    })
}

pub(super) fn end(outcome: &Outcome, cancelled: bool) -> TurnEnd {
    let failure = |code: &str, message: &str| TurnEnd::Failed {
        code: Some(outcome.code.clone().unwrap_or_else(|| code.to_owned())),
        message: outcome
            .message
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| message.to_owned()),
    };
    match outcome.kind {
        OutcomeKind::Completed | OutcomeKind::Declined => TurnEnd::EndTurn,
        OutcomeKind::MaxTokens => TurnEnd::MaxTokens,
        OutcomeKind::Refused => TurnEnd::Refusal,
        OutcomeKind::Cancelled => TurnEnd::Cancelled,
        // The user asked for the end of this turn, and it is over.
        OutcomeKind::Failed | OutcomeKind::NotStarted | OutcomeKind::Unknown if cancelled => {
            TurnEnd::Cancelled
        }
        OutcomeKind::Failed => failure("failed", "Refact could not finish its work on this message"),
        OutcomeKind::NotStarted => failure(
            "not_started",
            "Refact did not start on this message: nothing reached the model",
        ),
        OutcomeKind::Unknown => failure(
            "unknown",
            "Refact cannot tell how its work on this message ended. Look at the chat before you send it again",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::QuestionSet;

    fn row(state: SubmissionState) -> Submission {
        Submission {
            state,
            message_id: None,
            reason: None,
            waiting: None,
            joined_to: None,
            outcome: None,
        }
    }

    fn outcome(kind: OutcomeKind) -> Outcome {
        Outcome {
            kind,
            code: None,
            message: None,
            last_message_id: None,
            continuation: None,
        }
    }

    #[test]
    fn only_a_confirmed_end_is_a_success() {
        for kind in [
            OutcomeKind::Failed,
            OutcomeKind::NotStarted,
            OutcomeKind::Unknown,
        ] {
            assert!(
                matches!(end(&outcome(kind), false), TurnEnd::Failed { .. }),
                "{kind:?}"
            );
            assert_eq!(end(&outcome(kind), true), TurnEnd::Cancelled);
        }
        assert_eq!(
            end(&outcome(OutcomeKind::Declined), false),
            TurnEnd::EndTurn
        );
        // The turn was over before the cancel arrived.
        assert_eq!(
            end(&outcome(OutcomeKind::Completed), true),
            TurnEnd::EndTurn
        );
        assert_eq!(
            end(&outcome(OutcomeKind::MaxTokens), true),
            TurnEnd::MaxTokens
        );
    }

    #[test]
    fn a_joined_prompt_ends_with_the_prompt_it_joined() {
        let mut view = ChatView::default();
        let mut first = row(SubmissionState::Saved);
        first.joined_to = Some("b".into());
        view.submissions.insert("a".into(), first);
        assert_eq!(end_of(&view, "a", false), None);
        view.submissions
            .insert("b".into(), row(SubmissionState::Saved));
        assert_eq!(end_of(&view, "a", false), None);
        view.submissions.get_mut("b").unwrap().outcome = Some(outcome(OutcomeKind::Completed));
        assert_eq!(end_of(&view, "a", false), Some(TurnEnd::EndTurn));
        assert_eq!(end_of(&view, "c", false), None);
    }

    #[test]
    fn a_circle_of_joined_prompts_ends_the_search() {
        let mut view = ChatView::default();
        let mut only = row(SubmissionState::Saved);
        only.joined_to = Some("a".into());
        view.submissions.insert("a".into(), only);
        assert_eq!(end_of(&view, "a", false), None);
        assert!(!stands_still(&view, "a"));
    }

    #[test]
    fn a_turn_stands_still_for_what_is_open_but_not_for_an_approval() {
        let mut view = ChatView::default();
        for (waiting, question, stands) in [
            (Some("question"), Some("q"), true),
            (Some("question"), Some("agent-approval:child"), false),
            (Some("question"), None, false),
            (Some("agents"), None, true),
            (Some("something new"), None, true),
            (Some("tool_approval"), Some("q"), false),
            (None, Some("q"), false),
        ] {
            let mut only = row(SubmissionState::Saved);
            only.waiting = waiting.map(str::to_owned);
            view.submissions.insert("a".into(), only);
            let set = question.map(|id| QuestionSet {
                tool_call_id: id.to_owned(),
                asked_at_ms: 7,
                questions: Vec::new(),
            });
            view.questions = set.into_iter().collect();
            assert_eq!(
                stands_still(&view, "a"),
                stands,
                "{waiting:?}, {question:?}"
            );
        }
    }
}
