//! Immutable thread anchors in the main chat history.
//!
//! A main message that carries a collaboration thread (any persisted contribution: reply, ask,
//! decision, question or assignment) is locked. No in-place edit, delete, retry or rewind from an
//! earlier message, regenerate truncation or `chat.patch` may change or erase it; the refusal
//! names the locked message and offers "Branch from here" instead, which copies history into a
//! new chat and stays available. Non-destructive operations (append, regenerate at the tail,
//! restore-by-append, branching) are untouched.
//!
//! # Serialization
//!
//! [`guard`] is one async mutex per chat, shared by the collaboration store (first contribution
//! on a message) and every destructive history path. Whoever holds it sees a stable answer to
//! "is this message locked?":
//!
//! * the store, holding the guard, calls [`validate_anchor`] before committing the first
//!   contribution on a message; an edit that already removed the message makes the reply stale;
//! * a destructive path, holding the guard, reads the locked set ([`EditLock::acquire`]) and
//!   checks the complete affected range before any state changes; a committed thread makes the
//!   edit fail with [`LOCKED_CODE`].
//!
//! Lock order: the guard is outermost. A holder may then take the chat session lock briefly and,
//! separately, read the store. Nobody acquires the guard while holding a session lock or a store
//! lock, the guard is not reentrant, and it is never held across generation, child dispatch or
//! network calls.
//!
//! # Other engine processes
//!
//! The guard is per process. The workspace lease (`host::lock`) normally keeps a second engine
//! off a workspace, so one process owns every live copy of its chats and nothing more is needed.
//! When `--allow-shared-workspace` lets another engine hold a live copy of the same chat,
//! [`validate_anchor`] rewrites the unchanged history under the guard before the first
//! contribution commits: that moves the trajectory file pin, so the other engine's later save of
//! an older copy fails with `SourceConflict` instead of erasing the anchor, and if the other engine
//! saved first, this rewrite fails the same way and the contribution is refused as stale. What
//! stays open is the other engine reloading the file after that rewrite and saving a destructive
//! edit before the store commits; the shared-workspace mode already warns that both engines write
//! the same state.
//!
//! # Drafts racing in-place edits
//!
//! An in-place edit keeps the message id, so an id check alone cannot tell that the message a
//! reply was drafted against has changed. Clients send the history revision they rendered;
//! [`validate_anchor_revision`] refuses the first contribution only when the anchor row itself
//! was rewritten since that revision, not for appends or changes elsewhere.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use refact_chat_api::ChatCommand;
use refact_chat_history::history_patch::{
    plan_history_patch, FrozenSystem, PatchEnv, PatchOp, PatchOutcome,
};
use tokio::sync::{Mutex as AMutex, OwnedMutexGuard};

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::types::ThreadParams;

/// `code` of a refused destructive history change.
pub const LOCKED_CODE: &str = "message_locked";
/// `code` of a first contribution whose message is no longer in the history.
pub const STALE_ANCHOR_CODE: &str = "stale_anchor";
/// `code` of a first contribution on a message that can never start a discussion.
pub const INVALID_ANCHOR_CODE: &str = "invalid_anchor";
/// `code` of a first contribution that could not be made durable yet; retrying may succeed.
pub const ANCHOR_UNAVAILABLE_CODE: &str = "anchor_unavailable";
/// The command a client can offer instead of a refused rewrite.
pub const BRANCH_ALTERNATIVE: &str = "branch_from_chat";

/// How long a first contribution waits for its message to be saved.
const ANCHOR_SAVE_TIMEOUT: Duration = Duration::from_secs(5);

static GUARDS: LazyLock<Mutex<HashMap<String, Arc<AMutex<()>>>>> = LazyLock::new(Default::default);

/// The per-chat history mutation guard (see the module docs for the lock order).
pub async fn guard(chat_id: &str) -> OwnedMutexGuard<()> {
    let lock = {
        let mut guards = GUARDS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // An entry nobody holds or waits for has a single reference: drop it so the map only
        // keeps chats with a guard in use.
        guards.retain(|id, lock| id == chat_id || Arc::strong_count(lock) > 1);
        guards.entry(chat_id.to_owned()).or_default().clone()
    };
    lock.lock_owned().await
}

/// Why a message cannot start a discussion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnchorError {
    /// The message is not in the chat's current history: it was edited, removed or rewound away
    /// (or never committed). The client keeps the draft and reloads.
    Stale(String),
    /// The message can never start a discussion (wrong role, no saved content, unsaved chat).
    Invalid(String),
    /// The message is still streaming or could not be saved in time; retrying may succeed.
    Unavailable(String),
}

impl AnchorError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Stale(_) => STALE_ANCHOR_CODE,
            Self::Invalid(_) => INVALID_ANCHOR_CODE,
            Self::Unavailable(_) => ANCHOR_UNAVAILABLE_CODE,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Stale(message) | Self::Invalid(message) | Self::Unavailable(message) => message,
        }
    }

    /// The HTTP status a collaboration route answers with.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Stale(_) => 409,
            Self::Invalid(_) => 400,
            Self::Unavailable(_) => 503,
        }
    }

    pub fn is_stale(&self) -> bool {
        matches!(self, Self::Stale(_))
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "error": self.message(), "code": self.code() })
    }
}

impl std::fmt::Display for AnchorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for AnchorError {}

impl AnchorError {
    /// `"<code>: <message>"`, the string the store returns, so the HTTP layer can recover the
    /// kind with [`AnchorError::from_wire`].
    pub fn to_wire(&self) -> String {
        format!("{}: {}", self.code(), self.message())
    }

    /// Parses [`AnchorError::to_wire`]; `None` for any other error string.
    pub fn from_wire(error: &str) -> Option<Self> {
        let (code, message) = error.split_once(": ")?;
        let message = message.to_owned();
        match code {
            STALE_ANCHOR_CODE => Some(Self::Stale(message)),
            INVALID_ANCHOR_CODE => Some(Self::Invalid(message)),
            ANCHOR_UNAVAILABLE_CODE => Some(Self::Unavailable(message)),
            _ => None,
        }
    }
}

impl From<AnchorError> for String {
    fn from(error: AnchorError) -> Self {
        error.to_wire()
    }
}

