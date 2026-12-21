use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::attention::{AttentionPriority, AttentionRequest};
use refact_chat_api::{QuestionContract, QuestionKind};
use crate::chat::types::{PendingQuestion, PendingQuestionSet, PendingQuestionStatus};
use crate::app_state::AppState;
use crate::chat::collaboration::workflow::ballot::{self, BallotWait, TeamBallot};
use crate::chat::collaboration::{Actor, Anchor, Change, Question, Snapshot};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QuestionItem {
    id: String,
    #[serde(rename = "type")]
    question_type: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<String>,
}

pub struct ToolAskQuestions {
    pub config_path: String,
}

#[async_trait]
impl Tool for ToolAskQuestions {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "ask_questions".to_string(),
            display_name: "Ask Questions".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Present inline questions and stop generation until the user responds. Types: yes_no, single_select, multi_select, free_text. Users may write an arbitrary answer, explain a choice, skip any question, and add overall comments. A skip is not consent or a default: decide how to proceed without repeating the same question. Question text supports Markdown, tables, images, fenced mermaid/svg diagrams, and fenced html interfaces. In question HTML, call window.refactQuestion.setAnswer('a concise answer') to update the user's draft; it never submits. HTML must be self-contained (inline JS/CSS). CSP blocks scripted resource/network requests, not iframe self-navigation. The frame never receives text typed in the native controls. Always include a readable prompt; normal answer controls remain available. Optional `team` puts exactly one yes_no or single_select question to the chat's members as a vote anchored on a committed message: you get the outcome (decided, tie, disagreement or timed out) as this tool's result and keep working; advisory ballots return at once. A ballot is advice from people and never approves tools or operations. In a discussion-thread agent inline questions cannot reach a person, so a single yes_no or single_select question becomes a first-answer ballot of the members and other shapes are rejected.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "description": "List of questions to present to the user.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {
                                    "type": "string",
                                    "description": "Unique identifier for the question."
                                },
                                "type": {
                                    "type": "string",
                                    "description": "Question type: yes_no, single_select, multi_select, or free_text.",
                                    "enum": ["yes_no", "single_select", "multi_select", "free_text"]
                                },
                                "text": {
                                    "type": "string",
                                    "description": "Readable Markdown prompt. May include fenced mermaid, svg, or self-contained html. HTML can call window.refactQuestion.setAnswer(text) to populate a custom draft; the user reviews and submits it."
                                },
                                "options": {
                                    "type": "array",
                                    "description": "Options for single_select or multi_select questions.",
                                    "items": { "type": "string" }
                                },
                                "priority": {
                                    "type": "string",
                                    "description": "How much of the user's attention this claims. 'blocking' skips the batching window, 'low' is refused when the user is already saturated. Defaults to normal.",
                                    "enum": ["low", "normal", "blocking"]
                                },
                                "default": {
                                    "type": "string",
                                    "description": "Safe answer applied if the user never responds. Only allowed with priority 'low'. The outcome is recorded as defaulted, never as answered."
                                }
                            },
                            "required": ["id", "type", "text"]
                        }
                    },
                    "team": {
                        "type": "object",
                        "description": "Opt-in team ballot: put the single yes_no or single_select question to the chat's members instead of only your user, and return the outcome to you. priority does not apply and default is not allowed.",
                        "properties": {
                            "message_id": {
                                "type": "string",
                                "description": "Committed main message the ballot is anchored to. Defaults to the discussion's message in a thread agent, otherwise to the latest user message of this chat."
                            },
                            "policy": {
                                "type": "string",
                                "description": "first: the first member's vote decides; assigned: the one voter decides; majority: more than half of the voters; unanimous: every voter alike; advisory: votes are collected without deciding and the tool does not wait.",
                                "enum": ["first", "assigned", "majority", "unanimous", "advisory"]
                            },
                            "voters": {
                                "type": "array",
                                "description": "Member account ids allowed to vote, frozen when the ballot opens. Empty means every current member; assigned needs exactly one. Agents cannot vote.",
                                "items": { "type": "string" }
                            },
                            "timeout_s": {
                                "type": "integer",
                                "description": "Seconds to wait for an outcome, 1-3600, default 600. On timeout the ballot stays open and the result says so; silence is not consent.",
                                "minimum": 1,
                                "maximum": 3600
                            }
                        },
                        "required": ["policy"]
                    }
                },
                "required": ["questions"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let questions_value = args
            .get("questions")
            .ok_or("argument `questions` is missing")?;

        let questions: Vec<QuestionItem> = match questions_value {
            serde_json::Value::String(s) => serde_json::from_str(s)
                .map_err(|e| format!("failed to parse questions JSON string: {}", e))?,
            serde_json::Value::Array(_) => serde_json::from_value(questions_value.clone())
                .map_err(|e| format!("failed to parse questions array: {}", e))?,
            _ => return Err("questions must be a JSON string or array".to_string()),
        };

        if questions.is_empty() {
            return Err("questions array cannot be empty".to_string());
        }

        let mut seen_ids = std::collections::HashSet::new();
        for q in &questions {
            if q.id.is_empty() {
                return Err("question id cannot be empty".to_string());
            }
            if q.text.is_empty() {
                return Err(format!("question '{}' text cannot be empty", q.id));
            }
            if !seen_ids.insert(&q.id) {
                return Err(format!("duplicate question id: '{}'", q.id));
            }
            match q.question_type.as_str() {
                "yes_no" | "free_text" => {}
                "single_select" | "multi_select" => {
                    if q.options.is_none() || q.options.as_ref().unwrap().is_empty() {
                        return Err(format!(
                            "question '{}' of type '{}' requires non-empty options array",
                            q.id, q.question_type
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "unknown question type '{}' for question '{}'. Valid types: yes_no, single_select, multi_select, free_text",
                        other, q.id
                    ));
                }
            }
        }

        let team = match args.get("team") {
            None | Some(Value::Null) => None,
            Some(value) => Some(TeamBallot::parse(value)?),
        };

        let (chat_id, app) = {
            let ccx_lock = ccx.lock().await;
            (ccx_lock.chat_id.clone(), ccx_lock.app.clone())
        };

        // A discussion-thread agent has no session a person watches, so even a
        // plain question goes to the members of the anchored chat as a ballot.
        let fork = crate::chat::collaboration::runner::participant(&app, &chat_id).await;
        if team.is_some() || fork.is_some() {
            return ask_team(&ccx, &app, &chat_id, tool_call_id, &questions, team, fork).await;
        }

        let session_arc = app.chat.sessions.read().await.get(&chat_id).cloned();
        let asked_at_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let pending = PendingQuestionSet {
            tool_call_id: tool_call_id.clone(),
            questions: questions
                .iter()
                .map(|q| PendingQuestion {
                    id: q.id.clone(),
                    question_type: q.question_type.clone(),
                    text: q.text.clone(),
                    options: q.options.clone(),
                })
                .collect(),
            asked_at_ms,
            status: PendingQuestionStatus::Pending,
            answers: Vec::new(),
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        };
        let asked_at = chrono::Utc::now();
        let scope = crate::attention::scope_for_chat(&app, &chat_id).await;
        let waiter = format!("{chat_id}:{tool_call_id}");
        let budget = app.attention();
        let mut contracts: Vec<QuestionContract> = Vec::with_capacity(questions.len());
        for question in &questions {
            let priority = match question.priority.as_deref() {
                Some(priority) => crate::attention::parse_priority(priority)?,
                None => AttentionPriority::Normal,
            };
            let admission = budget
                .join(
                    AttentionRequest::new(
                        scope.clone(),
                        QuestionKind::UserInput,
                        format!("chat:{chat_id}"),
                        "user",
                        question.text.clone(),
                    )
                    .with_options(question.options.clone())
                    .with_priority(priority)
                    .with_default_answer(question.default.clone())
                    .with_delivery(Some(crate::attention::PromptDelivery {
                        chat_id: chat_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        asked_at_ms,
                        question: crate::attention::PromptDeliveryQuestion {
                            id: question.id.clone(),
                            question_type: question.question_type.clone(),
                            text: question.text.clone(),
                            options: question.options.clone(),
                        },
                    })),
                    &waiter,
                    asked_at,
                )
                .map_err(|error| error.to_string())?;
            contracts.push(
                budget
                    .questions()
                    .get(&admission.question_id)
                    .ok_or("admitted question is missing from the question service")?,
            );
        }
        if let Some(session_arc) = session_arc {
            {
                let mut session = session_arc.lock().await;
                session.register_pending_questions(pending)?;
            }
            {
                let mut session = session_arc.lock().await;
                let snapshot = session.snapshot();
                session.emit(snapshot);
            }
        }

        {
            let ccx_lock = ccx.lock().await;
            ccx_lock.abort_flag.store(true, Ordering::SeqCst);
        }

        let result = serde_json::json!({
            "type": "ask_questions",
            "tool_call_id": tool_call_id,
            "questions": questions,
            "contracts": contracts,
            "asked_at_ms": asked_at_ms,
        });

        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(result.to_string()),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

/// How often a waiting ballot rechecks stop flags and its snapshot even when
/// no change arrives.
const BALLOT_RECHECK: Duration = Duration::from_secs(5);

const FORK_HINT: &str = "This agent answers in a discussion thread, where inline questions cannot reach a person. Ask exactly one yes_no or single_select question without a default (the chat's members vote and the first answer decides), pass `team` for another voting policy, or state the open question in your final answer.";

/// Where a ballot is posted and who posts it.
#[derive(Debug, Clone, PartialEq)]
struct BallotTarget {
    chat_id: String,
    /// The run (thread agent) or chat (root) the request id is scoped to.
    scope: String,
    actor: Actor,
    message_id: String,
    anchor: Option<Anchor>,
}

/// Signals that end a ballot wait without an outcome.
struct BallotStop {
    cancellation: CancellationToken,
    shutdown: CancellationToken,
    flags: Vec<Arc<AtomicBool>>,
}

impl BallotStop {
    fn stopped(&self) -> bool {
        self.cancellation.is_cancelled()
            || self.shutdown.is_cancelled()
            || self.flags.iter().any(|flag| flag.load(Ordering::SeqCst))
    }
}

/// The one question a ballot carries, with its options. `explicit` is false
/// for a plain question a thread agent asked; its errors explain why plain
/// questions cannot be shown there.
fn ballot_question(
    questions: &[QuestionItem],
    explicit: bool,
) -> Result<(&QuestionItem, Vec<String>), String> {
    let reject = |reason: String| {
        if explicit {
            reason
        } else {
            format!("{reason}. {FORK_HINT}")
        }
    };
    let [question] = questions else {
        return Err(reject(format!(
            "a team ballot carries exactly one question, got {}",
            questions.len()
        )));
    };
    let options = ballot::ballot_options(&question.question_type, question.options.as_deref())
        .map_err(reject)?;
    if question.default.is_some() {
        return Err(reject(
            "a team ballot has no default answer: silence is never consent".to_string(),
        ));
    }
    Ok((question, options))
}

/// The newest committed user message of a chat, the default ballot anchor of
/// a root chat.
fn latest_user_message_id(messages: &[ChatMessage]) -> Option<String> {
    messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !message.message_id.trim().is_empty())
        .map(|message| message.message_id.clone())
}

/// A thread agent posts into the chat its discussion belongs to, as its own
/// participant, on the discussion's message and artifact anchor.
async fn fork_target(
    app: &AppState,
    (origin, run_id, actor): (String, String, Actor),
    team: &TeamBallot,
) -> Result<BallotTarget, String> {
    let snapshot = crate::chat::collaboration::snapshot(app, &origin, &actor).await?;
    let run = snapshot
        .run(&run_id)
        .ok_or_else(|| format!("discussion run {run_id} is no longer part of its chat"))?;
    let thread = snapshot
        .thread(&run.thread_id)
        .ok_or_else(|| format!("the discussion of run {run_id} no longer exists"))?;
    let (message_id, anchor) = match &team.message_id {
        Some(message_id) if message_id != &thread.message_id => (message_id.clone(), None),
        _ => (thread.message_id.clone(), thread.anchor.clone()),
    };
    Ok(BallotTarget {
        chat_id: origin,
        scope: run_id,
        actor,
        message_id,
        anchor,
    })
}

/// A root chat posts into itself as the agent named by its alias.
async fn root_target(
    app: &AppState,
    chat_id: &str,
    team: &TeamBallot,
) -> Result<BallotTarget, String> {
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let (root, latest) = match session {
        Some(session) => {
            let session = session.lock().await;
            (
                crate::coordination::scope::session_source_root(&session),
                latest_user_message_id(&session.messages),
            )
        }
        None => (None, None),
    };
    let message_id = match (&team.message_id, latest) {
        (Some(message_id), _) => message_id.clone(),
        (None, Some(latest)) => latest,
        (None, None) => return Err(
            "this chat has no committed user message to anchor the ballot; pass `team.message_id`"
                .to_string(),
        ),
    };
    let name = match root {
        Some(root) => crate::chat::alias::alias_for(&root, chat_id)
            .await
            .unwrap_or_else(|_| chat_id.to_string()),
        None => chat_id.to_string(),
    };
    Ok(BallotTarget {
        chat_id: chat_id.to_string(),
        scope: chat_id.to_string(),
        actor: Actor::agent(chat_id, name),
        message_id,
        anchor: None,
    })
}

fn ballot_in<'a>(snapshot: &'a Snapshot, question_id: &str) -> Result<&'a Question, String> {
    snapshot
        .questions
        .iter()
        .find(|question| question.id == question_id)
        .ok_or_else(|| format!("team ballot {question_id} is missing from its chat"))
}

