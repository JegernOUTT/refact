//! Model-facing collaboration tools over the current chat's discussion store:
//! `list_threads`, `read_thread`, `add_reaction`, `remove_reaction`, `list_decisions`,
//! `read_decision` and `propose_decision`.
//!
//! Every tool binds to the chat that runs it and acts as that chat's server agent, never as a
//! person: there is no chat, actor or author argument, and unknown arguments are rejected. A
//! thread-run fork binds to its origin chat only through the runner's trusted registration
//! (`collaboration::runner::bound_chat`). Reads go through `collaboration::snapshot`, which has
//! no side effects (nothing is marked seen); writes go through `collaboration::command` with a
//! request id derived from the tool call, so a replayed call is an idempotent no-op. Thread and
//! decision bodies appear only on an explicit read (`read_thread`, `read_decision`, or
//! `list_decisions` with `preview`); every listing is filtered, paged and bounded. Reactions and
//! decisions never authorize anything: agents may propose decisions, only people ratify them,
//! and no tool here reaches tool approvals or another chat.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::collaboration::{
    self as collaboration, Actor, Anchor, Decision, Reaction, Reply, Run, Snapshot, Thread,
};
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use refact_tool_api::tool_output::{output_schema_for, TOOL_OUTPUT_EXTRA_KEY};

/// Page size when `limit` is omitted.
pub const DEFAULT_LIMIT: usize = 20;
/// Largest accepted `limit`.
pub const MAX_LIMIT: usize = 50;
/// Characters of one reply body `read_thread` returns before clipping it.
pub const MAX_REPLY_BODY_CHARS: usize = 4_000;
/// Characters of reply bodies one `read_thread` page carries before it ends early.
pub const MAX_PAGE_BODY_CHARS: usize = 24_000;
/// Characters of an artifact anchor's selection in listings.
pub const LIST_SELECTION_CHARS: usize = 300;
/// Characters of an artifact anchor's selection in `read_thread`.
pub const READ_SELECTION_CHARS: usize = 2_000;
/// Participant names one thread summary lists.
pub const MAX_PARTICIPANTS: usize = 8;
/// Actor names one reaction group lists (its `count` stays exact).
pub const MAX_REACTION_ACTORS: usize = 10;
/// Characters of the opt-in decision preview.
pub const PREVIEW_CHARS: usize = 120;
/// Characters of a run's status detail.
pub const MAX_DETAIL_CHARS: usize = 500;
/// Characters of one emoji (multi-codepoint sequences included).
pub const MAX_EMOJI_CHARS: usize = 32;
/// Characters of one id argument.
pub const MAX_ID_CHARS: usize = 256;
/// Characters of a request id the collaboration store accepts.
pub const MAX_REQUEST_ID_CHARS: usize = 128;

const THREAD_FILTERS: &[&str] = &["all", "unread", "following", "active"];
const DECISION_STATUS_FILTERS: &[&str] = &[
    "all",
    collaboration::DECISION_PROPOSED,
    collaboration::DECISION_ACCEPTED,
    collaboration::DECISION_REJECTED,
    collaboration::DECISION_SUPERSEDED,
];

/// The seven collaboration tools, in catalog order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollaborationTool {
    ListThreads,
    ReadThread,
    AddReaction,
    RemoveReaction,
    ListDecisions,
    ReadDecision,
    ProposeDecision,
}

impl CollaborationTool {
    pub const ALL: [CollaborationTool; 7] = [
        CollaborationTool::ListThreads,
        CollaborationTool::ReadThread,
        CollaborationTool::AddReaction,
        CollaborationTool::RemoveReaction,
        CollaborationTool::ListDecisions,
        CollaborationTool::ReadDecision,
        CollaborationTool::ProposeDecision,
    ];

