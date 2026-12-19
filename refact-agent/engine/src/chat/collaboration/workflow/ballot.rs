//! Team ballots: an agent asks the members of a chat one `yes_no` or
//! `single_select` question through `ask_questions` and gets the outcome back
//! as its own tool result. The ballot is an ordinary collaborative question
//! (see `questions`), so votes, eligibility and tie handling are the same as
//! for a question a person asks; this module only shapes the agent-facing
//! request and report. A ballot outcome is advice from people: it never
//! approves a tool, an edit or any other operation.

use serde_json::{json, Value};

use super::super::types::{Anchor, Question, Snapshot};
use super::{
    question_outcome, POLICIES, POLICY_ADVISORY, POLICY_FIRST, QUESTION_CLOSED,
    QUESTION_DISAGREEMENT, QUESTION_OPEN, QUESTION_RESOLVED, QUESTION_TIE,
};

/// `type` of the tool result a team ballot returns. The chat loop uses it to
/// tell a ballot (the agent continues) from a user question (the turn parks).
pub const TEAM_BALLOT_RESULT: &str = "team_ballot";
/// How long an agent waits for an outcome unless it asks otherwise.
pub const DEFAULT_TIMEOUT_S: u64 = 600;
/// Longest wait an agent may request.
pub const MAX_TIMEOUT_S: u64 = 3_600;

const NOTE: &str = "A team ballot is advice from people. It never approves tools, edits or other operations, and silence or a timeout is not consent.";

/// The `team` argument of `ask_questions`.
#[derive(Clone, Debug, PartialEq)]
pub struct TeamBallot {
    /// Committed main message the ballot is anchored to; `None` picks the
    /// caller's default anchor.
    pub message_id: Option<String>,
    pub policy: String,
    /// Member account ids; empty means every current member.
    pub voters: Vec<String>,
    pub timeout_s: u64,
}

impl TeamBallot {
    /// Parse the `team` argument: an object, or the same object as a JSON
    /// string. Policy, voter and option rules are enforced again by the
    /// workflow when the question is created.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let parsed;
        let object = match value {
            Value::Object(object) => object,
            Value::String(text) => {
                parsed = serde_json::from_str::<Value>(text)
                    .map_err(|error| format!("`team` is not valid JSON: {error}"))?;
                parsed.as_object().ok_or("`team` must be an object")?
            }
            _ => return Err("`team` must be an object".to_string()),
        };
        let message_id = match object.get("message_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if id.trim().is_empty() => None,
            Some(Value::String(id)) => Some(id.trim().to_string()),
            Some(_) => return Err("`team.message_id` must be a string".to_string()),
        };
        let policy = match object.get("policy") {
            Some(Value::String(policy)) if POLICIES.contains(&policy.trim()) => {
                policy.trim().to_string()
            }
            Some(Value::String(policy)) => {
                return Err(format!(
                    "unknown `team.policy` `{policy}`; expected one of {}",
                    POLICIES.join(", ")
                ))
            }
            None | Some(Value::Null) => {
                return Err(format!(
                    "`team.policy` is required; one of {}",
                    POLICIES.join(", ")
                ))
            }
            Some(_) => return Err("`team.policy` must be a string".to_string()),
        };
        let voters = match object.get("voters") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(|voter| voter.trim().to_string())
                        .filter(|voter| !voter.is_empty())
                        .ok_or_else(|| "`team.voters` must be member account ids".to_string())
                })
                .collect::<Result<Vec<String>, String>>()?,
            Some(_) => return Err("`team.voters` must be a list of member account ids".to_string()),
        };
        let timeout_s = match object.get("timeout_s") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT_S,
            Some(value) => value
                .as_u64()
                .filter(|seconds| (1..=MAX_TIMEOUT_S).contains(seconds))
                .ok_or_else(|| {
                    format!("`team.timeout_s` must be whole seconds from 1 to {MAX_TIMEOUT_S}")
                })?,
        };

        Ok(Self {
            message_id,
            policy,
            voters,
            timeout_s,
        })
    }

    /// The ballot a plain question asked by a discussion fork becomes: the
    /// first answer from any member of the anchored chat decides.
    pub fn fork_default() -> Self {
        Self {
            message_id: None,
            policy: POLICY_FIRST.to_string(),
            voters: Vec::new(),
            timeout_s: DEFAULT_TIMEOUT_S,
        }
    }

    pub fn is_advisory(&self) -> bool {
        self.policy == POLICY_ADVISORY
    }
}

/// Ballot options for one `ask_questions` question. Only `yes_no` and
/// `single_select` questions can be put to a vote.
pub fn ballot_options(
    question_type: &str,
    options: Option<&[String]>,
) -> Result<Vec<String>, String> {
    match question_type {
        "yes_no" => Ok(vec!["yes".to_string(), "no".to_string()]),
        "single_select" => Ok(options.map(<[String]>::to_vec).unwrap_or_default()),
        other => Err(format!(
            "a team ballot needs a yes_no or single_select question, not {other}"
        )),
    }
}