/// Waits until the ballot settles, the deadline passes or the caller stops.
/// Every change of the ballot's chat (and every missed change) refetches the
/// snapshot; changes of other chats are ignored.
async fn await_ballot<F, Fut>(
    mut snapshot: Snapshot,
    question_id: &str,
    changes: &mut broadcast::Receiver<Change>,
    deadline: tokio::time::Instant,
    stop: &BallotStop,
    mut refresh: F,
) -> Result<(Snapshot, BallotWait), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Snapshot, String>>,
{
    let stopped = || format!("stopped waiting for team ballot {question_id}; it stays open");
    loop {
        if ballot::settled(ballot_in(&snapshot, question_id)?) {
            return Ok((snapshot, BallotWait::Settled));
        }
        if stop.stopped() {
            return Err(stopped());
        }
        tokio::select! {
            _ = stop.cancellation.cancelled() => return Err(stopped()),
            _ = stop.shutdown.cancelled() => return Err(stopped()),
            _ = tokio::time::sleep_until(deadline) => return Ok((snapshot, BallotWait::TimedOut)),
            change = changes.recv() => match change {
                Ok(change) if change.chat_id != snapshot.chat_id || change.presence => continue,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(format!(
                        "collaboration updates stopped; team ballot {question_id} stays open"
                    ))
                }
            },
            _ = tokio::time::sleep(BALLOT_RECHECK) => {}
        }
        snapshot = refresh().await?;
    }
}