/// Checks that `message_id` names a complete stored row that may start a discussion: a user or
/// assistant message of the history itself, not the streaming draft and not a UI-only row.
pub fn check_anchor_row(
    messages: &[ChatMessage],
    draft_id: Option<&str>,
    message_id: &str,
) -> Result<(), AnchorError> {
    if message_id.trim().is_empty() {
        return Err(AnchorError::Invalid(
            "A discussion must name the message it starts from.".into(),
        ));
    }
    let Some(row) = messages
        .iter()
        .rev()
        .find(|row| row.message_id == message_id)
    else {
        if draft_id == Some(message_id) {
            return Err(AnchorError::Unavailable(
                "This message is still being written; start the discussion once it is complete."
                    .into(),
            ));
        }
        return Err(AnchorError::Stale(format!(
            "Message {message_id} is no longer in this chat's history (it was edited, removed or \
             rewound). Your draft was kept; reload the chat and start the discussion on a current \
             message."
        )));
    };
    if !matches!(row.role.as_str(), "user" | "assistant") {
        return Err(AnchorError::Invalid(format!(
            "Only user and assistant messages can start a discussion, not {} messages.",
            row.role
        )));
    }
    if refact_core::chat_types::is_never_model_visible(row) {
        return Err(AnchorError::Invalid(
            "This message is a display-only notice, not part of the conversation.".into(),
        ));
    }
    if !crate::chat::trajectories::retain_in_snapshot(row) {
        return Err(AnchorError::Invalid(
            "This assistant message has no saved content to discuss.".into(),
        ));
    }
    Ok(())
}

/// Confirms, while the caller holds [`guard`] for `chat_id`, that `message_id` may anchor a new
/// discussion and that the history holding it is durably saved. Call it only before committing
/// the first contribution on a message (reactions do not lock and never call it); commit nothing
/// on error. Opening the chat from its trajectory and, in shared-workspace mode, rewriting the
/// unchanged history to move the file pin are its only side effects.
pub async fn validate_anchor(
    app: &AppState,
    chat_id: &str,
    message_id: &str,
) -> Result<(), AnchorError> {
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};

    if message_id.trim().is_empty() {
        return check_anchor_row(&[], None, message_id);
    }
    // Without the workspace lease another engine may hold a live copy of this chat.
    let shared = app.gcx.cmdline.allow_shared_workspace;
    let session_arc = open_session(app, chat_id).await?;
    {
        let session = session_arc.lock().await;
        check_live_anchor(&session, message_id)?;
        if !shared && crate::chat::trajectories::live_trajectory_is_saved(&session) {
            return Ok(());
        }
    }
    crate::chat::trajectories::bind_live_writer(app, &session_arc)
        .await
        .map_err(|error| {
            AnchorError::Unavailable(format!("The chat could not be saved: {error}"))
        })?;
    let (target, mut status) = {
        let mut session = session_arc.lock().await;
        check_live_anchor(&session, message_id)?;
        let status = match session.persistence_source.as_ref() {
            Some(source) => source.subscribe(),
            None => {
                return Err(AnchorError::Invalid(
                    "This chat's history is not saved, so its messages cannot start a \
                     discussion."
                        .into(),
                ))
            }
        };
        if shared {
            session.republish_history_for_anchor();
        } else if crate::chat::trajectories::live_trajectory_is_saved(&session) {
            return Ok(());
        }
        (session.trajectory_version, status)
    };
    let saved = tokio::time::timeout(
        ANCHOR_SAVE_TIMEOUT,
        status.wait_for(|state| {
            state.saved_version.is_some_and(|saved| saved >= target)
                || state.state
                    == ChatPersistenceState::Failed {
                        reason: ChatPersistenceFailure::SourceConflict,
                    }
        }),
    )
    .await;
    match saved {
        Ok(Ok(state)) if state.saved_version.is_some_and(|saved| saved >= target) => Ok(()),
        Ok(Ok(_)) => Err(AnchorError::Stale(
            "This chat was changed by another engine before the message could be pinned. Your \
             draft was kept; reload the chat and try again."
                .into(),
        )),
        Ok(Err(_)) | Err(_) => Err(AnchorError::Unavailable(
            "The chat could not be saved in time to pin this message; try again.".into(),
        )),
    }
}

/// Read-only check that `message_id` is a complete user or assistant row of the chat's current
/// history: for contributions that do not lock the message, such as reactions. Never saves or
/// moves the trajectory pin and needs no [`guard`].
pub async fn check_anchor(
    app: &AppState,
    chat_id: &str,
    message_id: &str,
) -> Result<(), AnchorError> {
    if message_id.trim().is_empty() {
        return check_anchor_row(&[], None, message_id);
    }
    let session_arc = open_session(app, chat_id).await?;
    let session = session_arc.lock().await;
    check_live_anchor(&session, message_id)
}

async fn open_session(
    app: &AppState,
    chat_id: &str,
) -> Result<Arc<AMutex<crate::chat::types::ChatSession>>, AnchorError> {
    let sessions = app.chat.sessions.clone();
    crate::chat::get_or_create_session_with_trajectory(app.clone(), &sessions, chat_id)
        .await
        .map_err(|error| AnchorError::Unavailable(format!("The chat could not be opened: {error}")))
}

/// Strict revision check: refuses a first contribution when the client rendered any other
/// history revision than the current one. Appends keep the revision; turn-context inserts,
/// compaction and every in-place change move it. Prefer [`validate_anchor_revision`]. An empty
/// `expected` (tools, no live UI) passes. Errors start with `"conflict: "`.
pub async fn validate_revision(
    app: &AppState,
    chat_id: &str,
    expected: &str,
) -> Result<(), String> {
    if expected.is_empty() {
        return Ok(());
    }
    let session_arc = open_session(app, chat_id).await.map_err(String::from)?;
    let current = session_arc.lock().await.ui_history_revision.clone();
    if current == expected {
        return Ok(());
    }
    Err(format!(
        "{CONFLICT_PREFIX}This chat's history was rewritten after you started this reply. Review \
         the message again before posting; your draft was kept."
    ))
}

/// Refuses a first contribution on `message_id` when that row was rewritten in place after the
/// client rendered history revision `expected` (an edit keeps the id), or when that revision is
/// unknown or older than the kept log. Appends, inserts, removals and edits of other rows pass;
/// removal of the anchor itself is [`validate_anchor`]'s stale error. Call under [`guard`]. An
/// empty `expected` (tools, no live UI) passes. Errors start with `"conflict: "`.
pub async fn validate_anchor_revision(
    app: &AppState,
    chat_id: &str,
    message_id: &str,
    expected: &str,
) -> Result<(), String> {
    if expected.is_empty() {
        return Ok(());
    }
    let session_arc = open_session(app, chat_id).await.map_err(String::from)?;
    let current = session_arc.lock().await.ui_history_revision.clone();
    anchor_revision_conflict(chat_id, message_id, expected, &current)
}

