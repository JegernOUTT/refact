//! Server-side finite-state workflows of a collaborative discussion:
//! decisions, collaborative questions and message-level delegation.
//!
//! [`apply`] is synchronous and pure over the hydrated [`Snapshot`]: it
//! validates one `propose | resolve | question | vote | assign | respond`
//! command, mutates the snapshot's `decisions`, `questions` and `assignments`
//! and returns the inbox deliveries `(recipient account id, item)` the store
//! must persist in the same transaction. A response of an agent assignee
//! with a body is also appended to its assignment's thread as that agent's
//! reply, which the store persists in that transaction too. The store
//! persists, publishes and, for an assignment addressed to an agent, calls
//! `directory::dispatch_assignment` afterwards.
//!
//! Guarantees the store relies on:
//! - On `Err` the snapshot is left exactly as it was (validate, then mutate).
//! - New records are appended to the end of their vector.
//! - Record ids derive from `(kind, chat, actor, request_id)`, so a retried
//!   request is an idempotent no-op and reusing a request id for different
//!   content is rejected. Inbox item ids are deterministic per recipient and
//!   event, so deliveries are safe to upsert.
//! - Only the server-stamped `actor` is trusted; every other participant is
//!   resolved from the snapshot roster (`members`, `agents`).
//! - Inbox items go only to current user members, never to the actor and
//!   never to agents (agents are reached through the directory).
//! - Nothing here touches runs or tool approvals: votes, decisions and
//!   assignment responses never authorize a tool.

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::types::{commands, Actor, Anchor, InboxItem, Snapshot};

mod assignments;
pub mod ballot;
mod decisions;
mod questions;
#[cfg(test)]
mod tests;

pub use assignments::assignment_transition_allowed;
pub use decisions::{decision_transition_allowed, scope_rank};
pub use questions::question_outcome;

/// One inbox delivery: the recipient account id and its item.
pub type Delivery = (String, InboxItem);

/// Decision scopes, narrowest first. A scope is a label of the decision's
/// reach; it never widens who can see the decision.
pub const SCOPES: &[&str] = &["thread", "chat", "task", "project"];

pub const POLICY_FIRST: &str = "first";
pub const POLICY_ASSIGNED: &str = "assigned";
pub const POLICY_MAJORITY: &str = "majority";
pub const POLICY_UNANIMOUS: &str = "unanimous";
pub const POLICY_ADVISORY: &str = "advisory";
pub const POLICIES: &[&str] = &[
    POLICY_FIRST,
    POLICY_ASSIGNED,
    POLICY_MAJORITY,
    POLICY_UNANIMOUS,
    POLICY_ADVISORY,
];

// Question statuses:
// - `open`: accepting votes, no outcome yet.
// - `resolved`: a binding outcome; `result` holds the winning option. Terminal.
// - `tie`: majority policy, every voter answered and the leading options are
//   tied. Voters may still change their votes.
// - `disagreement`: unanimous with differing votes, or majority with every
//   vote in and no strict majority. Voters may still change their votes.
// - `closed`: advisory question with every vote in. Terminal; never has a
//   `result`.
pub use super::types::{
    QUESTION_CLOSED, QUESTION_DISAGREEMENT, QUESTION_OPEN, QUESTION_RESOLVED, QUESTION_TIE,
};

pub const ASSIGNMENT_KIND_ASSIGNMENT: &str = "assignment";
pub const ASSIGNMENT_KIND_REVIEW: &str = "review";
pub const ASSIGNMENT_KIND_HANDOFF: &str = "handoff";
pub const ASSIGNMENT_KIND_REQUEST: &str = "request";
pub const ASSIGNMENT_KIND_CHALLENGE: &str = "challenge";
pub const ASSIGNMENT_KIND_BLOCKER: &str = "blocker";
pub const ASSIGNMENT_KINDS: &[&str] = &[
    ASSIGNMENT_KIND_ASSIGNMENT,
    ASSIGNMENT_KIND_REVIEW,
    ASSIGNMENT_KIND_HANDOFF,
    ASSIGNMENT_KIND_REQUEST,
    ASSIGNMENT_KIND_CHALLENGE,
    ASSIGNMENT_KIND_BLOCKER,
];