/// Puts one question to the members of a chat as a ballot and returns the
/// outcome as this tool's own result. The turn continues: no pending user
/// question is registered and generation is not stopped (see
/// `chat::tools::tool_requested_stop`).
async fn ask_team(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    app: &AppState,
    chat_id: &str,
    tool_call_id: &str,
    questions: &[QuestionItem],
    team: Option<TeamBallot>,
    fork: Option<(String, String, Actor)>,
) -> Result<(bool, Vec<ContextEnum>), String> {
    let (question, options) = ballot_question(questions, team.is_some())?;
    let team = team.unwrap_or_else(TeamBallot::fork_default);
    let target = match fork {
        Some(fork) => fork_target(app, fork, &team).await?,
        None => root_target(app, chat_id, &team).await?,
    };
    let stop = {
        let ccx = ccx.lock().await;
        BallotStop {
            cancellation: ccx.execution_cancellation.clone(),
            shutdown: app.gcx.shutdown.clone(),
            flags: vec![
                ccx.abort_flag.clone(),
                ccx.execution_abort.clone(),
                app.runtime.shutdown_flag.clone(),
            ],
        }
    };
    let request_id = ballot::request_id(&target.chat_id, &target.scope, tool_call_id);
    let question_id = crate::chat::collaboration::workflow::question_id(
        &target.chat_id,
        &target.actor,
        &request_id,
    );
    let cmd = ballot::question_command(
        &request_id,
        &target.message_id,
        &question.text,
        &options,
        &team,
        target.anchor.as_ref(),
    );
    // Subscribe before posting so no vote between the two is missed.
    let mut changes = crate::chat::collaboration::subscribe(app).await;
    let posted =
        crate::chat::collaboration::command(app, &target.chat_id, &target.actor, cmd).await?;
    let started = std::time::Instant::now();
    let (snapshot, wait) = if team.is_advisory() {
        (posted, BallotWait::Posted)
    } else {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(team.timeout_s);
        await_ballot(posted, &question_id, &mut changes, deadline, &stop, || {
            crate::chat::collaboration::snapshot(app, &target.chat_id, &target.actor)
        })
        .await?
    };
    let report = ballot::report(
        &snapshot,
        ballot_in(&snapshot, &question_id)?,
        tool_call_id,
        wait,
        started.elapsed().as_secs(),
    );
    Ok((
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(report.to_string()),
            tool_calls: None,
            tool_call_id: tool_call_id.to_string(),
            ..Default::default()
        })],
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use serde_json::json;

    use super::*;
    use crate::chat::collaboration::workflow::{self, POLICIES, QUESTION_OPEN, QUESTION_RESOLVED};

    fn item(id: &str, question_type: &str, options: Option<&[&str]>) -> QuestionItem {
        QuestionItem {
            id: id.to_string(),
            question_type: question_type.to_string(),
            text: format!("{id}?"),
            options: options.map(|options| options.iter().map(|o| o.to_string()).collect()),
            priority: None,
            default: None,
        }
    }

    #[test]
    fn a_ballot_carries_exactly_one_votable_question_without_default() {
        let yes_no = [item("q1", "yes_no", None)];
        let (question, options) = ballot_question(&yes_no, true).unwrap();
        assert_eq!(
            (question.id.as_str(), options),
            ("q1", vec!["yes".to_string(), "no".to_string()])
        );
        let select = [item("q1", "single_select", Some(&["a", "b", "c"]))];
        assert_eq!(
            ballot_question(&select, true).unwrap().1,
            vec!["a", "b", "c"]
        );

        let two = [item("q1", "yes_no", None), item("q2", "yes_no", None)];
        let error = ballot_question(&two, true).unwrap_err();
        assert!(error.contains("exactly one question, got 2"), "{error}");
        assert!(
            !error.contains("discussion thread"),
            "explicit ballots get no fork hint"
        );
        let free = [item("q1", "free_text", None)];
        assert!(ballot_question(&free, true)
            .unwrap_err()
            .contains("yes_no or single_select"));
        let mut defaulted = item("q1", "yes_no", None);
        defaulted.default = Some("yes".to_string());
        let error = ballot_question(&[defaulted], true).unwrap_err();
        assert!(error.contains("silence is never consent"), "{error}");

        // A thread agent's plain question that cannot be a ballot is rejected
        // with the way forward instead of being parked where nobody sees it.
        let multi = [item("q1", "multi_select", Some(&["a", "b"]))];
        let error = ballot_question(&multi, false).unwrap_err();
        assert!(error.contains("discussion thread"), "{error}");
        assert!(error.contains("final answer"), "{error}");
    }

    #[test]
    fn the_default_root_anchor_is_the_newest_committed_user_message() {
        let message = |role: &str, id: &str| ChatMessage {
            role: role.to_string(),
            message_id: id.to_string(),
            ..Default::default()
        };
        let messages = vec![
            message("user", "m-1"),
            message("assistant", "m-2"),
            message("user", "m-3"),
            message("assistant", "m-4"),
            message("user", ""),
        ];
        assert_eq!(latest_user_message_id(&messages).as_deref(), Some("m-3"));
        assert_eq!(latest_user_message_id(&messages[1..2]), None);
    }

    #[test]
    fn the_schema_offers_the_workflow_policies() {
        let description = ToolAskQuestions {
            config_path: String::new(),
        }
        .tool_description();
        let team = &description.input_schema["properties"]["team"];
        assert_eq!(team["required"], json!(["policy"]));
        assert_eq!(team["properties"]["policy"]["enum"], json!(POLICIES));
        assert_eq!(
            team["properties"]["timeout_s"]["maximum"],
            json!(ballot::MAX_TIMEOUT_S)
        );
        assert_eq!(description.input_schema["required"], json!(["questions"]));
    }

    /// A ballot fern-27 posted in `chat-1` (members Alice and Bob) and its id.
    fn posted_ballot(policy: &str) -> (Snapshot, String) {
        let mut snapshot = Snapshot {
            chat_id: "chat-1".to_string(),
            members: vec![Actor::user("u-alice", "Alice"), Actor::user("u-bob", "Bob")],
            ..Default::default()
        };
        let agent = Actor::agent("chat-root", "fern-27");
        let team = TeamBallot {
            policy: policy.to_string(),
            ..TeamBallot::fork_default()
        };
        let request_id = ballot::request_id("chat-1", "chat-root", "call-1");
        let options = ["yes".to_string(), "no".to_string()];
        let cmd = ballot::question_command(&request_id, "m-1", "Ship it?", &options, &team, None);
        workflow::apply_at(&mut snapshot, &agent, &cmd, 1).unwrap();
        let question_id = workflow::question_id("chat-1", &agent, &request_id);
        (snapshot, question_id)
    }

    fn idle_stop() -> BallotStop {
        BallotStop {
            cancellation: CancellationToken::new(),
            shutdown: CancellationToken::new(),
            flags: vec![Arc::new(AtomicBool::new(false))],
        }
    }

    fn change(chat_id: &str, presence: bool) -> Change {
        Change {
            chat_id: chat_id.to_string(),
            presence,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn waiting_ends_when_a_member_decides() {
        let (snapshot, question_id) = posted_ballot("first");
        let shared = Arc::new(std::sync::Mutex::new(snapshot.clone()));
        let (tx, mut changes) = broadcast::channel(16);
        let voter = {
            let (shared, question_id) = (shared.clone(), question_id.clone());
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                let vote = json!({"type": "vote", "request_id": "v", "question_id": question_id, "option": 1});
                let bob = Actor::user("u-bob", "Bob");
                workflow::apply_at(&mut shared.lock().unwrap(), &bob, &vote, 2).unwrap();
                tx.send(change("chat-1", false)).unwrap();
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let refresh = || {
            let current = shared.lock().unwrap().clone();
            async move { Ok(current) }
        };
        let (settled, wait) = await_ballot(
            snapshot,
            &question_id,
            &mut changes,
            deadline,
            &idle_stop(),
            refresh,
        )
        .await
        .unwrap();
        voter.await.unwrap();
        assert_eq!(wait, BallotWait::Settled);
        let question = ballot_in(&settled, &question_id).unwrap();
        assert_eq!(
            (question.status.as_str(), question.result),
            (QUESTION_RESOLVED, Some(1))
        );
        let report = ballot::report(&settled, question, "call-1", wait, 0);
        assert_eq!(report["outcome"], "decided");
        assert!(ballot::is_team_ballot_result(&report.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_times_out_without_treating_silence_as_consent() {
        let (snapshot, question_id) = posted_ballot("majority");
        let (_tx, mut changes) = broadcast::channel::<Change>(4);
        let fixed = snapshot.clone();
        let refresh = move || {
            let current = fixed.clone();
            async move { Ok(current) }
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
        let (open, wait) = await_ballot(
            snapshot,
            &question_id,
            &mut changes,
            deadline,
            &idle_stop(),
            refresh,
        )
        .await
        .unwrap();
        assert_eq!(wait, BallotWait::TimedOut);
        let question = ballot_in(&open, &question_id).unwrap();
        assert_eq!(
            (question.status.as_str(), question.result),
            (QUESTION_OPEN, None)
        );
        let report = ballot::report(&open, question, "call-1", wait, 600);
        assert_eq!(report["outcome"], "timed_out");
    }

    #[tokio::test]
    async fn waiting_ignores_other_chats_and_stops_when_the_turn_stops() {
        let (snapshot, question_id) = posted_ballot("first");
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refresh = {
            let (refreshes, fixed) = (refreshes.clone(), snapshot.clone());
            move || {
                refreshes.fetch_add(1, Ordering::SeqCst);
                let current = fixed.clone();
                async move { Ok(current) }
            }
        };
        let (tx, mut changes) = broadcast::channel(16);
        tx.send(change("chat-2", false)).unwrap();
        tx.send(change("chat-1", true)).unwrap();
        let stop = idle_stop();
        let cancel = stop.cancellation.clone();
        tokio::spawn(async move {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let error = await_ballot(
            snapshot.clone(),
            &question_id,
            &mut changes,
            deadline,
            &stop,
            refresh.clone(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("stays open"), "{error}");
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            0,
            "other chats and presence never refetch"
        );

        let aborted = idle_stop();
        aborted.flags[0].store(true, Ordering::SeqCst);
        let error = await_ballot(
            snapshot,
            &question_id,
            &mut changes,
            deadline,
            &aborted,
            refresh,
        )
        .await
        .unwrap_err();
        assert!(error.contains("stopped waiting"), "{error}");
        drop(tx);
    }

    #[tokio::test]
    async fn plain_questions_in_a_regular_chat_still_park_the_turn() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let session = crate::chat::types::ChatSession::new("chat-plain".to_string());
        app.chat
            .sessions
            .write()
            .await
            .insert("chat-plain".to_string(), Arc::new(AMutex::new(session)));
        let context = AtCommandsContext::new_from_app(
            app.clone(),
            4096,
            20,
            false,
            vec![],
            "chat-plain".to_string(),
            None,
            "test-model".to_string(),
            None,
            None,
        )
        .await;
        let ccx = Arc::new(AMutex::new(context));
        let mut tool = ToolAskQuestions {
            config_path: String::new(),
        };
        let question = json!({"id": "q1", "type": "yes_no", "text": "Proceed?"});

        let misuse = HashMap::from([
            (
                "questions".to_string(),
                json!([question, {"id": "q2", "type": "yes_no", "text": "And?"}]),
            ),
            ("team".to_string(), json!({"policy": "majority"})),
        ]);
        let error = tool
            .tool_execute(ccx.clone(), &"call-team".to_string(), &misuse)
            .await
            .unwrap_err();
        assert!(error.contains("exactly one question"), "{error}");
        let bad_policy = HashMap::from([
            ("questions".to_string(), json!([question])),
            ("team".to_string(), json!({"policy": "loudest"})),
        ]);
        let error = tool
            .tool_execute(ccx.clone(), &"call-policy".to_string(), &bad_policy)
            .await
            .unwrap_err();
        assert!(error.contains("unknown `team.policy`"), "{error}");
        assert!(
            !ccx.lock().await.abort_flag.load(Ordering::SeqCst),
            "a rejected ballot neither parks nor stops the turn"
        );

        let plain = HashMap::from([("questions".to_string(), json!([question]))]);
        let (_, messages) = tool
            .tool_execute(ccx.clone(), &"call-plain".to_string(), &plain)
            .await
            .unwrap();
        let ContextEnum::ChatMessage(result) = &messages[0] else {
            panic!("ask_questions answers with a tool message");
        };
        let body: Value = serde_json::from_str(&result.content.content_text_only()).unwrap();
        assert_eq!(body["type"], "ask_questions");
        assert!(!ballot::is_team_ballot_result(
            &result.content.content_text_only()
        ));
        assert!(
            ccx.lock().await.abort_flag.load(Ordering::SeqCst),
            "a plain question still stops generation for the user"
        );
    }
}
