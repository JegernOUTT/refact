use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::client::Question;
use crate::update::{ChildAgent, Goal, TurnEnd};

/// The chat as the engine last described it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatView {
    /// False until the first snapshot, and after changes were lost.
    pub current: bool,
    /// The engine's `thread` object: model, mode and the other settings.
    pub thread: Map<String, Value>,
    pub settings_revision: Option<String>,
    /// Where the chat's tools run.
    pub root: Option<PathBuf>,
    pub run: RunState,
    pub error: Option<String>,
    pub pause: Option<Pause>,
    pub script_approvals: Vec<ScriptApproval>,
    /// Those still waiting for an answer.
    pub questions: Vec<QuestionSet>,
    /// Somebody wrote a message after these, so the agent does not wait for them. The engine would
    /// still take an answer.
    pub passed_over: Vec<QuestionSet>,
    /// By request id.
    pub submissions: BTreeMap<String, Submission>,
    /// The requests that the engine has not got to yet.
    pub queue: Vec<String>,
    pub goal: Option<Goal>,
    pub agents: Vec<ChildAgent>,
    pub compactions: Compactions,
}

impl ChatView {
    pub fn setting(&self, name: &str) -> Option<&str> {
        self.thread.get(name).and_then(Value::as_str)
    }

    pub fn model(&self) -> &str {
        self.setting("model").unwrap_or_default()
    }

    pub fn mode(&self) -> &str {
        self.setting("mode").unwrap_or_default()
    }
}

/// Attempts to shorten the conversation, whoever wanted them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compactions {
    pub running: bool,
    /// How many have ended while the chat was followed.
    pub ended: usize,
    /// The last of them did shorten it.
    pub worked: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunState {
    #[default]
    Idle,
    Generating,
    ExecutingTools,
    Paused,
    WaitingIde,
    WaitingUserInput,
    Interrupted,
    Completed,
    Error,
}

/// Whether the agent works, for whichever client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    Running,
    /// Blocked on a permission or an answer.
    RequiresAction,
    Idle {
        end: Option<TurnEnd>,
    },
}

/// Tool calls waiting for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pause {
    /// Sent back with the decision, so that it cannot answer a newer question. Absent on engines
    /// without `pause_id`.
    pub id: Option<String>,
    pub reasons: Vec<PauseReason>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PauseReason {
    pub tool_call_id: String,
    pub tool_name: String,
    pub command: String,
    pub rule: String,
    /// The engine's `type`: `confirmation`, or a denial the user cannot lift.
    pub kind: String,
}

/// A call inside a script (`python` tool) waiting for a decision.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptApproval {
    pub request_id: String,
    /// The `python` call.
    pub tool_call_id: String,
    /// The call inside of it.
    pub call_id: String,
    pub tool_name: String,
    pub args_preview: String,
    pub command: Option<String>,
    pub rule: String,
    pub editing_tool: bool,
    /// No standing permission may cover it.
    pub needs_person: bool,
    /// Set when the script wants to change Refact itself.
    pub engine: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionSet {
    pub tool_call_id: String,
    pub asked_at_ms: u64,
    pub questions: Vec<Question>,
}

impl QuestionSet {
    /// Whether a child agent needs permission for a command, which the engine passes on as a question
    /// of its own. For the engine every answer refuses the command unless it approves.
    pub fn is_approval(&self) -> bool {
        self.tool_call_id.starts_with("agent-approval:")
    }
}

/// A message sent by some client of this chat, from acceptance to outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub state: SubmissionState,
    pub message_id: Option<String>,
    /// Why it was rejected or cancelled.
    pub reason: Option<String>,
    /// What the turn is suspended on.
    pub waiting: Option<String>,
    /// The later message that took over this turn.
    pub joined_to: Option<String>,
    /// Set once, when the turn is over.
    pub outcome: Option<Outcome>,
}

impl Submission {
    pub fn is_open(&self) -> bool {
        let is_void = matches!(
            self.state,
            SubmissionState::Rejected | SubmissionState::Cancelled
        );
        self.outcome.is_none() && !is_void
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionState {
    Queued,
    Preparing,
    /// In the conversation.
    Saved,
    Dispatched,
    Rejected,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub kind: OutcomeKind,
    /// Stable, for programs.
    pub code: Option<String>,
    /// For people.
    pub message: Option<String>,
    pub last_message_id: Option<String>,
    /// `goal` when Refact goes on by itself.
    pub continuation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeKind {
    Completed,
    MaxTokens,
    Refused,
    /// The user rejected a tool call and the turn stopped there.
    Declined,
    Cancelled,
    Failed,
    /// Nothing was sent to the model.
    NotStarted,
    /// The engine cannot tell, or reported something this version does not know.
    Unknown,
}