fn anchor_revision_conflict(
    chat_id: &str,
    message_id: &str,
    expected: &str,
    current: &str,
) -> Result<(), String> {
    if expected == current {
        return Ok(());
    }
    match rewrites_since(chat_id, expected, current) {
        Some(rewrites) if rewrites.iter().all(|rewrite| !rewrite.touches(message_id)) => Ok(()),
        Some(_) => Err(format!(
            "{CONFLICT_PREFIX}Message {message_id} changed after you started this reply. Review \
             it again before posting; your draft was kept."
        )),
        None => Err(format!(
            "{CONFLICT_PREFIX}This chat's history was rewritten after you started this reply and \
             the change to message {message_id} cannot be ruled out. Review it again before \
             posting; your draft was kept."
        )),
    }
}

/// Prefix of every revision conflict.
pub const CONFLICT_PREFIX: &str = "conflict: ";

/// What one structural history change (a new history revision) rewrote in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rewrite {
    /// Only inserts, appends, removals or truncations: every kept row is unchanged.
    Kept,
    /// These rows were rewritten in place; their ids were kept.
    Rows(Vec<String>),
    /// Unknown scope: any row may have changed.
    All,
}

impl Rewrite {
    fn touches(&self, message_id: &str) -> bool {
        match self {
            Self::Kept => false,
            Self::Rows(ids) => ids.iter().any(|id| id == message_id),
            Self::All => true,
        }
    }
}

/// Revisions kept per chat, and chats kept.
const REWRITE_LOG_LEN: usize = 32;
const REWRITE_LOG_CHATS: usize = 1024;

#[derive(Default)]
struct RewriteLog {
    /// Chat ids, least recently changed first.
    order: VecDeque<String>,
    /// Per chat: `(revision before, revision after, what changed)`, oldest first.
    chats: HashMap<String, VecDeque<(String, String, Rewrite)>>,
}

static REWRITES: LazyLock<Mutex<RewriteLog>> = LazyLock::new(Default::default);

/// Records that `chat_id`'s history moved from revision `before` to `after` by `rewrite`. The
/// session calls it whenever it replaces its UI history revision; in memory only.
pub(crate) fn note_rewrite(chat_id: &str, before: &str, after: &str, rewrite: Rewrite) {
    let mut log = REWRITES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(position) = log.order.iter().position(|id| id == chat_id) {
        log.order.remove(position);
    }
    log.order.push_back(chat_id.to_owned());
    while log.order.len() > REWRITE_LOG_CHATS {
        if let Some(oldest) = log.order.pop_front() {
            log.chats.remove(&oldest);
        }
    }
    let entries = log.chats.entry(chat_id.to_owned()).or_default();
    entries.push_back((before.to_owned(), after.to_owned(), rewrite));
    while entries.len() > REWRITE_LOG_LEN {
        entries.pop_front();
    }
}

/// The rewrites leading from revision `expected` to `current`, or `None` when the kept log does
/// not connect them (an older, unknown or other-session revision).
fn rewrites_since(chat_id: &str, expected: &str, current: &str) -> Option<Vec<Rewrite>> {
    let log = REWRITES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entries = log.chats.get(chat_id)?;
    let start = entries
        .iter()
        .rposition(|(before, _, _)| before == expected)?;
    let mut at = expected;
    let mut rewrites = Vec::new();
    for (before, after, rewrite) in entries.iter().skip(start) {
        if before != at {
            return None;
        }
        rewrites.push(rewrite.clone());
        at = after.as_str();
    }
    (at == current).then_some(rewrites)
}

fn check_live_anchor(
    session: &crate::chat::types::ChatSession,
    message_id: &str,
) -> Result<(), AnchorError> {
    check_anchor_row(
        &session.messages,
        session
            .draft_message
            .as_ref()
            .map(|draft| draft.message_id.as_str()),
        message_id,
    )
}

/// What a refused change would have done to the locked message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockedAction {
    Edit,
    Remove,
    Rewind,
    Patch,
    Rewrite,
}

impl LockedAction {
    fn describe(self) -> &'static str {
        match self {
            Self::Edit => "edited",
            Self::Remove => "deleted",
            Self::Rewind => {
                "removed by retrying, regenerating or rewinding from an earlier message"
            }
            Self::Patch => "changed or removed by chat.patch",
            Self::Rewrite => "changed or removed by this history rewrite",
        }
    }
}

/// A destructive change refused because it would change or erase a locked message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedMessage {
    pub message_id: String,
    pub action: LockedAction,
}

impl LockedMessage {
    fn new(message_id: &str, action: LockedAction) -> Self {
        Self {
            message_id: message_id.to_owned(),
            action,
        }
    }

    pub fn error(&self) -> String {
        format!(
            "Message {} has a discussion thread, so it cannot be {}. Discussed messages are \
             immutable; use Branch from here to continue from an earlier point in a new chat.",
            self.message_id,
            self.action.describe()
        )
    }

    /// The `result` of a refused command and the body of its HTTP refusal. `error` stays the
    /// human-readable reason, as for every other refusal.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.error(),
            "code": LOCKED_CODE,
            "message_id": self.message_id,
            "alternative": BRANCH_ALTERNATIVE,
        })
    }
}

impl std::fmt::Display for LockedMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error())
    }
}

impl std::error::Error for LockedMessage {}

/// A destructive change of a chat's own history, as the command queue applies it.
#[derive(Clone, Copy, Debug)]
pub enum HistoryEdit<'a> {
    /// `retry_from_index`: drops every message from `from` on.
    Truncate { from: usize },
    /// `update_message`: rewrites the message; with `regenerate`, drops everything after it.
    Update {
        message_id: &'a str,
        regenerate: bool,
    },
    /// `remove_message`: drops the message and its tool results; with `regenerate`, drops
    /// everything after it.
    Remove {
        message_id: &'a str,
        regenerate: bool,
    },
    /// `patch_messages`: a `chat.patch` the chat queued for itself.
    Patch { ops: &'a [serde_json::Value] },
}

