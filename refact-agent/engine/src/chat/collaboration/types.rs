//! Shared collaboration DTOs (pinned contract v1).
//!
//! Every record the GUI, the HTTP layer, the runner, the directory, the
//! workflow engine and the notices see goes through these types. Wire format:
//! ids and enumerated values are strings, times are milliseconds since the
//! epoch, optional fields are nullable. Incoming actor fields are never
//! trusted: the HTTP layer stamps the caller and the store resolves every
//! other actor from its own records.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// `kind` of a human account.
pub const ACTOR_USER: &str = "user";
/// `kind` of an agent (a chat, worker or thread run).
pub const ACTOR_AGENT: &str = "agent";

/// A participant. `id` is a stable account id for users and a stable agent id
/// (chat id, worker id or run id) for agents.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct Actor {
    pub id: String,
    pub name: String,
    /// `"user"` or `"agent"`.
    pub kind: String,
}

impl Actor {
    pub fn user(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: ACTOR_USER.into(),
        }
    }

    pub fn agent(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: ACTOR_AGENT.into(),
        }
    }

    pub fn is_agent(&self) -> bool {
        self.kind == ACTOR_AGENT
    }

    pub fn is_user(&self) -> bool {
        self.kind == ACTOR_USER
    }
}

/// Typed artifact anchor (code/diff range, diagram node, table row, document
/// passage, image rectangle, chart point, App element). A plain message
/// thread has no anchor.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Anchor {
    pub kind: String,
    pub resource: String,
    pub revision: String,
    pub selection: String,
}

/// One contribution to a thread. Ids are server generated.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Reply {
    pub id: String,
    pub author: Actor,
    pub body: String,
    pub created_at_ms: u64,
    /// Account or agent ids this reply addresses.
    pub mentions: Vec<String>,
    /// `Some(true)` on the question that started a run.
    pub ask: Option<bool>,
    /// The run this reply asked (question) or answered (agent reply).
    pub run_id: Option<String>,
}

/// One flat discussion per (chat, message, anchor). `following` and `unread`
/// are projected for the viewing member.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Thread {
    pub id: String,
    pub message_id: String,
    pub anchor: Option<Anchor>,
    pub replies: Vec<Reply>,
    pub following: bool,
    pub unread: u64,
}

/// Membership of one actor in one emoji on one main message or reply.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Reaction {
    /// A main message id or a reply id.
    pub message_id: String,
    pub emoji: String,
    pub actor: Actor,
}

/// A project-directory row for an addressable agent.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Agent {
    pub id: String,
    pub name: String,
    /// Always `"agent"`.
    pub kind: String,
    pub status: String,
    pub summary: Option<String>,
    pub files: Option<Vec<String>>,
}

/// Ephemeral presence; never persisted, expires after `PRESENCE_TTL_MS`.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Presence {
    pub actor: Actor,
    pub message_id: Option<String>,
    pub typing: bool,
    pub at_ms: u64,
}

/// A personal inbox entry, projected per account.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct InboxItem {
    pub id: String,
    pub chat_id: String,
    pub message_id: String,
    /// `mention`, `reply`, `answer`, `approval`, `question`, `decision`,
    /// `assignment`, `reaction`, `run`, ...
    pub kind: String,
    pub title: String,
    pub created_at_ms: u64,
    pub read: bool,
    pub thread_id: Option<String>,
}

/// A pending tool approval that belongs to a thread run.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Approval {
    pub id: String,
    pub text: String,
    /// Account currently allowed to answer it.
    pub owner_id: String,
    /// Projected for the viewer: whether they may take it over.
    pub can_take_over: bool,
}

pub const RUN_RUNNING: &str = "running";
pub const RUN_WAITING: &str = "waiting";
pub const RUN_COMPLETED: &str = "completed";
pub const RUN_FAILED: &str = "failed";
pub const RUN_CANCELLED: &str = "cancelled";
pub const RUN_LIMITED: &str = "limited";