    pub fn name(self) -> &'static str {
        match self {
            CollaborationTool::ListThreads => "list_threads",
            CollaborationTool::ReadThread => "read_thread",
            CollaborationTool::AddReaction => "add_reaction",
            CollaborationTool::RemoveReaction => "remove_reaction",
            CollaborationTool::ListDecisions => "list_decisions",
            CollaborationTool::ReadDecision => "read_decision",
            CollaborationTool::ProposeDecision => "propose_decision",
        }
    }

    /// Whether the tool only reads the collaboration store.
    pub fn is_read_only(self) -> bool {
        matches!(
            self,
            CollaborationTool::ListThreads
                | CollaborationTool::ReadThread
                | CollaborationTool::ListDecisions
                | CollaborationTool::ReadDecision
        )
    }

    fn display_name(self) -> &'static str {
        match self {
            CollaborationTool::ListThreads => "List Threads",
            CollaborationTool::ReadThread => "Read Thread",
            CollaborationTool::AddReaction => "Add Reaction",
            CollaborationTool::RemoveReaction => "Remove Reaction",
            CollaborationTool::ListDecisions => "List Decisions",
            CollaborationTool::ReadDecision => "Read Decision",
            CollaborationTool::ProposeDecision => "Propose Decision",
        }
    }

    fn description(self) -> &'static str {
        match self {
            CollaborationTool::ListThreads => "List the threads of this chat (discussions anchored to its messages) without their contents: thread and message ids, reply and unread counts, participants, last activity, run statuses and decision counts. Newest activity first, paged. Thread content never enters your context on its own; call read_thread to read one.",
            CollaborationTool::ReadThread => "Read one thread of this chat by `thread_id` or by its main `message_id`: replies with authors, times, bodies, mentions and reactions, plus the thread's runs and decisions. Paged; `tail` reads the newest replies. Long bodies are clipped. Reading marks nothing as seen.",
            CollaborationTool::AddReaction => "Add your emoji reaction to a message or thread reply of this chat. A reaction is a social signal only: it never approves, votes or authorizes anything. Adding a reaction you already have changes nothing.",
            CollaborationTool::RemoveReaction => "Remove your own emoji reaction from a message or thread reply of this chat. Other participants' reactions cannot be removed. Removing a reaction you do not have changes nothing.",
            CollaborationTool::ListDecisions => "List the decisions recorded in this chat's threads without their bodies (opt in to a short `preview`): id, anchoring message, status, scope, author, time, source count and supersession. Filter by status, message or scope; newest first, paged. Call read_decision for the full text.",
            CollaborationTool::ReadDecision => "Read one decision of this chat: full body, status, scope, author, what it supersedes or is superseded by, and the messages, replies or decisions it cites (ids, authors and times; read their bodies with read_thread).",
            CollaborationTool::ProposeDecision => "Propose a decision in the thread of a main message of this chat, citing the replies, messages or decisions it rests on. It starts as `proposed` and notifies the chat's members; only people can accept, reject or supersede it, and a proposal never authorizes an action. Pass the thread's main message as `message_id` and cite replies in `sources`.",
        }
    }

    fn allowed_args(self) -> &'static [&'static str] {
        match self {
            CollaborationTool::ListThreads => {
                &["filter", "message_id", "since_ms", "offset", "limit"]
            }
            CollaborationTool::ReadThread => {
                &["thread_id", "message_id", "offset", "limit", "tail"]
            }
            CollaborationTool::AddReaction | CollaborationTool::RemoveReaction => {
                &["message_id", "emoji"]
            }
            CollaborationTool::ListDecisions => &[
                "status",
                "message_id",
                "scope",
                "preview",
                "offset",
                "limit",
            ],
            CollaborationTool::ReadDecision => &["decision_id"],
            CollaborationTool::ProposeDecision => {
                &["message_id", "body", "sources", "scope", "supersedes"]
            }
        }
    }

    fn input_schema(self) -> Value {
        let mut properties = serde_json::Map::new();
        let mut add = |name: &str, schema: Value| {
            properties.insert(name.to_string(), schema);
        };
        let required: &[&str] = match self {
            CollaborationTool::ListThreads => {
                add(
                    "filter",
                    json!({"type": "string", "enum": THREAD_FILTERS, "description": "all (default), unread (replies you have not seen), following, or active (a run is running or waiting)."}),
                );
                add(
                    "message_id",
                    json!({"type": "string", "description": "Only the thread anchored to this main message."}),
                );
                add(
                    "since_ms",
                    json!({"type": "integer", "minimum": 0, "description": "Only threads with activity after this Unix time in milliseconds."}),
                );
                add("offset", offset_schema("Threads to skip. Default 0."));
                add("limit", limit_schema());
                &[]
            }
            CollaborationTool::ReadThread => {
                add(
                    "thread_id",
                    json!({"type": "string", "description": "Thread id from list_threads. Give this or message_id."}),
                );
                add(
                    "message_id",
                    json!({"type": "string", "description": "Main message the thread is anchored to. Give this or thread_id."}),
                );
                add("offset", offset_schema("Replies to skip, from the oldest (or from the newest with tail). Default 0."));
                add("limit", limit_schema());
                add(
                    "tail",
                    json!({"type": "boolean", "description": "Read the newest replies first; offset then counts back from the newest. Default false."}),
                );
                &[]
            }
            CollaborationTool::AddReaction | CollaborationTool::RemoveReaction => {
                add(
                    "message_id",
                    json!({"type": "string", "description": "Id of a main message of this chat or of a thread reply."}),
                );
                add(
                    "emoji",
                    json!({"type": "string", "minLength": 1, "maxLength": MAX_EMOJI_CHARS, "description": "One emoji, for example 👍."}),
                );
                &["message_id", "emoji"]
            }
            CollaborationTool::ListDecisions => {
                add(
                    "status",
                    json!({"type": "string", "enum": DECISION_STATUS_FILTERS, "description": "Default all."}),
                );
                add(
                    "message_id",
                    json!({"type": "string", "description": "Only decisions anchored to this main message."}),
                );
                add(
                    "scope",
                    json!({"type": "string", "enum": collaboration::workflow::SCOPES, "description": "Only decisions of this scope."}),
                );
                add(
                    "preview",
                    json!({"type": "boolean", "description": format!("Include the first {PREVIEW_CHARS} characters of each body. Default false.")}),
                );
                add("offset", offset_schema("Decisions to skip. Default 0."));
                add("limit", limit_schema());
                &[]
            }
            CollaborationTool::ReadDecision => {
                add(
                    "decision_id",
                    json!({"type": "string", "description": "Decision id from list_decisions."}),
                );
                &["decision_id"]
            }
            CollaborationTool::ProposeDecision => {
                add(
                    "message_id",
                    json!({"type": "string", "description": "Main message of this chat whose thread holds the decision; never a reply id."}),
                );
                add(
                    "body",
                    json!({"type": "string", "minLength": 1, "maxLength": collaboration::workflow::MAX_BODY_CHARS, "description": "The decision, stated so that it stands on its own."}),
                );
                add(
                    "sources",
                    json!({"type": "array", "items": {"type": "string"}, "maxItems": collaboration::workflow::MAX_SOURCES, "description": "Reply, main message or decision ids the decision rests on. Default: the anchoring message."}),
                );
                add(
                    "scope",
                    json!({"type": "string", "enum": collaboration::workflow::SCOPES, "description": "Reach of the decision: thread (default), chat, task or project. A scope never widens who can see it."}),
                );
                add(
                    "supersedes",
                    json!({"type": "string", "description": "Id of an accepted decision this one replaces once a person accepts it."}),
                );
                &["message_id", "body"]
            }
        };
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        })
    }

    fn output_schema(self) -> Value {
        match self {
            CollaborationTool::ListThreads => output_schema_for::<ListThreadsOutput>(),
            CollaborationTool::ReadThread => output_schema_for::<ReadThreadOutput>(),
            CollaborationTool::AddReaction | CollaborationTool::RemoveReaction => {
                output_schema_for::<ReactionOutput>()
            }
            CollaborationTool::ListDecisions => output_schema_for::<ListDecisionsOutput>(),
            CollaborationTool::ReadDecision => output_schema_for::<ReadDecisionOutput>(),
            CollaborationTool::ProposeDecision => output_schema_for::<ProposeDecisionOutput>(),
        }
    }
}

fn offset_schema(description: &str) -> Value {
    json!({"type": "integer", "minimum": 0, "description": description})
}

fn limit_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": MAX_LIMIT,
        "description": format!("Page size, 1-{MAX_LIMIT}. Default {DEFAULT_LIMIT}.")
    })
}

/// One collaboration tool.
pub struct ToolCollaboration {
    pub kind: CollaborationTool,
    pub config_path: String,
}