impl<'a> HistoryEdit<'a> {
    /// The destructive history change `command` makes, if any. Appends, tail regeneration,
    /// restores (appends) and branches into a new chat are not destructive.
    pub fn of(command: &'a ChatCommand) -> Option<Self> {
        match command {
            ChatCommand::RetryFromIndex {
                index, ..
            } => Some(Self::Truncate {
                from: *index,
            }),
            ChatCommand::UpdateMessage {
                message_id,
                regenerate,
                ..
            } => Some(Self::Update {
                message_id,
                regenerate: *regenerate,
            }),
            ChatCommand::RemoveMessage {
                message_id,
                regenerate,
            } => Some(Self::Remove {
                message_id,
                regenerate: *regenerate,
            }),
            ChatCommand::PatchMessages {
                patch,
            } => Some(Self::Patch {
                ops: &patch.ops,
            }),
            _ => None,
        }
    }
}

/// Refuses `edit` when it would change or erase a message in `locked`. Pure: decided from the
/// history as it is now, before anything changes.
pub fn check_edit(
    messages: &[ChatMessage],
    thread: &ThreadParams,
    edit: &HistoryEdit,
    locked: &HashSet<String>,
) -> Result<(), LockedMessage> {
    if locked.is_empty() {
        return Ok(());
    }
    match *edit {
        HistoryEdit::Truncate {
            from,
        } => locked_from(messages, from, locked, LockedAction::Rewind),
        HistoryEdit::Update {
            message_id,
            regenerate,
        } => {
            if locked.contains(message_id) {
                return Err(LockedMessage::new(message_id, LockedAction::Edit));
            }
            match (regenerate, mutable_target(messages, message_id)) {
                (true, Some((first, _))) => {
                    locked_from(messages, first + 1, locked, LockedAction::Rewind)
                }
                _ => Ok(()),
            }
        }
        HistoryEdit::Remove {
            message_id,
            regenerate,
        } => {
            if locked.contains(message_id) {
                return Err(LockedMessage::new(message_id, LockedAction::Remove));
            }
            let Some((index, _)) = mutable_target(messages, message_id) else {
                return Ok(());
            };
            let calls: HashSet<&str> = messages[index]
                .tool_calls
                .iter()
                .flatten()
                .map(|call| call.id.as_str())
                .collect();
            if let Some(result) = messages[index + 1..].iter().find(|row| {
                row.role == "tool"
                    && calls.contains(row.tool_call_id.as_str())
                    && locked.contains(&row.message_id)
            }) {
                return Err(LockedMessage::new(&result.message_id, LockedAction::Remove));
            }
            if regenerate {
                locked_from(messages, index + 1, locked, LockedAction::Rewind)
            } else {
                Ok(())
            }
        }
        HistoryEdit::Patch {
            ops,
        } => check_patch(messages, thread, ops, locked),
    }
}

/// Refuses a whole-history replacement that drops a locked message present in `before` or
/// changes its role, content or tool calls. For engine paths that replace a chat's messages.
pub fn check_rewrite(
    locked: &HashSet<String>,
    before: &[ChatMessage],
    after: &[ChatMessage],
) -> Result<(), String> {
    rewrite_refusal(locked, before, after).map_err(|error| error.error())
}

/// [`check_rewrite`] with the structured refusal, for routes that answer with its JSON.
pub fn rewrite_refusal(
    locked: &HashSet<String>,
    before: &[ChatMessage],
    after: &[ChatMessage],
) -> Result<(), LockedMessage> {
    rewrite_conflict(locked, before, after, LockedAction::Rewrite)
}

fn rewrite_conflict(
    locked: &HashSet<String>,
    before: &[ChatMessage],
    after: &[ChatMessage],
    action: LockedAction,
) -> Result<(), LockedMessage> {
    if locked.is_empty() {
        return Ok(());
    }
    let kept = latest_locked_rows(after, locked);
    let mut previous: Vec<(&str, usize)> = latest_locked_rows(before, locked).into_iter().collect();
    previous.sort_by_key(|(_, index)| *index);
    for (id, index) in previous {
        let unchanged = kept
            .get(id)
            .is_some_and(|&kept| same_row(&before[index], &after[kept]));
        if !unchanged {
            return Err(LockedMessage::new(id, action));
        }
    }
    Ok(())
}

/// The index of the last row of each locked id in `rows`.
fn latest_locked_rows<'a>(
    rows: &'a [ChatMessage],
    locked: &HashSet<String>,
) -> HashMap<&'a str, usize> {
    let mut latest = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if locked.contains(&row.message_id) {
            latest.insert(row.message_id.as_str(), index);
        }
    }
    latest
}