pub const MODE_INDEPENDENT: &str = "independent";
pub const MODE_DISCUSSION: &str = "discussion";
pub const MODE_CONSENSUS: &str = "consensus";

/// Default shared contribution limit of one discussion run.
pub const DEFAULT_TURN_CAP: u32 = 100;
/// Hard upper bound accepted for `turn_cap`.
pub const MAX_TURN_CAP: u32 = 1000;

/// Whether a run status is terminal (no further replies or status changes).
pub fn run_status_terminal(status: &str) -> bool {
    matches!(
        status,
        RUN_COMPLETED | RUN_FAILED | RUN_CANCELLED | RUN_LIMITED
    )
}

/// Whether `status` is one of the run statuses of the contract.
pub fn run_status_valid(status: &str) -> bool {
    matches!(
        status,
        RUN_RUNNING | RUN_WAITING | RUN_COMPLETED | RUN_FAILED | RUN_CANCELLED | RUN_LIMITED
    )
}

/// `Run.models` entry of a run addressed to an existing agent.
pub const AGENT_MODEL_PREFIX: &str = "agent:";

/// The `Run.models` discriminator of a run addressed to agent `agent_id`.
pub fn agent_model(agent_id: &str) -> String {
    format!("{AGENT_MODEL_PREFIX}{agent_id}")
}

/// The agent id of an `agent:<id>` run model, if it is one.
pub fn agent_of_model(model: &str) -> Option<&str> {
    model.strip_prefix(AGENT_MODEL_PREFIX)
}

/// One thread execution (an Ask).
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Run {
    pub id: String,
    pub thread_id: String,
    /// Id of the question reply that started the run.
    pub question_id: String,
    pub requester_id: String,
    /// `running | waiting | completed | failed | cancelled | limited`.
    pub status: String,
    /// `independent | discussion | consensus`.
    pub mode: String,
    /// Requested models, or one `agent:<id>` entry for a named agent.
    pub models: Vec<String>,
    pub turns: u32,
    pub turn_cap: u32,
    pub detail: Option<String>,
    pub approval: Option<Approval>,
}

pub const DECISION_PROPOSED: &str = "proposed";
pub const DECISION_ACCEPTED: &str = "accepted";
pub const DECISION_REJECTED: &str = "rejected";
pub const DECISION_SUPERSEDED: &str = "superseded";

pub const QUESTION_OPEN: &str = "open";
pub const QUESTION_RESOLVED: &str = "resolved";
pub const QUESTION_TIE: &str = "tie";
pub const QUESTION_DISAGREEMENT: &str = "disagreement";
pub const QUESTION_CLOSED: &str = "closed";