#[async_trait]
impl Tool for ToolCollaboration {
    fn tool_description(&self) -> ToolDesc {
        let read_only = self.kind.is_read_only();
        ToolDesc {
            name: self.kind.name().to_string(),
            display_name: self.kind.display_name().to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: read_only,
            description: self.kind.description().to_string(),
            input_schema: self.kind.input_schema(),
            output_schema: Some(self.kind.output_schema()),
            annotations: Some(json!({
                "readOnlyHint": read_only,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            })),
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (app, chat_id) = {
            let ccx = ccx.lock().await;
            (ccx.app.clone(), ccx.chat_id.clone())
        };
        let output = run(self.kind, &app, &chat_id, tool_call_id, args).await?;
        Ok((
            false,
            vec![ContextEnum::ChatMessage(tool_message(tool_call_id, output))],
        ))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

fn tool_message(tool_call_id: &str, output: Value) -> ChatMessage {
    let mut message = ChatMessage {
        role: "tool".to_string(),
        content: ChatContent::SimpleText(output.to_string()),
        tool_call_id: tool_call_id.to_string(),
        output_filter: Some(OutputFilter::no_limits()),
        ..Default::default()
    };
    message.extra.insert(TOOL_OUTPUT_EXTRA_KEY.into(), output);
    message
}

/// The chat a tool call acts on and the server agent it acts as.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Binding {
    pub chat_id: String,
    pub actor: Actor,
}

/// Binds a call to its chat. A thread-run fork binds to its origin chat only through the
/// runner's trusted registration; a fork id the runner no longer knows is refused rather than
/// treated as a chat of its own. Any other caller must be a committed chat session and acts as
/// `Actor::agent(chat_id, alias)`, so no tool call can create collaboration records for a chat
/// that does not exist.
pub(crate) async fn bind(app: &AppState, chat_id: &str) -> Result<Binding, String> {
    if chat_id.trim().is_empty() {
        return Err("collaboration tools run only inside a chat".to_string());
    }
    if let Some((origin, actor)) = collaboration::runner::bound_chat(app, chat_id).await {
        if !actor.is_agent() || actor.id.trim().is_empty() || origin.trim().is_empty() {
            return Err(
                "this thread run's collaboration binding has no agent identity".to_string(),
            );
        }
        return Ok(Binding {
            chat_id: origin,
            actor,
        });
    }
    if collaboration::runner::is_fork(chat_id) {
        return Err(
            "this thread run is no longer registered (it finished, was cancelled or the engine \
             restarted), so it cannot use collaboration tools"
                .to_string(),
        );
    }
    let Some(session) = app.chat.sessions.committed_session(chat_id) else {
        return Err(format!(
            "collaboration tools need a live chat; `{chat_id}` is not an open chat session"
        ));
    };
    let root = crate::coordination::scope::session_source_root(&*session.lock().await);
    let name = match root {
        Some(root) => crate::chat::alias::alias_for(&root, chat_id)
            .await
            .unwrap_or_else(|_| chat_id.to_string()),
        None => chat_id.to_string(),
    };
    Ok(Binding {
        chat_id: chat_id.to_string(),
        actor: Actor::agent(chat_id, name),
    })
}

/// The request id of a write: one per tool call, so the store deduplicates a replayed call. An
/// id longer than the store accepts is replaced by a SHA-256 digest of the chat and call ids:
/// still deterministic for a replay, and never a shortened key another call could share.
pub(crate) fn request_id(chat_id: &str, tool_call_id: &str) -> Result<String, String> {
    let call = tool_call_id.trim();
    if call.is_empty() {
        return Err("a collaboration write needs a tool call id to stay idempotent".to_string());
    }
    let id = format!("tool:{chat_id}:{call}");
    if id.chars().count() <= MAX_REQUEST_ID_CHARS && !id.chars().any(char::is_control) {
        return Ok(id);
    }
    let key = format!("{chat_id}\u{1f}{call}");
    Ok(format!(
        "tool:sha256:{}",
        crate::chat::trajectory_archive::digest(key.as_bytes())
    ))
}

/// Runs one collaboration tool for the chat `chat_id` and returns its structured output.
pub(crate) async fn run(
    kind: CollaborationTool,
    app: &AppState,
    chat_id: &str,
    tool_call_id: &str,
    args: &HashMap<String, Value>,
) -> Result<Value, String> {
    reject_unknown(kind, args)?;
    match kind {
        CollaborationTool::ListThreads => {
            let query = ThreadQuery::parse(args)?;
            let bound = bind(app, chat_id).await?;
            let snapshot = collaboration::snapshot(app, &bound.chat_id, &bound.actor).await?;
            to_value(list_threads_view(&snapshot, &query))
        }
        CollaborationTool::ReadThread => {
            let query = ReadQuery::parse(args)?;
            let bound = bind(app, chat_id).await?;
            let snapshot = collaboration::snapshot(app, &bound.chat_id, &bound.actor).await?;
            to_value(read_thread_view(&snapshot, &bound.actor, &query)?)
        }
        CollaborationTool::AddReaction | CollaborationTool::RemoveReaction => {
            let add = kind == CollaborationTool::AddReaction;
            let (message_id, emoji) = reaction_args(args)?;
            let bound = bind(app, chat_id).await?;
            let before = collaboration::snapshot(app, &bound.chat_id, &bound.actor).await?;
            let had = has_reaction(&before, &bound.actor, &message_id, &emoji);
            let request = request_id(&bound.chat_id, tool_call_id)?;
            let command = json!({
                "type": collaboration::commands::REACT,
                "request_id": request,
                "message_id": message_id,
                "emoji": emoji,
                "add": add,
            });
            let after = collaboration::command(app, &bound.chat_id, &bound.actor, command).await?;
            to_value(reaction_view(
                &after,
                &bound.actor,
                &message_id,
                &emoji,
                add,
                had,
            )?)
        }
        CollaborationTool::ListDecisions => {
            let query = DecisionQuery::parse(args)?;
            let bound = bind(app, chat_id).await?;
            let snapshot = collaboration::snapshot(app, &bound.chat_id, &bound.actor).await?;
            to_value(list_decisions_view(&snapshot, &query))
        }
        CollaborationTool::ReadDecision => {
            let decision_id = required_id(args, "decision_id")?;
            let bound = bind(app, chat_id).await?;
            let snapshot = collaboration::snapshot(app, &bound.chat_id, &bound.actor).await?;
            to_value(read_decision_view(&snapshot, &decision_id)?)
        }
        CollaborationTool::ProposeDecision => {
            let proposal = Proposal::parse(args)?;
            let bound = bind(app, chat_id).await?;
            let command = proposal.command(&request_id(&bound.chat_id, tool_call_id)?);
            let after = collaboration::command(app, &bound.chat_id, &bound.actor, command).await?;
            to_value(proposed_decision_view(&after, &bound.actor, &proposal)?)
        }
    }
}

fn to_value<T: Serialize>(output: T) -> Result<Value, String> {
    serde_json::to_value(output).map_err(|error| format!("cannot encode the result: {error}"))
}

// ---------------------------------------------------------------------------------------------
// Arguments

fn reject_unknown(kind: CollaborationTool, args: &HashMap<String, Value>) -> Result<(), String> {
    let allowed = kind.allowed_args();
    let mut unknown: Vec<&str> = args
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let unknown: Vec<String> = unknown.iter().map(|key| format!("`{key}`")).collect();
    Err(format!(
        "{} does not accept {}; it always acts on the current chat as this chat's agent. Accepted arguments: {}",
        kind.name(),
        unknown.join(", "),
        allowed.join(", ")
    ))
}

fn optional_str<'a>(
    args: &'a HashMap<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            Ok((!value.is_empty()).then_some(value))
        }
        Some(_) => Err(format!("argument `{key}` must be a string")),
    }
}