/// Request id of the ballot an `ask_questions` call creates. A retried tool
/// call maps onto the same ballot.
pub fn request_id(chat_id: &str, scope_id: &str, tool_call_id: &str) -> String {
    format!(
        "ask_questions:{}",
        super::digest(&[chat_id, scope_id, tool_call_id])
    )
}

/// The `question` collaboration command of a ballot.
pub fn question_command(
    request_id: &str,
    message_id: &str,
    body: &str,
    options: &[String],
    ballot: &TeamBallot,
    anchor: Option<&Anchor>,
) -> Value {
    let mut cmd = json!({
        "type": "question",
        "request_id": request_id,
        "message_id": message_id,
        "body": body,
        "options": options,
        "policy": ballot.policy,
        "voters": ballot.voters,
    });
    if let Some(anchor) = anchor {
        cmd["anchor"] = json!(anchor);
    }
    cmd
}

/// Why a ballot report was produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BallotWait {
    /// The question reached an outcome (decided, tie, disagreement or closed).
    Settled,
    /// An advisory ballot was posted; the agent does not wait for it.
    Posted,
    /// The wait ended before an outcome; the ballot stays open.
    TimedOut,
}

/// Whether the members reached an outcome the agent should act on: decided,
/// tied, in disagreement or (advisory) every vote in.
pub fn settled(question: &Question) -> bool {
    current_status(question) != QUESTION_OPEN
}

fn current_status(question: &Question) -> &str {
    if question.status.is_empty() {
        question_outcome(question).0
    } else {
        question.status.as_str()
    }
}

/// The agent-facing report of a ballot. Names come from the chat roster;
/// nothing here is an authorization.
pub fn report(
    snapshot: &Snapshot,
    question: &Question,
    tool_call_id: &str,
    wait: BallotWait,
    waited_s: u64,
) -> Value {
    let status = current_status(question);
    let mut tally = vec![0u64; question.options.len()];
    let ballots: Vec<Value> = question
        .voters
        .iter()
        .map(|voter| {
            let name = snapshot
                .members
                .iter()
                .find(|member| &member.id == voter)
                .map(|member| member.name.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| voter.clone());
            let option = question.votes.get(voter).and_then(|index| {
                question
                    .options
                    .get(*index as usize)
                    .map(|text| (*index, text))
            });
            if let Some((index, _)) = option {
                tally[index as usize] += 1;
            }
            json!({
                "voter": voter,
                "name": name,
                "option": option.map(|(_, text)| text.clone()),
            })
        })
        .collect();
    let cast: u64 = tally.iter().sum();
    let voters = question.voters.len();
    let result = question.result.and_then(|index| {
        question
            .options
            .get(index as usize)
            .map(|option| json!({"index": index, "option": option}))
    });
    let split = || {
        question
            .options
            .iter()
            .zip(&tally)
            .filter(|(_, votes)| **votes > 0)
            .map(|(option, votes)| format!("\"{option}\" {votes}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (outcome, summary) = match (wait, status) {
        (_, QUESTION_RESOLVED) => (
            "decided",
            match &question.result {
                Some(index) => format!(
                    "Decided \"{}\" under the {} policy; {cast} of {voters} voters answered.",
                    question.options.get(*index as usize).map(String::as_str).unwrap_or("?"),
                    question.policy
                ),
                None => format!("Resolved under the {} policy.", question.policy),
            },
        ),
        (_, QUESTION_TIE) => (
            "tie",
            format!(
                "Tied: {}. All {voters} voters answered and no option has a majority, so nothing was decided.",
                split()
            ),
        ),
        (_, QUESTION_DISAGREEMENT) => (
            "disagreement",
            format!(
                "No agreement under the {} policy: {}. Nothing was decided.",
                question.policy,
                split()
            ),
        ),
        (_, QUESTION_CLOSED) => (
            "advisory_complete",
            format!(
                "Advisory ballot complete: {}. Advisory votes inform you; they decide nothing.",
                split()
            ),
        ),
        (BallotWait::Posted, _) => (
            "advisory_posted",
            format!(
                "Advisory ballot posted to {voters} voters; it does not wait or decide. Votes so far: {cast}."
            ),
        ),
        _ => (
            "timed_out",
            format!(
                "No outcome after {waited_s}s; {cast} of {voters} voters answered. The ballot stays open."
            ),
        ),
    };
    json!({
        "type": TEAM_BALLOT_RESULT,
        "tool_call_id": tool_call_id,
        "chat_id": snapshot.chat_id,
        "message_id": question.message_id,
        "question_id": question.id,
        "question": question.body,
        "policy": question.policy,
        "status": status,
        "outcome": outcome,
        "result": result,
        "tally": question
            .options
            .iter()
            .zip(&tally)
            .map(|(option, votes)| json!({"option": option, "votes": votes}))
            .collect::<Vec<_>>(),
        "ballots": ballots,
        "waited_s": waited_s,
        "summary": summary,
        "note": NOTE,
    })
}

/// Whether a tool result body is a team ballot report.
pub fn is_team_ballot_result(content: &str) -> bool {
    serde_json::from_str::<Value>(content)
        .is_ok_and(|body| body.get("type").and_then(Value::as_str) == Some(TEAM_BALLOT_RESULT))
}