pub use super::types::{
    ASSIGNMENT_ACCEPTED, ASSIGNMENT_DECLINED, ASSIGNMENT_DONE, ASSIGNMENT_PENDING,
    ASSIGNMENT_REPLIED,
};

pub const INBOX_DECISION_PROPOSED: &str = "decision_proposed";
pub const INBOX_DECISION_RESOLVED: &str = "decision_resolved";
pub const INBOX_QUESTION: &str = "question";
pub const INBOX_QUESTION_RESOLVED: &str = "question_resolved";
/// A new assignment is delivered with its assignment kind as the inbox kind
/// (`assignment | review | handoff | request | challenge | blocker`).
pub const INBOX_ASSIGNMENT_RESPONSE: &str = "assignment_response";

pub const MAX_BODY_CHARS: usize = 8_000;
pub const MAX_SOURCES: usize = 32;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 20;
pub const MAX_OPTION_CHARS: usize = 300;
pub const MAX_VOTERS: usize = 500;
const MAX_ID_CHARS: usize = 256;
const TITLE_SNIPPET_CHARS: usize = 80;

/// Apply one workflow command at the current time. See the module docs.
pub fn apply(snapshot: &mut Snapshot, actor: &Actor, cmd: &Value) -> Result<Vec<Delivery>, String> {
    apply_at(snapshot, actor, cmd, now_ms())
}

/// [`apply`] with an explicit clock, for deterministic replays and tests.
pub fn apply_at(
    snapshot: &mut Snapshot,
    actor: &Actor,
    cmd: &Value,
    now_ms: u64,
) -> Result<Vec<Delivery>, String> {
    let kind = match cmd.get("type") {
        Some(Value::String(kind)) => kind.as_str(),
        _ => return Err("workflow command needs a string `type`".to_string()),
    };
    if !commands::WORKFLOW.contains(&kind) {
        return Err(format!("`{kind}` is not a workflow command"));
    }
    validate_actor(actor)?;
    let ctx = Ctx {
        actor,
        now_ms,
    };
    match kind {
        commands::PROPOSE => decisions::propose(snapshot, &ctx, cmd),
        commands::RESOLVE => decisions::resolve(snapshot, &ctx, cmd),
        commands::QUESTION => questions::create(snapshot, &ctx, cmd),
        commands::VOTE => questions::vote(snapshot, &ctx, cmd),
        commands::ASSIGN => assignments::assign(snapshot, &ctx, cmd),
        commands::RESPOND => assignments::respond(snapshot, &ctx, cmd),
        other => Err(format!("`{other}` is not a workflow command")),
    }
}

/// Per-command context shared by the workflow handlers.
struct Ctx<'a> {
    actor: &'a Actor,
    now_ms: u64,
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn validate_actor(actor: &Actor) -> Result<(), String> {
    if actor.id.trim().is_empty() {
        return Err("workflow commands need an authenticated actor".to_string());
    }
    if !actor.is_user() && !actor.is_agent() {
        return Err(format!("unsupported actor kind `{}`", actor.kind));
    }
    Ok(())
}

/// A required, trimmed, non-empty string field.
fn required_str<'a>(cmd: &'a Value, key: &str) -> Result<&'a str, String> {
    match cmd.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim()),
        None | Some(Value::Null) | Some(Value::String(_)) => Err(format!("`{key}` is required")),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// An optional string field; blank counts as absent.
