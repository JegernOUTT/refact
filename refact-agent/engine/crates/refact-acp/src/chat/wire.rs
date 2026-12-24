//! What the engine puts on the wire, read without trusting its shape.

use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::client::{Question, QuestionKind};
use crate::update::{Block, ChildStatus, GoalStatus, PlanItem, PlanStatus};

use super::view::{
    Outcome, OutcomeKind, Pause, PauseReason, QuestionSet, RunState, ScriptApproval, Submission,
    SubmissionState,
};

pub(super) type Object = Map<String, Value>;

pub(super) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A string that says something.
pub(super) fn string(value: &Value, key: &str) -> Option<String> {
    Some(text(value, key))
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

pub(super) fn count(value: &Value, key: &str) -> Option<u64> {
    let value = value.get(key)?;
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0)
            .map(|number| number as u64)
    })
}

pub(super) fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(super) fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(super) fn object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|value| value.is_object())
}

pub(super) enum Part {
    Text(String),
    Block(Block),
    File(FilePart),
}

#[derive(Clone)]
pub(super) struct FilePart {
    pub name: String,
    pub text: String,
    pub line: Option<u32>,
    pub last_line: Option<u32>,
}

pub(super) struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub started: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Spent {
    /// Tokens in context after this model call.
    pub used: Option<u64>,
    pub cost: Option<f64>,
}

/// One row of the conversation.
pub(super) struct Message {
    pub id: String,
    pub role: String,
    pub parts: Vec<Part>,
    pub thought: Option<String>,
    pub calls: Option<Vec<ToolCall>>,
    pub call_id: String,
    pub failed: bool,
    pub finished: bool,
    pub spent: Spent,
    pub citations: Vec<Value>,
    pub server_blocks: Vec<Value>,
    pub extra: Value,
}

impl Message {
    pub fn read(value: Value) -> Self {
        let mut fields = match value {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        let mut take = |key: &str| fields.remove(key).unwrap_or(Value::Null);
        let owned = |value: Value| match value {
            Value::String(text) => text,
            _ => String::new(),
        };
        let rows = |value: Value| match value {
            Value::Array(rows) => rows,
            _ => Vec::new(),
        };
        let content = take("content");
        let calls = match take("tool_calls") {
            Value::Array(calls) => Some(calls.iter().filter_map(tool_call).collect()),
            _ => None,
        };
        Self {
            id: owned(take("message_id")),
            role: owned(take("role")),
            parts: parts(content),
            thought: take("reasoning_content")
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned),
            calls,
            call_id: owned(take("tool_call_id")),
            failed: take("tool_failed") == Value::Bool(true),
            finished: take("finish_reason").is_string(),
            spent: spent(&take("usage")),
            citations: rows(take("citations")),
            server_blocks: rows(take("server_content_blocks")),
            extra: Value::Object(fields),
        }
    }

    pub fn ui_only(&self) -> bool {
        flag(&self.extra, "_ui_only")
    }

    /// The engine left out content that is too large for this answer.
    pub fn deferred(&self) -> bool {
        flag(&self.extra, "deferred_output") || self.placeholder()
    }