fn same_row(before: &ChatMessage, after: &ChatMessage) -> bool {
    let calls = |row: &ChatMessage| {
        row.tool_calls
            .iter()
            .flatten()
            .map(|call| {
                (
                    call.id.clone(),
                    call.function.name.clone(),
                    call.function.arguments.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    before.role == after.role
        && before.content == after.content
        && before.tool_call_id == after.tool_call_id
        && calls(before) == calls(after)
}

fn locked_from(
    messages: &[ChatMessage],
    from: usize,
    locked: &HashSet<String>,
    action: LockedAction,
) -> Result<(), LockedMessage> {
    match messages
        .get(from..)
        .unwrap_or_default()
        .iter()
        .find(|row| locked.contains(&row.message_id))
    {
        Some(row) => Err(LockedMessage::new(&row.message_id, action)),
        None => Ok(()),
    }
}

/// The rows `ChatSession::update_message_with` and `remove_message` would act on.
fn mutable_target(messages: &[ChatMessage], message_id: &str) -> Option<(usize, usize)> {
    let start = refact_core::active_context::active_context_mutable_start(messages).ok()?;
    refact_core::active_context::mutable_message_indices(messages, start, message_id)
}

fn check_patch(
    messages: &[ChatMessage],
    thread: &ThreadParams,
    ops: &[serde_json::Value],
    locked: &HashSet<String>,
) -> Result<(), LockedMessage> {
    // Ops that do not parse are refused by the patch itself before any change.
    let Ok(ops) = serde_json::from_value::<Vec<PatchOp>>(serde_json::Value::Array(ops.to_vec()))
    else {
        return Ok(());
    };
    let position = |id: &str| messages.iter().position(|row| row.message_id == id);
    for op in &ops {
        match op {
            PatchOp::Edit {
                message_id, ..
            } if locked.contains(message_id) => {
                return Err(LockedMessage::new(message_id, LockedAction::Patch));
            }
            PatchOp::Remove {
                message_id,
                through,
                ..
            } => {
                if locked.contains(message_id) {
                    return Err(LockedMessage::new(message_id, LockedAction::Patch));
                }
                if let (Some(from), Some(to)) = (
                    position(message_id),
                    through.as_deref().and_then(|through| position(through)),
                ) {
                    let range = from.min(to)..=from.max(to);
                    if let Some(row) = messages[range]
                        .iter()
                        .find(|row| locked.contains(&row.message_id))
                    {
                        return Err(LockedMessage::new(&row.message_id, LockedAction::Patch));
                    }
                }
            }
            _ => {}
        }
    }
    // Cascades (results removed with their call) and anything else the planner derives: plan
    // the same ops on the same history and compare. The real apply plans again with stricter
    // secret checks, so a patch it accepts is planned here too.
    let env = PatchEnv {
        frozen: frozen_system(thread),
        stamp_source: "collaboration.anchor_check",
        now_ms: 0,
        carry: &|_| Ok(()),
        secret_spans: &|_| Vec::new(),
    };
    if let Ok(PatchOutcome::Planned(plan)) = plan_history_patch(messages, &ops, &env) {
        rewrite_conflict(locked, messages, &plan.messages, LockedAction::Patch)?;
    }
    Ok(())
}

fn frozen_system(thread: &ThreadParams) -> FrozenSystem<'_> {
    let Some(prefix) = &thread.frozen_request_prefix else {
        return FrozenSystem::Absent;
    };
    match prefix
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
    {
        Some(prompt) if crate::chat::trajectories::frozen_prefix_is_complete(prefix) => {
            FrozenSystem::Complete(prompt)
        }
        _ => FrozenSystem::Partial,
    }
}

/// The ids of `chat_id`'s locked messages, from the collaboration store. Never takes [`guard`]:
/// destructive paths call it while holding the guard.
pub async fn locked_ids(app: &AppState, chat_id: &str) -> Result<HashSet<String>, String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(locked) = test_locks::get(chat_id) {
        return locked;
    }
    super::locked(app, chat_id).await
}

/// The guard plus the locked set read under it: a destructive path holds this from its check
/// through its history change, and drops it before starting generation.
pub struct EditLock {
    _guard: OwnedMutexGuard<()>,
    locked: HashSet<String>,
}

impl EditLock {
    /// Takes [`guard`] (never while holding the session lock) and reads the locked set. Fails
    /// closed: when the store cannot answer, the history change must not happen.
    pub async fn acquire(app: &AppState, chat_id: &str) -> Result<Self, String> {
        let guard = guard(chat_id).await;
        let locked = locked_ids(app, chat_id).await.map_err(|error| {
            format!(
                "The chat history was not changed: its discussion threads could not be checked \
                 ({error}). Try again."
            )
        })?;
        Ok(Self {
            _guard: guard,
            locked,
        })
    }

    pub fn locked(&self) -> &HashSet<String> {
        &self.locked
    }

    pub fn check(
        &self,
        messages: &[ChatMessage],
        thread: &ThreadParams,
        edit: &HistoryEdit,
    ) -> Result<(), LockedMessage> {
        check_edit(messages, thread, edit, &self.locked)
    }
}

/// Test seam: a locked set (or a store failure) for one chat id, instead of the store. Only
/// chats a test registered are affected.
#[cfg(any(test, feature = "test-support"))]
pub mod test_locks {
    use super::*;

    static LOCKS: LazyLock<Mutex<HashMap<String, Result<HashSet<String>, String>>>> =
        LazyLock::new(Default::default);

    pub fn set<I, S>(chat_id: &str, ids: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        LOCKS.lock().unwrap().insert(
            chat_id.to_owned(),
            Ok(ids.into_iter().map(Into::into).collect()),
        );
    }

    pub fn fail(chat_id: &str, error: &str) {
        LOCKS
            .lock()
            .unwrap()
            .insert(chat_id.to_owned(), Err(error.to_owned()));
    }

    pub fn get(chat_id: &str) -> Option<Result<HashSet<String>, String>> {
        LOCKS.lock().unwrap().get(chat_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatToolCall, ChatToolFunction};
    use crate::chat::types::ChatSession;
    use serde_json::json;

    fn row(id: &str, role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            message_id: id.into(),
            ..ChatMessage::new(role.into(), text.into())
        }
    }

    fn history() -> Vec<ChatMessage> {
        vec![
            row("sys", "system", "system prompt"),
            row("u1", "user", "first question"),
            row("a1", "assistant", "first answer"),
            row("u2", "user", "second question"),
            row("a2", "assistant", "second answer"),
        ]
    }

    fn locked(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn check(edit: HistoryEdit, ids: &[&str]) -> Result<(), LockedMessage> {
        check_edit(&history(), &ThreadParams::default(), &edit, &locked(ids))
    }

    #[test]
    fn first_anchor_accepts_complete_rows_and_classifies_refusals() {
        let mut messages = history();
        messages.push(row("empty", "assistant", "  "));
        let mut notice = row("notice", "user", "shown only");
        notice.extra.insert("_ui_only".into(), json!(true));
        messages.push(notice);
        assert_eq!(check_anchor_row(&messages, None, "u1"), Ok(()));
        assert_eq!(check_anchor_row(&messages, None, "a2"), Ok(()));
        for (id, draft, code) in [
            ("", None, INVALID_ANCHOR_CODE),
            ("sys", None, INVALID_ANCHOR_CODE),
            ("empty", None, INVALID_ANCHOR_CODE),
            ("notice", None, INVALID_ANCHOR_CODE),
            ("streaming", Some("streaming"), ANCHOR_UNAVAILABLE_CODE),
            ("removed", Some("streaming"), STALE_ANCHOR_CODE),
        ] {
            let error = check_anchor_row(&messages, draft, id).unwrap_err();
            assert_eq!(error.code(), code, "{id}: {error}");
            assert_eq!(error.to_json()["code"], code);
        }
        let stale = check_anchor_row(&messages, None, "removed").unwrap_err();
        assert!(stale.is_stale() && stale.http_status() == 409, "{stale}");
        assert_eq!(
            check_anchor_row(&messages, None, "sys")
                .unwrap_err()
                .http_status(),
            400
        );
    }

    #[test]
    fn older_retry_or_rewind_refuses_a_locked_tail_and_allows_later_cuts() {
        let refused = check(
            HistoryEdit::Truncate {
                from: 1,
            },
            &["a2"],
        )
        .unwrap_err();
        assert_eq!(refused.message_id, "a2");
        assert_eq!(refused.action, LockedAction::Rewind);
        let json = refused.to_json();
        assert_eq!(json["code"], LOCKED_CODE);
        assert_eq!(json["message_id"], "a2");
        assert_eq!(json["alternative"], BRANCH_ALTERNATIVE);
        assert!(json["error"].as_str().unwrap().contains("Branch from here"));
        assert_eq!(
            check(
                HistoryEdit::Truncate {
                    from: 3
                },
                &["a1"]
            ),
            Ok(()),
            "cutting after the anchor leaves it intact"
        );
        assert_eq!(
            check(
                HistoryEdit::Truncate {
                    from: 99
                },
                &["a2"]
            ),
            Ok(())
        );
        assert_eq!(
            check(
                HistoryEdit::Truncate {
                    from: 0
                },
                &[]
            ),
            Ok(())
        );
    }

    #[test]
    fn edits_refuse_the_anchor_and_regenerations_that_drop_it() {
        let edit = |id, regenerate| HistoryEdit::Update {
            message_id: id,
            regenerate,
        };
        assert_eq!(
            check(edit("a1", false), &["a1"]).unwrap_err().action,
            LockedAction::Edit
        );
        assert_eq!(check(edit("u1", false), &["a1"]), Ok(()));
        let older = check(edit("u1", true), &["a2"]).unwrap_err();
        assert_eq!(
            (older.message_id.as_str(), older.action),
            ("a2", LockedAction::Rewind)
        );
        assert_eq!(check(edit("u2", true), &["a1"]), Ok(()));
    }

    #[test]
    fn removals_refuse_the_anchor_its_results_and_a_regenerated_tail() {
        let remove = |id, regenerate| HistoryEdit::Remove {
            message_id: id,
            regenerate,
        };
        assert_eq!(
            check(remove("a1", false), &["a1"]).unwrap_err().action,
            LockedAction::Remove
        );
        assert_eq!(check(remove("u2", false), &["a1", "a2"]), Ok(()));
        assert_eq!(
            check(remove("u1", true), &["a2"]).unwrap_err().message_id,
            "a2"
        );

        let mut messages = history();
        messages[2].tool_calls = Some(vec![ChatToolCall {
            id: "call-1".into(),
            index: None,
            function: ChatToolFunction {
                arguments: "{}".into(),
                name: "cat".into(),
            },
            tool_type: "function".into(),
            extra_content: None,
            started_at_ms: None,
            completed_at_ms: None,
        }]);
        let mut result = row("result", "tool", "file");
        result.tool_call_id = "call-1".into();
        messages.insert(3, result);
        let refused = check_edit(
            &messages,
            &ThreadParams::default(),
            &remove("a1", false),
            &locked(&["result"]),
        )
        .unwrap_err();
        assert_eq!(refused.message_id, "result");
    }

    #[test]
    fn patches_refuse_edits_and_ranges_over_the_anchor() {
        let patch = |ops: serde_json::Value| {
            let ops = ops.as_array().unwrap().clone();
            check_edit(
                &history(),
                &ThreadParams::default(),
                &HistoryEdit::Patch {
                    ops: &ops,
                },
                &locked(&["a1"]),
            )
        };
        assert_eq!(
            patch(json!([{"op":"edit","message_id":"a1","text":"rewritten"}]))
                .unwrap_err()
                .action,
            LockedAction::Patch
        );
        assert_eq!(
            patch(json!([{"op":"remove","message_id":"u1","through":"u2"}]))
                .unwrap_err()
                .message_id,
            "a1"
        );
        assert_eq!(
            patch(json!([{"op":"remove","message_id":"a1"}]))
                .unwrap_err()
                .message_id,
            "a1"
        );
        assert_eq!(
            patch(json!([{"op":"insert","after":"a2","role":"user","text":"more"}])),
            Ok(())
        );
        assert_eq!(
            patch(json!([{"op":"edit","message_id":"u2","text":"reworded"}])),
            Ok(())
        );
        assert_eq!(patch(json!([{"op":"unknown"}])), Ok(()));
    }

    #[test]
    fn rewrites_must_keep_every_locked_row_unchanged() {
        let before = history();
        let ids = locked(&["a1"]);
        let mut appended = before.clone();
        appended.push(row("u3", "user", "third"));
        appended[2].usage = Some(Default::default());
        assert_eq!(check_rewrite(&ids, &before, &appended), Ok(()));

        let dropped: Vec<_> = before
            .iter()
            .filter(|m| m.message_id != "a1")
            .cloned()
            .collect();
        assert!(check_rewrite(&ids, &before, &dropped)
            .unwrap_err()
            .contains("Message a1 has a discussion thread"));

        let mut changed = before.clone();
        changed[2].content = crate::call_validation::ChatContent::SimpleText("other".into());
        assert!(check_rewrite(&ids, &before, &changed).is_err());
        assert_eq!(check_rewrite(&locked(&["gone"]), &before, &[]), Ok(()));
    }

    #[test]
    fn only_destructive_commands_are_history_edits() {
        let command =
            |value: serde_json::Value| -> ChatCommand { serde_json::from_value(value).unwrap() };
        assert!(HistoryEdit::of(&command(
            json!({"type":"retry_from_index","index":2,"content":"x"})
        ))
        .is_some());
        assert!(HistoryEdit::of(&command(
            json!({"type":"update_message","message_id":"a","content":"x"})
        ))
        .is_some());
        assert!(
            HistoryEdit::of(&command(json!({"type":"remove_message","message_id":"a"}))).is_some()
        );
        for allowed in [
            json!({"type":"regenerate"}),
            json!({"type":"restore_messages","messages":[]}),
            json!({"type":"branch_from_chat","source_chat_id":"s","up_to_message_id":"a1"}),
        ] {
            assert!(
                HistoryEdit::of(&command(allowed.clone())).is_none(),
                "{allowed}"
            );
        }
        // Sends arrive as typed commands, never deserialized into `ChatCommand`.
        let send = ChatCommand::UserMessage {
            content: json!("next"),
            attachments: Vec::new(),
            context_files: Vec::new(),
            suppress_auto_enrichment: false,
            client_message_id: None,
            app_context_ids: Vec::new(),
        };
        assert!(HistoryEdit::of(&send).is_none());
    }

    #[tokio::test]
    async fn guard_serializes_one_chat_only() {
        let held = guard("history-guard-a").await;
        let other = tokio::time::timeout(Duration::from_secs(5), guard("history-guard-b"))
            .await
            .expect("another chat is not blocked");
        let mut waiter = Box::pin(guard("history-guard-a"));
        assert!(futures::poll!(&mut waiter).is_pending());
        drop(held);
        let second = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("released guard is handed over");
        drop((second, other));
        let _ = guard("history-guard-c").await;
        let guards = GUARDS.lock().unwrap();
        assert!(!guards.contains_key("history-guard-a"));
        assert!(!guards.contains_key("history-guard-b"));
    }

    #[tokio::test]
    async fn edit_lock_fails_closed_when_threads_cannot_be_checked() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        test_locks::fail("history-store-down", "database is locked");
        let error = EditLock::acquire(&app, "history-store-down")
            .await
            .err()
            .unwrap();
        assert!(
            error.contains("database is locked") && error.contains("not changed"),
            "{error}"
        );
        test_locks::set("history-store-up", ["a1"]);
        let lock = EditLock::acquire(&app, "history-store-up").await.unwrap();
        assert!(lock.locked().contains("a1"));
        assert_eq!(
            lock.check(
                &history(),
                &ThreadParams::default(),
                &HistoryEdit::Truncate {
                    from: 1
                }
            )
            .unwrap_err()
            .message_id,
            "a1"
        );
    }

    #[tokio::test]
    async fn validate_anchor_rejects_stale_and_invalid_rows_and_pins_a_saved_one() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::chat::handlers::test_app_with_workspace(root.path()).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(chat_id.clone());
        for message in history() {
            live.add_message(message);
        }
        let live = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), live.clone());
        let _guard = guard(&chat_id).await;
        assert!(validate_anchor(&app, &chat_id, "edited-away")
            .await
            .unwrap_err()
            .is_stale());
        assert_eq!(
            validate_anchor(&app, &chat_id, "sys")
                .await
                .unwrap_err()
                .code(),
            INVALID_ANCHOR_CODE
        );
        validate_anchor(&app, &chat_id, "a1").await.unwrap();
        assert!(crate::chat::trajectories::live_trajectory_is_saved(
            &*live.lock().await
        ));
        let saved = tokio::fs::read_to_string(
            root.path()
                .join(".refact")
                .join("trajectories")
                .join(&chat_id)
                .join(format!("{chat_id}.json")),
        )
        .await
        .unwrap();
        let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert!(saved["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["message_id"] == "a1"));
    }

    #[test]
    fn anchor_errors_round_trip_through_the_store_string() {
        for error in [
            AnchorError::Stale("gone".into()),
            AnchorError::Invalid("system row".into()),
            AnchorError::Unavailable("saving".into()),
        ] {
            let wire = String::from(error.clone());
            assert!(wire.starts_with(error.code()), "{wire}");
            assert_eq!(AnchorError::from_wire(&wire), Some(error));
        }
        assert_eq!(AnchorError::from_wire("conflict: other"), None);
        assert_eq!(AnchorError::from_wire("no code"), None);
    }

    #[test]
    fn anchor_revision_conflicts_only_when_the_anchor_row_was_rewritten() {
        let chat_id = format!("history-revision-{}", uuid::Uuid::new_v4());
        let mut live = ChatSession::new(chat_id.clone());
        for message in history() {
            live.add_message(message);
        }
        let drafted = live.ui_history_revision.clone();
        let conflict = |live: &ChatSession, anchor: &str, expected: &str| {
            anchor_revision_conflict(&chat_id, anchor, expected, &live.ui_history_revision)
        };

        live.add_message(row("u3", "user", "appended main message"));
        assert_eq!(
            live.ui_history_revision, drafted,
            "appends keep the revision"
        );
        assert_eq!(conflict(&live, "a1", &drafted), Ok(()));

        assert!(live.remove_message("u3").is_some());
        assert!(live
            .update_message("u2", row("u2", "user", "reworded"))
            .is_some());
        assert_ne!(live.ui_history_revision, drafted);
        assert_eq!(
            conflict(&live, "a1", &drafted),
            Ok(()),
            "edits and removals of other rows are unrelated"
        );
        assert!(conflict(&live, "u2", &drafted)
            .unwrap_err()
            .starts_with(CONFLICT_PREFIX));

        assert!(live
            .update_message("a1", row("a1", "assistant", "rewritten"))
            .is_some());
        let error = conflict(&live, "a1", &drafted).unwrap_err();
        assert!(
            error.starts_with(CONFLICT_PREFIX) && error.contains("a1"),
            "{error}"
        );
        let reviewed = live.ui_history_revision.clone();
        assert_eq!(conflict(&live, "a1", &reviewed), Ok(()));

        let messages = live.messages.clone();
        live.replace_messages(messages);
        assert!(conflict(&live, "a1", &reviewed).is_err(), "unknown scope");
        assert!(conflict(&live, "a1", "never-rendered").is_err());
    }

    async fn workspace_chat(
        root: &std::path::Path,
        shared: bool,
    ) -> (AppState, String, Arc<AMutex<ChatSession>>) {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .allow_shared_workspace = shared;
        let app = AppState::from_gcx(gcx).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.to_path_buf()];
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(chat_id.clone());
        for message in history() {
            live.add_message(message);
        }
        // A chat that has answered a turn has a complete frozen request prefix. Without one, every
        // open derives a legacy prefix from the system message and re-saves it
        // (`migrate_legacy_frozen_prefix_on_open`), which would move every other engine's pin.
        live.thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: chrono::Utc::now().to_rfc3339(),
            system_prompt: Some("system prompt".into()),
            tools_canonical: Some(json!([])),
        });
        let live = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), live.clone());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &live).await;
        (app, chat_id, live)
    }

    async fn other_engine(
        root: &std::path::Path,
        chat_id: &str,
    ) -> (AppState, Arc<AMutex<ChatSession>>) {
        let app = crate::chat::handlers::test_app_with_workspace(root).await;
        let live = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions.clone(),
            chat_id,
        )
        .await
        .unwrap();
        crate::chat::trajectories::bind_saved_live_writer_for_test(&app, &live).await;
        assert!(live
            .lock()
            .await
            .messages
            .iter()
            .any(|m| m.message_id == "a1"));
        (app, live)
    }

    fn saved_ids(root: &std::path::Path, chat_id: &str) -> Vec<String> {
        let path = root
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        saved["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["message_id"].as_str().map(str::to_owned))
            .collect()
    }

    #[test]
    fn goal_transfer_on_mode_transition_keeps_discussed_rows() {
        let mut live = ChatSession::new("transfer-source".into());
        live.add_message(row("u1", "user", "question"));
        live.add_message(row("a1", "assistant", "answer"));
        live.install_goal("agent", "Ship safely", true, Default::default());
        live.add_message(row("u2", "user", "follow-up"));
        let raw = live.messages.clone();
        let transfer = crate::agentic::mode_transition_persistence::transition_goal(
            &raw,
            live.goal.as_ref(),
            "transfer-source",
            "transfer-target",
            "agent",
        )
        .unwrap();
        assert!(transfer.transferred());
        assert_eq!(
            check_rewrite(
                &locked(&["u1", "a1", "u2"]),
                &raw,
                &transfer.source_messages
            ),
            Ok(())
        );
    }

    #[tokio::test]
    async fn reaction_checks_never_rewrite_the_history() {
        let root = tempfile::tempdir().unwrap();
        let (app, chat_id, live) = workspace_chat(root.path(), true).await;
        let version = live.lock().await.trajectory_version;
        check_anchor(&app, &chat_id, "a1").await.unwrap();
        assert!(check_anchor(&app, &chat_id, "gone")
            .await
            .unwrap_err()
            .is_stale());
        assert_eq!(
            check_anchor(&app, &chat_id, "sys")
                .await
                .unwrap_err()
                .code(),
            INVALID_ANCHOR_CODE
        );
        assert_eq!(live.lock().await.trajectory_version, version);
    }

    #[tokio::test]
    async fn leased_workspace_pins_without_rewriting_a_saved_history() {
        let root = tempfile::tempdir().unwrap();
        let (app, chat_id, live) = workspace_chat(root.path(), false).await;
        let version = live.lock().await.trajectory_version;
        let _guard = guard(&chat_id).await;
        validate_anchor(&app, &chat_id, "a1").await.unwrap();
        assert_eq!(live.lock().await.trajectory_version, version);
    }

    fn trajectory_path(root: &std::path::Path, chat_id: &str) -> std::path::PathBuf {
        root.join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"))
    }

    /// Whether `live`'s writer last published exactly the file now on disk, so its next save
    /// succeeds.
    async fn in_sync(live: &Arc<AMutex<ChatSession>>, path: &std::path::Path) -> bool {
        let pin = crate::chat::persistence::file_pin(path).unwrap();
        live.lock()
            .await
            .persistence_source
            .as_ref()
            .is_some_and(|source| source.matches_backing(pin))
    }

    /// Two engines with live copies of one saved chat, both in sync with the file: the creating
    /// engine saves it, a second engine opens it (any save its open makes settles first), then a
    /// third opens the settled file. Opening a chat with a complete frozen prefix writes nothing,
    /// which the in-sync assertions check before the scenario starts.
    async fn two_engines(
        root: &std::path::Path,
    ) -> (
        String,
        (AppState, Arc<AMutex<ChatSession>>),
        (AppState, Arc<AMutex<ChatSession>>),
        (AppState, Arc<AMutex<ChatSession>>),
    ) {
        let (seed_app, chat_id, seed) = workspace_chat(root, true).await;
        let path = trajectory_path(root, &chat_id);
        let (other_app, other) = other_engine(root, &chat_id).await;
        crate::chat::trajectories::wait_live_writer_for_test(&other_app, &other).await;
        let (app, live) = other_engine(root, &chat_id).await;
        crate::chat::trajectories::wait_live_writer_for_test(&app, &live).await;
        assert!(in_sync(&live, &path).await, "the engine that opened last");
        assert!(
            in_sync(&other, &path).await,
            "opening the settled file must not move the other engine's pin"
        );
        assert!(app.gcx.cmdline.allow_shared_workspace);
        // The engine that created the chat stays open, idle and clean.
        (chat_id, (app, live), (other_app, other), (seed_app, seed))
    }

    #[tokio::test]
    async fn shared_workspace_pin_makes_a_stale_engine_save_fail_instead_of_erasing_the_anchor() {
        let root = tempfile::tempdir().unwrap();
        let (chat_id, (app, live), (_other_app, other), _seed) = two_engines(root.path()).await;
        let version = live.lock().await.trajectory_version;
        {
            let _guard = guard(&chat_id).await;
            validate_anchor(&app, &chat_id, "a1").await.unwrap();
        }
        assert!(
            live.lock().await.trajectory_version > version,
            "history re-published"
        );
        let path = trajectory_path(root.path(), &chat_id);
        assert!(in_sync(&live, &path).await && !in_sync(&other, &path).await);
        other.lock().await.truncate_messages(1);
        crate::chat::trajectories::wait_live_writer_conflict_for_test(&other).await;
        assert!(saved_ids(root.path(), &chat_id).contains(&"a1".to_string()));
    }

    #[tokio::test]
    async fn shared_workspace_first_post_is_stale_after_another_engine_saved_a_rewrite() {
        let root = tempfile::tempdir().unwrap();
        let (chat_id, (app, _live), (other_app, other), _seed) = two_engines(root.path()).await;
        other.lock().await.truncate_messages(1);
        crate::chat::trajectories::wait_live_writer_for_test(&other_app, &other).await;
        assert!(!saved_ids(root.path(), &chat_id).contains(&"a1".to_string()));
        let _guard = guard(&chat_id).await;
        let error = validate_anchor(&app, &chat_id, "a1").await.unwrap_err();
        assert!(error.is_stale(), "{error}");
    }

    #[tokio::test]
    async fn strict_revision_check_accepts_appends_and_refuses_rewrites() {
        let root = tempfile::tempdir().unwrap();
        let (app, chat_id, live) = workspace_chat(root.path(), false).await;
        let rendered = live.lock().await.ui_history_revision.clone();
        live.lock().await.add_message(row("u3", "user", "appended"));
        assert_eq!(validate_revision(&app, &chat_id, &rendered).await, Ok(()));
        assert_eq!(validate_revision(&app, &chat_id, "").await, Ok(()));
        assert_eq!(
            validate_anchor_revision(&app, &chat_id, "a1", "").await,
            Ok(())
        );
        live.lock()
            .await
            .update_message("u2", row("u2", "user", "reworded"));
        assert!(validate_revision(&app, &chat_id, &rendered)
            .await
            .unwrap_err()
            .starts_with(CONFLICT_PREFIX));
        assert_eq!(
            validate_anchor_revision(&app, &chat_id, "a1", &rendered).await,
            Ok(())
        );
    }
}