fn optional_str<'a>(cmd: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match cmd.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            Ok((!value.is_empty()).then_some(value))
        }
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// An optional list of strings; every entry is trimmed and must be non-empty.
fn string_list(cmd: &Value, key: &str) -> Result<Vec<String>, String> {
    match cmd.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
                Value::String(_) => Err(format!("`{key}` must not contain empty entries")),
                _ => Err(format!("`{key}` must be a list of strings")),
            })
            .collect(),
        Some(_) => Err(format!("`{key}` must be a list of strings")),
    }
}

fn id_field<'a>(cmd: &'a Value, key: &str) -> Result<&'a str, String> {
    let value = required_str(cmd, key)?;
    if value.chars().count() > MAX_ID_CHARS {
        return Err(format!("`{key}` is too long"));
    }
    Ok(value)
}

fn body_field(cmd: &Value) -> Result<String, String> {
    let body = required_str(cmd, "body")?;
    check_body_len(body)?;
    Ok(body.to_string())
}

fn optional_body_field(cmd: &Value) -> Result<Option<String>, String> {
    let Some(body) = optional_str(cmd, "body")? else {
        return Ok(None);
    };
    check_body_len(body)?;
    Ok(Some(body.to_string()))
}

fn check_body_len(body: &str) -> Result<(), String> {
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(format!("`body` exceeds {MAX_BODY_CHARS} characters"));
    }
    Ok(())
}

/// The thread parent of a new record: a main message, never a reply. Cite
/// replies through `sources` instead.
fn main_message_id(snapshot: &Snapshot, cmd: &Value) -> Result<String, String> {
    let message_id = id_field(cmd, "message_id")?;
    let is_reply = snapshot
        .threads
        .iter()
        .any(|thread| thread.replies.iter().any(|reply| reply.id == message_id));
    if is_reply {
        return Err(format!(
            "`message_id` {message_id} is a thread reply; use the thread's main message and cite replies in `sources`"
        ));
    }
    Ok(message_id.to_string())
}

/// Stable record id for a create command, so a retried request maps onto the
/// record it already created. Scoped by chat and actor: one member cannot
/// collide with another member's request ids.
fn record_id(prefix: &str, snapshot: &Snapshot, ctx: &Ctx, cmd: &Value) -> Result<String, String> {
    let request_id = id_field(cmd, "request_id")?;
    Ok(derived_id(prefix, &snapshot.chat_id, ctx.actor, request_id))
}

fn derived_id(prefix: &str, chat_id: &str, actor: &Actor, request_id: &str) -> String {
    format!(
        "{prefix}_{}",
        digest(&[prefix, chat_id, &actor.kind, &actor.id, request_id])
    )
}

/// Id of the question a `question` command with `request_id` creates (or
/// already created) for `actor` in `chat_id`, so a caller can follow it
/// without searching by content.
pub fn question_id(chat_id: &str, actor: &Actor, request_id: &str) -> String {
    derived_id("q", chat_id, actor, request_id)
}

/// The optional typed `anchor` a command names.
fn anchor_field(cmd: &Value) -> Result<Option<Anchor>, String> {
    match cmd.get("anchor") {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => serde_json::from_value::<Anchor>(value.clone())
            .map(Some)
            .map_err(|error| format!("`anchor` is malformed: {error}")),
        Some(_) => Err("`anchor` must be an object".to_string()),
    }
}

/// Index of the discussion of `message_id` with exactly `anchor` (`None`:
/// the plain one).
fn thread_at(snapshot: &Snapshot, message_id: &str, anchor: Option<&Anchor>) -> Option<usize> {
    snapshot
        .threads
        .iter()
        .position(|thread| thread.message_id == message_id && thread.anchor.as_ref() == anchor)
}

/// The discussion of `message_id` with exactly `anchor`, which must exist
/// when given. Without one it is the plain discussion, never a typed one.
fn exact_thread(
    snapshot: &Snapshot,
    message_id: &str,
    anchor: Option<&Anchor>,
) -> Result<Option<String>, String> {
    match (thread_at(snapshot, message_id, anchor), anchor) {
        (None, Some(_)) => Err(format!(
            "message {message_id} has no discussion with that `anchor`"
        )),
        (at, _) => Ok(at.map(|at| snapshot.threads[at].id.clone())),
    }
}