fn optional_id(args: &HashMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match optional_str(args, key)? {
        Some(value) if value.chars().count() > MAX_ID_CHARS => Err(format!(
            "argument `{key}` is longer than {MAX_ID_CHARS} characters"
        )),
        Some(value) => Ok(Some(value.to_string())),
        None => Ok(None),
    }
}

fn required_id(args: &HashMap<String, Value>, key: &str) -> Result<String, String> {
    optional_id(args, key)?.ok_or_else(|| format!("argument `{key}` is required"))
}

fn optional_uint(args: &HashMap<String, Value>, key: &str) -> Result<Option<u64>, String> {
    let invalid = || format!("argument `{key}` must be a non-negative integer");
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(invalid),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => text.trim().parse::<u64>().map(Some).map_err(|_| invalid()),
        Some(_) => Err(invalid()),
    }
}

fn optional_bool(args: &HashMap<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::String(text)) => match text.trim() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            "" => Ok(None),
            _ => Err(format!("argument `{key}` must be a boolean")),
        },
        Some(_) => Err(format!("argument `{key}` must be a boolean")),
    }
}

fn optional_enum(
    args: &HashMap<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<String>, String> {
    match optional_str(args, key)? {
        Some(value) if allowed.contains(&value) => Ok(Some(value.to_string())),
        Some(value) => Err(format!(
            "argument `{key}` must be one of {}, not `{value}`",
            allowed.join(", ")
        )),
        None => Ok(None),
    }
}

/// A list of ids, given as an array or as a JSON-encoded array; duplicates collapse.
fn optional_id_list(
    args: &HashMap<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    let invalid = || format!("argument `{key}` must be a list of strings");
    let items = match args.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(text)) if text.trim().is_empty() => return Ok(None),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text.trim()) {
            Ok(Value::Array(items)) => items,
            _ => return Err(invalid()),
        },
        Some(_) => return Err(invalid()),
    };
    let mut ids: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(id) = item else {
            return Err(invalid());
        };
        let id = id.trim();
        if id.is_empty() {
            return Err(format!("argument `{key}` must not contain empty ids"));
        }
        if id.chars().count() > MAX_ID_CHARS {
            return Err(format!(
                "an id in `{key}` is longer than {MAX_ID_CHARS} characters"
            ));
        }
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
    Ok(Some(ids))
}

fn limit_arg(args: &HashMap<String, Value>) -> Result<usize, String> {
    match optional_uint(args, "limit")? {
        None => Ok(DEFAULT_LIMIT),
        Some(limit) if (1..=MAX_LIMIT as u64).contains(&limit) => Ok(limit as usize),
        Some(limit) => Err(format!(
            "argument `limit` must be between 1 and {MAX_LIMIT}, not {limit}"
        )),
    }
}

fn offset_arg(args: &HashMap<String, Value>) -> Result<usize, String> {
    Ok(optional_uint(args, "offset")?
        .map(|offset| usize::try_from(offset).unwrap_or(usize::MAX))
        .unwrap_or(0))
}

/// One emoji: no whitespace, no control characters and not plain ASCII text.
pub(crate) fn validate_emoji(emoji: &str) -> Result<String, String> {
    let emoji = emoji.trim();
    if emoji.is_empty() {
        return Err("argument `emoji` is required".to_string());
    }
    if emoji.chars().count() > MAX_EMOJI_CHARS {
        return Err(format!(
            "argument `emoji` is longer than {MAX_EMOJI_CHARS} characters"
        ));
    }
    if emoji.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("argument `emoji` must be one emoji without spaces".to_string());
    }
    if emoji.is_ascii() {
        return Err(format!(
            "argument `emoji` must be an emoji such as 👍, not `{emoji}`"
        ));
    }
    Ok(emoji.to_string())
}

fn reaction_args(args: &HashMap<String, Value>) -> Result<(String, String), String> {
    let message_id = required_id(args, "message_id")?;
    let emoji = match args.get("emoji") {
        Some(Value::String(emoji)) => validate_emoji(emoji)?,
        None | Some(Value::Null) => return Err("argument `emoji` is required".to_string()),
        Some(_) => return Err("argument `emoji` must be a string".to_string()),
    };
    Ok((message_id, emoji))
}

/// `list_threads` arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ThreadQuery {
    pub filter: String,
    pub message_id: Option<String>,
    pub since_ms: Option<u64>,
    pub offset: usize,
    pub limit: usize,
}