    /// Not even the role is known.
    pub fn placeholder(&self) -> bool {
        flag(&self.extra, "deferred_history_row")
    }

    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(text.as_str()),
                Part::Block(_) | Part::File(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(super) fn tool_call(value: &Value) -> Option<ToolCall> {
    let function = object(value, "function")?;
    let id = text(value, "id");
    if id.is_empty() {
        return None;
    }
    Some(ToolCall {
        id: id.to_owned(),
        name: text(function, "name").to_owned(),
        arguments: match function.get("arguments") {
            Some(Value::String(arguments)) => arguments.clone(),
            Some(arguments @ Value::Object(_)) => arguments.to_string(),
            _ => String::new(),
        },
        started: count(value, "started_at_ms").is_some(),
    })
}

pub(super) fn parts(content: Value) -> Vec<Part> {
    match content {
        Value::String(text) if text.is_empty() => Vec::new(),
        Value::String(text) => vec![Part::Text(text)],
        Value::Array(parts) => parts.into_iter().filter_map(part).collect(),
        _ => Vec::new(),
    }
}

fn part(value: Value) -> Option<Part> {
    if value.get("file_name").is_some() {
        return Some(Part::File(FilePart {
            name: string(&value, "file_name")?,
            text: text(&value, "file_content").to_owned(),
            line: line(&value, "line1"),
            last_line: line(&value, "line2"),
        }));
    }
    let content = text(&value, "m_content");
    match text(&value, "m_type") {
        "text" => Some(Part::Text(content.to_owned())),
        "attachment" => {
            let attachment: Value = serde_json::from_str(content).unwrap_or_default();
            let name = string(&attachment, "name").unwrap_or_else(|| "file".into());
            Some(Part::Text(format!("[Attached file: {name}]")))
        }
        kind if kind.starts_with("image/") => Some(Part::Block(image(kind, content))),
        _ => match text(&value, "type") {
            "text" => Some(Part::Text(text(&value, "text").to_owned())),
            "image_url" => {
                let url = text(value.get("image_url")?, "url");
                let (kind, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
                Some(Part::Block(image(kind, data)))
            }
            _ => None,
        },
    }
}

fn image(mime_type: &str, data: &str) -> Block {
    Block::Image {
        mime_type: mime_type.to_owned(),
        data: data
            .split_once(";base64,")
            .map_or(data, |(_, data)| data)
            .to_owned(),
    }
}

/// One-based; the engine writes 0 for "unknown".
pub(super) fn line(value: &Value, key: &str) -> Option<u32> {
    count(value, key)
        .and_then(|line| u32::try_from(line).ok())
        .filter(|line| *line > 0)
}

pub(super) fn spent(usage: &Value) -> Spent {
    let part = |key| count(usage, key).unwrap_or(0);
    let input = part("prompt_tokens")
        + part("cache_read_input_tokens")
        + part("cache_creation_input_tokens");
    Spent {
        used: (input > 0).then(|| input + part("completion_tokens")),
        cost: usage
            .pointer("/metering_usd/total_usd")
            .and_then(Value::as_f64)
            .filter(|cost| cost.is_finite()),
    }
}

/// An unknown state is busy: it must never look idle or finished.
pub(super) fn run_state(state: &str) -> RunState {
    match state {
        "idle" => RunState::Idle,
        "executing_tools" => RunState::ExecutingTools,
        "paused" => RunState::Paused,
        "waiting_ide" => RunState::WaitingIde,
        "waiting_user_input" => RunState::WaitingUserInput,
        "interrupted" => RunState::Interrupted,
        "completed" => RunState::Completed,
        "error" => RunState::Error,
        _ => RunState::Generating,
    }
}

pub(super) fn pause(value: &Value, reasons: &str) -> Option<Pause> {
    let reasons: Vec<_> = list(value, reasons)
        .iter()
        .map(|reason| PauseReason {
            tool_call_id: text(reason, "tool_call_id").to_owned(),
            tool_name: text(reason, "tool_name").to_owned(),
            command: text(reason, "command").to_owned(),
            rule: text(reason, "rule").to_owned(),
            kind: text(reason, "type").to_owned(),
        })
        .collect();
    (!reasons.is_empty()).then(|| Pause {
        id: string(value, "pause_id"),
        reasons,
    })
}

pub(super) fn script_approval(value: &Value) -> Option<ScriptApproval> {
    Some(ScriptApproval {
        request_id: string(value, "request_id")?,
        tool_call_id: text(value, "tool_call_id").to_owned(),
        call_id: text(value, "call_id").to_owned(),
        tool_name: text(value, "tool_name").to_owned(),
        args_preview: text(value, "args_preview").to_owned(),
        command: string(value, "command"),
        rule: text(value, "rule").to_owned(),
        editing_tool: flag(value, "editing_tool"),
        needs_person: flag(value, "needs_person"),
        engine: object(value, "engine").cloned(),
    })
}

/// `None` when the set was answered or withdrawn.
pub(super) fn question_set(value: &Value) -> Option<QuestionSet> {
    if matches!(text(value, "status"), "answered" | "cancelled") {
        return None;
    }
    Some(QuestionSet {
        tool_call_id: string(value, "tool_call_id")?,
        asked_at_ms: count(value, "asked_at_ms")?,
        questions: list(value, "questions").iter().map(question).collect(),
    })
}

pub(super) fn question(value: &Value) -> Question {
    let options = || {
        list(value, "options")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    Question {
        id: text(value, "id").to_owned(),
        text: text(value, "text").to_owned(),
        kind: match text(value, "type") {
            "yes_no" => QuestionKind::YesNo,
            "single_select" => QuestionKind::Single(options()),
            "multi_select" => QuestionKind::Multi(options()),
            _ => QuestionKind::Text,
        },
    }
}

pub(super) fn queue(value: &Value) -> Vec<String> {
    let queued = list(value, "queued_items").iter();
    queued
        .filter_map(|item| string(item, "client_request_id"))
        .collect()
}

pub(super) fn submission(value: &Value) -> Option<(String, Submission)> {
    let message_id = string(value, "message_id");
    let state = match text(value, "state") {
        "queued" => SubmissionState::Queued,
        "preparing" => SubmissionState::Preparing,
        "saved" => SubmissionState::Saved,
        "dispatched" => SubmissionState::Dispatched,
        "rejected" => SubmissionState::Rejected,
        "cancelled" => SubmissionState::Cancelled,
        _ if message_id.is_some() => SubmissionState::Saved,
        _ => SubmissionState::Queued,
    };
    Some((
        string(value, "request_id")?,
        Submission {
            state,
            message_id,
            reason: string(value, "reason"),
            waiting: string(value, "waiting"),
            joined_to: string(value, "joined_to"),
            outcome: object(value, "outcome").map(outcome),
        },
    ))
}

pub(super) fn outcome(value: &Value) -> Outcome {
    Outcome {
        kind: match text(value, "kind") {
            "completed" => OutcomeKind::Completed,
            "max_tokens" => OutcomeKind::MaxTokens,
            "refused" => OutcomeKind::Refused,
            "declined" => OutcomeKind::Declined,
            "cancelled" => OutcomeKind::Cancelled,
            "failed" => OutcomeKind::Failed,
            "not_started" => OutcomeKind::NotStarted,
            _ => OutcomeKind::Unknown,
        },
        code: string(value, "code"),
        message: string(value, "message"),
        last_message_id: string(value, "last_message_id"),
        continuation: string(value, "continuation"),
    }
}

/// `None` for a status that means the goal lives elsewhere now.
pub(super) fn goal_status(status: &str, active: bool) -> Option<GoalStatus> {
    Some(match status {
        "active" | "verifying" => GoalStatus::Active,
        "paused" | "stopped" => GoalStatus::Paused,
        "completed" => GoalStatus::Complete,
        "budget_exhausted" => GoalStatus::Limited,
        "no_progress" => GoalStatus::Blocked,
        "transferred" => return None,
        _ if active => GoalStatus::Active,
        _ => GoalStatus::Paused,
    })
}

/// Why a goal rests, in words. `planning`: here an agent's goal starts only when the user agrees.
pub(super) fn goal_reason(goal: &Value, planning: bool) -> Option<String> {
    if let Some(reason) = string(goal, "stop_reason") {
        return Some(match reason.as_str() {
            "manual_abort" => "Stopped. The next message resumes it.".into(),
            "goal_control" => "Stopped by the user".into(),
            reason => reason.replace('_', " "),
        });
    }
    let progress = &goal["progress"];
    let untouched = |key| count(progress, key).unwrap_or(0) == 0;
    let waits = planning && text(goal, "status") == "paused";
    (waits && untouched("turns_used") && untouched("started_at_ms"))
        .then(|| "Waits for your approval. Resume it to start the work.".into())
}

pub(super) fn plan_item(value: &Value) -> PlanItem {
    PlanItem {
        id: text(value, "id").to_owned(),
        text: text(value, "content").to_owned(),
        status: match text(value, "status") {
            "in_progress" => PlanStatus::InProgress,
            "completed" => PlanStatus::Completed,
            "failed" => PlanStatus::Failed,
            _ => PlanStatus::Pending,
        },
    }
}

/// What a child agent was asked to do, which its chat begins with. The words around it, the same for
/// every child, are left out.
pub(super) fn assignment(message: &Message) -> Option<String> {
    let event = message.extra.get("event")?;
    let payload = object(event, "payload")?;
    // A child's report has the same source, in the chat of its parent.
    let starts = text(event, "source") == "agents.spawn"
        && string(payload, "config_name").is_some()
        && payload.get("agent_id").is_none();
    if !starts {
        return None;
    }
    let text = message.text();
    let own = text
        .rsplit_once("\n\n## Configured child role instructions\n")
        .map_or(text.as_str(), |(own, _)| own);
    let task = own
        .strip_prefix("# Role\n")
        .and_then(|own| own.split_once("\n\n# Your Task\n"))
        .and_then(|(_, own)| own.rsplit_once("\n\n# Active peers\n"))
        .map_or(own, |(task, _)| task);
    Some(task.trim().to_owned()).filter(|task| !task.is_empty())
}

/// Clients say that it is an agent.
pub(super) fn child_title(title: &str) -> &str {
    title.strip_prefix("Subagent: ").unwrap_or(title)
}

pub(super) fn child_status(status: &str) -> ChildStatus {
    match status {
        "queued" => ChildStatus::Queued,
        "waiting_for_approval" => ChildStatus::WaitingForApproval,
        "completed" => ChildStatus::Completed,
        "failed" | "interrupted" => ChildStatus::Failed,
        "cancelled" | "closed" => ChildStatus::Cancelled,
        _ => ChildStatus::Running,
    }
}

pub(super) fn path(value: &Value, key: &str) -> Option<PathBuf> {
    string(value, key).map(PathBuf::from)
}