pub const ASSIGNMENT_PENDING: &str = "pending";
pub const ASSIGNMENT_ACCEPTED: &str = "accepted";
pub const ASSIGNMENT_DECLINED: &str = "declined";
pub const ASSIGNMENT_DONE: &str = "done";
pub const ASSIGNMENT_REPLIED: &str = "replied";

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Decision {
    pub id: String,
    /// Thread parent (main message id).
    pub message_id: String,
    pub body: String,
    pub author: Actor,
    /// Reply ids (or the main message id) the decision cites.
    pub sources: Vec<String>,
    /// `thread | chat | project | task`. A scope label never widens access.
    pub scope: String,
    /// `proposed | accepted | rejected | superseded`.
    pub status: String,
    pub created_at_ms: u64,
    /// Id of the decision this one supersedes.
    pub supersedes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Question {
    pub id: String,
    pub message_id: String,
    pub body: String,
    pub author: Actor,
    pub options: Vec<String>,
    /// `first | assigned | majority | unanimous | advisory`.
    pub policy: String,
    /// Frozen voter account ids (user members only in v1).
    pub voters: Vec<String>,
    /// Voter id -> option index.
    pub votes: BTreeMap<String, u32>,
    /// Winning option index, once resolved.
    pub result: Option<u32>,
    pub created_at_ms: u64,
    /// `open | resolved | tie | disagreement | closed` (`closed` for advisory).
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Assignment {
    pub id: String,
    pub message_id: String,
    /// The typed discussion of `message_id` it belongs to; `None` is the
    /// plain discussion (and every assignment stored before anchors).
    pub anchor: Option<Anchor>,
    pub body: String,
    pub author: Actor,
    pub assignee: Actor,
    /// `assignment | review | handoff | request | challenge | blocker`.
    pub kind: String,
    /// `pending | accepted | declined | done | replied`.
    pub status: String,
    pub created_at_ms: u64,
    pub reply: Option<String>,
}

/// Everything one member sees of one chat's collaboration.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Snapshot {
    pub chat_id: String,
    /// Monotonic per chat; bumps on every committed chat change (not on
    /// presence or inbox reads).
    pub revision: u64,
    pub me: Actor,
    pub members: Vec<Actor>,
    pub agents: Vec<Agent>,
    pub threads: Vec<Thread>,
    pub reactions: Vec<Reaction>,
    pub decisions: Vec<Decision>,
    pub questions: Vec<Question>,
    pub assignments: Vec<Assignment>,
    pub presence: Vec<Presence>,
    pub runs: Vec<Run>,
}

impl Snapshot {
    pub fn thread_for_message(&self, message_id: &str) -> Option<&Thread> {
        self.threads.iter().find(|t| t.message_id == message_id)
    }

    pub fn thread(&self, thread_id: &str) -> Option<&Thread> {
        self.threads.iter().find(|t| t.id == thread_id)
    }

    pub fn run(&self, run_id: &str) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == run_id)
    }

    /// Resolve a member or agent id against the hydrated roster.
    pub fn actor(&self, id: &str) -> Option<Actor> {
        if let Some(m) = self.members.iter().find(|m| m.id == id) {
            return Some(m.clone());
        }
        self.agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| Actor::agent(a.id.clone(), a.name.clone()))
    }

    /// Whether `id` names a main message that has a thread, or a reply.
    pub fn knows_target(&self, id: &str) -> bool {
        self.threads
            .iter()
            .any(|t| t.message_id == id || t.replies.iter().any(|r| r.id == id))
    }
}

/// Error body of every non-2xx collaboration response.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ErrorBody {
    pub error: String,
}

/// `GET /v1/collaboration/inbox` response.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct InboxResponse {
    pub items: Vec<InboxItem>,
}

/// Command `type`s the store accepts.
pub mod commands {
    pub const REPLY: &str = "reply";
    pub const REACT: &str = "react";
    pub const FOLLOW: &str = "follow";
    pub const SEEN: &str = "seen";
    pub const PRESENCE: &str = "presence";
    pub const READ_INBOX: &str = "read_inbox";
    pub const ASK: &str = "ask";
    pub const CANCEL_RUN: &str = "cancel_run";
    pub const TAKEOVER: &str = "takeover";
    pub const APPROVE: &str = "approve";
    pub const DENY: &str = "deny";
    pub const PROPOSE: &str = "propose";
    pub const RESOLVE: &str = "resolve";
    pub const QUESTION: &str = "question";
    pub const VOTE: &str = "vote";
    pub const ASSIGN: &str = "assign";
    pub const RESPOND: &str = "respond";

    /// Commands `workflow::apply` handles.
    pub const WORKFLOW: &[&str] = &[PROPOSE, RESOLVE, QUESTION, VOTE, ASSIGN, RESPOND];
    /// Commands `runner::control` handles.
    pub const RUN_CONTROL: &[&str] = &[CANCEL_RUN, TAKEOVER, APPROVE, DENY];
    /// Every command type of contract v1.
    pub const ALL: &[&str] = &[
        REPLY, REACT, FOLLOW, SEEN, PRESENCE, READ_INBOX, ASK, CANCEL_RUN, TAKEOVER, APPROVE, DENY,
        PROPOSE, RESOLVE, QUESTION, VOTE, ASSIGN, RESPOND,
    ];
}