impl ThreadQuery {
    pub(crate) fn parse(args: &HashMap<String, Value>) -> Result<Self, String> {
        Ok(ThreadQuery {
            filter: optional_enum(args, "filter", THREAD_FILTERS)?
                .unwrap_or_else(|| "all".to_string()),
            message_id: optional_id(args, "message_id")?,
            since_ms: optional_uint(args, "since_ms")?,
            offset: offset_arg(args)?,
            limit: limit_arg(args)?,
        })
    }
}

/// `read_thread` arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReadQuery {
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
    pub offset: usize,
    pub limit: usize,
    pub tail: bool,
}

impl ReadQuery {
    pub(crate) fn parse(args: &HashMap<String, Value>) -> Result<Self, String> {
        let query = ReadQuery {
            thread_id: optional_id(args, "thread_id")?,
            message_id: optional_id(args, "message_id")?,
            offset: offset_arg(args)?,
            limit: limit_arg(args)?,
            tail: optional_bool(args, "tail")?.unwrap_or(false),
        };
        match (&query.thread_id, &query.message_id) {
            (Some(_), Some(_)) => Err("give either `thread_id` or `message_id`, not both".into()),
            (None, None) => {
                Err("give `thread_id` (from list_threads) or the thread's main `message_id`".into())
            }
            _ => Ok(query),
        }
    }
}

/// `list_decisions` arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecisionQuery {
    pub status: Option<String>,
    pub message_id: Option<String>,
    pub scope: Option<String>,
    pub preview: bool,
    pub offset: usize,
    pub limit: usize,
}

impl DecisionQuery {
    pub(crate) fn parse(args: &HashMap<String, Value>) -> Result<Self, String> {
        Ok(DecisionQuery {
            status: optional_enum(args, "status", DECISION_STATUS_FILTERS)?
                .filter(|status| status != "all"),
            message_id: optional_id(args, "message_id")?,
            scope: optional_enum(args, "scope", collaboration::workflow::SCOPES)?,
            preview: optional_bool(args, "preview")?.unwrap_or(false),
            offset: offset_arg(args)?,
            limit: limit_arg(args)?,
        })
    }
}

/// `propose_decision` arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Proposal {
    pub message_id: String,
    pub body: String,
    pub sources: Vec<String>,
    pub scope: String,
    pub supersedes: Option<String>,
}

impl Proposal {
    pub(crate) fn parse(args: &HashMap<String, Value>) -> Result<Self, String> {
        let message_id = required_id(args, "message_id")?;
        let body = match args.get("body") {
            Some(Value::String(body)) if !body.trim().is_empty() => body.trim().to_string(),
            Some(Value::String(_)) | None | Some(Value::Null) => {
                return Err("argument `body` is required".into())
            }
            Some(_) => return Err("argument `body` must be a string".into()),
        };
        let max_body = collaboration::workflow::MAX_BODY_CHARS;
        if body.chars().count() > max_body {
            return Err(format!(
                "argument `body` is longer than {max_body} characters"
            ));
        }
        let mut sources = optional_id_list(args, "sources")?.unwrap_or_default();
        if sources.is_empty() {
            sources.push(message_id.clone());
        }
        let max_sources = collaboration::workflow::MAX_SOURCES;
        if sources.len() > max_sources {
            return Err(format!("a decision can cite at most {max_sources} sources"));
        }
        Ok(Proposal {
            message_id,
            body,
            sources,
            scope: optional_enum(args, "scope", collaboration::workflow::SCOPES)?
                .unwrap_or_else(|| "thread".to_string()),
            supersedes: optional_id(args, "supersedes")?,
        })
    }

    /// The store command proposing this decision under `request_id`.
    pub(crate) fn command(&self, request_id: &str) -> Value {
        let mut command = json!({
            "type": collaboration::commands::PROPOSE,
            "request_id": request_id,
            "message_id": self.message_id,
            "body": self.body,
            "sources": self.sources,
            "scope": self.scope,
        });
        if let Some(supersedes) = &self.supersedes {
            command["supersedes"] = json!(supersedes);
        }
        command
    }
}

// ---------------------------------------------------------------------------------------------
// Outputs

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ActorOutput {
    pub id: String,
    pub name: String,
    // `user` or `agent`.
    pub kind: String,
}