/// The discussion a new record belongs to. With an `anchor` the command
/// names one typed discussion of the message, which must exist. Without one
/// it is the plain discussion of the message, or its first anchored one.
fn anchored_thread(
    snapshot: &Snapshot,
    cmd: &Value,
    message_id: &str,
) -> Result<Option<String>, String> {
    match anchor_field(cmd)? {
        None => Ok(default_thread(snapshot, message_id)),
        anchor => exact_thread(snapshot, message_id, anchor.as_ref()),
    }
}

/// The plain discussion of a message, else its first anchored discussion.
fn default_thread(snapshot: &Snapshot, message_id: &str) -> Option<String> {
    let mut threads = snapshot
        .threads
        .iter()
        .filter(|thread| thread.message_id == message_id);
    let first = threads.next()?;
    let plain = if first.anchor.is_none() {
        first
    } else {
        threads
            .find(|thread| thread.anchor.is_none())
            .unwrap_or(first)
    };
    Some(plain.id.clone())
}

fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0x1f]);
    }
    let hex = format!("{:x}", hasher.finalize());
    hex[..32].to_string()
}

fn is_user_member(snapshot: &Snapshot, id: &str) -> bool {
    snapshot
        .members
        .iter()
        .any(|member| member.id == id && member.is_user())
}

fn display_name(actor: &Actor) -> &str {
    if actor.name.trim().is_empty() {
        &actor.id
    } else {
        actor.name.trim()
    }
}

/// One line of at most `TITLE_SNIPPET_CHARS` characters for inbox titles.
fn snippet(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TITLE_SNIPPET_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(TITLE_SNIPPET_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Collects inbox deliveries for one command. Drops the actor, non-members,
/// agents and duplicate recipients.
struct Outbox<'a> {
    snapshot: &'a Snapshot,
    ctx: &'a Ctx<'a>,
    /// The discussion every item points at, once the command resolved it.
    thread_id: Option<Option<String>>,
    deliveries: Vec<Delivery>,
}

impl<'a> Outbox<'a> {
    fn new(snapshot: &'a Snapshot, ctx: &'a Ctx<'a>) -> Self {
        Self {
            snapshot,
            ctx,
            thread_id: None,
            deliveries: Vec::new(),
        }
    }

    /// Point every item at `thread_id` instead of the message's default
    /// discussion; used by commands that resolved their discussion.
    fn in_thread(mut self, thread_id: Option<String>) -> Self {
        self.thread_id = Some(thread_id);
        self
    }

    /// `event` distinguishes successive events of one record and kind, e.g.
    /// the new status, so a later event never overwrites an earlier one.
    fn notify(
        &mut self,
        recipient: &str,
        kind: &str,
        record_id: &str,
        event: &str,
        message_id: &str,
        title: String,
    ) {
        if recipient == self.ctx.actor.id || !is_user_member(self.snapshot, recipient) {
            return;
        }
        let id = format!(
            "wf_{}",
            digest(&[&self.snapshot.chat_id, record_id, kind, event, recipient])
        );
        if self.deliveries.iter().any(|(_, item)| item.id == id) {
            return;
        }
        let item = InboxItem {
            id,
            chat_id: self.snapshot.chat_id.clone(),
            message_id: message_id.to_string(),
            kind: kind.to_string(),
            title,
            created_at_ms: self.ctx.now_ms,
            read: false,
            thread_id: match &self.thread_id {
                Some(thread_id) => thread_id.clone(),
                None => default_thread(self.snapshot, message_id),
            },
        };
        self.deliveries.push((recipient.to_string(), item));
    }

    fn finish(self) -> Vec<Delivery> {
        self.deliveries
    }
}