impl From<&Actor> for ActorOutput {
    fn from(actor: &Actor) -> Self {
        ActorOutput {
            id: actor.id.clone(),
            name: display_name(actor).to_string(),
            kind: actor.kind.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct AnchorOutput {
    pub kind: String,
    pub resource: String,
    pub revision: String,
    pub selection: String,
    pub selection_truncated: bool,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct RunSummary {
    pub run_id: String,
    pub status: String,
    pub mode: String,
    pub turns: u32,
    pub turn_cap: u32,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ThreadSummary {
    pub thread_id: String,
    pub message_id: String,
    pub anchor: Option<AnchorOutput>,
    pub replies: u64,
    pub unread: u64,
    pub following: bool,
    pub last_activity_ms: u64,
    pub last_author: Option<ActorOutput>,
    pub participants: Vec<String>,
    pub runs: Vec<RunSummary>,
    pub decisions: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ListThreadsOutput {
    pub chat_id: String,
    pub revision: u64,
    pub total: u64,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub threads: Vec<ThreadSummary>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ReactionGroup {
    pub emoji: String,
    pub count: u64,
    // Whether this chat's agent reacted with it.
    pub mine: bool,
    pub actors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ReplyOutput {
    pub id: String,
    pub author: ActorOutput,
    pub created_at_ms: u64,
    pub body: String,
    pub body_truncated: bool,
    pub mentions: Vec<String>,
    pub ask: bool,
    pub run_id: Option<String>,
    pub reactions: Vec<ReactionGroup>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct RunDetail {
    pub run_id: String,
    pub status: String,
    pub mode: String,
    pub models: Vec<String>,
    pub turns: u32,
    pub turn_cap: u32,
    pub detail: Option<String>,
    pub waiting_for_approval: bool,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct DecisionRef {
    pub decision_id: String,
    pub status: String,
    pub scope: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ReadThreadOutput {
    pub chat_id: String,
    pub revision: u64,
    pub thread_id: String,
    pub message_id: String,
    pub anchor: Option<AnchorOutput>,
    pub total_replies: u64,
    pub offset: u64,
    pub next_offset: Option<u64>,
    // The page ended early or a body was clipped to stay within the output budget.
    pub truncated: bool,
    pub replies: Vec<ReplyOutput>,
    pub message_reactions: Vec<ReactionGroup>,
    pub runs: Vec<RunDetail>,
    pub decisions: Vec<DecisionRef>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ReactionOutput {
    pub chat_id: String,
    pub revision: u64,
    pub message_id: String,
    pub emoji: String,
    // Whether this chat's agent has the reaction now.
    pub reacted: bool,
    // Whether this call changed it.
    pub changed: bool,
    // Reactions with this emoji on the message, from everyone.
    pub count: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct DecisionSummary {
    pub decision_id: String,
    pub message_id: String,
    pub status: String,
    pub scope: String,
    pub author: ActorOutput,
    pub created_at_ms: u64,
    pub sources: u64,
    pub supersedes: Option<String>,
    // Only with `preview`.
    pub preview: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ListDecisionsOutput {
    pub chat_id: String,
    pub revision: u64,
    pub total: u64,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub decisions: Vec<DecisionSummary>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct SourceRef {
    pub id: String,
    // `message`, `reply`, `decision` or `unknown`.
    pub kind: String,
    pub thread_id: Option<String>,
    pub author: Option<ActorOutput>,
    pub created_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct DecisionDetail {
    pub decision_id: String,
    pub message_id: String,
    pub body: String,
    pub author: ActorOutput,
    pub status: String,
    pub scope: String,
    pub created_at_ms: u64,
    pub supersedes: Option<String>,
    pub superseded_by: Vec<String>,
    pub sources: Vec<SourceRef>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ReadDecisionOutput {
    pub chat_id: String,
    pub revision: u64,
    pub decision: DecisionDetail,
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ProposeDecisionOutput {
    pub chat_id: String,
    pub revision: u64,
    pub decision_id: String,
    pub status: String,
    pub scope: String,
    pub message_id: String,
    pub sources: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Views over a snapshot

fn display_name(actor: &Actor) -> &str {
    if actor.name.trim().is_empty() {
        &actor.id
    } else {
        actor.name.trim()
    }
}

fn same_actor(left: &Actor, right: &Actor) -> bool {
    left.id == right.id && left.kind == right.kind
}

/// At most `max` characters, with an ellipsis when cut.
fn clip(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_string(), false);
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    (cut, true)
}

fn anchor_output(anchor: &Option<Anchor>, selection_chars: usize) -> Option<AnchorOutput> {
    anchor.as_ref().map(|anchor| {
        let (selection, selection_truncated) = clip(&anchor.selection, selection_chars);
        AnchorOutput {
            kind: anchor.kind.clone(),
            resource: anchor.resource.clone(),
            revision: anchor.revision.clone(),
            selection,
            selection_truncated,
        }
    })
}

fn last_activity_ms(thread: &Thread) -> u64 {
    thread
        .replies
        .iter()
        .map(|reply| reply.created_at_ms)
        .max()
        .unwrap_or(0)
}

fn last_reply(thread: &Thread) -> Option<&Reply> {
    thread
        .replies
        .iter()
        .enumerate()
        .max_by_key(|(index, reply)| (reply.created_at_ms, *index))
        .map(|(_, reply)| reply)
}

fn thread_runs<'a>(snapshot: &'a Snapshot, thread: &'a Thread) -> impl Iterator<Item = &'a Run> {
    snapshot
        .runs
        .iter()
        .filter(move |run| run.thread_id == thread.id)
}

fn run_active(run: &Run) -> bool {
    run.status == collaboration::RUN_RUNNING || run.status == collaboration::RUN_WAITING
}

fn thread_decisions<'a>(
    snapshot: &'a Snapshot,
    thread: &'a Thread,
) -> impl Iterator<Item = &'a Decision> {
    snapshot
        .decisions
        .iter()
        .filter(move |decision| decision.message_id == thread.message_id)
}

/// `[start, end)` of one page and the offset of the next page, if any.
fn page_bounds(total: usize, offset: usize, limit: usize) -> (usize, usize, Option<u64>) {
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    (start, end, (end < total).then_some(end as u64))
}

fn participants(thread: &Thread) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for reply in &thread.replies {
        if names.len() >= MAX_PARTICIPANTS {
            break;
        }
        let name = display_name(&reply.author);
        if !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

pub(crate) fn list_threads_view(snapshot: &Snapshot, query: &ThreadQuery) -> ListThreadsOutput {
    let mut threads: Vec<&Thread> = snapshot
        .threads
        .iter()
        .filter(|thread| {
            let message_matches = query
                .message_id
                .as_ref()
                .map_or(true, |message_id| &thread.message_id == message_id);
            let recent = query
                .since_ms
                .map_or(true, |since| last_activity_ms(thread) > since);
            let selected = match query.filter.as_str() {
                "unread" => thread.unread > 0,
                "following" => thread.following,
                "active" => thread_runs(snapshot, thread).any(run_active),
                _ => true,
            };
            message_matches && recent && selected
        })
        .collect();
    threads.sort_by(|left, right| {
        last_activity_ms(right)
            .cmp(&last_activity_ms(left))
            .then_with(|| left.id.cmp(&right.id))
    });
    let (start, end, next_offset) = page_bounds(threads.len(), query.offset, query.limit);
    let summaries = threads[start..end]
        .iter()
        .map(|thread| ThreadSummary {
            thread_id: thread.id.clone(),
            message_id: thread.message_id.clone(),
            anchor: anchor_output(&thread.anchor, LIST_SELECTION_CHARS),
            replies: thread.replies.len() as u64,
            unread: thread.unread,
            following: thread.following,
            last_activity_ms: last_activity_ms(thread),
            last_author: last_reply(thread).map(|reply| ActorOutput::from(&reply.author)),
            participants: participants(thread),
            runs: thread_runs(snapshot, thread)
                .map(|run| RunSummary {
                    run_id: run.id.clone(),
                    status: run.status.clone(),
                    mode: run.mode.clone(),
                    turns: run.turns,
                    turn_cap: run.turn_cap,
                })
                .collect(),
            decisions: thread_decisions(snapshot, thread).count() as u64,
        })
        .collect();
    ListThreadsOutput {
        chat_id: snapshot.chat_id.clone(),
        revision: snapshot.revision,
        total: threads.len() as u64,
        offset: start as u64,
        next_offset,
        threads: summaries,
    }
}

/// Reactions on one target grouped by emoji, in first-reaction order.
fn reaction_groups(reactions: &[Reaction], target: &str, me: &Actor) -> Vec<ReactionGroup> {
    let mut groups: Vec<ReactionGroup> = Vec::new();
    for reaction in reactions
        .iter()
        .filter(|reaction| reaction.message_id == target)
    {
        let index = match groups
            .iter()
            .position(|group| group.emoji == reaction.emoji)
        {
            Some(index) => index,
            None => {
                groups.push(ReactionGroup {
                    emoji: reaction.emoji.clone(),
                    count: 0,
                    mine: false,
                    actors: Vec::new(),
                });
                groups.len() - 1
            }
        };
        let group = &mut groups[index];
        group.count += 1;
        group.mine |= same_actor(&reaction.actor, me);
        if group.actors.len() < MAX_REACTION_ACTORS {
            group.actors.push(display_name(&reaction.actor).to_string());
        }
    }
    groups
}

fn find_thread<'a>(snapshot: &'a Snapshot, query: &ReadQuery) -> Result<&'a Thread, String> {
    if let Some(thread_id) = &query.thread_id {
        return snapshot.thread(thread_id).ok_or_else(|| {
            format!("this chat has no thread `{thread_id}`; call list_threads for thread ids")
        });
    }
    let message_id = query.message_id.as_deref().unwrap_or_default();
    snapshot.thread_for_message(message_id).ok_or_else(|| {
        let is_reply = snapshot
            .threads
            .iter()
            .any(|thread| thread.replies.iter().any(|reply| reply.id == message_id));
        if is_reply {
            format!("`{message_id}` is a thread reply, not a main message; pass its thread_id")
        } else {
            format!("message `{message_id}` of this chat has no thread")
        }
    })
}

fn reply_output(snapshot: &Snapshot, me: &Actor, reply: &Reply) -> ReplyOutput {
    let (body, body_truncated) = clip(&reply.body, MAX_REPLY_BODY_CHARS);
    ReplyOutput {
        id: reply.id.clone(),
        author: ActorOutput::from(&reply.author),
        created_at_ms: reply.created_at_ms,
        body,
        body_truncated,
        mentions: reply.mentions.clone(),
        ask: reply.ask.unwrap_or(false),
        run_id: reply.run_id.clone(),
        reactions: reaction_groups(&snapshot.reactions, &reply.id, me),
    }
}

fn run_detail(run: &Run) -> RunDetail {
    RunDetail {
        run_id: run.id.clone(),
        status: run.status.clone(),
        mode: run.mode.clone(),
        models: run.models.clone(),
        turns: run.turns,
        turn_cap: run.turn_cap,
        detail: run
            .detail
            .as_deref()
            .map(|detail| clip(detail, MAX_DETAIL_CHARS).0),
        waiting_for_approval: run.approval.is_some(),
    }
}

pub(crate) fn read_thread_view(
    snapshot: &Snapshot,
    me: &Actor,
    query: &ReadQuery,
) -> Result<ReadThreadOutput, String> {
    let thread = find_thread(snapshot, query)?;
    let total = thread.replies.len();
    let skip = query.offset.min(total);
    // The requested page, before the output budget applies.
    let (first, last) = if query.tail {
        let end = total - skip;
        (end.saturating_sub(query.limit), end)
    } else {
        (skip, skip.saturating_add(query.limit).min(total))
    };
    // Whole replies within the page budget: the oldest are kept first when reading forward, the
    // newest with `tail`. The first kept reply always fits; its body is clipped already.
    let candidates: Vec<usize> = if query.tail {
        (first..last).rev().collect()
    } else {
        (first..last).collect()
    };
    let mut kept: Vec<(usize, ReplyOutput)> = Vec::new();
    let mut budget = MAX_PAGE_BODY_CHARS;
    let mut ended_early = false;
    for index in candidates {
        let reply = reply_output(snapshot, me, &thread.replies[index]);
        let cost = reply.body.chars().count();
        if !kept.is_empty() && cost > budget {
            ended_early = true;
            break;
        }
        budget = budget.saturating_sub(cost);
        kept.push((index, reply));
    }
    kept.sort_by_key(|(index, _)| *index);
    let next_offset = match (kept.first(), kept.last()) {
        (Some((lowest, _)), Some((highest, _))) => {
            if query.tail {
                (*lowest > 0).then(|| (total - lowest) as u64)
            } else {
                (highest + 1 < total).then(|| (highest + 1) as u64)
            }
        }
        _ => None,
    };
    let truncated = ended_early || kept.iter().any(|(_, reply)| reply.body_truncated);
    Ok(ReadThreadOutput {
        chat_id: snapshot.chat_id.clone(),
        revision: snapshot.revision,
        thread_id: thread.id.clone(),
        message_id: thread.message_id.clone(),
        anchor: anchor_output(&thread.anchor, READ_SELECTION_CHARS),
        total_replies: total as u64,
        offset: skip as u64,
        next_offset,
        truncated,
        replies: kept.into_iter().map(|(_, reply)| reply).collect(),
        message_reactions: reaction_groups(&snapshot.reactions, &thread.message_id, me),
        runs: thread_runs(snapshot, thread).map(run_detail).collect(),
        decisions: thread_decisions(snapshot, thread)
            .map(|decision| DecisionRef {
                decision_id: decision.id.clone(),
                status: decision.status.clone(),
                scope: decision.scope.clone(),
            })
            .collect(),
    })
}

pub(crate) fn has_reaction(snapshot: &Snapshot, me: &Actor, message_id: &str, emoji: &str) -> bool {
    snapshot.reactions.iter().any(|reaction| {
        reaction.message_id == message_id
            && reaction.emoji == emoji
            && same_actor(&reaction.actor, me)
    })
}

/// The outcome of a reaction change, checked against the snapshot the store returned.
pub(crate) fn reaction_view(
    after: &Snapshot,
    me: &Actor,
    message_id: &str,
    emoji: &str,
    add: bool,
    had: bool,
) -> Result<ReactionOutput, String> {
    let reacted = has_reaction(after, me, message_id, emoji);
    if reacted != add {
        let state = if reacted { "present" } else { "absent" };
        return Err(format!(
            "the collaboration store accepted the change, but your {emoji} on `{message_id}` is still {state}"
        ));
    }
    let count = after
        .reactions
        .iter()
        .filter(|reaction| reaction.message_id == message_id && reaction.emoji == emoji)
        .count();
    Ok(ReactionOutput {
        chat_id: after.chat_id.clone(),
        revision: after.revision,
        message_id: message_id.to_string(),
        emoji: emoji.to_string(),
        reacted,
        changed: had != reacted,
        count: count as u64,
    })
}

fn newest_first<'a>(decisions: impl Iterator<Item = &'a Decision>) -> Vec<&'a Decision> {
    let mut decisions: Vec<(usize, &Decision)> = decisions.enumerate().collect();
    decisions.sort_by(|(left_index, left), (right_index, right)| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| right_index.cmp(left_index))
    });
    decisions
        .into_iter()
        .map(|(_, decision)| decision)
        .collect()
}

fn preview(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(&collapsed, PREVIEW_CHARS).0
}

pub(crate) fn list_decisions_view(
    snapshot: &Snapshot,
    query: &DecisionQuery,
) -> ListDecisionsOutput {
    let decisions = newest_first(snapshot.decisions.iter().filter(|decision| {
        let status = query
            .status
            .as_ref()
            .map_or(true, |status| &decision.status == status);
        let message = query
            .message_id
            .as_ref()
            .map_or(true, |message_id| &decision.message_id == message_id);
        let scope = query
            .scope
            .as_ref()
            .map_or(true, |scope| &decision.scope == scope);
        status && message && scope
    }));
    let (start, end, next_offset) = page_bounds(decisions.len(), query.offset, query.limit);
    ListDecisionsOutput {
        chat_id: snapshot.chat_id.clone(),
        revision: snapshot.revision,
        total: decisions.len() as u64,
        offset: start as u64,
        next_offset,
        decisions: decisions[start..end]
            .iter()
            .map(|decision| DecisionSummary {
                decision_id: decision.id.clone(),
                message_id: decision.message_id.clone(),
                status: decision.status.clone(),
                scope: decision.scope.clone(),
                author: ActorOutput::from(&decision.author),
                created_at_ms: decision.created_at_ms,
                sources: decision.sources.len() as u64,
                supersedes: decision.supersedes.clone(),
                preview: query.preview.then(|| preview(&decision.body)),
            })
            .collect(),
    }
}

/// What a cited id names in this chat. Bodies are not copied; `read_thread` reads them.
fn source_ref(snapshot: &Snapshot, id: &str) -> SourceRef {
    if let Some(decision) = snapshot.decisions.iter().find(|decision| decision.id == id) {
        return SourceRef {
            id: id.to_string(),
            kind: "decision".to_string(),
            thread_id: snapshot
                .thread_for_message(&decision.message_id)
                .map(|thread| thread.id.clone()),
            author: Some(ActorOutput::from(&decision.author)),
            created_at_ms: Some(decision.created_at_ms),
        };
    }
    for thread in &snapshot.threads {
        if let Some(reply) = thread.replies.iter().find(|reply| reply.id == id) {
            return SourceRef {
                id: id.to_string(),
                kind: "reply".to_string(),
                thread_id: Some(thread.id.clone()),
                author: Some(ActorOutput::from(&reply.author)),
                created_at_ms: Some(reply.created_at_ms),
            };
        }
    }
    let thread = snapshot.thread_for_message(id);
    let anchors_a_decision = snapshot
        .decisions
        .iter()
        .any(|decision| decision.message_id == id);
    let kind = if thread.is_some() || anchors_a_decision {
        "message"
    } else {
        "unknown"
    };
    SourceRef {
        id: id.to_string(),
        kind: kind.to_string(),
        thread_id: thread.map(|thread| thread.id.clone()),
        author: None,
        created_at_ms: None,
    }
}

pub(crate) fn read_decision_view(
    snapshot: &Snapshot,
    decision_id: &str,
) -> Result<ReadDecisionOutput, String> {
    let decision = snapshot
        .decisions
        .iter()
        .find(|decision| decision.id == decision_id)
        .ok_or_else(|| {
            format!(
                "this chat has no decision `{decision_id}`; call list_decisions for decision ids"
            )
        })?;
    Ok(ReadDecisionOutput {
        chat_id: snapshot.chat_id.clone(),
        revision: snapshot.revision,
        decision: DecisionDetail {
            decision_id: decision.id.clone(),
            message_id: decision.message_id.clone(),
            body: decision.body.clone(),
            author: ActorOutput::from(&decision.author),
            status: decision.status.clone(),
            scope: decision.scope.clone(),
            created_at_ms: decision.created_at_ms,
            supersedes: decision.supersedes.clone(),
            superseded_by: snapshot
                .decisions
                .iter()
                .filter(|other| other.supersedes.as_deref() == Some(decision_id))
                .map(|other| other.id.clone())
                .collect(),
            sources: decision
                .sources
                .iter()
                .map(|source| source_ref(snapshot, source))
                .collect(),
        },
    })
}

/// The decision a proposal created (or, for a replayed call, created before).
pub(crate) fn proposed_decision_view(
    after: &Snapshot,
    me: &Actor,
    proposal: &Proposal,
) -> Result<ProposeDecisionOutput, String> {
    let decision = after
        .decisions
        .iter()
        .rev()
        .find(|decision| {
            same_actor(&decision.author, me)
                && decision.message_id == proposal.message_id
                && decision.body == proposal.body
                && decision.supersedes == proposal.supersedes
        })
        .ok_or_else(|| {
            "the collaboration store accepted the proposal, but it is missing from the chat's decisions"
                .to_string()
        })?;
    Ok(ProposeDecisionOutput {
        chat_id: after.chat_id.clone(),
        revision: after.revision,
        decision_id: decision.id.clone(),
        status: decision.status.clone(),
        scope: decision.scope.clone(),
        message_id: decision.message_id.clone(),
        sources: decision.sources.clone(),
    })
}

#[cfg(test)]
#[path = "tool_collaboration_tests.rs"]
mod tests;
