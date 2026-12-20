//! Durable, project-scoped collaboration store.
//!
//! One SQLite database per project, next to the chat trajectories
//! (`<project>/.refact/collaboration/collaboration.sqlite`, or the global config
//! dir when no workspace is open). The engine is the only writer.
//!
//! Every command runs in one `BEGIN IMMEDIATE` transaction that checks the
//! durable `(chat, actor, request_id)` record, applies the change, records the
//! request and bumps the chat revision. A retried request never applies twice
//! and two engine processes on one project serialize on the database. Replies,
//! threads, reactions, records, runs, follows, read cursors and inbox items are
//! rows; only reaction memberships are ever removed, so archived chats keep
//! their discussions.
//!
//! Lock order: `history::guard(chat)` (a new anchored contribution or an Ask)
//! -> `history::validate_anchor` -> `runner::freeze` (Ask) -> SQLite
//! transaction. Runner, directory and notice calls run after commit with no
//! store or history lock held. Presence and typing live only in memory and
//! expire.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::types::commands as cmds;
use super::types::*;
use crate::app_state::AppState;

/// A presence entry disappears this long after its last update.
pub const PRESENCE_TTL_MS: u64 = 30_000;
/// `typing` reads as false this long after its last update.
pub const TYPING_TTL_MS: u64 = 8_000;

const DB_DIR: &str = "collaboration";
const DB_FILE: &str = "collaboration.sqlite";
const SCHEMA_VERSION: i64 = 2;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_ANSWER_BYTES: usize = 512 * 1024;
const MAX_DETAIL_CHARS: usize = 4_000;
const MAX_MENTIONS: usize = 32;
const MAX_MODELS: usize = 8;
const MAX_MODEL_BYTES: usize = 200;
const MAX_ID_CHARS: usize = 256;
const MAX_REQUEST_ID_CHARS: usize = 128;
const MAX_EMOJI_BYTES: usize = 32;
const MAX_APPROVAL_TEXT_CHARS: usize = 4_000;
const ANCHOR_KINDS: &[&str] = &[
    "code", "diff", "diagram", "table", "passage", "image", "app", "chart",
];
const MAX_ANCHOR_KIND_CHARS: usize = 32;
const MAX_ANCHOR_RESOURCE_CHARS: usize = 1_200;
const MAX_ANCHOR_REVISION_CHARS: usize = 128;
const MAX_ANCHOR_SELECTION_CHARS: usize = 600;
const INBOX_LIMIT: usize = 500;
const INBOX_SCAN: usize = 5_000;
const REQUEST_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const TITLE_CHARS: usize = 100;

type R<T> = Result<T, String>;

pub(crate) fn forbidden(message: impl std::fmt::Display) -> String {
    format!("forbidden: {message}")
}

pub(crate) fn not_found(message: impl std::fmt::Display) -> String {
    format!("not_found: {message}")
}

pub(crate) fn conflict(message: impl std::fmt::Display) -> String {
    format!("conflict: {message}")
}

pub(crate) fn unavailable(message: impl std::fmt::Display) -> String {
    format!("unavailable: {message}")
}

trait DbResult<T> {
    fn db(self) -> R<T>;
}

impl<T> DbResult<T> for rusqlite::Result<T> {
    fn db(self) -> R<T> {
        self.map_err(|error| unavailable(format!("collaboration store: {error}")))
    }
}

fn encode<T: Serialize>(value: &T) -> R<String> {
    serde_json::to_string(value)
        .map_err(|error| unavailable(format!("collaboration record: {error}")))
}

fn decode<T: DeserializeOwned>(text: &str) -> R<T> {
    serde_json::from_str(text)
        .map_err(|error| unavailable(format!("collaboration record: {error}")))
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

fn now_ms() -> u64 {
    crate::chat::recovery::now_ms()
}

fn sql_ms(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

// ---------------------------------------------------------------------------
// Change feed (one per project store)

/// A committed change (or a presence update) of one chat. Carries ids only;
/// subscribers refetch an authorized snapshot or inbox.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Change {
    pub chat_id: String,
    /// The chat revision after the change (unchanged for presence updates).
    pub revision: u64,
    /// Accounts whose inbox gained or changed items.
    pub inbox_accounts: Vec<String>,
    /// Only ephemeral presence changed.
    pub presence: bool,
}

fn feeds() -> &'static Mutex<HashMap<PathBuf, broadcast::Sender<Change>>> {
    static FEEDS: OnceLock<Mutex<HashMap<PathBuf, broadcast::Sender<Change>>>> = OnceLock::new();
    FEEDS.get_or_init(Default::default)
}

fn feed(path: &Path) -> broadcast::Sender<Change> {
    let mut feeds = feeds().lock().unwrap_or_else(|poison| poison.into_inner());
    feeds
        .entry(path.to_path_buf())
        .or_insert_with(|| broadcast::channel(1024).0)
        .clone()
}

fn publish(path: &Path, change: Change) {
    let _ = feed(path).send(change);
}

/// Live change notifications of the current project's store only. On
/// `Lagged`, refetch every watched snapshot and the inbox.
pub async fn subscribe(app: &AppState) -> broadcast::Receiver<Change> {
    feed(&store_path(app).await).subscribe()
}

// ---------------------------------------------------------------------------
// Database

pub(crate) struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;
CREATE TABLE IF NOT EXISTS chats(
    chat_id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS threads(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    chat_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    anchor_key TEXT NOT NULL,
    anchor TEXT,
    created_at_ms INTEGER NOT NULL);
CREATE UNIQUE INDEX IF NOT EXISTS threads_anchor ON threads(chat_id, message_id, anchor_key);
CREATE TABLE IF NOT EXISTS replies(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    document TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS replies_chat ON replies(chat_id, seq);
CREATE INDEX IF NOT EXISTS replies_thread ON replies(thread_id, seq);
CREATE TABLE IF NOT EXISTS reactions(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id TEXT NOT NULL,
    target_id TEXT NOT NULL,
    emoji TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    target_digest TEXT,
    UNIQUE(chat_id, target_id, emoji, actor_id));
CREATE TABLE IF NOT EXISTS records(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    document TEXT NOT NULL,
    UNIQUE(chat_id, kind, id));
CREATE TABLE IF NOT EXISTS runs(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    chat_id TEXT NOT NULL,
    terminal INTEGER NOT NULL,
    document TEXT NOT NULL,
    request TEXT NOT NULL,
    answered TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS runs_chat ON runs(chat_id, seq);
CREATE INDEX IF NOT EXISTS runs_open ON runs(terminal, seq);
CREATE TABLE IF NOT EXISTS follows(
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    following INTEGER NOT NULL,
    PRIMARY KEY(thread_id, account_id));
CREATE INDEX IF NOT EXISTS follows_member ON follows(chat_id, account_id);
CREATE TABLE IF NOT EXISTS cursors(
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    seen_seq INTEGER NOT NULL,
    PRIMARY KEY(thread_id, account_id));
CREATE INDEX IF NOT EXISTS cursors_member ON cursors(chat_id, account_id);
CREATE TABLE IF NOT EXISTS inbox(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    account_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT,
    dedup_key TEXT NOT NULL,
    read INTEGER NOT NULL,
    document TEXT NOT NULL,
    UNIQUE(account_id, dedup_key));
CREATE INDEX IF NOT EXISTS inbox_account ON inbox(account_id, seq);
CREATE INDEX IF NOT EXISTS inbox_thread ON inbox(thread_id, account_id);
CREATE TABLE IF NOT EXISTS requests(
    chat_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY(chat_id, actor_id, request_id));
CREATE INDEX IF NOT EXISTS requests_age ON requests(created_at_ms);
CREATE TABLE IF NOT EXISTS outbox(
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    last_error TEXT);
CREATE INDEX IF NOT EXISTS outbox_request ON outbox(chat_id, actor_id, request_id);
";

impl Db {
    /// Opens (creating when missing) the store at `path`. Refuses symlinked
    /// files and directories.
    pub(crate) fn open(path: &Path) -> R<Db> {
        let dir = path
            .parent()
            .ok_or_else(|| unavailable("collaboration store path has no directory"))?;
        std::fs::create_dir_all(dir)
            .map_err(|error| unavailable(format!("collaboration store directory: {error}")))?;
        let dir_meta = std::fs::symlink_metadata(dir)
            .map_err(|error| unavailable(format!("collaboration store directory: {error}")))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(unavailable(
                "collaboration store directory is not a plain directory",
            ));
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let file = PathBuf::from(format!("{}{suffix}", path.display()));
            if let Ok(meta) = std::fs::symlink_metadata(&file) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(unavailable("collaboration store file is not a plain file"));
                }
            }
        }
        let conn = Connection::open(path).db()?;
        conn.busy_timeout(std::time::Duration::from_secs(10)).db()?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .db()?;
        if version > SCHEMA_VERSION {
            return Err(unavailable(format!(
                "collaboration store schema {version} is newer than this engine ({SCHEMA_VERSION})"
            )));
        }
        conn.execute_batch(SCHEMA).db()?;
        migrate(&conn)?;
        conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))
            .db()?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn with<T>(&self, f: impl FnOnce(&mut Connection) -> R<T>) -> R<T> {
        // A panic mid-transaction drops (rolls back) the transaction, so the
        // connection behind a poisoned lock is still consistent.
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(&mut conn)
    }
}

/// Upgrades a store written by an older engine in place.
fn migrate(conn: &Connection) -> R<()> {
    let has_digest = conn
        .prepare("SELECT 1 FROM pragma_table_info('reactions') WHERE name='target_digest'")
        .db()?
        .exists([])
        .db()?;
    if !has_digest {
        conn.execute_batch("ALTER TABLE reactions ADD COLUMN target_digest TEXT;")
            .db()?;
    }
    Ok(())
}

fn open_stores() -> &'static Mutex<HashMap<PathBuf, Arc<Db>>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Arc<Db>>>> = OnceLock::new();
    STORES.get_or_init(Default::default)
}

/// The open store at `path`; `None` when `create` is false and no store file
/// exists (reads never create one).
fn store_at(path: &Path, create: bool) -> R<Option<Arc<Db>>> {
    let mut stores = open_stores()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(db) = stores.get(path) {
        return Ok(Some(db.clone()));
    }
    if !create && !path.is_file() {
        return Ok(None);
    }
    let db = Arc::new(Db::open(path)?);
    stores.insert(path.to_path_buf(), db.clone());
    Ok(Some(db))
}

async fn store_path(app: &AppState) -> PathBuf {
    match crate::chat::trajectories::get_trajectories_dir(app.gcx.clone()).await {
        Ok(trajectories) => trajectories
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(trajectories)
            .join(DB_DIR)
            .join(DB_FILE),
        Err(_) => app.paths.config_dir.join(DB_DIR).join(DB_FILE),
    }
}

async fn blocking<T: Send + 'static>(
    db: Arc<Db>,
    f: impl FnOnce(&mut Connection) -> R<T> + Send + 'static,
) -> R<T> {
    tokio::task::spawn_blocking(move || db.with(f))
        .await
        .map_err(|error| unavailable(format!("collaboration store task: {error}")))?
}

// ---------------------------------------------------------------------------
// Presence (ephemeral, never persisted, per project store)

type PresenceBook = HashMap<(PathBuf, String), HashMap<String, Presence>>;

fn presence_book() -> &'static Mutex<PresenceBook> {
    static BOOK: OnceLock<Mutex<PresenceBook>> = OnceLock::new();
    BOOK.get_or_init(Default::default)
}

pub(crate) fn note_presence(
    project: &Path,
    chat_id: &str,
    actor: &Actor,
    message_id: Option<String>,
    typing: bool,
    now: u64,
) {
    let mut book = presence_book()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    book.retain(|_, chat| {
        chat.retain(|_, entry| now.saturating_sub(entry.at_ms) < PRESENCE_TTL_MS);
        !chat.is_empty()
    });
    let entry = Presence {
        actor: actor.clone(),
        message_id,
        typing,
        at_ms: now,
    };
    book.entry((project.to_path_buf(), chat_id.to_string()))
        .or_default()
        .insert(actor.id.clone(), entry);
}

/// Stops `typing` for an actor who just posted, keeping where they are.
fn stop_typing(project: &Path, chat_id: &str, actor_id: &str) {
    let mut book = presence_book()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let key = (project.to_path_buf(), chat_id.to_string());
    if let Some(entry) = book.get_mut(&key).and_then(|chat| chat.get_mut(actor_id)) {
        entry.typing = false;
    }
}

pub(crate) fn live_presence(project: &Path, chat_id: &str, now: u64) -> Vec<Presence> {
    let book = presence_book()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let key = (project.to_path_buf(), chat_id.to_string());
    let mut live: Vec<Presence> = Vec::new();
    if let Some(chat) = book.get(&key) {
        for entry in chat.values() {
            let age = now.saturating_sub(entry.at_ms);
            if age >= PRESENCE_TTL_MS {
                continue;
            }
            let mut entry = entry.clone();
            entry.typing = entry.typing && age < TYPING_TTL_MS;
            live.push(entry);
        }
    }
    live.sort_by(|a, b| {
        b.at_ms
            .cmp(&a.at_ms)
            .then_with(|| a.actor.id.cmp(&b.actor.id))
    });
    live
}

// ---------------------------------------------------------------------------
// Roster, actors and authorization

/// Hydrated participants of one chat: members with chat access and agents
/// from the project directory.
#[derive(Clone, Debug, Default)]
pub(crate) struct Roster {
    pub members: Vec<Actor>,
    pub agents: Vec<Agent>,
}

impl Roster {
    fn member(&self, id: &str) -> Option<&Actor> {
        self.members.iter().find(|member| member.id == id)
    }

    fn agent(&self, id: &str) -> Option<&Agent> {
        self.agents.iter().find(|agent| agent.id == id)
    }

    fn is_agent(&self, id: &str) -> bool {
        self.agent(id).is_some()
    }

    /// Whether `id` is a current member (named access to the chat).
    fn admits(&self, id: &str) -> bool {
        self.member(id).is_some_and(Actor::is_user)
    }
}

async fn roster(app: &AppState, chat_id: &str, actor: &Actor) -> R<Roster> {
    let members = super::http::members(app, chat_id, actor).await?;
    let agents = super::directory::agents(app, chat_id, actor).await;
    Ok(Roster {
        members,
        agents,
    })
}

fn display_name(actor: &Actor) -> String {
    let name = actor.name.trim();
    if name.is_empty() {
        actor.id.clone()
    } else {
        name.to_string()
    }
}

/// The server-side identity of a caller. A user must be a current member and
/// takes the roster's name; a user can never take an agent id and an agent
/// never a member's account id. Engine-internal callers stamp agents (a chat
/// acting as itself is not in its own directory).
pub(crate) fn resolve_actor(actor: &Actor, roster: &Roster) -> R<Actor> {
    let id = actor.id.as_str();
    if id.trim().is_empty()
        || id.trim() != id
        || id.chars().count() > MAX_ID_CHARS
        || id.chars().any(char::is_control)
    {
        return Err(forbidden("the caller has no valid identity"));
    }
    match actor.kind.as_str() {
        ACTOR_USER => {
            if roster.is_agent(id) {
                return Err(forbidden("an account cannot act as an agent"));
            }
            let member = roster
                .member(id)
                .filter(|member| member.is_user())
                .ok_or_else(|| forbidden("you are not a member of this chat"))?;
            Ok(Actor::user(id, display_name(member)))
        }
        ACTOR_AGENT => {
            if roster.member(id).is_some_and(Actor::is_user) {
                return Err(forbidden("an agent cannot act as an account"));
            }
            let name = roster
                .agent(id)
                .map(|agent| {
                    let name = agent.name.trim();
                    if name.is_empty() {
                        agent.id.clone()
                    } else {
                        name.to_string()
                    }
                })
                .unwrap_or_else(|| display_name(actor));
            Ok(Actor::agent(id, name))
        }
        other => Err(forbidden(format!("unsupported actor kind `{other}`"))),
    }
}

/// Agents may discuss, react and run workflows; starting work, stopping runs
/// and answering tool approvals stay with people.
fn authorize(actor: &Actor, kind: &str) -> R<()> {
    let human_only = matches!(
        kind,
        cmds::ASK
            | cmds::CANCEL_RUN
            | cmds::TAKEOVER
            | cmds::APPROVE
            | cmds::DENY
            | cmds::READ_INBOX
    );
    if actor.is_agent() && human_only {
        return Err(forbidden(format!("agents cannot `{kind}`")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command fields

fn field<'a>(cmd: &'a Value, key: &str) -> Option<&'a Value> {
    cmd.get(key).filter(|value| !value.is_null())
}

fn opt_str(cmd: &Value, key: &str) -> R<Option<String>> {
    match field(cmd, key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn req_str(cmd: &Value, key: &str) -> R<String> {
    opt_str(cmd, key)?.ok_or_else(|| format!("`{key}` is required"))
}

fn check_id(key: &str, value: &str) -> R<String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("`{key}` is required"));
    }
    if value.chars().count() > MAX_ID_CHARS || value.chars().any(char::is_control) {
        return Err(format!("`{key}` is not a valid id"));
    }
    Ok(value.to_string())
}

fn id_field(cmd: &Value, key: &str) -> R<String> {
    check_id(key, &req_str(cmd, key)?)
}

fn opt_id(cmd: &Value, key: &str) -> R<Option<String>> {
    match opt_str(cmd, key)? {
        Some(value) if !value.trim().is_empty() => check_id(key, &value).map(Some),
        _ => Ok(None),
    }
}

fn opt_bool(cmd: &Value, key: &str) -> R<Option<bool>> {
    match field(cmd, key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn req_bool(cmd: &Value, key: &str) -> R<bool> {
    opt_bool(cmd, key)?.ok_or_else(|| format!("`{key}` is required"))
}

fn opt_u64(cmd: &Value, key: &str) -> R<Option<u64>> {
    match field(cmd, key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

fn str_list(cmd: &Value, key: &str) -> R<Vec<String>> {
    match field(cmd, key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|value| value.trim().to_string())
                    .ok_or_else(|| format!("`{key}` must be a list of strings"))
            })
            .collect(),
        Some(_) => Err(format!("`{key}` must be a list of strings")),
    }
}

fn body_field(cmd: &Value, max_bytes: usize) -> R<String> {
    let body = req_str(cmd, "body")?;
    if body.trim().is_empty() {
        return Err("`body` must not be empty".into());
    }
    if body.len() > max_bytes {
        return Err(format!("`body` exceeds {max_bytes} bytes"));
    }
    Ok(body)
}

fn command_type(cmd: &Value) -> R<String> {
    let kind = match cmd.get("type") {
        Some(Value::String(kind)) => kind.as_str(),
        _ => return Err("a command needs a string `type`".into()),
    };
    if !cmds::ALL.contains(&kind) {
        return Err(format!("unsupported command `{}`", snippet(kind)));
    }
    Ok(kind.to_string())
}

fn request_id(cmd: &Value) -> R<String> {
    let id = opt_str(cmd, "request_id")?.unwrap_or_default();
    let id = id.trim();
    if id.is_empty()
        || id.chars().count() > MAX_REQUEST_ID_CHARS
        || id.chars().any(char::is_control)
    {
        return Err(format!(
            "`request_id` is required (at most {MAX_REQUEST_ID_CHARS} characters)"
        ));
    }
    Ok(id.to_string())
}

/// Key-order independent JSON of a command without its `request_id` and
/// `history_revision`: what a retried request must repeat exactly.
fn fingerprint(cmd: &Value) -> String {
    let mut out = String::new();
    match cmd {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|key| !matches!(key.as_str(), "request_id" | "history_revision"))
                .collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                canonical(&map[key.as_str()], &mut out);
            }
            out.push('}');
        }
        other => canonical(other, &mut out),
    }
    out
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                canonical(&map[key.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn mentions_field(cmd: &Value, roster: &Roster) -> R<Vec<String>> {
    let mut mentions: Vec<String> = Vec::new();
    for raw in str_list(cmd, "mentions")? {
        let id = check_id("mentions", &raw)?;
        if roster.member(&id).is_none() && roster.agent(&id).is_none() {
            return Err(not_found(format!("unknown mention `{id}`")));
        }
        if !mentions.contains(&id) {
            mentions.push(id);
        }
    }
    if mentions.len() > MAX_MENTIONS {
        return Err(format!("at most {MAX_MENTIONS} mentions"));
    }
    Ok(mentions)
}

fn emoji_field(cmd: &Value) -> R<String> {
    let emoji = req_str(cmd, "emoji")?;
    let emoji = emoji.trim();
    let bad = emoji.is_empty()
        || emoji.len() > MAX_EMOJI_BYTES
        || emoji.chars().any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err("`emoji` must be one short emoji or shortcode".into());
    }
    Ok(emoji.to_string())
}

fn models_field(cmd: &Value) -> R<Vec<String>> {
    let mut models: Vec<String> = Vec::new();
    for model in str_list(cmd, "models")? {
        let bad = model.is_empty()
            || model.len() > MAX_MODEL_BYTES
            || model.chars().any(|c| c.is_whitespace() || c.is_control());
        if bad {
            return Err(format!("invalid model `{}`", snippet(&model)));
        }
        if agent_of_model(&model).is_some() {
            return Err("`agent:` models are reserved; ask an agent with `agent_id`".into());
        }
        if !models.contains(&model) {
            models.push(model);
        }
    }
    if models.len() > MAX_MODELS {
        return Err(format!("at most {MAX_MODELS} models"));
    }
    Ok(models)
}

fn anchor_field(cmd: &Value, chat_id: &str, message_id: &str) -> R<Option<Anchor>> {
    let Some(value) = field(cmd, "anchor") else {
        return Ok(None);
    };
    let anchor: Anchor = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid `anchor`: {error}"))?;
    validate_anchor(&anchor, chat_id, message_id)?;
    Ok(Some(anchor))
}

fn plain_text(value: &str, max_chars: usize, multiline: bool) -> bool {
    value.chars().count() <= max_chars
        && !value
            .chars()
            .any(|c| c.is_control() && !(multiline && (c == '\n' || c == '\t')))
}

/// Typed artifact anchors are opaque identities over all four fields. The
/// resource must point into the anchored message or this chat's artifacts;
/// nothing else (no URLs, no other chats) is accepted.
pub(crate) fn validate_anchor(anchor: &Anchor, chat_id: &str, message_id: &str) -> R<()> {
    if anchor.kind.chars().count() > MAX_ANCHOR_KIND_CHARS
        || !ANCHOR_KINDS.contains(&anchor.kind.as_str())
    {
        return Err(format!(
            "unsupported anchor kind `{}`",
            snippet(&anchor.kind)
        ));
    }
    let resource = anchor.resource.as_str();
    if resource.trim().is_empty() || !plain_text(resource, MAX_ANCHOR_RESOURCE_CHARS, false) {
        return Err("invalid anchor `resource`".into());
    }
    if let Some(rest) = resource.strip_prefix("message:") {
        let (target, part) = rest
            .split_once('/')
            .ok_or("anchor resource must be `message:<message_id>/<part>:<hash>`")?;
        if target != message_id {
            return Err("anchor resource must point into the anchored message".into());
        }
        let well_formed = part
            .split_once(':')
            .is_some_and(|(name, hash)| !name.is_empty() && !hash.is_empty());
        if !well_formed {
            return Err("anchor resource must be `message:<message_id>/<part>:<hash>`".into());
        }
    } else if let Some(rest) = resource.strip_prefix("artifact:") {
        let (owner, path) = rest
            .split_once('/')
            .ok_or("anchor resource must be `artifact:<chat_id>/<path>`")?;
        if owner != chat_id {
            return Err("anchor artifact must belong to this chat".into());
        }
        let unsafe_path = path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.contains(':')
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..");
        if unsafe_path {
            return Err("anchor artifact path must be a plain relative path".into());
        }
    } else {
        return Err("anchor resource must start with `message:` or `artifact:`".into());
    }
    if anchor.revision.trim().is_empty()
        || !plain_text(&anchor.revision, MAX_ANCHOR_REVISION_CHARS, false)
    {
        return Err("invalid anchor `revision`".into());
    }
    if !plain_text(&anchor.selection, MAX_ANCHOR_SELECTION_CHARS, true) {
        return Err(format!(
            "anchor `selection` must be at most {MAX_ANCHOR_SELECTION_CHARS} characters"
        ));
    }
    Ok(())
}

fn anchor_key(anchor: Option<&Anchor>) -> String {
    match anchor {
        None => String::new(),
        Some(anchor) => serde_json::to_string(&[
            &anchor.kind,
            &anchor.resource,
            &anchor.revision,
            &anchor.selection,
        ])
        .unwrap_or_default(),
    }
}

/// One line of at most `TITLE_CHARS` characters.
fn snippet(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TITLE_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(TITLE_CHARS - 1).collect();
    cut.push('…');
    cut
}

fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars - 1).collect();
    cut.push('…');
    cut
}

// ---------------------------------------------------------------------------
// Rows and projection

const KIND_DECISION: &str = "decision";
const KIND_QUESTION: &str = "question";
const KIND_ASSIGNMENT: &str = "assignment";
const OUTBOX_ASSIGNMENT: &str = "assignment";

/// Everything stored for one chat, before the per-member projection.
#[derive(Default)]
pub(crate) struct ChatState {
    revision: u64,
    /// Threads with the store sequence number of each reply.
    threads: Vec<(Thread, Vec<i64>)>,
    reactions: Vec<Reaction>,
    /// Per reaction: the content digest of the main message it was given to
    /// (`None` for replies, which never change).
    reaction_digests: Vec<Option<String>>,
    decisions: Vec<Decision>,
    questions: Vec<Question>,
    assignments: Vec<Assignment>,
    runs: Vec<Run>,
}

fn revision(conn: &Connection, chat_id: &str) -> R<u64> {
    let revision: Option<i64> = conn
        .query_row(
            "SELECT revision FROM chats WHERE chat_id=?1",
            [chat_id],
            |row| row.get(0),
        )
        .optional()
        .db()?;
    Ok(revision.unwrap_or(0).max(0) as u64)
}

fn bump(conn: &Connection, chat_id: &str) -> R<u64> {
    conn.execute(
        "INSERT INTO chats(chat_id, revision) VALUES(?1, 1)
         ON CONFLICT(chat_id) DO UPDATE SET revision=revision+1",
        [chat_id],
    )
    .db()?;
    revision(conn, chat_id)
}

fn load_threads(conn: &Connection, chat_id: &str, state: &mut ChatState) -> R<()> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut stmt = conn
        .prepare_cached("SELECT id, message_id, anchor FROM threads WHERE chat_id=?1 ORDER BY seq")
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .db()?;
    for row in rows {
        let (id, message_id, anchor) = row.db()?;
        let anchor = anchor.as_deref().map(decode::<Anchor>).transpose()?;
        index.insert(id.clone(), state.threads.len());
        state.threads.push((
            Thread {
                id,
                message_id,
                anchor,
                ..Default::default()
            },
            Vec::new(),
        ));
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT thread_id, seq, document FROM replies WHERE chat_id=?1 ORDER BY seq",
        )
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .db()?;
    for row in rows {
        let (thread_id, seq, document) = row.db()?;
        if let Some(&at) = index.get(&thread_id) {
            let (thread, seqs) = &mut state.threads[at];
            thread.replies.push(decode(&document)?);
            seqs.push(seq);
        }
    }
    Ok(())
}

fn load_state(conn: &Connection, chat_id: &str) -> R<ChatState> {
    let mut state = ChatState {
        revision: revision(conn, chat_id)?,
        ..Default::default()
    };
    load_threads(conn, chat_id, &mut state)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT target_id, emoji, actor, target_digest FROM reactions WHERE chat_id=?1 ORDER BY seq",
        )
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .db()?;
    for row in rows {
        let (message_id, emoji, actor, digest) = row.db()?;
        state.reactions.push(Reaction {
            message_id,
            emoji,
            actor: decode(&actor)?,
        });
        state.reaction_digests.push(digest);
    }
    let mut stmt = conn
        .prepare_cached("SELECT kind, document FROM records WHERE chat_id=?1 ORDER BY seq")
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .db()?;
    for row in rows {
        let (kind, document) = row.db()?;
        match kind.as_str() {
            KIND_DECISION => state.decisions.push(decode(&document)?),
            KIND_QUESTION => state.questions.push(decode(&document)?),
            KIND_ASSIGNMENT => state.assignments.push(decode(&document)?),
            _ => {}
        }
    }
    let mut stmt = conn
        .prepare_cached("SELECT document FROM runs WHERE chat_id=?1 ORDER BY seq")
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| row.get::<_, String>(0))
        .db()?;
    for row in rows {
        state.runs.push(decode(&row.db()?)?);
    }
    Ok(state)
}

type Marks = (HashMap<String, bool>, HashMap<String, i64>);

fn member_marks(conn: &Connection, chat_id: &str, account_id: &str) -> R<Marks> {
    let mut follows = HashMap::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT thread_id, following FROM follows WHERE chat_id=?1 AND account_id=?2",
        )
        .db()?;
    let rows = stmt
        .query_map([chat_id, account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .db()?;
    for row in rows {
        let (thread_id, following) = row.db()?;
        follows.insert(thread_id, following != 0);
    }
    let mut cursors = HashMap::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT thread_id, seen_seq FROM cursors WHERE chat_id=?1 AND account_id=?2",
        )
        .db()?;
    let rows = stmt
        .query_map([chat_id, account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .db()?;
    for row in rows {
        let (thread_id, seen) = row.db()?;
        cursors.insert(thread_id, seen);
    }
    Ok((follows, cursors))
}

/// The snapshot `me` sees: following, unread and takeover eligibility are
/// projected for `me`; everything else is shared by every member.
pub(crate) fn projection(
    conn: &Connection,
    state: ChatState,
    chat_id: &str,
    me: &Actor,
    roster: &Roster,
    presence: Vec<Presence>,
) -> R<Snapshot> {
    let (follows, cursors) = member_marks(conn, chat_id, &me.id)?;
    let mut threads = Vec::with_capacity(state.threads.len());
    for (mut thread, seqs) in state.threads {
        let seen = cursors.get(&thread.id).copied().unwrap_or(0);
        thread.following = follows.get(&thread.id).copied().unwrap_or(false);
        thread.unread = thread
            .replies
            .iter()
            .zip(&seqs)
            .filter(|(reply, seq)| **seq > seen && reply.author.id != me.id)
            .count() as u64;
        threads.push(thread);
    }
    let eligible = me.is_user() && roster.admits(&me.id);
    let mut runs = state.runs;
    for run in &mut runs {
        let open = !run_status_terminal(&run.status);
        if let Some(approval) = run.approval.as_mut() {
            approval.can_take_over = open && eligible && approval.owner_id != me.id;
        }
    }
    Ok(Snapshot {
        chat_id: chat_id.to_string(),
        revision: state.revision,
        me: me.clone(),
        members: roster.members.clone(),
        agents: roster.agents.clone(),
        threads,
        reactions: state.reactions,
        decisions: state.decisions,
        questions: state.questions,
        assignments: state.assignments,
        presence,
        runs,
    })
}

#[derive(Clone, Debug)]
struct ThreadRef {
    id: String,
    message_id: String,
}

fn find_thread(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    key: &str,
) -> R<Option<ThreadRef>> {
    conn.query_row(
        "SELECT id, message_id FROM threads WHERE chat_id=?1 AND message_id=?2 AND anchor_key=?3",
        [chat_id, message_id, key],
        |row| {
            Ok(ThreadRef {
                id: row.get(0)?,
                message_id: row.get(1)?,
            })
        },
    )
    .optional()
    .db()
}

fn thread_by_id(conn: &Connection, chat_id: &str, thread_id: &str) -> R<ThreadRef> {
    conn.query_row(
        "SELECT id, message_id FROM threads WHERE chat_id=?1 AND id=?2",
        [chat_id, thread_id],
        |row| {
            Ok(ThreadRef {
                id: row.get(0)?,
                message_id: row.get(1)?,
            })
        },
    )
    .optional()
    .db()?
    .ok_or_else(|| not_found(format!("thread `{thread_id}`")))
}

/// One stored thread with every reply, unprojected.
fn load_thread(conn: &Connection, chat_id: &str, thread_id: &str) -> R<Thread> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT id, message_id, anchor FROM threads WHERE chat_id=?1 AND id=?2",
            [chat_id, thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .db()?;
    let (id, message_id, anchor) = row.ok_or_else(|| not_found(format!("thread `{thread_id}`")))?;
    let anchor = anchor.as_deref().map(decode::<Anchor>).transpose()?;
    let mut thread = Thread {
        id,
        message_id,
        anchor,
        ..Default::default()
    };
    let mut stmt = conn
        .prepare_cached("SELECT document FROM replies WHERE thread_id=?1 ORDER BY seq")
        .db()?;
    let rows = stmt
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .db()?;
    for row in rows {
        thread.replies.push(decode(&row.db()?)?);
    }
    Ok(thread)
}

fn last_seq(conn: &Connection, thread_id: &str) -> R<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM replies WHERE thread_id=?1",
        [thread_id],
        |row| row.get(0),
    )
    .db()
}

#[derive(Clone, Debug)]
struct RunRow {
    run: Run,
    /// The sanitized Ask that started the run.
    request: Value,
    /// Approval ids already answered, cleared or superseded; a stale runner
    /// copy of one of them never comes back.
    answered: Vec<String>,
}

fn load_run(conn: &Connection, chat_id: &str, run_id: &str) -> R<RunRow> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT document, request, answered FROM runs WHERE chat_id=?1 AND id=?2",
            [chat_id, run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .db()?;
    let (document, request, answered) = row.ok_or_else(|| not_found(format!("run `{run_id}`")))?;
    Ok(RunRow {
        run: decode(&document)?,
        request: decode(&request)?,
        answered: decode(&answered)?,
    })
}

fn insert_run(conn: &Connection, chat_id: &str, row: &RunRow) -> R<()> {
    conn.execute(
        "INSERT INTO runs(id, chat_id, terminal, document, request, answered) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            row.run.id,
            chat_id,
            run_status_terminal(&row.run.status) as i64,
            encode(&row.run)?,
            encode(&row.request)?,
            encode(&row.answered)?,
        ],
    )
    .db()?;
    Ok(())
}

fn save_run(conn: &Connection, chat_id: &str, row: &RunRow) -> R<()> {
    conn.execute(
        "UPDATE runs SET terminal=?3, document=?4, answered=?5 WHERE chat_id=?1 AND id=?2",
        params![
            chat_id,
            row.run.id,
            run_status_terminal(&row.run.status) as i64,
            encode(&row.run)?,
            encode(&row.answered)?,
        ],
    )
    .db()?;
    Ok(())
}

fn set_follow(
    conn: &Connection,
    chat_id: &str,
    thread_id: &str,
    account: &str,
    following: bool,
) -> R<()> {
    conn.execute(
        "INSERT INTO follows(chat_id, thread_id, account_id, following) VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET following=excluded.following",
        params![chat_id, thread_id, account, following as i64],
    )
    .db()?;
    Ok(())
}

/// Contributors follow a thread unless they already chose otherwise.
fn follow_if_new(conn: &Connection, chat_id: &str, thread_id: &str, account: &str) -> R<()> {
    conn.execute(
        "INSERT OR IGNORE INTO follows(chat_id, thread_id, account_id, following) VALUES(?1, ?2, ?3, 1)",
        params![chat_id, thread_id, account],
    )
    .db()?;
    Ok(())
}

/// Moves `account`'s read cursor of a thread forward to `seq`; never back.
/// Returns whether it moved.
fn mark_seen(
    conn: &Connection,
    chat_id: &str,
    thread_id: &str,
    account: &str,
    seq: i64,
) -> R<bool> {
    let current: Option<i64> = conn
        .query_row(
            "SELECT seen_seq FROM cursors WHERE thread_id=?1 AND account_id=?2",
            [thread_id, account],
            |row| row.get(0),
        )
        .optional()
        .db()?;
    if seq <= current.unwrap_or(0) {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO cursors(chat_id, thread_id, account_id, seen_seq) VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET seen_seq=MAX(seen_seq, excluded.seen_seq)",
        params![chat_id, thread_id, account, seq],
    )
    .db()?;
    Ok(true)
}

fn followers(conn: &Connection, thread_id: &str) -> R<Vec<String>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT account_id FROM follows WHERE thread_id=?1 AND following=1 ORDER BY account_id",
        )
        .db()?;
    let rows = stmt
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .db()?;
    rows.map(|row| row.db()).collect()
}

// ---------------------------------------------------------------------------
// Inbox rows

fn add_inbox(
    conn: &Connection,
    fx: &mut Effects,
    account: &str,
    mut item: InboxItem,
    dedup_key: &str,
) -> R<()> {
    if account.trim().is_empty() {
        return Ok(());
    }
    if item.id.is_empty() {
        item.id = new_id("inb");
    }
    item.read = false;
    let added = conn
        .execute(
            "INSERT OR IGNORE INTO inbox(id, account_id, chat_id, thread_id, dedup_key, read, document)
             VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![item.id, account, item.chat_id, item.thread_id, dedup_key, encode(&item)?],
        )
        .db()?;
    if added > 0 {
        fx.inbox_accounts.insert(account.to_string());
    }
    Ok(())
}

/// Marks read every unread item whose dedup key starts with `prefix`, for one
/// account or for everyone.
fn read_inbox_prefix(
    conn: &Connection,
    fx: &mut Effects,
    account: Option<&str>,
    prefix: &str,
) -> R<()> {
    let length = prefix.chars().count() as i64;
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT account_id FROM inbox
             WHERE read=0 AND substr(dedup_key, 1, ?2)=?1 AND (?3 IS NULL OR account_id=?3)",
        )
        .db()?;
    let accounts: Vec<String> = stmt
        .query_map(params![prefix, length, account], |row| row.get(0))
        .db()?
        .collect::<rusqlite::Result<_>>()
        .db()?;
    conn.execute(
        "UPDATE inbox SET read=1
         WHERE read=0 AND substr(dedup_key, 1, ?2)=?1 AND (?3 IS NULL OR account_id=?3)",
        params![prefix, length, account],
    )
    .db()?;
    fx.inbox_accounts.extend(accounts);
    Ok(())
}

fn approval_key(run_id: &str, approval_id: &str) -> String {
    format!("approval:{run_id}:{approval_id}:")
}

fn notify_approval(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    thread: &ThreadRef,
    run: &Run,
    now: u64,
) -> R<()> {
    let Some(approval) = run.approval.as_ref() else {
        return Ok(());
    };
    let item = InboxItem {
        id: String::new(),
        chat_id: chat_id.to_string(),
        message_id: thread.message_id.clone(),
        kind: "approval".into(),
        title: format!("Approval needed: {}", snippet(&approval.text)),
        created_at_ms: now,
        read: false,
        thread_id: Some(thread.id.clone()),
    };
    let key = format!(
        "{}{}",
        approval_key(&run.id, &approval.id),
        approval.owner_id
    );
    add_inbox(conn, fx, &approval.owner_id, item, &key)
}

/// Inbox items of a new reply: mentions, then followers. `skip` never gets one.
fn notify_reply(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    thread: &ThreadRef,
    reply: &Reply,
    roster: &Roster,
    skip: &[&str],
) -> R<()> {
    let title = format!("{}: {}", display_name(&reply.author), snippet(&reply.body));
    let item = |kind: &str| InboxItem {
        id: String::new(),
        chat_id: chat_id.to_string(),
        message_id: thread.message_id.clone(),
        kind: kind.to_string(),
        title: title.clone(),
        created_at_ms: reply.created_at_ms,
        read: false,
        thread_id: Some(thread.id.clone()),
    };
    let skipped = |id: &str| id == reply.author.id || skip.contains(&id) || roster.is_agent(id);
    for mention in &reply.mentions {
        if !skipped(mention) {
            add_inbox(
                conn,
                fx,
                mention,
                item("mention"),
                &format!("mention:{}", reply.id),
            )?;
        }
    }
    for follower in followers(conn, &thread.id)? {
        if !skipped(&follower) && !reply.mentions.contains(&follower) {
            add_inbox(
                conn,
                fx,
                &follower,
                item("reply"),
                &format!("reply:{}", reply.id),
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command execution (one transaction)

/// What a committed command still has to do once every lock is released.
#[derive(Debug)]
pub(crate) enum Post {
    /// Start the run of a new Ask.
    Start {
        run: Run,
        thread: Thread,
        cmd: Value,
    },
    /// Let the runner act on a stop, takeover or approval answer.
    Control { run: Run, cmd: Value, undo: Undo },
    /// Deliver an assignment to an agent (durable outbox row `outbox_id`).
    Dispatch {
        outbox_id: String,
        assignment: Assignment,
    },
    /// A reaction that actually changed.
    Reaction {
        message_id: String,
        emoji: String,
        add: bool,
    },
}

/// How to settle a run if the runner refuses a control command.
#[derive(Clone, Debug)]
pub(crate) enum Undo {
    /// Keep the stop; note the runner's error on the run.
    Note,
    /// Give the approval back to the owner it was taken from.
    Takeover {
        approval_id: String,
        previous_owner: String,
    },
    /// Reopen the answered approval.
    Answer { approval: Approval },
}

#[derive(Debug, Default)]
pub(crate) struct Effects {
    pub revision: u64,
    pub changed: bool,
    /// The request was already applied; nothing changed now.
    pub replay: bool,
    pub post: Vec<Post>,
    pub inbox_accounts: BTreeSet<String>,
}

pub(crate) type WorkflowFn =
    fn(&mut Snapshot, &Actor, &Value) -> Result<Vec<(String, InboxItem)>, String>;

/// What the guarded preparation learned from the frozen Ask context.
#[derive(Clone, Debug, Default)]
pub(crate) struct FrozenFacts {
    pub model: String,
    pub has_anchor: bool,
}

/// One command with everything resolved before the transaction.
pub(crate) struct Ctx {
    pub chat_id: String,
    /// Server-resolved caller (`resolve_actor`).
    pub actor: Actor,
    pub cmd: Value,
    pub roster: Roster,
    /// Message id `history::validate_anchor` accepted under the history guard.
    pub validated: Option<String>,
    /// Facts of `runner::freeze` for an Ask without `agent_id`.
    pub frozen: Option<FrozenFacts>,
    /// React on a main message: the content digest of its current version.
    pub reaction_digest: Option<String>,
    pub now: u64,
    pub workflow: WorkflowFn,
}

/// Applies one command atomically. A repeated `(actor, request_id)` with the
/// same content is a replay (it re-offers undelivered assignment dispatches);
/// with different content it is a conflict.
pub(crate) fn execute(conn: &mut Connection, ctx: &Ctx) -> R<Effects> {
    let kind = command_type(&ctx.cmd)?;
    authorize(&ctx.actor, &kind)?;
    let request = request_id(&ctx.cmd)?;
    let fingerprint = fingerprint(&ctx.cmd);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .db()?;
    let previous: Option<String> = tx
        .query_row(
            "SELECT fingerprint FROM requests WHERE chat_id=?1 AND actor_id=?2 AND request_id=?3",
            [&ctx.chat_id, &ctx.actor.id, &request],
            |row| row.get(0),
        )
        .optional()
        .db()?;
    if let Some(previous) = previous {
        if previous != fingerprint {
            return Err(conflict(
                "`request_id` was already used for a different command",
            ));
        }
        let post = pending_dispatches(&tx, &ctx.chat_id, &ctx.actor.id, &request)?;
        let revision = revision(&tx, &ctx.chat_id)?;
        return Ok(Effects {
            revision,
            replay: true,
            post,
            ..Default::default()
        });
    }
    let mut fx = Effects::default();
    dispatch_command(&tx, ctx, &kind, &request, &mut fx)?;
    fx.revision = if fx.changed {
        bump(&tx, &ctx.chat_id)?
    } else {
        revision(&tx, &ctx.chat_id)?
    };
    tx.execute(
        "INSERT INTO requests(chat_id, actor_id, request_id, fingerprint, created_at_ms) VALUES(?1, ?2, ?3, ?4, ?5)",
        params![ctx.chat_id, ctx.actor.id, request, fingerprint, sql_ms(ctx.now)],
    )
    .db()?;
    tx.execute(
        "DELETE FROM requests WHERE created_at_ms < ?1",
        [sql_ms(ctx.now.saturating_sub(REQUEST_RETENTION_MS))],
    )
    .db()?;
    tx.commit().db()?;
    Ok(fx)
}

fn dispatch_command(
    conn: &Connection,
    ctx: &Ctx,
    kind: &str,
    request: &str,
    fx: &mut Effects,
) -> R<()> {
    match kind {
        cmds::REPLY => reply(conn, ctx, fx),
        cmds::ASK => ask(conn, ctx, request, fx),
        cmds::REACT => react(conn, ctx, fx),
        cmds::FOLLOW => follow(conn, ctx, fx),
        cmds::SEEN => seen(conn, ctx, fx),
        cmds::READ_INBOX => read_inbox(conn, ctx, fx),
        cmds::CANCEL_RUN => cancel_run(conn, ctx, fx),
        cmds::TAKEOVER => takeover(conn, ctx, fx),
        cmds::APPROVE | cmds::DENY => answer_approval(conn, ctx, fx),
        cmds::PROPOSE
        | cmds::RESOLVE
        | cmds::QUESTION
        | cmds::VOTE
        | cmds::ASSIGN
        | cmds::RESPOND => workflow(conn, ctx, kind, request, fx),
        other => Err(format!("unsupported command `{other}`")),
    }
}

/// The thread of `(message, anchor)`, opened by this first contribution when
/// missing. Opening requires the message to have passed
/// `history::validate_anchor` under the history guard; the unique index
/// keeps one thread per anchor even across processes.
fn ensure_thread(
    conn: &Connection,
    ctx: &Ctx,
    fx: &mut Effects,
    message_id: &str,
    anchor: Option<&Anchor>,
) -> R<ThreadRef> {
    let key = anchor_key(anchor);
    if let Some(found) = find_thread(conn, &ctx.chat_id, message_id, &key)? {
        return Ok(found);
    }
    if ctx.validated.as_deref() != Some(message_id) {
        return Err(conflict(
            "the anchor message was not validated under the history lock; retry",
        ));
    }
    let id = new_id("thr");
    let anchor_json = anchor.map(encode::<Anchor>).transpose()?;
    conn.execute(
        "INSERT INTO threads(id, chat_id, message_id, anchor_key, anchor, created_at_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, ctx.chat_id, message_id, key, anchor_json, sql_ms(ctx.now)],
    )
    .db()?;
    fx.changed = true;
    Ok(ThreadRef {
        id,
        message_id: message_id.to_string(),
    })
}

fn append_reply(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    thread: &ThreadRef,
    reply: &Reply,
    roster: &Roster,
    skip: &[&str],
) -> R<i64> {
    conn.execute(
        "INSERT INTO replies(id, chat_id, thread_id, document) VALUES(?1, ?2, ?3, ?4)",
        params![reply.id, chat_id, thread.id, encode(reply)?],
    )
    .db()?;
    let seq = conn.last_insert_rowid();
    if reply.author.is_user() {
        follow_if_new(conn, chat_id, &thread.id, &reply.author.id)?;
        mark_seen(conn, chat_id, &thread.id, &reply.author.id, seq)?;
    }
    notify_reply(conn, fx, chat_id, thread, reply, roster, skip)?;
    fx.changed = true;
    Ok(seq)
}

fn reply(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let cmd = &ctx.cmd;
    let message_id = id_field(cmd, "message_id")?;
    let body = body_field(cmd, MAX_BODY_BYTES)?;
    let mentions = mentions_field(cmd, &ctx.roster)?;
    let anchor = anchor_field(cmd, &ctx.chat_id, &message_id)?;
    let thread = ensure_thread(conn, ctx, fx, &message_id, anchor.as_ref())?;
    let reply = Reply {
        id: new_id("rep"),
        author: ctx.actor.clone(),
        body,
        created_at_ms: ctx.now,
        mentions,
        ask: None,
        run_id: None,
    };
    append_reply(conn, fx, &ctx.chat_id, &thread, &reply, &ctx.roster, &[])?;
    Ok(())
}

fn ask(conn: &Connection, ctx: &Ctx, request: &str, fx: &mut Effects) -> R<()> {
    let cmd = &ctx.cmd;
    let message_id = id_field(cmd, "message_id")?;
    let body = body_field(cmd, MAX_BODY_BYTES)?;
    let mentions = mentions_field(cmd, &ctx.roster)?;
    let anchor = anchor_field(cmd, &ctx.chat_id, &message_id)?;
    let agent_id = opt_id(cmd, "agent_id")?;
    let mut models = models_field(cmd)?;
    let mode = opt_str(cmd, "mode")?
        .map(|mode| mode.trim().to_string())
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| MODE_INDEPENDENT.to_string());
    if ![MODE_INDEPENDENT, MODE_DISCUSSION, MODE_CONSENSUS].contains(&mode.as_str()) {
        return Err(format!("unsupported mode `{}`", snippet(&mode)));
    }
    let turn_cap = opt_u64(cmd, "turn_cap")?.unwrap_or(u64::from(DEFAULT_TURN_CAP));
    if turn_cap == 0 || turn_cap > u64::from(MAX_TURN_CAP) {
        return Err(format!("`turn_cap` must be between 1 and {MAX_TURN_CAP}"));
    }
    match &agent_id {
        Some(agent) => {
            if *agent == ctx.chat_id {
                return Err(forbidden("a chat cannot ask itself from its own threads"));
            }
            if ctx.roster.agent(agent).is_none() {
                return Err(not_found(format!("unknown agent `{agent}`")));
            }
            if !models.is_empty() {
                return Err("ask either `models` or `agent_id`, not both".into());
            }
            models = vec![agent_model(agent)];
        }
        None => {
            let frozen = ctx
                .frozen
                .as_ref()
                .ok_or_else(|| unavailable("the Ask context was not frozen"))?;
            if !frozen.has_anchor {
                return Err(conflict(
                    "the anchor message is not in the frozen conversation",
                ));
            }
            if models.is_empty() {
                let model = frozen.model.trim();
                if model.is_empty() {
                    return Err("choose a model: this chat has no model".into());
                }
                models.push(model.to_string());
            }
        }
    }
    let thread = ensure_thread(conn, ctx, fx, &message_id, anchor.as_ref())?;
    let run_id = new_id("run");
    let question = Reply {
        id: new_id("rep"),
        author: ctx.actor.clone(),
        body: body.clone(),
        created_at_ms: ctx.now,
        mentions: mentions.clone(),
        ask: Some(true),
        run_id: Some(run_id.clone()),
    };
    append_reply(conn, fx, &ctx.chat_id, &thread, &question, &ctx.roster, &[])?;
    let run = Run {
        id: run_id,
        thread_id: thread.id.clone(),
        question_id: question.id.clone(),
        requester_id: ctx.actor.id.clone(),
        status: RUN_RUNNING.into(),
        mode: mode.clone(),
        models: models.clone(),
        turns: 0,
        turn_cap: turn_cap as u32,
        detail: None,
        approval: None,
    };
    let request_cmd = json!({
        "type": cmds::ASK,
        "request_id": request,
        "message_id": message_id,
        "body": body,
        "mentions": mentions,
        "anchor": anchor,
        "models": models,
        "mode": mode,
        "turn_cap": turn_cap,
        "agent_id": agent_id,
    });
    let row = RunRow {
        run: run.clone(),
        request: request_cmd.clone(),
        answered: Vec::new(),
    };
    insert_run(conn, &ctx.chat_id, &row)?;
    let thread = load_thread(conn, &ctx.chat_id, &thread.id)?;
    fx.post.push(Post::Start {
        run,
        thread,
        cmd: request_cmd,
    });
    Ok(())
}

fn reply_by_id(conn: &Connection, chat_id: &str, reply_id: &str) -> R<Option<(String, Reply)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT thread_id, document FROM replies WHERE chat_id=?1 AND id=?2",
            [chat_id, reply_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .db()?;
    row.map(|(thread_id, document)| Ok((thread_id, decode(&document)?)))
        .transpose()
}

fn has_thread(conn: &Connection, chat_id: &str, message_id: &str) -> R<bool> {
    conn.query_row(
        "SELECT 1 FROM threads WHERE chat_id=?1 AND message_id=?2 LIMIT 1",
        [chat_id, message_id],
        |_| Ok(()),
    )
    .optional()
    .db()
    .map(|found| found.is_some())
}

/// Content digest of one version of a main message: role, text (with image
/// placeholders) and tool calls. A same-id rewrite changes it; saving and
/// reloading the chat, timing and usage metadata do not.
pub(crate) fn message_digest(message: &crate::call_validation::ChatMessage) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(message.role.as_bytes());
    hasher.update([0x1f]);
    hasher.update(message.content.to_text_with_image_placeholders().as_bytes());
    for call in message.tool_calls.iter().flatten() {
        for part in [&call.id, &call.function.name, &call.function.arguments] {
            hasher.update([0x1e]);
            hasher.update(part.as_bytes());
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Digests of the user and assistant rows among `ids` (the last row wins
/// when an id repeats, as in history lookups).
pub(crate) fn digests_of(
    messages: &[crate::call_validation::ChatMessage],
    ids: &HashSet<String>,
) -> HashMap<String, String> {
    messages
        .iter()
        .filter(|message| matches!(message.role.as_str(), "user" | "assistant"))
        .filter(|message| ids.contains(&message.message_id))
        .map(|message| (message.message_id.clone(), message_digest(message)))
        .collect()
}

/// Current digests of the main messages `ids` of `chat_id`: from the live
/// session, else read from the saved trajectory (no session is opened).
/// `None` when the chat has no history to compare with.
async fn message_digests(
    app: &AppState,
    chat_id: &str,
    ids: &HashSet<String>,
) -> R<Option<HashMap<String, String>>> {
    let live = app.chat.sessions.read().await.get(chat_id).cloned();
    if let Some(session) = live {
        let session = session.lock().await;
        if !session.closed {
            return Ok(Some(digests_of(&session.messages, ids)));
        }
    }
    let saved = Box::pin(crate::chat::trajectories::load_trajectory_for_chat(
        app.gcx.clone(),
        chat_id,
    ))
    .await;
    Ok(saved.map(|saved| digests_of(&saved.messages, ids)))
}

/// Keeps reply reactions and main-message reactions whose message still has
/// the version they were given to. A reaction never transfers to a rewritten
/// body or survives the removal of its message.
pub(crate) fn retain_current_reactions(
    reactions: &mut Vec<Reaction>,
    digests: &[Option<String>],
    current: &HashMap<String, String>,
) {
    let mut index = 0;
    reactions.retain(|reaction| {
        let keep = match digests.get(index) {
            Some(Some(digest)) => current.get(&reaction.message_id) == Some(digest),
            _ => true,
        };
        index += 1;
        keep
    });
}

/// Toggles one actor's emoji on a main message or reply. Reactions never
/// open a thread or lock a message. A main-message reaction is bound to the
/// message version it was given to (`ctx.reaction_digest`); reactions to an
/// earlier version are dropped instead of carrying over.
fn react(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let target = id_field(&ctx.cmd, "message_id")?;
    let emoji = emoji_field(&ctx.cmd)?;
    let add = req_bool(&ctx.cmd, "add")?;
    let reply = reply_by_id(conn, &ctx.chat_id, &target)?;
    let known = reply.is_some()
        || has_thread(conn, &ctx.chat_id, &target)?
        || ctx.validated.as_deref() == Some(target.as_str());
    if !known {
        return Err(not_found(format!("message `{target}`")));
    }
    let digest = match &reply {
        Some(_) => None,
        None => Some(
            ctx.reaction_digest
                .clone()
                .ok_or_else(|| unavailable("the message's current version could not be read"))?,
        ),
    };
    let visible = if add {
        if let Some(digest) = &digest {
            // Reactions to an earlier version were never shown for this one.
            conn.execute(
                "DELETE FROM reactions WHERE chat_id=?1 AND target_id=?2
                 AND target_digest IS NOT NULL AND target_digest<>?3",
                params![ctx.chat_id, target, digest],
            )
            .db()?;
        }
        let added = conn
            .execute(
                "INSERT OR IGNORE INTO reactions(chat_id, target_id, emoji, actor_id, actor, target_digest)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![ctx.chat_id, target, emoji, ctx.actor.id, encode(&ctx.actor)?, digest],
            )
            .db()?;
        added > 0
    } else {
        let removed: Option<Option<String>> = conn
            .query_row(
                "SELECT target_digest FROM reactions
                 WHERE chat_id=?1 AND target_id=?2 AND emoji=?3 AND actor_id=?4",
                params![ctx.chat_id, target, emoji, ctx.actor.id],
                |row| row.get(0),
            )
            .optional()
            .db()?;
        conn.execute(
            "DELETE FROM reactions WHERE chat_id=?1 AND target_id=?2 AND emoji=?3 AND actor_id=?4",
            params![ctx.chat_id, target, emoji, ctx.actor.id],
        )
        .db()?;
        match removed {
            None => false,
            // A reaction to an earlier version was not shown; removing it is silent.
            Some(Some(stored)) => digest.as_ref() == Some(&stored),
            Some(None) => true,
        }
    };
    if !visible {
        return Ok(());
    }
    fx.changed = true;
    fx.post.push(Post::Reaction {
        message_id: target.clone(),
        emoji: emoji.clone(),
        add,
    });
    let Some((thread_id, reply)) = reply.filter(|_| add) else {
        return Ok(());
    };
    if !reply.author.is_user() || reply.author.id == ctx.actor.id {
        return Ok(());
    }
    let thread = thread_by_id(conn, &ctx.chat_id, &thread_id)?;
    let item = InboxItem {
        id: String::new(),
        chat_id: ctx.chat_id.clone(),
        message_id: thread.message_id,
        kind: "reaction".into(),
        title: format!(
            "{} reacted {emoji} to: {}",
            display_name(&ctx.actor),
            snippet(&reply.body)
        ),
        created_at_ms: ctx.now,
        read: false,
        thread_id: Some(thread_id),
    };
    let key = format!("reaction:{target}:{emoji}:{}", ctx.actor.id);
    add_inbox(conn, fx, &reply.author.id, item, &key)
}

fn follow(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let thread_id = id_field(&ctx.cmd, "thread_id")?;
    let following = req_bool(&ctx.cmd, "following")?;
    let thread = thread_by_id(conn, &ctx.chat_id, &thread_id)?;
    set_follow(conn, &ctx.chat_id, &thread.id, &ctx.actor.id, following)?;
    fx.changed = true;
    Ok(())
}

/// The store sequence number of reply `reply_id` of this chat's thread.
fn reply_seq(conn: &Connection, chat_id: &str, thread_id: &str, reply_id: &str) -> R<i64> {
    conn.query_row(
        "SELECT seq FROM replies WHERE chat_id=?1 AND thread_id=?2 AND id=?3",
        [chat_id, thread_id, reply_id],
        |row| row.get(0),
    )
    .optional()
    .db()?
    .ok_or_else(|| not_found(format!("reply `{reply_id}` in this thread")))
}

/// Advances the caller's read cursor of a thread, monotonically.
///
/// Automatic (the client saw the thread): through `through_reply_id`, the
/// last reply it rendered, or the latest reply when absent. It marks read
/// only the mention, reply and answer items of replies up to that point, so
/// later deliveries and approval, workflow, run and reaction items stay
/// unread. `all: true` is the explicit "mark thread read": through the latest
/// reply, clearing every item of the thread.
fn seen(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let thread_id = id_field(&ctx.cmd, "thread_id")?;
    let through = opt_id(&ctx.cmd, "through_reply_id")?;
    let all = opt_bool(&ctx.cmd, "all")?.unwrap_or(false);
    if all && through.is_some() {
        return Err("`all` and `through_reply_id` cannot be combined".into());
    }
    let thread = thread_by_id(conn, &ctx.chat_id, &thread_id)?;
    let seq = match &through {
        Some(reply_id) => reply_seq(conn, &ctx.chat_id, &thread.id, reply_id)?,
        None => last_seq(conn, &thread.id)?,
    };
    let advanced = mark_seen(conn, &ctx.chat_id, &thread.id, &ctx.actor.id, seq)?;
    let read = if all {
        conn.execute(
            "UPDATE inbox SET read=1 WHERE account_id=?1 AND chat_id=?2 AND thread_id=?3 AND read=0",
            params![ctx.actor.id, ctx.chat_id, thread.id],
        )
        .db()?
    } else {
        conn.execute(
            "UPDATE inbox SET read=1
             WHERE account_id=?1 AND chat_id=?2 AND thread_id=?3 AND read=0
               AND EXISTS (
                 SELECT 1 FROM replies r
                 WHERE r.chat_id=?2 AND r.thread_id=?3 AND r.seq<=?4
                   AND inbox.dedup_key IN ('mention:' || r.id, 'reply:' || r.id, 'answer:' || r.id))",
            params![ctx.actor.id, ctx.chat_id, thread.id, seq],
        )
        .db()?
    };
    if read > 0 {
        fx.inbox_accounts.insert(ctx.actor.id.clone());
    }
    fx.changed = advanced;
    Ok(())
}

fn read_inbox(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let item_id = id_field(&ctx.cmd, "item_id")?;
    let found = conn
        .execute(
            "UPDATE inbox SET read=1 WHERE id=?1 AND account_id=?2 AND chat_id=?3",
            params![item_id, ctx.actor.id, ctx.chat_id],
        )
        .db()?;
    if found == 0 {
        return Err(not_found(format!("inbox item `{item_id}`")));
    }
    fx.inbox_accounts.insert(ctx.actor.id.clone());
    Ok(())
}

fn open_run(conn: &Connection, ctx: &Ctx) -> R<RunRow> {
    let run_id = id_field(&ctx.cmd, "run_id")?;
    let row = load_run(conn, &ctx.chat_id, &run_id)?;
    if run_status_terminal(&row.run.status) {
        return Err(conflict("run is terminal"));
    }
    Ok(row)
}

fn notify_requester(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    run: &Run,
    title: String,
    now: u64,
) -> R<()> {
    let thread = thread_by_id(conn, chat_id, &run.thread_id)?;
    let item = InboxItem {
        id: String::new(),
        chat_id: chat_id.to_string(),
        message_id: thread.message_id,
        kind: "run".into(),
        title,
        created_at_ms: now,
        read: false,
        thread_id: Some(thread.id),
    };
    let key = format!("run:{}:{}", run.id, run.status);
    add_inbox(conn, fx, &run.requester_id, item, &key)
}

/// Stops a run first, durably: no answer can publish after this commits,
/// whatever the runner does with the stop.
fn cancel_run(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let mut row = open_run(conn, ctx)?;
    if let Some(approval) = row.run.approval.take() {
        read_inbox_prefix(conn, fx, None, &approval_key(&row.run.id, &approval.id))?;
        row.answered.push(approval.id);
    }
    row.run.status = RUN_CANCELLED.into();
    row.run.detail = Some(format!("Stopped by {}", display_name(&ctx.actor)));
    save_run(conn, &ctx.chat_id, &row)?;
    if row.run.requester_id != ctx.actor.id {
        let title = format!("Run stopped by {}", display_name(&ctx.actor));
        notify_requester(conn, fx, &ctx.chat_id, &row.run, title, ctx.now)?;
    }
    fx.changed = true;
    fx.post.push(Post::Control {
        run: row.run,
        cmd: ctx.cmd.clone(),
        undo: Undo::Note,
    });
    Ok(())
}

/// Atomically moves a pending approval to the caller. The former owner's
/// answer is stale from this commit on.
fn takeover(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let approval_id = id_field(&ctx.cmd, "approval_id")?;
    let mut row = open_run(conn, ctx)?;
    if !ctx.roster.admits(&ctx.actor.id) {
        return Err(forbidden("only chat members can take over an approval"));
    }
    let approval = row
        .run
        .approval
        .as_mut()
        .filter(|approval| approval.id == approval_id)
        .ok_or_else(|| conflict("the approval is no longer pending"))?;
    if approval.owner_id == ctx.actor.id {
        return Err(conflict("you already own this approval"));
    }
    let previous_owner = std::mem::replace(&mut approval.owner_id, ctx.actor.id.clone());
    read_inbox_prefix(
        conn,
        fx,
        Some(&previous_owner),
        &approval_key(&row.run.id, &approval_id),
    )?;
    save_run(conn, &ctx.chat_id, &row)?;
    let thread = thread_by_id(conn, &ctx.chat_id, &row.run.thread_id)?;
    notify_approval(conn, fx, &ctx.chat_id, &thread, &row.run, ctx.now)?;
    fx.changed = true;
    let undo = Undo::Takeover {
        approval_id,
        previous_owner,
    };
    fx.post.push(Post::Control {
        run: row.run,
        cmd: ctx.cmd.clone(),
        undo,
    });
    Ok(())
}

/// Claims the one valid answer to a pending approval: only its current owner
/// may answer, and only once.
fn answer_approval(conn: &Connection, ctx: &Ctx, fx: &mut Effects) -> R<()> {
    let approval_id = id_field(&ctx.cmd, "approval_id")?;
    let mut row = open_run(conn, ctx)?;
    let approval = row
        .run
        .approval
        .clone()
        .filter(|approval| approval.id == approval_id)
        .ok_or_else(|| conflict("the approval is no longer pending"))?;
    if approval.owner_id != ctx.actor.id {
        return Err(forbidden(
            "only the approval owner can answer it; take it over first",
        ));
    }
    let before = row.run.clone();
    row.run.approval = None;
    if row.run.status == RUN_WAITING {
        row.run.status = RUN_RUNNING.into();
    }
    row.answered.push(approval_id.clone());
    read_inbox_prefix(conn, fx, None, &approval_key(&row.run.id, &approval_id))?;
    save_run(conn, &ctx.chat_id, &row)?;
    fx.changed = true;
    fx.post.push(Post::Control {
        run: before,
        cmd: ctx.cmd.clone(),
        undo: Undo::Answer {
            approval,
        },
    });
    Ok(())
}

trait Record: Serialize + Clone + PartialEq {
    fn record_id(&self) -> &str;
    fn record_message(&self) -> &str;
}

impl Record for Decision {
    fn record_id(&self) -> &str {
        &self.id
    }
    fn record_message(&self) -> &str {
        &self.message_id
    }
}

impl Record for Question {
    fn record_id(&self) -> &str {
        &self.id
    }
    fn record_message(&self) -> &str {
        &self.message_id
    }
}

impl Record for Assignment {
    fn record_id(&self) -> &str {
        &self.id
    }
    fn record_message(&self) -> &str {
        &self.message_id
    }
}

/// Writes what the workflow changed. Records are append-only: one the
/// workflow dropped or moved to another message is an error. Returns the
/// records it created.
fn persist_records<T: Record>(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    kind: &str,
    before: &[T],
    after: &[T],
    threads: &HashSet<String>,
) -> R<Vec<T>> {
    let mut ids = HashSet::new();
    for record in after {
        if record.record_id().trim().is_empty() || !ids.insert(record.record_id()) {
            return Err(unavailable(format!(
                "workflow produced an invalid {kind} id"
            )));
        }
    }
    if let Some(dropped) = before.iter().find(|old| !ids.contains(old.record_id())) {
        return Err(unavailable(format!(
            "workflow dropped {kind} `{}`",
            dropped.record_id()
        )));
    }
    let mut created = Vec::new();
    for record in after {
        match before
            .iter()
            .find(|old| old.record_id() == record.record_id())
        {
            None => {
                if !threads.contains(record.record_message()) {
                    return Err(not_found(format!("the {kind}'s message has no thread")));
                }
                conn.execute(
                    "INSERT INTO records(chat_id, kind, id, document) VALUES(?1, ?2, ?3, ?4)",
                    params![chat_id, kind, record.record_id(), encode(record)?],
                )
                .db()?;
                fx.changed = true;
                created.push(record.clone());
            }
            Some(old) if old != record => {
                if old.record_message() != record.record_message() {
                    return Err(unavailable(format!(
                        "workflow moved {kind} `{}`",
                        record.record_id()
                    )));
                }
                conn.execute(
                    "UPDATE records SET document=?4 WHERE chat_id=?1 AND kind=?2 AND id=?3",
                    params![chat_id, kind, record.record_id(), encode(record)?],
                )
                .db()?;
                fx.changed = true;
            }
            Some(_) => {}
        }
    }
    Ok(created)
}

/// Writes the replies the workflow appended (an agent assignee's response).
/// Discussions and their earlier replies never change, and a new reply is
/// the caller's own. Accounts in `notified` already got an inbox item for
/// the event and are not told again.
fn persist_replies(
    conn: &Connection,
    fx: &mut Effects,
    ctx: &Ctx,
    before: &[(String, usize)],
    after: &[Thread],
    notified: &[&str],
) -> R<()> {
    let kept = before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|((id, count), thread)| *id == thread.id && thread.replies.len() >= *count);
    if !kept {
        return Err(unavailable("workflow changed a discussion"));
    }
    for ((_, count), thread) in before.iter().zip(after) {
        let target = ThreadRef {
            id: thread.id.clone(),
            message_id: thread.message_id.clone(),
        };
        for reply in &thread.replies[*count..] {
            if reply.author != ctx.actor
                || reply.id.trim().is_empty()
                || reply.body.trim().is_empty()
            {
                return Err(unavailable("workflow produced an invalid reply"));
            }
            append_reply(
                conn,
                fx,
                &ctx.chat_id,
                &target,
                reply,
                &ctx.roster,
                notified,
            )?;
        }
    }
    Ok(())
}

fn workflow(conn: &Connection, ctx: &Ctx, kind: &str, request: &str, fx: &mut Effects) -> R<()> {
    if matches!(kind, cmds::PROPOSE | cmds::QUESTION | cmds::ASSIGN) {
        let message_id = id_field(&ctx.cmd, "message_id")?;
        // An assignment opens the exact discussion it names; decisions and
        // questions open the plain one and may only name an existing anchor.
        let anchor = match kind {
            cmds::ASSIGN => anchor_field(&ctx.cmd, &ctx.chat_id, &message_id)?,
            _ => None,
        };
        ensure_thread(conn, ctx, fx, &message_id, anchor.as_ref())?;
    }
    let state = load_state(conn, &ctx.chat_id)?;
    let mut snapshot = projection(
        conn,
        state,
        &ctx.chat_id,
        &ctx.actor,
        &ctx.roster,
        Vec::new(),
    )?;
    let decisions = snapshot.decisions.clone();
    let questions = snapshot.questions.clone();
    let assignments = snapshot.assignments.clone();
    let discussions: Vec<(String, usize)> = snapshot
        .threads
        .iter()
        .map(|thread| (thread.id.clone(), thread.replies.len()))
        .collect();
    let deliveries = (ctx.workflow)(&mut snapshot, &ctx.actor, &ctx.cmd)?;
    let threads: HashSet<String> = snapshot
        .threads
        .iter()
        .map(|thread| thread.message_id.clone())
        .collect();
    persist_records(
        conn,
        fx,
        &ctx.chat_id,
        KIND_DECISION,
        &decisions,
        &snapshot.decisions,
        &threads,
    )?;
    persist_records(
        conn,
        fx,
        &ctx.chat_id,
        KIND_QUESTION,
        &questions,
        &snapshot.questions,
        &threads,
    )?;
    let created = persist_records(
        conn,
        fx,
        &ctx.chat_id,
        KIND_ASSIGNMENT,
        &assignments,
        &snapshot.assignments,
        &threads,
    )?;
    for assignment in created
        .into_iter()
        .filter(|assignment| assignment.assignee.is_agent())
    {
        let outbox_id = new_id("out");
        conn.execute(
            "INSERT INTO outbox(id, chat_id, actor_id, request_id, kind, payload, attempts, last_error)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, 0, NULL)",
            params![outbox_id, ctx.chat_id, ctx.actor.id, request, OUTBOX_ASSIGNMENT, encode(&assignment)?],
        )
        .db()?;
        fx.post.push(Post::Dispatch {
            outbox_id,
            assignment,
        });
    }
    let notified: Vec<&str> = deliveries
        .iter()
        .map(|(account, _)| account.as_str())
        .collect();
    persist_replies(conn, fx, ctx, &discussions, &snapshot.threads, &notified)?;
    for (account, mut item) in deliveries {
        item.chat_id = ctx.chat_id.clone();
        let key = if item.id.is_empty() {
            new_id("wf")
        } else {
            item.id.clone()
        };
        add_inbox(conn, fx, &account, item, &key)?;
    }
    Ok(())
}

fn pending_dispatches(
    conn: &Connection,
    chat_id: &str,
    actor_id: &str,
    request: &str,
) -> R<Vec<Post>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, payload FROM outbox WHERE chat_id=?1 AND actor_id=?2 AND request_id=?3 AND kind=?4 ORDER BY rowid",
        )
        .db()?;
    let rows = stmt
        .query_map(
            params![chat_id, actor_id, request, OUTBOX_ASSIGNMENT],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .db()?;
    let mut posts = Vec::new();
    for row in rows {
        let (outbox_id, payload) = row.db()?;
        posts.push(Post::Dispatch {
            outbox_id,
            assignment: decode(&payload)?,
        });
    }
    Ok(posts)
}

/// Records the outcome of one assignment delivery.
pub(crate) fn settle_dispatch(
    conn: &mut Connection,
    outbox_id: &str,
    error: Option<&str>,
) -> R<()> {
    match error {
        None => conn
            .execute("DELETE FROM outbox WHERE id=?1", [outbox_id])
            .db()?,
        Some(error) => conn
            .execute(
                "UPDATE outbox SET attempts=attempts+1, last_error=?2 WHERE id=?1",
                params![outbox_id, bounded(error, MAX_DETAIL_CHARS)],
            )
            .db()?,
    };
    Ok(())
}

// ---------------------------------------------------------------------------
// Runs: settlement after the runner acted

/// Marks a run failed (when still open), e.g. because it could not start.
pub(crate) fn fail_run(
    conn: &mut Connection,
    chat_id: &str,
    run_id: &str,
    detail: &str,
    now: u64,
) -> R<Effects> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .db()?;
    let mut fx = Effects::default();
    let mut row = load_run(&tx, chat_id, run_id)?;
    if run_status_terminal(&row.run.status) {
        fx.revision = revision(&tx, chat_id)?;
        return Ok(fx);
    }
    if let Some(approval) = row.run.approval.take() {
        read_inbox_prefix(&tx, &mut fx, None, &approval_key(run_id, &approval.id))?;
        row.answered.push(approval.id);
    }
    row.run.status = RUN_FAILED.into();
    row.run.detail = Some(bounded(detail, MAX_DETAIL_CHARS));
    save_run(&tx, chat_id, &row)?;
    let title = format!("Run failed: {}", snippet(detail));
    notify_requester(&tx, &mut fx, chat_id, &row.run, title, now)?;
    fx.changed = true;
    fx.revision = bump(&tx, chat_id)?;
    tx.commit().db()?;
    Ok(fx)
}

fn reopen_approval_item(
    conn: &Connection,
    fx: &mut Effects,
    run_id: &str,
    approval: &Approval,
) -> R<()> {
    let key = format!(
        "{}{}",
        approval_key(run_id, &approval.id),
        approval.owner_id
    );
    let reopened = conn
        .execute(
            "UPDATE inbox SET read=0 WHERE account_id=?1 AND dedup_key=?2 AND read=1",
            params![approval.owner_id, key],
        )
        .db()?;
    if reopened > 0 {
        fx.inbox_accounts.insert(approval.owner_id.clone());
    }
    Ok(())
}

/// Settles a control command the runner refused.
pub(crate) fn undo_control(
    conn: &mut Connection,
    chat_id: &str,
    run_id: &str,
    undo: &Undo,
    error: &str,
) -> R<Effects> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .db()?;
    let mut fx = Effects::default();
    let mut row = load_run(&tx, chat_id, run_id)?;
    let open = !run_status_terminal(&row.run.status);
    match undo {
        Undo::Note => {
            let detail = row.run.detail.take().unwrap_or_default();
            let noted = format!("{detail} (the runner reported: {error})");
            row.run.detail = Some(bounded(noted.trim(), MAX_DETAIL_CHARS));
            fx.changed = true;
        }
        Undo::Takeover {
            approval_id,
            previous_owner,
        } => {
            let current = row
                .run
                .approval
                .clone()
                .filter(|approval| open && approval.id == *approval_id);
            if let Some(mut approval) = current {
                read_inbox_prefix(
                    &tx,
                    &mut fx,
                    Some(&approval.owner_id),
                    &approval_key(run_id, approval_id),
                )?;
                approval.owner_id = previous_owner.clone();
                reopen_approval_item(&tx, &mut fx, run_id, &approval)?;
                row.run.approval = Some(approval);
                fx.changed = true;
            }
        }
        Undo::Answer {
            approval,
        } => {
            if open && row.run.approval.is_none() {
                row.answered.retain(|id| *id != approval.id);
                row.run.approval = Some(approval.clone());
                row.run.status = RUN_WAITING.into();
                reopen_approval_item(&tx, &mut fx, run_id, approval)?;
                fx.changed = true;
            }
        }
    }
    if fx.changed {
        save_run(&tx, chat_id, &row)?;
        fx.revision = bump(&tx, chat_id)?;
    } else {
        fx.revision = revision(&tx, chat_id)?;
    }
    tx.commit().db()?;
    Ok(fx)
}

fn publish_answer(
    conn: &Connection,
    fx: &mut Effects,
    chat_id: &str,
    thread: &ThreadRef,
    run: &Run,
    mut answer: Reply,
    now: u64,
) -> R<()> {
    if !answer.author.is_agent() || answer.author.id.trim().is_empty() {
        return Err(forbidden("a run answer must be authored by an agent"));
    }
    if answer.body.trim().is_empty() {
        return Err("a run answer must not be empty".into());
    }
    if answer.body.len() > MAX_ANSWER_BYTES {
        return Err(format!("a run answer exceeds {MAX_ANSWER_BYTES} bytes"));
    }
    answer.id = if answer.id.trim().is_empty() {
        new_id("rep")
    } else {
        check_id("answer id", &answer.id)?
    };
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT chat_id, thread_id FROM replies WHERE id=?1",
            [&answer.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .db()?;
    if let Some((owner_chat, owner_thread)) = existing {
        if owner_chat == chat_id && owner_thread == thread.id {
            return Ok(());
        }
        return Err(conflict("the answer id belongs to another thread"));
    }
    let mut mentions: Vec<String> = Vec::new();
    for mention in &answer.mentions {
        let mention = check_id("mentions", mention)?;
        if !mentions.contains(&mention) && mentions.len() < MAX_MENTIONS {
            mentions.push(mention);
        }
    }
    answer.author = Actor::agent(answer.author.id.trim(), display_name(&answer.author));
    answer.mentions = mentions;
    answer.run_id = Some(run.id.clone());
    answer.ask = None;
    answer.created_at_ms = now;
    let requester = run.requester_id.as_str();
    append_reply(
        conn,
        fx,
        chat_id,
        thread,
        &answer,
        &Roster::default(),
        &[requester],
    )?;
    let item = InboxItem {
        id: String::new(),
        chat_id: chat_id.to_string(),
        message_id: thread.message_id.clone(),
        kind: "answer".into(),
        title: format!(
            "{} answered: {}",
            display_name(&answer.author),
            snippet(&answer.body)
        ),
        created_at_ms: now,
        read: false,
        thread_id: Some(thread.id.clone()),
    };
    add_inbox(conn, fx, requester, item, &format!("answer:{}", answer.id))
}

fn retire_approval(conn: &Connection, fx: &mut Effects, row: &mut RunRow) -> R<()> {
    if let Some(old) = row.run.approval.take() {
        read_inbox_prefix(conn, fx, None, &approval_key(&row.run.id, &old.id))?;
        row.answered.push(old.id);
    }
    Ok(())
}

/// Applies the runner's view of an open run (status, turns, detail, models,
/// mode and pending approval) and an optional answer in one transaction.
/// Approval ownership stays with the store: a new approval id goes to the
/// requester, the same id keeps its (possibly taken over) owner, and an
/// answered id never comes back.
pub(crate) fn apply_run_update(
    conn: &mut Connection,
    chat_id: &str,
    update: &Run,
    answer: Option<Reply>,
    now: u64,
) -> R<Effects> {
    if !run_status_valid(&update.status) {
        return Err(format!("invalid run status `{}`", snippet(&update.status)));
    }
    let models_ok = update.models.len() <= MAX_MODELS
        && update
            .models
            .iter()
            .all(|model| !model.trim().is_empty() && model.len() <= MAX_MODEL_BYTES);
    if !models_ok {
        return Err("invalid run models".into());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .db()?;
    let mut fx = Effects::default();
    let mut row = load_run(&tx, chat_id, &update.id)?;
    if run_status_terminal(&row.run.status) {
        return Err(conflict("run is terminal"));
    }
    let thread = thread_by_id(&tx, chat_id, &row.run.thread_id)?;
    if let Some(answer) = answer {
        publish_answer(&tx, &mut fx, chat_id, &thread, &row.run, answer, now)?;
    }
    row.run.status = update.status.clone();
    row.run.turns = update.turns;
    row.run.detail = update
        .detail
        .as_deref()
        .map(|detail| bounded(detail, MAX_DETAIL_CHARS));
    if !update.models.is_empty() {
        row.run.models = update.models.clone();
    }
    if [MODE_INDEPENDENT, MODE_DISCUSSION, MODE_CONSENSUS].contains(&update.mode.as_str()) {
        row.run.mode = update.mode.clone();
    }
    let mut announce = false;
    match update.approval.as_ref() {
        None => retire_approval(&tx, &mut fx, &mut row)?,
        Some(incoming) => {
            let id = check_id("approval id", &incoming.id)?;
            let text = bounded(&incoming.text, MAX_APPROVAL_TEXT_CHARS);
            let same = row
                .run
                .approval
                .as_ref()
                .is_some_and(|current| current.id == id);
            if same {
                if let Some(current) = row.run.approval.as_mut() {
                    current.text = text;
                }
            } else if !row.answered.contains(&id) {
                retire_approval(&tx, &mut fx, &mut row)?;
                row.run.approval = Some(Approval {
                    id,
                    text,
                    owner_id: row.run.requester_id.clone(),
                    can_take_over: false,
                });
                announce = true;
            }
        }
    }
    if run_status_terminal(&row.run.status) {
        retire_approval(&tx, &mut fx, &mut row)?;
        announce = false;
        if row.run.status != RUN_COMPLETED {
            let detail = row.run.detail.clone().unwrap_or_default();
            let title = format!("Run {}: {}", row.run.status, snippet(&detail));
            notify_requester(
                &tx,
                &mut fx,
                chat_id,
                &row.run,
                title.trim_end_matches([':', ' ']).to_string(),
                now,
            )?;
        }
    }
    if announce {
        notify_approval(&tx, &mut fx, chat_id, &thread, &row.run, now)?;
    }
    save_run(&tx, chat_id, &row)?;
    fx.changed = true;
    fx.revision = bump(&tx, chat_id)?;
    tx.commit().db()?;
    Ok(fx)
}

// ---------------------------------------------------------------------------
// Reads

pub(crate) fn locked_ids(conn: &Connection, chat_id: &str) -> R<HashSet<String>> {
    let mut stmt = conn
        .prepare_cached("SELECT DISTINCT message_id FROM threads WHERE chat_id=?1")
        .db()?;
    let rows = stmt
        .query_map([chat_id], |row| row.get::<_, String>(0))
        .db()?;
    rows.map(|row| row.db()).collect()
}

fn inbox_rank(item: &InboxItem) -> u8 {
    match (item.read, item.kind.as_str()) {
        (false, "approval" | "blocker") => 0,
        (false, _) => 1,
        (true, _) => 2,
    }
}

/// The newest inbox items of `account` from `allowed` chats: unread approvals
/// and blockers first, then other unread items, then read ones, newest first
/// within each group.
pub(crate) fn inbox_items(
    conn: &Connection,
    account: &str,
    allowed: &HashSet<String>,
) -> R<Vec<InboxItem>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT chat_id, read, document FROM inbox WHERE account_id=?1 ORDER BY seq DESC LIMIT ?2",
        )
        .db()?;
    let rows = stmt
        .query_map(params![account, INBOX_SCAN as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .db()?;
    let mut items = Vec::new();
    for row in rows {
        let (chat_id, read, document) = row.db()?;
        if !allowed.contains(&chat_id) {
            continue;
        }
        let mut item: InboxItem = decode(&document)?;
        item.chat_id = chat_id;
        item.read = read != 0;
        items.push(item);
        if items.len() >= INBOX_LIMIT {
            break;
        }
    }
    items.sort_by_key(inbox_rank);
    Ok(items)
}

/// The chat of each of the newest rows of `account` that [`inbox_items`]
/// scans, newest first. Reads no item.
fn inbox_scan(conn: &Connection, account: &str) -> R<Vec<String>> {
    let mut stmt = conn
        .prepare_cached("SELECT chat_id FROM inbox WHERE account_id=?1 ORDER BY seq DESC LIMIT ?2")
        .db()?;
    let rows = stmt
        .query_map(params![account, INBOX_SCAN as i64], |row| {
            row.get::<_, String>(0)
        })
        .db()?;
    rows.map(|row| row.db()).collect()
}

/// The next chats of `rows` (see [`inbox_chats`]) whose access still decides
/// the inbox, at most `batch`, in the order they first appear. None once the
/// rows of chats `decided` allows fill the inbox before an undecided chat:
/// older rows are never shown, so their chats are never checked.
pub(crate) fn inbox_chats_to_check(
    rows: &[String],
    decided: &HashMap<String, bool>,
    batch: usize,
) -> Vec<String> {
    let mut next: Vec<String> = Vec::new();
    let mut shown = 0;
    for chat in rows {
        if shown >= INBOX_LIMIT || next.len() >= batch.max(1) {
            break;
        }
        match decided.get(chat) {
            Some(true) => shown += 1,
            Some(false) => {}
            None if next.contains(chat) => {}
            None => next.push(chat.clone()),
        }
    }
    next
}

pub(crate) fn run_with_thread(
    conn: &Connection,
    chat_id: &str,
    run_id: &str,
) -> R<Option<(Run, Thread, Value)>> {
    let row = match load_run(conn, chat_id, run_id) {
        Ok(row) => row,
        Err(error) if error.starts_with("not_found:") => return Ok(None),
        Err(error) => return Err(error),
    };
    let thread = load_thread(conn, chat_id, &row.run.thread_id)?;
    Ok(Some((row.run, thread, row.request)))
}

pub(crate) fn open_run_list(conn: &Connection) -> R<Vec<(String, Run)>> {
    let mut stmt = conn
        .prepare_cached("SELECT chat_id, document FROM runs WHERE terminal=0 ORDER BY seq")
        .db()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .db()?;
    let mut runs = Vec::new();
    for row in rows {
        let (chat_id, document) = row.db()?;
        runs.push((chat_id, decode(&document)?));
    }
    Ok(runs)
}

// ---------------------------------------------------------------------------
// Public API

/// What a command needs before its transaction.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Plan {
    /// The command's main message id.
    message: String,
    /// Pass `message` through `history::validate_anchor`.
    validate: bool,
    /// Hold the history guard: a first contribution or an Ask.
    lock: bool,
    /// Freeze the main conversation (Ask without `agent_id`).
    freeze: bool,
    /// React on a main message (not a reply): bind it to the current version.
    main_reaction: bool,
}

pub(crate) fn plan_command(conn: &Connection, chat_id: &str, kind: &str, cmd: &Value) -> R<Plan> {
    let mut plan = Plan::default();
    match opt_str(cmd, "message_id") {
        Ok(Some(id)) if !id.trim().is_empty() => plan.message = id.trim().to_string(),
        _ => return Ok(plan),
    }
    match kind {
        cmds::REPLY | cmds::ASK | cmds::PROPOSE | cmds::QUESTION | cmds::ASSIGN => {
            let anchored = matches!(kind, cmds::REPLY | cmds::ASK | cmds::ASSIGN);
            let anchor = if anchored {
                anchor_field(cmd, chat_id, &plan.message).ok().flatten()
            } else {
                None
            };
            let key = anchor_key(anchor.as_ref());
            if find_thread(conn, chat_id, &plan.message, &key)?.is_none() {
                plan.validate = true;
                plan.lock = true;
            }
            if kind == cmds::ASK && opt_id(cmd, "agent_id").ok().flatten().is_none() {
                plan.lock = true;
                plan.freeze = true;
            }
        }
        cmds::REACT => {
            plan.main_reaction = reply_by_id(conn, chat_id, &plan.message)?.is_none();
            plan.validate = plan.main_reaction && !has_thread(conn, chat_id, &plan.message)?;
        }
        _ => {}
    }
    Ok(plan)
}

/// Anchor errors travel in their wire form (`"<code>: <message>"`) so the
/// HTTP layer keeps their status and code (a stale anchor keeps the draft).
fn anchor_error(error: super::history::AnchorError) -> String {
    String::from(error)
}

async fn open_db(store: &Path, create: bool) -> R<Option<Arc<Db>>> {
    let store = store.to_path_buf();
    tokio::task::spawn_blocking(move || store_at(&store, create))
        .await
        .map_err(|error| unavailable(format!("collaboration store task: {error}")))?
}

fn announce(store: &Path, chat_id: &str, fx: &Effects) {
    if fx.changed || !fx.inbox_accounts.is_empty() {
        let change = Change {
            chat_id: chat_id.to_string(),
            revision: fx.revision,
            inbox_accounts: fx.inbox_accounts.iter().cloned().collect(),
            presence: false,
        };
        publish(store, change);
    }
}

fn check_chat_id(chat_id: &str) -> R<()> {
    check_id("chat_id", chat_id).map(|_| ()).and_then(|_| {
        if chat_id.trim() == chat_id {
            Ok(())
        } else {
            Err("`chat_id` is not a valid id".into())
        }
    })
}

/// The caller checks chat access. A read never creates the store, but can
/// finish publishing an answer already saved in project mail.
pub async fn snapshot(app: &AppState, chat_id: &str, actor: &Actor) -> Result<Snapshot, String> {
    check_chat_id(chat_id)?;
    let roster = roster(app, chat_id, actor).await?;
    let me = resolve_actor(actor, &roster)?;
    let store = store_path(app).await;
    let current = snapshot_at(app, &store, chat_id, &me, roster).await?;
    match super::directory::recover_assignments(app, &current).await {
        Ok(true) => {
            let roster = Roster {
                members: current.members,
                agents: current.agents,
            };
            return snapshot_at(app, &store, chat_id, &me, roster).await;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%chat_id, %error, "could not check for recorded assignment answers")
        }
    }
    Ok(current)
}

async fn snapshot_at(
    app: &AppState,
    store: &Path,
    chat_id: &str,
    me: &Actor,
    roster: Roster,
) -> R<Snapshot> {
    let presence = live_presence(store, chat_id, now_ms());
    let Some(db) = open_db(store, false).await? else {
        return Ok(Snapshot {
            chat_id: chat_id.to_string(),
            me: me.clone(),
            members: roster.members,
            agents: roster.agents,
            presence,
            ..Default::default()
        });
    };
    let (chat, me) = (chat_id.to_string(), me.clone());
    let (mut snapshot, digests) = blocking(db, move |conn| {
        let state = load_state(conn, &chat)?;
        let digests = state.reaction_digests.clone();
        Ok((
            projection(conn, state, &chat, &me, &roster, presence)?,
            digests,
        ))
    })
    .await?;
    let targets: HashSet<String> = snapshot
        .reactions
        .iter()
        .zip(&digests)
        .filter(|(_, digest)| digest.is_some())
        .map(|(reaction, _)| reaction.message_id.clone())
        .collect();
    if !targets.is_empty() {
        if let Some(current) = message_digests(app, chat_id, &targets).await? {
            retain_current_reactions(&mut snapshot.reactions, &digests, &current);
        }
    }
    Ok(snapshot)
}

/// Applies one command as `actor` (stamped by the caller, never read from
/// `cmd`) and returns the fresh snapshot. The caller checks chat access.
pub async fn command(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    cmd: Value,
) -> Result<Snapshot, String> {
    check_chat_id(chat_id)?;
    let kind = command_type(&cmd)?;
    let roster = roster(app, chat_id, actor).await?;
    let actor = resolve_actor(actor, &roster)?;
    authorize(&actor, &kind)?;
    let store = store_path(app).await;
    if kind == cmds::PRESENCE {
        let message_id = opt_id(&cmd, "message_id")?;
        let typing = opt_bool(&cmd, "typing")?.unwrap_or(false);
        note_presence(&store, chat_id, &actor, message_id, typing, now_ms());
        let snapshot = snapshot_at(app, &store, chat_id, &actor, roster).await?;
        let change = Change {
            chat_id: chat_id.to_string(),
            revision: snapshot.revision,
            presence: true,
            ..Default::default()
        };
        publish(&store, change);
        return Ok(snapshot);
    }
    request_id(&cmd)?;
    let db = open_db(&store, true)
        .await?
        .ok_or_else(|| unavailable("collaboration store could not be opened"))?;
    let plan = {
        let (chat, kind, cmd) = (chat_id.to_string(), kind.clone(), cmd.clone());
        blocking(db.clone(), move |conn| {
            plan_command(conn, &chat, &kind, &cmd)
        })
        .await?
    };
    let guard = if plan.lock {
        Some(super::history::guard(chat_id).await)
    } else {
        None
    };
    if plan.validate && plan.lock {
        // A first contribution pins its message: it must be durably saved.
        super::history::validate_anchor(app, chat_id, &plan.message)
            .await
            .map_err(anchor_error)?;
        let expected = opt_str(&cmd, "history_revision")?.unwrap_or_default();
        if !expected.trim().is_empty() {
            super::history::validate_anchor_revision(app, chat_id, &plan.message, expected.trim())
                .await?;
        }
    } else if plan.validate {
        // A reaction never locks its message; it only has to exist.
        super::history::check_anchor(app, chat_id, &plan.message)
            .await
            .map_err(anchor_error)?;
    }
    let mut frozen = None;
    let mut facts = None;
    if plan.freeze {
        let context = super::runner::freeze(app, chat_id).await?;
        facts = Some(FrozenFacts {
            model: context.model().to_string(),
            has_anchor: context.has_message(&plan.message),
        });
        frozen = Some(context);
        #[cfg(any(test, feature = "test-support"))]
        crate::chat::test_gates::pass("collaboration.ask.frozen", chat_id).await;
    }
    let mut reaction_digest = None;
    if plan.main_reaction {
        let targets = HashSet::from([plan.message.clone()]);
        let current = message_digests(app, chat_id, &targets)
            .await?
            .ok_or_else(|| unavailable("this chat's history could not be read"))?;
        let digest = current.get(&plan.message).cloned().ok_or_else(|| {
            not_found(format!(
                "message `{}` is no longer in this chat's history",
                plan.message
            ))
        })?;
        reaction_digest = Some(digest);
    }
    let ctx = Ctx {
        chat_id: chat_id.to_string(),
        actor: actor.clone(),
        cmd,
        roster: roster.clone(),
        validated: plan.validate.then(|| plan.message.clone()),
        frozen: facts,
        reaction_digest,
        now: now_ms(),
        workflow: super::workflow::apply,
    };
    let fx = blocking(db.clone(), move |conn| execute(conn, &ctx)).await?;
    drop(guard);
    announce(&store, chat_id, &fx);
    if !fx.replay && matches!(kind.as_str(), cmds::REPLY | cmds::ASK) {
        stop_typing(&store, chat_id, &actor.id);
    }
    let failure = settle(app, &store, &db, chat_id, &actor, fx.post, frozen).await;
    let snapshot = snapshot_at(app, &store, chat_id, &actor, roster).await?;
    match failure {
        Some(error) => Err(error),
        None => Ok(snapshot),
    }
}

/// Runs the side effects of a committed command with no lock held. Returns
/// the first failure a caller must see; state stays consistent either way.
async fn settle(
    app: &AppState,
    store: &Path,
    db: &Arc<Db>,
    chat_id: &str,
    actor: &Actor,
    posts: Vec<Post>,
    mut frozen: Option<super::runner::Frozen>,
) -> Option<String> {
    let mut failure: Option<String> = None;
    for post in posts {
        match post {
            Post::Start {
                run,
                thread,
                cmd,
            } => {
                let run_id = run.id.clone();
                let started =
                    super::runner::start(app, chat_id, actor, run, thread, cmd, frozen.take())
                        .await;
                if let Err(error) = started {
                    tracing::warn!(%run_id, %error, "collaboration run could not start");
                    let (chat, detail, now) = (
                        chat_id.to_string(),
                        format!("Could not start: {error}"),
                        now_ms(),
                    );
                    match blocking(db.clone(), move |conn| {
                        fail_run(conn, &chat, &run_id, &detail, now)
                    })
                    .await
                    {
                        Ok(fx) => announce(store, chat_id, &fx),
                        Err(error) => {
                            failure.get_or_insert(error);
                        }
                    }
                }
            }
            Post::Control {
                run,
                cmd,
                undo,
            } => {
                let run_id = run.id.clone();
                if let Err(error) = super::runner::control(app, chat_id, actor, run, cmd).await {
                    let (chat, reported) = (chat_id.to_string(), error.clone());
                    match blocking(db.clone(), move |conn| {
                        undo_control(conn, &chat, &run_id, &undo, &reported)
                    })
                    .await
                    {
                        Ok(fx) => announce(store, chat_id, &fx),
                        Err(undo_error) => {
                            tracing::warn!(%undo_error, "collaboration control could not be settled")
                        }
                    }
                    failure.get_or_insert(error);
                }
            }
            Post::Dispatch {
                outbox_id,
                assignment,
            } => {
                let assignment_id = assignment.id.clone();
                let delivered =
                    super::directory::dispatch_assignment(app, chat_id, assignment).await;
                let reported = delivered.as_ref().err().cloned();
                let settled = blocking(db.clone(), move |conn| {
                    settle_dispatch(conn, &outbox_id, reported.as_deref())
                })
                .await;
                if let Err(error) = settled {
                    tracing::warn!(%assignment_id, %error, "collaboration outbox could not record the delivery");
                }
                if let Err(error) = delivered {
                    failure.get_or_insert(unavailable(format!(
                        "assignment `{assignment_id}` was saved but not delivered ({error}); retry the same request to deliver it"
                    )));
                }
            }
            Post::Reaction {
                message_id,
                emoji,
                add,
            } => {
                if let Err(error) =
                    super::notices::reaction(app, chat_id, actor, &message_id, &emoji, add).await
                {
                    tracing::warn!(%message_id, %error, "collaboration reaction notice failed");
                }
            }
        }
    }
    failure
}

/// Personal inbox of `actor` across the `allowed` chats only (revoked chats
/// drop out immediately). Read-only.
pub async fn inbox(
    app: &AppState,
    actor: &Actor,
    allowed: &HashSet<String>,
) -> Result<Vec<InboxItem>, String> {
    if actor.id.trim().is_empty() {
        return Err(forbidden("the caller has no valid identity"));
    }
    if allowed.is_empty() {
        return Ok(Vec::new());
    }
    let store = store_path(app).await;
    let Some(db) = open_db(&store, false).await? else {
        return Ok(Vec::new());
    };
    let (account, allowed) = (actor.id.clone(), allowed.clone());
    blocking(db, move |conn| inbox_items(conn, &account, &allowed)).await
}

/// The chat of each row of `actor`'s inbox that [`inbox`] scans, newest first,
/// so access can be decided for exactly these chats instead of every chat of
/// the project. Reads no item. Read-only: never creates the store.
pub async fn inbox_chats(app: &AppState, actor: &Actor) -> Result<Vec<String>, String> {
    if actor.id.trim().is_empty() {
        return Err(forbidden("the caller has no valid identity"));
    }
    let store = store_path(app).await;
    let Some(db) = open_db(&store, false).await? else {
        return Ok(Vec::new());
    };
    let account = actor.id.clone();
    blocking(db, move |conn| inbox_scan(conn, &account)).await
}

/// Test seam for the routes: delivers `item` to `account` in the project
/// store, creating it, as a committed command does.
#[cfg(test)]
pub(crate) async fn deliver(app: &AppState, account: &str, item: InboxItem) -> R<()> {
    let store = store_path(app).await;
    let db = open_db(&store, true)
        .await?
        .ok_or_else(|| unavailable("collaboration store was not created"))?;
    let account = account.to_string();
    blocking(db, move |conn| {
        let key = format!("test:{}", item.id);
        add_inbox(conn, &mut Effects::default(), &account, item, &key)
    })
    .await
}

/// Test seam for the routes: the file of the project store.
#[cfg(test)]
pub(crate) async fn store_file(app: &AppState) -> PathBuf {
    store_path(app).await
}

/// Main message ids of `chat_id` that anchor a discussion and must never be
/// rewritten. Takes no history guard (callers hold it); never creates the
/// store; a store error fails the caller's edit closed.
pub async fn locked(app: &AppState, chat_id: &str) -> Result<HashSet<String>, String> {
    let store = store_path(app).await;
    let Some(db) = open_db(&store, false).await? else {
        return Ok(HashSet::new());
    };
    let chat = chat_id.to_string();
    blocking(db, move |conn| locked_ids(conn, &chat)).await
}

/// The runner's update of an open run and, optionally, its answer, committed
/// together. `Err("conflict: run is terminal")` once the run has ended (an
/// answer racing a stop is dropped); a repeated answer id is a no-op.
pub async fn update_run(
    app: &AppState,
    chat_id: &str,
    run: &Run,
    answer: Option<Reply>,
) -> Result<(), String> {
    let store = store_path(app).await;
    let db = open_db(&store, true)
        .await?
        .ok_or_else(|| unavailable("collaboration store could not be opened"))?;
    let (chat, run, now) = (chat_id.to_string(), run.clone(), now_ms());
    let fx = blocking(db, move |conn| {
        apply_run_update(conn, &chat, &run, answer, now)
    })
    .await?;
    announce(&store, chat_id, &fx);
    Ok(())
}

/// A stored run with its whole (unprojected) thread.
pub async fn run(
    app: &AppState,
    chat_id: &str,
    run_id: &str,
) -> Result<Option<(Run, Thread)>, String> {
    Ok(run_request(app, chat_id, run_id)
        .await?
        .map(|(run, thread, _)| (run, thread)))
}

/// A stored run, its thread and the sanitized Ask command that started it.
pub async fn run_request(
    app: &AppState,
    chat_id: &str,
    run_id: &str,
) -> Result<Option<(Run, Thread, Value)>, String> {
    let store = store_path(app).await;
    let Some(db) = open_db(&store, false).await? else {
        return Ok(None);
    };
    let (chat, run_id) = (chat_id.to_string(), run_id.to_string());
    blocking(db, move |conn| run_with_thread(conn, &chat, &run_id)).await
}

/// Every run that has not ended, across the project's chats, for restart
/// reconciliation.
pub async fn open_runs(app: &AppState) -> Result<Vec<(String, Run)>, String> {
    let store = store_path(app).await;
    let Some(db) = open_db(&store, false).await? else {
        return Ok(Vec::new());
    };
    blocking(db, |conn| open_run_list(conn)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "chat-main";

    fn alice() -> Actor {
        Actor::user("acc-alice", "alice")
    }

    fn bob() -> Actor {
        Actor::user("acc-bob", "bob")
    }

    fn carol() -> Actor {
        Actor::user("acc-carol", "carol")
    }

    fn fern() -> Agent {
        Agent {
            id: "chat-fern".into(),
            name: "fern-27".into(),
            kind: ACTOR_AGENT.into(),
            status: "idle".into(),
            ..Default::default()
        }
    }

    fn fern_actor() -> Actor {
        Actor::agent("chat-fern", "fern-27")
    }

    fn roster() -> Roster {
        Roster {
            members: vec![alice(), bob(), carol()],
            agents: vec![fern()],
        }
    }

    fn open(dir: &tempfile::TempDir) -> Db {
        Db::open(&dir.path().join(DB_DIR).join(DB_FILE)).unwrap()
    }

    fn no_workflow(
        _: &mut Snapshot,
        _: &Actor,
        _: &Value,
    ) -> Result<Vec<(String, InboxItem)>, String> {
        Err("no workflow expected".into())
    }

    fn ctx(actor: &Actor, cmd: Value) -> Ctx {
        Ctx {
            chat_id: CHAT.into(),
            actor: actor.clone(),
            cmd,
            roster: roster(),
            validated: None,
            frozen: None,
            reaction_digest: None,
            now: 1_000,
            workflow: no_workflow,
        }
    }

    /// A reaction on a main message whose current version has digest `version`.
    fn react_main(db: &Db, actor: &Actor, cmd: Value, version: &str) -> R<Effects> {
        let mut ctx = ctx(actor, cmd);
        ctx.validated = ctx.cmd["message_id"].as_str().map(str::to_string);
        ctx.reaction_digest = Some(version.to_string());
        run_ctx(db, ctx)
    }

    fn run_ctx(db: &Db, ctx: Ctx) -> R<Effects> {
        db.with(|conn| execute(conn, &ctx))
    }

    fn exec(db: &Db, actor: &Actor, cmd: Value) -> R<Effects> {
        run_ctx(db, ctx(actor, cmd))
    }

    /// A command whose message passed `history::validate_anchor`.
    fn exec_validated(db: &Db, actor: &Actor, cmd: Value) -> R<Effects> {
        let mut ctx = ctx(actor, cmd);
        ctx.validated = ctx.cmd["message_id"].as_str().map(str::to_string);
        run_ctx(db, ctx)
    }

    fn reply_cmd(request: &str, message: &str, body: &str) -> Value {
        json!({"type": "reply", "request_id": request, "message_id": message, "body": body})
    }

    fn snap(db: &Db, me: &Actor) -> Snapshot {
        db.with(|conn| {
            let state = load_state(conn, CHAT)?;
            projection(conn, state, CHAT, me, &roster(), Vec::new())
        })
        .unwrap()
    }

    fn inbox_of(db: &Db, actor: &Actor) -> Vec<InboxItem> {
        let allowed = HashSet::from([CHAT.to_string()]);
        db.with(|conn| inbox_items(conn, &actor.id, &allowed))
            .unwrap()
    }

    fn frozen_ctx(actor: &Actor, cmd: Value) -> Ctx {
        let mut ctx = ctx(actor, cmd);
        ctx.validated = ctx.cmd["message_id"].as_str().map(str::to_string);
        ctx.frozen = Some(FrozenFacts {
            model: "model-a".into(),
            has_anchor: true,
        });
        ctx
    }

    fn ask(db: &Db, actor: &Actor, request: &str, message: &str) -> Run {
        let cmd = json!({"type": "ask", "request_id": request, "message_id": message, "body": "Which checkpoint?"});
        let fx = run_ctx(db, frozen_ctx(actor, cmd)).unwrap();
        match fx.post.into_iter().next() {
            Some(Post::Start {
                run, ..
            }) => run,
            other => panic!("expected a start, got {other:?}"),
        }
    }

    fn update(db: &Db, run: &Run, answer: Option<Reply>) -> R<Effects> {
        db.with(|conn| apply_run_update(conn, CHAT, run, answer, 2_000))
    }

    fn stored_run(db: &Db, run_id: &str) -> Run {
        db.with(|conn| load_run(conn, CHAT, run_id)).unwrap().run
    }

    #[test]
    fn simultaneous_first_replies_open_one_thread_and_retries_never_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let first = exec_validated(&db, &alice(), reply_cmd("r1", "m1", "Which dataset?")).unwrap();
        assert!(first.changed && !first.replay);
        exec_validated(&db, &bob(), reply_cmd("r1", "m1", "The new one.")).unwrap();
        let snapshot = snap(&db, &carol());
        assert_eq!(snapshot.threads.len(), 1);
        let thread = &snapshot.threads[0];
        assert_eq!(thread.message_id, "m1");
        assert!(thread.anchor.is_none());
        let authors: Vec<&str> = thread
            .replies
            .iter()
            .map(|reply| reply.author.id.as_str())
            .collect();
        assert_eq!(authors, ["acc-alice", "acc-bob"]);
        assert!(thread
            .replies
            .iter()
            .all(|reply| reply.id.starts_with("rep_")));
        assert_ne!(thread.replies[0].id, thread.replies[1].id);

        let replay =
            exec_validated(&db, &alice(), reply_cmd("r1", "m1", "Which dataset?")).unwrap();
        assert!(replay.replay && !replay.changed);
        assert_eq!(snap(&db, &carol()).threads[0].replies.len(), 2);
        let reused =
            exec_validated(&db, &alice(), reply_cmd("r1", "m1", "Something else")).unwrap_err();
        assert!(reused.starts_with("conflict:"), "{reused}");
        let revision = snap(&db, &carol()).revision;
        assert_eq!(revision, 2);
    }

    #[test]
    fn concurrent_first_replies_from_two_connections_share_one_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_DIR).join(DB_FILE);
        let left = Arc::new(Db::open(&path).unwrap());
        let right = Arc::new(Db::open(&path).unwrap());
        let workers: Vec<_> = [(left, alice()), (right, bob())]
            .into_iter()
            .map(|(db, actor)| {
                std::thread::spawn(move || {
                    for index in 0..10 {
                        let request = format!("r{index}");
                        let message = format!("m{index}");
                        exec_validated(&db, &actor, reply_cmd(&request, &message, "first"))
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let snapshot = snap(&Db::open(&path).unwrap(), &carol());
        assert_eq!(snapshot.threads.len(), 10);
        assert!(snapshot
            .threads
            .iter()
            .all(|thread| thread.replies.len() == 2));
    }

    #[test]
    fn only_a_validated_first_contribution_locks_and_drafts_never_do() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let store = dir.path().join(DB_DIR).join(DB_FILE);
        let unvalidated = exec(&db, &alice(), reply_cmd("r1", "m1", "hi")).unwrap_err();
        assert!(unvalidated.starts_with("conflict:"), "{unvalidated}");
        note_presence(&store, CHAT, &alice(), Some("m1".into()), true, 1_000);
        let react = json!({"type": "react", "request_id": "x1", "message_id": "m1", "emoji": "👍", "add": true});
        react_main(&db, &alice(), react, "v1").unwrap();
        assert!(db.with(|conn| locked_ids(conn, CHAT)).unwrap().is_empty());
        assert!(snap(&db, &alice()).threads.is_empty());

        let plan = db
            .with(|conn| plan_command(conn, CHAT, "reply", &reply_cmd("r1", "m1", "hi")))
            .unwrap();
        assert_eq!(
            plan,
            Plan {
                message: "m1".into(),
                validate: true,
                lock: true,
                freeze: false,
                main_reaction: false
            }
        );
        exec_validated(&db, &alice(), reply_cmd("r1", "m1", "hi")).unwrap();
        assert_eq!(
            db.with(|conn| locked_ids(conn, CHAT)).unwrap(),
            HashSet::from(["m1".to_string()])
        );
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "reply", &reply_cmd("r2", "m1", "again")))
            .unwrap();
        assert!(!plan.validate && !plan.lock);
        let ask = json!({"type": "ask", "request_id": "a", "message_id": "m1", "body": "?"});
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "ask", &ask))
            .unwrap();
        assert!(plan.lock && plan.freeze && !plan.validate);
        let named = json!({"type": "ask", "request_id": "a", "message_id": "m1", "body": "?", "agent_id": "chat-fern"});
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "ask", &named))
            .unwrap();
        assert!(!plan.lock && !plan.freeze);
        let reply_id = snap(&db, &alice()).threads[0].replies[0].id.clone();
        let on_reply = json!({"type": "react", "request_id": "x", "message_id": reply_id, "emoji": "👀", "add": true});
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "react", &on_reply))
            .unwrap();
        assert!(
            !plan.validate && !plan.main_reaction,
            "replies never change"
        );
        let on_anchor = json!({"type": "react", "request_id": "x", "message_id": "m1", "emoji": "👀", "add": true});
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "react", &on_anchor))
            .unwrap();
        assert!(!plan.validate && plan.main_reaction);
        let on_other = json!({"type": "react", "request_id": "x", "message_id": "m9", "emoji": "👀", "add": true});
        let plan = db
            .with(|conn| plan_command(conn, CHAT, "react", &on_other))
            .unwrap();
        assert!(plan.validate && !plan.lock && plan.main_reaction);
    }

    #[test]
    fn commands_cannot_forge_identities_or_authority() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let mut forged = reply_cmd("r1", "m1", "hello");
        forged["author"] = json!({"id": "acc-bob", "name": "bob", "kind": "user"});
        forged["actor"] = json!({"id": "chat-fern", "name": "fern", "kind": "agent"});
        exec_validated(&db, &alice(), forged).unwrap();
        assert_eq!(snap(&db, &alice()).threads[0].replies[0].author, alice());

        let roster = roster();
        let spoofed = resolve_actor(&Actor::user("acc-alice", "Mallory"), &roster).unwrap();
        assert_eq!(spoofed.name, "alice");
        assert!(resolve_actor(&Actor::user("chat-fern", "x"), &roster)
            .unwrap_err()
            .starts_with("forbidden:"));
        assert!(resolve_actor(&Actor::agent("acc-bob", "x"), &roster)
            .unwrap_err()
            .starts_with("forbidden:"));
        let admin = Actor {
            id: "acc-alice".into(),
            name: "alice".into(),
            kind: "admin".into(),
        };
        assert!(resolve_actor(&admin, &roster)
            .unwrap_err()
            .starts_with("forbidden:"));
        assert!(resolve_actor(&Actor::user("", "x"), &roster)
            .unwrap_err()
            .starts_with("forbidden:"));
        assert_eq!(resolve_actor(&fern_actor(), &roster).unwrap(), fern_actor());

        for kind in [
            "ask",
            "cancel_run",
            "takeover",
            "approve",
            "deny",
            "read_inbox",
        ] {
            let cmd = json!({"type": kind, "request_id": "q", "message_id": "m1", "body": "x", "run_id": "r", "approval_id": "a", "item_id": "i"});
            let error = exec(&db, &fern_actor(), cmd).unwrap_err();
            assert!(error.starts_with("forbidden:"), "{kind}: {error}");
        }
        exec(&db, &fern_actor(), reply_cmd("f1", "m1", "agent note")).unwrap();
        assert_eq!(
            snap(&db, &alice()).threads[0].replies[1].author,
            fern_actor()
        );
        let unknown = exec(
            &db,
            &alice(),
            json!({"type": "save_knowledge", "request_id": "k"}),
        )
        .unwrap_err();
        assert!(unknown.contains("unsupported command"), "{unknown}");
        let missing = exec(
            &db,
            &alice(),
            json!({"type": "reply", "message_id": "m1", "body": "x"}),
        )
        .unwrap_err();
        assert!(missing.contains("request_id"), "{missing}");
    }

    #[test]
    fn mentions_follows_unread_and_inbox_are_per_member() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let mut mention = reply_cmd("r1", "m1", "@bob please look");
        mention["mentions"] = json!(["acc-bob", "chat-fern", "acc-bob"]);
        exec_validated(&db, &alice(), mention).unwrap();
        let bob_inbox = inbox_of(&db, &bob());
        assert_eq!(bob_inbox.len(), 1);
        assert_eq!(bob_inbox[0].kind, "mention");
        assert_eq!(bob_inbox[0].message_id, "m1");
        assert!(!bob_inbox[0].read);
        assert!(inbox_of(&db, &alice()).is_empty());
        let stored = &snap(&db, &alice()).threads[0].replies[0];
        assert_eq!(stored.mentions, ["acc-bob", "chat-fern"]);

        exec(&db, &carol(), reply_cmd("r2", "m1", "I can help")).unwrap();
        let alice_inbox = inbox_of(&db, &alice());
        assert_eq!(alice_inbox.len(), 1);
        assert_eq!(alice_inbox[0].kind, "reply");
        assert_eq!(inbox_of(&db, &bob()).len(), 1);

        let for_bob = snap(&db, &bob());
        assert_eq!(
            (for_bob.threads[0].unread, for_bob.threads[0].following),
            (2, false)
        );
        let for_alice = snap(&db, &alice());
        assert_eq!(
            (for_alice.threads[0].unread, for_alice.threads[0].following),
            (1, true)
        );
        let thread_id = for_bob.threads[0].id.clone();
        exec(
            &db,
            &bob(),
            json!({"type": "seen", "request_id": "s1", "thread_id": thread_id}),
        )
        .unwrap();
        assert_eq!(snap(&db, &bob()).threads[0].unread, 0);
        assert_eq!(snap(&db, &alice()).threads[0].unread, 1);
        assert!(inbox_of(&db, &bob()).iter().all(|item| item.read));
        let none = db
            .with(|conn| inbox_items(conn, "acc-bob", &HashSet::new()))
            .unwrap();
        assert!(none.is_empty(), "revoked chats drop out of the inbox");

        let item = inbox_of(&db, &alice())[0].id.clone();
        let foreign = exec(
            &db,
            &bob(),
            json!({"type": "read_inbox", "request_id": "i1", "item_id": item}),
        )
        .unwrap_err();
        assert!(foreign.starts_with("not_found:"), "{foreign}");
        exec(
            &db,
            &alice(),
            json!({"type": "read_inbox", "request_id": "i1", "item_id": item}),
        )
        .unwrap();
        assert!(inbox_of(&db, &alice())[0].read);

        exec(&db, &alice(), json!({"type": "follow", "request_id": "f1", "thread_id": thread_id, "following": false})).unwrap();
        exec(&db, &carol(), reply_cmd("r3", "m1", "Done")).unwrap();
        assert_eq!(
            inbox_of(&db, &alice()).len(),
            1,
            "unfollowed members get no reply items"
        );
        let mut unknown = reply_cmd("r4", "m1", "@ghost");
        unknown["mentions"] = json!(["acc-ghost"]);
        assert!(exec(&db, &alice(), unknown)
            .unwrap_err()
            .starts_with("not_found:"));
    }

    #[test]
    fn inbox_access_is_checked_only_for_chats_whose_rows_can_still_show() {
        let rows = ["a", "b", "a", "c", "b", "d"].map(String::from);
        let mut decided = HashMap::new();
        assert!(
            inbox_chats_to_check(&[], &decided, 8).is_empty(),
            "an empty inbox checks nothing"
        );
        assert_eq!(inbox_chats_to_check(&rows, &decided, 2), ["a", "b"]);
        decided.extend([("a".to_string(), true), ("b".to_string(), false)]);
        assert_eq!(inbox_chats_to_check(&rows, &decided, 8), ["c", "d"]);
        decided.extend([("c".to_string(), false), ("d".to_string(), true)]);
        assert!(inbox_chats_to_check(&rows, &decided, 8).is_empty());

        // Allowed rows that fill the inbox end it: older rows' chats are never checked.
        let mut full = vec!["a".to_string(); INBOX_LIMIT];
        full.push("z".to_string());
        let allowed = HashMap::from([("a".to_string(), true)]);
        assert!(inbox_chats_to_check(&full, &allowed, 8).is_empty());
        let denied = HashMap::from([("a".to_string(), false)]);
        assert_eq!(inbox_chats_to_check(&full, &denied, 8), ["z"]);
    }

    #[test]
    fn inbox_rows_name_their_chats_unread_and_checking_them_keeps_the_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let item = |n: usize, chat: &str| {
            let kind = if n % 7 == 0 { "approval" } else { "mention" };
            InboxItem {
                id: format!("i{n}"),
                chat_id: chat.into(),
                message_id: "m1".into(),
                kind: kind.into(),
                ..Default::default()
            }
        };
        db.with(|conn| {
            let tx = conn.transaction().db()?;
            let fx = &mut Effects::default();
            add_inbox(&tx, fx, "acc-bob", item(0, "chat-old"), "k0")?;
            for n in 1..=INBOX_SCAN {
                let chat = ["chat-a", "chat-b", "chat-c"][n % 3];
                add_inbox(&tx, fx, "acc-bob", item(n, chat), &format!("k{n}"))?;
            }
            let mut other = item(0, "chat-carol");
            other.id = "c0".into();
            add_inbox(&tx, fx, "acc-carol", other, "k0")?;
            // The newest row, in a chat Bob may not open, cannot even be decoded.
            tx.execute(
                "UPDATE inbox SET document='{' WHERE id=?1",
                params![format!("i{INBOX_SCAN}")],
            )
            .db()?;
            tx.commit().db()
        })
        .unwrap();

        let rows = db.with(|conn| inbox_scan(conn, "acc-bob")).unwrap();
        assert_eq!(rows.len(), INBOX_SCAN);
        assert_eq!(rows[0], "chat-c", "newest first");
        assert!(
            !rows
                .iter()
                .any(|chat| chat == "chat-old" || chat == "chat-carol"),
            "only the reader's rows the inbox scans"
        );

        let (mut decided, mut checked) = (HashMap::new(), Vec::new());
        loop {
            let next = inbox_chats_to_check(&rows, &decided, 2);
            if next.is_empty() {
                break;
            }
            for chat in next {
                let readable = chat != "chat-c";
                checked.push(chat.clone());
                decided.insert(chat, readable);
            }
        }
        assert_eq!(checked, ["chat-c", "chat-b", "chat-a"]);
        let allowed: HashSet<String> = decided
            .into_iter()
            .filter_map(|(chat, readable)| readable.then_some(chat))
            .collect();
        let targeted = db
            .with(|conn| inbox_items(conn, "acc-bob", &allowed))
            .unwrap();
        // Every chat of the project Bob may open gives the very same inbox.
        let project: HashSet<String> = ["chat-a", "chat-b", "chat-old", "chat-elsewhere"]
            .map(String::from)
            .into();
        let everything = db
            .with(|conn| inbox_items(conn, "acc-bob", &project))
            .unwrap();
        assert_eq!(targeted, everything);
        assert_eq!(targeted.len(), INBOX_LIMIT);
        assert_eq!(targeted[0].kind, "approval");
        assert!(targeted
            .windows(2)
            .all(|pair| inbox_rank(&pair[0]) <= inbox_rank(&pair[1])));
        let unreadable = HashSet::from(["chat-c".to_string()]);
        assert!(
            db.with(|conn| inbox_items(conn, "acc-bob", &unreadable))
                .is_err(),
            "the row skipped above really is undecodable"
        );
    }

    #[test]
    fn reactions_toggle_count_authors_and_notify_only_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let react = |request: &str, target: &str, emoji: &str, add: bool| json!({"type": "react", "request_id": request, "message_id": target, "emoji": emoji, "add": add});
        let added = react_main(&db, &alice(), react("x1", "m1", "👍", true), "v1").unwrap();
        assert!(matches!(
            &added.post[..],
            [Post::Reaction {
                add: true,
                ..
            }]
        ));
        let again = react_main(&db, &alice(), react("x2", "m1", "👍", true), "v1").unwrap();
        assert!(again.post.is_empty() && !again.changed);
        react_main(&db, &fern_actor(), react("x3", "m1", "👍", true), "v1").unwrap();
        let reactions = snap(&db, &bob()).reactions;
        assert_eq!(reactions.len(), 2);
        assert_eq!(reactions[1].actor, fern_actor());

        exec_validated(&db, &bob(), reply_cmd("r1", "m1", "Looks right")).unwrap();
        let reply_id = snap(&db, &bob()).threads[0].replies[0].id.clone();
        exec(&db, &alice(), react("x4", &reply_id, "🎉", true)).unwrap();
        let items = inbox_of(&db, &bob());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, "reaction");
        let removed = react_main(&db, &alice(), react("x5", "m1", "👍", false), "v1").unwrap();
        assert!(matches!(
            &removed.post[..],
            [Post::Reaction {
                add: false,
                ..
            }]
        ));
        assert_eq!(snap(&db, &bob()).reactions.len(), 2);
        let unknown = exec(&db, &alice(), react("x6", "m7", "👍", true)).unwrap_err();
        assert!(unknown.starts_with("not_found:"), "{unknown}");
        assert!(exec(&db, &alice(), react("x7", &reply_id, "two words", true)).is_err());
        assert_eq!(db.with(|conn| locked_ids(conn, CHAT)).unwrap().len(), 1);
    }

    #[test]
    fn ask_persists_question_and_run_before_the_runner_starts() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let cmd = json!({"type": "ask", "request_id": "a1", "message_id": "m1", "body": "Which checkpoint?", "mentions": ["acc-bob"]});
        let fx = run_ctx(&db, frozen_ctx(&alice(), cmd)).unwrap();
        let Some(Post::Start {
            run,
            thread,
            cmd,
        }) = fx.post.into_iter().next()
        else {
            panic!("an ask starts a run");
        };
        assert_eq!(run.models, ["model-a"]);
        assert_eq!(
            (run.mode.as_str(), run.turn_cap, run.turns),
            (MODE_INDEPENDENT, DEFAULT_TURN_CAP, 0)
        );
        assert_eq!(
            (run.status.as_str(), run.requester_id.as_str()),
            (RUN_RUNNING, "acc-alice")
        );
        let question = thread.replies.last().unwrap();
        assert_eq!(
            (
                question.id.as_str(),
                question.ask,
                question.run_id.as_deref()
            ),
            (run.question_id.as_str(), Some(true), Some(run.id.as_str()))
        );
        assert_eq!(cmd["models"], json!(["model-a"]));
        assert_eq!(cmd["turn_cap"], json!(100));
        let snapshot = snap(&db, &bob());
        assert_eq!(snapshot.runs, vec![run.clone()]);
        assert_eq!(inbox_of(&db, &bob())[0].kind, "mention");
        let stored = db
            .with(|conn| run_with_thread(conn, CHAT, &run.id))
            .unwrap()
            .unwrap();
        assert_eq!(stored.2, cmd);

        let base = json!({"type": "ask", "request_id": "a2", "message_id": "m1", "body": "?"});
        let unfrozen = exec_validated(&db, &alice(), base.clone()).unwrap_err();
        assert!(unfrozen.starts_with("unavailable:"), "{unfrozen}");
        let mut gone = frozen_ctx(&alice(), base.clone());
        gone.frozen = Some(FrozenFacts {
            model: "model-a".into(),
            has_anchor: false,
        });
        assert!(run_ctx(&db, gone).unwrap_err().starts_with("conflict:"));
        for (key, value) in [
            ("models", json!(["agent:chat-fern"])),
            ("turn_cap", json!(0)),
            ("mode", json!("chaos")),
            ("turn_cap", json!(1001)),
        ] {
            let mut bad = base.clone();
            bad[key] = value;
            assert!(run_ctx(&db, frozen_ctx(&alice(), bad)).is_err(), "{key}");
        }
        let mut wide = base.clone();
        wide["models"] = json!(["model-a", "model-b"]);
        wide["mode"] = json!("consensus");
        wide["turn_cap"] = json!(30);
        let fx = run_ctx(&db, frozen_ctx(&alice(), wide)).unwrap();
        let Some(Post::Start {
            run, ..
        }) = fx.post.into_iter().next()
        else {
            panic!()
        };
        assert_eq!(
            (run.models.len(), run.mode.as_str(), run.turn_cap),
            (2, MODE_CONSENSUS, 30)
        );
    }

    fn answer(id: &str, body: &str) -> Reply {
        Reply {
            id: id.into(),
            author: fern_actor(),
            body: body.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_run_publishes_exactly_one_answer_and_then_is_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let run = ask(&db, &alice(), "a1", "m1");
        let mut progress = run.clone();
        progress.turns = 1;
        progress.detail = Some("inspecting eval.py".into());
        update(&db, &progress, None).unwrap();
        assert_eq!(stored_run(&db, &run.id).turns, 1);

        let mut forged = answer("ans-1", "from a person");
        forged.author = bob();
        assert!(update(&db, &progress, Some(forged))
            .unwrap_err()
            .starts_with("forbidden:"));
        update(&db, &progress, Some(answer("ans-0", "interim"))).unwrap();
        update(&db, &progress, Some(answer("ans-0", "interim"))).unwrap();
        let mut done = progress.clone();
        done.status = RUN_COMPLETED.into();
        done.requester_id = "acc-bob".into();
        update(&db, &done, Some(answer("ans-1", "Checkpoint **fern-27**."))).unwrap();
        let stored = stored_run(&db, &run.id);
        assert_eq!(
            (stored.status.as_str(), stored.requester_id.as_str()),
            (RUN_COMPLETED, "acc-alice")
        );
        let replies = &snap(&db, &alice()).threads[0].replies;
        let answers: Vec<&Reply> = replies
            .iter()
            .filter(|reply| reply.run_id.as_deref() == Some(&run.id) && reply.ask.is_none())
            .collect();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[1].body, "Checkpoint **fern-27**.");
        assert_eq!(answers[1].author, fern_actor());
        assert!(inbox_of(&db, &alice())
            .iter()
            .any(|item| item.kind == "answer"));

        let late = update(&db, &done, Some(answer("ans-2", "late"))).unwrap_err();
        assert_eq!(late, "conflict: run is terminal");
        assert_eq!(snap(&db, &alice()).threads[0].replies.len(), 3);
        let mut ghost = done.clone();
        ghost.id = "run_missing".into();
        assert!(update(&db, &ghost, None)
            .unwrap_err()
            .starts_with("not_found:"));
        let mut invalid = run.clone();
        invalid.status = "exploded".into();
        assert!(update(&db, &invalid, None).is_err());
    }

    fn approval(id: &str) -> Option<Approval> {
        Some(Approval {
            id: id.into(),
            text: "run `rm -rf build`".into(),
            owner_id: "acc-carol".into(),
            can_take_over: true,
        })
    }

    fn control(db: &Db, actor: &Actor, kind: &str, run: &Run, approval_id: &str) -> R<Effects> {
        let cmd = json!({"type": kind, "request_id": format!("{kind}-{}-{approval_id}", actor.id), "run_id": run.id, "approval_id": approval_id});
        exec(db, actor, cmd)
    }

    #[test]
    fn approvals_go_to_the_requester_and_take_over_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let run = ask(&db, &alice(), "a1", "m1");
        let mut waiting = run.clone();
        waiting.status = RUN_WAITING.into();
        waiting.approval = approval("ap1");
        update(&db, &waiting, None).unwrap();
        let stored = stored_run(&db, &run.id).approval.unwrap();
        assert_eq!(
            (stored.owner_id.as_str(), stored.can_take_over),
            ("acc-alice", false)
        );
        assert_eq!(inbox_of(&db, &alice())[0].kind, "approval");
        assert!(
            snap(&db, &bob()).runs[0]
                .approval
                .as_ref()
                .unwrap()
                .can_take_over
        );
        assert!(
            !snap(&db, &alice()).runs[0]
                .approval
                .as_ref()
                .unwrap()
                .can_take_over
        );

        assert!(control(&db, &bob(), "approve", &run, "ap1")
            .unwrap_err()
            .starts_with("forbidden:"));
        assert!(control(&db, &bob(), "takeover", &run, "ap0")
            .unwrap_err()
            .starts_with("conflict:"));
        let taken = control(&db, &bob(), "takeover", &run, "ap1").unwrap();
        let Some(Post::Control {
            run: moved,
            undo: Undo::Takeover {
                previous_owner, ..
            },
            ..
        }) = taken.post.first()
        else {
            panic!("a takeover notifies the runner");
        };
        assert_eq!(
            (
                moved.approval.as_ref().unwrap().owner_id.as_str(),
                previous_owner.as_str()
            ),
            ("acc-bob", "acc-alice")
        );
        assert!(inbox_of(&db, &alice()).iter().all(|item| item.read));
        assert!(control(&db, &alice(), "approve", &run, "ap1")
            .unwrap_err()
            .starts_with("forbidden:"));
        update(&db, &waiting, None).unwrap();
        assert_eq!(
            stored_run(&db, &run.id).approval.unwrap().owner_id,
            "acc-bob",
            "a stale runner copy keeps the owner"
        );

        let answered = control(&db, &bob(), "approve", &run, "ap1").unwrap();
        let Some(Post::Control {
            run: before,
            undo: Undo::Answer {
                approval: claimed,
            },
            ..
        }) = answered.post.first()
        else {
            panic!("an approval answer reaches the runner");
        };
        assert_eq!(before.approval.as_ref().map(|a| a.id.as_str()), Some("ap1"));
        assert_eq!(claimed.owner_id, "acc-bob");
        let stored = stored_run(&db, &run.id);
        assert!(stored.approval.is_none());
        assert_eq!(stored.status, RUN_RUNNING);
        assert!(
            control(&db, &bob(), "deny", &run, "ap1")
                .unwrap_err()
                .starts_with("conflict:"),
            "one answer only"
        );
        update(&db, &waiting, None).unwrap();
        assert!(
            stored_run(&db, &run.id).approval.is_none(),
            "an answered approval never comes back"
        );

        db.with(|conn| {
            undo_control(
                conn,
                CHAT,
                &run.id,
                &Undo::Answer {
                    approval: claimed.clone(),
                },
                "runner gone",
            )
        })
        .unwrap();
        let reopened = stored_run(&db, &run.id);
        assert_eq!(reopened.approval.unwrap().owner_id, "acc-bob");
        assert_eq!(reopened.status, RUN_WAITING);

        waiting.approval = approval("ap2");
        update(&db, &waiting, None).unwrap();
        let next = stored_run(&db, &run.id).approval.unwrap();
        assert_eq!(
            (next.id.as_str(), next.owner_id.as_str()),
            ("ap2", "acc-alice")
        );
        let items = inbox_of(&db, &alice());
        assert_eq!(
            (items[0].kind.as_str(), items[0].read),
            ("approval", false),
            "unread approvals sort first"
        );
    }

    #[test]
    fn a_stop_commits_first_and_drops_late_answers() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let run = ask(&db, &alice(), "a1", "m1");
        let cancel = json!({"type": "cancel_run", "request_id": "c1", "run_id": run.id});
        let fx = exec(&db, &bob(), cancel.clone()).unwrap();
        assert!(matches!(
            &fx.post[..],
            [Post::Control {
                undo: Undo::Note,
                ..
            }]
        ));
        let stopped = stored_run(&db, &run.id);
        assert_eq!(
            (stopped.status.as_str(), stopped.detail.as_deref()),
            (RUN_CANCELLED, Some("Stopped by bob"))
        );
        assert!(inbox_of(&db, &alice())
            .iter()
            .any(|item| item.kind == "run"));
        let late = update(&db, &run, Some(answer("ans-late", "too late"))).unwrap_err();
        assert_eq!(late, "conflict: run is terminal");
        assert_eq!(snap(&db, &alice()).threads[0].replies.len(), 1);
        let replay = exec(&db, &bob(), cancel).unwrap();
        assert!(replay.replay && replay.post.is_empty());
        let again = exec(
            &db,
            &alice(),
            json!({"type": "cancel_run", "request_id": "c2", "run_id": run.id}),
        )
        .unwrap_err();
        assert!(again.starts_with("conflict:"));
        db.with(|conn| undo_control(conn, CHAT, &run.id, &Undo::Note, "no such run"))
            .unwrap();
        let noted = stored_run(&db, &run.id);
        assert_eq!(noted.status, RUN_CANCELLED);
        assert!(noted.detail.unwrap().contains("no such run"));
    }

    #[test]
    fn a_run_that_cannot_start_is_marked_failed_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let run = ask(&db, &alice(), "a1", "m1");
        let fx = db
            .with(|conn| fail_run(conn, CHAT, &run.id, "Could not start: no model", 3_000))
            .unwrap();
        assert!(fx.changed);
        let failed = stored_run(&db, &run.id);
        assert_eq!(
            (failed.status.as_str(), failed.detail.as_deref()),
            (RUN_FAILED, Some("Could not start: no model"))
        );
        let fx = db
            .with(|conn| fail_run(conn, CHAT, &run.id, "again", 4_000))
            .unwrap();
        assert!(!fx.changed);
        let open: Vec<String> = db
            .with(|conn| open_run_list(conn))
            .unwrap()
            .into_iter()
            .map(|(_, run)| run.id)
            .collect();
        assert!(open.is_empty());
        let live = ask(&db, &bob(), "a2", "m1");
        let open: Vec<String> = db
            .with(|conn| open_run_list(conn))
            .unwrap()
            .into_iter()
            .map(|(_, run)| run.id)
            .collect();
        assert_eq!(open, [live.id]);
    }

    #[test]
    fn named_agent_asks_skip_the_freeze_and_validate_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        exec_validated(&db, &alice(), reply_cmd("r1", "m1", "context")).unwrap();
        let named = |request: &str, agent: &str| json!({"type": "ask", "request_id": request, "message_id": "m1", "body": "Review this", "agent_id": agent});
        let fx = exec(&db, &alice(), named("a1", "chat-fern")).unwrap();
        let Some(Post::Start {
            run, ..
        }) = fx.post.into_iter().next()
        else {
            panic!()
        };
        assert_eq!(run.models, [agent_model("chat-fern")]);
        assert!(exec(&db, &alice(), named("a2", CHAT))
            .unwrap_err()
            .starts_with("forbidden:"));
        assert!(exec(&db, &alice(), named("a3", "chat-ghost"))
            .unwrap_err()
            .starts_with("not_found:"));
        let mut both = named("a4", "chat-fern");
        both["models"] = json!(["model-a"]);
        assert!(exec(&db, &alice(), both).is_err());
    }

    fn fake_workflow(
        snapshot: &mut Snapshot,
        actor: &Actor,
        cmd: &Value,
    ) -> Result<Vec<(String, InboxItem)>, String> {
        let message_id = cmd["message_id"].as_str().unwrap_or_default().to_string();
        let request = cmd["request_id"].as_str().unwrap_or_default();
        match cmd["type"].as_str() {
            Some("propose") => {
                let id = format!("dec_{request}");
                snapshot.decisions.push(Decision {
                    id: id.clone(),
                    message_id: message_id.clone(),
                    body: cmd["body"].as_str().unwrap_or_default().into(),
                    author: actor.clone(),
                    scope: "thread".into(),
                    status: DECISION_PROPOSED.into(),
                    ..Default::default()
                });
                let item = InboxItem {
                    id: format!("wf_{id}"),
                    message_id,
                    kind: "decision_proposed".into(),
                    title: "Proposed".into(),
                    ..Default::default()
                };
                Ok(vec![("acc-bob".into(), item)])
            }
            Some("resolve") => {
                let id = cmd["decision_id"].as_str().unwrap_or_default();
                let decision = snapshot
                    .decisions
                    .iter_mut()
                    .find(|d| d.id == id)
                    .ok_or("unknown decision")?;
                decision.status = cmd["status"].as_str().unwrap_or_default().into();
                Ok(Vec::new())
            }
            Some("assign") => {
                let assignee = snapshot
                    .actor(cmd["assignee_id"].as_str().unwrap_or_default())
                    .ok_or("unknown assignee")?;
                snapshot.assignments.push(Assignment {
                    id: format!("asg_{request}"),
                    message_id,
                    body: "Review the eval".into(),
                    author: actor.clone(),
                    assignee,
                    kind: "review".into(),
                    status: ASSIGNMENT_PENDING.into(),
                    ..Default::default()
                });
                Ok(Vec::new())
            }
            Some("vote") => {
                snapshot.decisions.clear();
                Ok(Vec::new())
            }
            Some("question") => {
                snapshot.questions.push(Question {
                    id: "q_1".into(),
                    message_id: "m-elsewhere".into(),
                    ..Default::default()
                });
                Ok(Vec::new())
            }
            _ => Err("unexpected command".into()),
        }
    }

    fn wf(db: &Db, actor: &Actor, cmd: Value, validated: bool) -> R<Effects> {
        let mut ctx = ctx(actor, cmd);
        ctx.workflow = fake_workflow;
        if validated {
            ctx.validated = ctx.cmd["message_id"].as_str().map(str::to_string);
        }
        run_ctx(db, ctx)
    }

    #[test]
    fn workflow_records_are_anchored_append_only_and_assignments_dispatch_durably() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let propose = json!({"type": "propose", "request_id": "p1", "message_id": "m2", "body": "Use fern-27", "sources": [], "scope": "thread"});
        assert!(wf(&db, &alice(), propose.clone(), false)
            .unwrap_err()
            .starts_with("conflict:"));
        assert!(snap(&db, &alice()).threads.is_empty());
        wf(&db, &alice(), propose, true).unwrap();
        let snapshot = snap(&db, &alice());
        assert_eq!(
            (
                snapshot.threads.len(),
                snapshot.threads[0].message_id.as_str()
            ),
            (1, "m2")
        );
        assert_eq!(snapshot.decisions[0].id, "dec_p1");
        assert_eq!(inbox_of(&db, &bob())[0].id, "wf_dec_p1");
        assert_eq!(inbox_of(&db, &bob())[0].chat_id, CHAT);
        assert!(db
            .with(|conn| locked_ids(conn, CHAT))
            .unwrap()
            .contains("m2"));

        let resolve = json!({"type": "resolve", "request_id": "p2", "decision_id": "dec_p1", "status": "accepted"});
        wf(&db, &bob(), resolve, false).unwrap();
        assert_eq!(snap(&db, &alice()).decisions[0].status, "accepted");
        let dropped = wf(
            &db,
            &bob(),
            json!({"type": "vote", "request_id": "v1", "question_id": "q", "option": 0}),
            false,
        )
        .unwrap_err();
        assert!(dropped.starts_with("unavailable:"), "{dropped}");
        assert_eq!(snap(&db, &alice()).decisions.len(), 1);
        let stray = json!({"type": "question", "request_id": "q1", "message_id": "m2", "body": "?", "options": ["a", "b"], "policy": "first", "voters": []});
        assert!(wf(&db, &alice(), stray, false)
            .unwrap_err()
            .starts_with("not_found:"));
        assert!(snap(&db, &alice()).questions.is_empty());

        let to_agent = json!({"type": "assign", "request_id": "g1", "message_id": "m2", "body": "Review", "assignee_id": "chat-fern", "kind": "review"});
        let fx = wf(&db, &alice(), to_agent.clone(), false).unwrap();
        let Some(Post::Dispatch {
            outbox_id,
            assignment,
        }) = fx.post.into_iter().next()
        else {
            panic!("an assignment to an agent is dispatched");
        };
        assert_eq!(assignment.assignee, fern_actor());
        let retry = wf(&db, &alice(), to_agent.clone(), false).unwrap();
        assert!(
            retry.replay && matches!(&retry.post[..], [Post::Dispatch { .. }]),
            "an undelivered dispatch is offered again"
        );
        db.with(|conn| settle_dispatch(conn, &outbox_id, Some("agent busy")))
            .unwrap();
        assert_eq!(
            wf(&db, &alice(), to_agent.clone(), false)
                .unwrap()
                .post
                .len(),
            1
        );
        db.with(|conn| settle_dispatch(conn, &outbox_id, None))
            .unwrap();
        assert!(wf(&db, &alice(), to_agent, false).unwrap().post.is_empty());
        let to_member = json!({"type": "assign", "request_id": "g2", "message_id": "m2", "body": "Review", "assignee_id": "acc-bob", "kind": "review"});
        assert!(wf(&db, &alice(), to_member, false).unwrap().post.is_empty());
        assert_eq!(snap(&db, &alice()).assignments.len(), 2);
    }

    #[test]
    fn the_store_is_durable_across_reopen_and_snapshots_are_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_DIR).join(DB_FILE);
        assert!(
            store_at(&path, false).unwrap().is_none(),
            "reads never create the store"
        );
        assert!(!path.exists());
        let before = {
            let db = Db::open(&path).unwrap();
            exec_validated(&db, &alice(), reply_cmd("r1", "m1", "durable")).unwrap();
            ask(&db, &alice(), "a1", "m1");
            snap(&db, &bob())
        };
        let reopened = Db::open(&path).unwrap();
        assert_eq!(snap(&reopened, &bob()), before);
        let replay = exec_validated(&reopened, &alice(), reply_cmd("r1", "m1", "durable")).unwrap();
        assert!(replay.replay, "request ids survive a restart");
        let empty = Snapshot::default();
        assert_eq!(
            reopened
                .with(|conn| load_state(conn, "other-chat"))
                .unwrap()
                .threads
                .len(),
            empty.threads.len()
        );
    }

    #[test]
    fn presence_expires_and_typing_fades_per_project() {
        let first = PathBuf::from("/projects/one/collaboration.sqlite");
        let second = PathBuf::from("/projects/two/collaboration.sqlite");
        let chat = "presence-chat";
        note_presence(&first, chat, &alice(), Some("m1".into()), true, 10_000);
        assert!(
            live_presence(&second, chat, 10_001).is_empty(),
            "presence never crosses projects"
        );
        let live = live_presence(&first, chat, 10_000 + TYPING_TTL_MS - 1);
        assert_eq!(
            (live.len(), live[0].typing, live[0].message_id.as_deref()),
            (1, true, Some("m1"))
        );
        let faded = live_presence(&first, chat, 10_000 + TYPING_TTL_MS);
        assert!(!faded[0].typing);
        stop_typing(&first, chat, "acc-alice");
        assert!(!live_presence(&first, chat, 10_001)[0].typing);
        assert!(live_presence(&first, chat, 10_000 + PRESENCE_TTL_MS).is_empty());
    }

    #[test]
    fn artifact_anchors_are_typed_scoped_and_open_their_own_threads() {
        let anchor = |resource: &str| Anchor {
            kind: "table".into(),
            resource: resource.into(),
            revision: "r1".into(),
            selection: "row 3".into(),
        };
        assert!(validate_anchor(&anchor("message:m1/table:ab12"), CHAT, "m1").is_ok());
        assert!(validate_anchor(&anchor("artifact:chat-main/out/report.html"), CHAT, "m1").is_ok());
        for bad in [
            "message:m2/table:ab12",
            "message:m1/table",
            "artifact:other-chat/report.html",
            "artifact:chat-main/../secrets",
            "artifact:chat-main//etc/passwd",
            "artifact:chat-main/C:/x",
            "https://example.com/x",
            "",
        ] {
            assert!(validate_anchor(&anchor(bad), CHAT, "m1").is_err(), "{bad}");
        }
        let mut wrong = anchor("message:m1/table:ab12");
        wrong.kind = "html".into();
        assert!(validate_anchor(&wrong, CHAT, "m1").is_err());
        wrong = anchor("message:m1/table:ab12");
        wrong.revision = String::new();
        assert!(validate_anchor(&wrong, CHAT, "m1").is_err());
        wrong.revision = "r".repeat(MAX_ANCHOR_REVISION_CHARS + 1);
        assert!(validate_anchor(&wrong, CHAT, "m1").is_err());
        wrong = anchor("message:m1/table:ab12");
        wrong.selection = "x".repeat(MAX_ANCHOR_SELECTION_CHARS + 1);
        assert!(validate_anchor(&wrong, CHAT, "m1").is_err());

        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        exec_validated(&db, &alice(), reply_cmd("r1", "m1", "plain")).unwrap();
        let mut anchored = reply_cmd("r2", "m1", "about row 3");
        anchored["anchor"] = serde_json::to_value(anchor("message:m1/table:ab12")).unwrap();
        exec_validated(&db, &alice(), anchored).unwrap();
        let threads = snap(&db, &alice()).threads;
        assert_eq!(threads.len(), 2);
        assert_eq!(
            threads[1].anchor.as_ref().map(|a| a.selection.as_str()),
            Some("row 3")
        );
        assert_eq!(db.with(|conn| locked_ids(conn, CHAT)).unwrap().len(), 1);
    }

    #[test]
    fn retries_match_on_content_not_key_order_or_history_revision() {
        let a = json!({"type": "reply", "request_id": "r1", "message_id": "m1", "body": "x", "history_revision": "h1"});
        let b = json!({"body": "x", "history_revision": "h2", "message_id": "m1", "request_id": "r9", "type": "reply"});
        assert_eq!(fingerprint(&a), fingerprint(&b));
        let c = json!({"type": "reply", "request_id": "r1", "message_id": "m1", "body": "y"});
        assert_ne!(fingerprint(&a), fingerprint(&c));
        let stranger =
            resolve_actor(&Actor::user("acc-mallory", "mallory"), &roster()).unwrap_err();
        assert!(stranger.starts_with("forbidden:"), "{stranger}");
    }

    fn stored_reactions(db: &Db) -> (Vec<Reaction>, Vec<Option<String>>) {
        db.with(|conn| {
            let state = load_state(conn, CHAT)?;
            Ok((state.reactions, state.reaction_digests))
        })
        .unwrap()
    }

    fn unread_kinds(db: &Db, actor: &Actor) -> Vec<String> {
        let mut kinds: Vec<String> = inbox_of(db, actor)
            .into_iter()
            .filter(|item| !item.read)
            .map(|item| item.kind)
            .collect();
        kinds.sort();
        kinds
    }

    fn seen_cmd(request: &str, thread_id: &str, extra: Value) -> Value {
        let mut cmd = json!({"type": "seen", "request_id": request, "thread_id": thread_id});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            cmd[key] = value;
        }
        cmd
    }

    #[test]
    fn automatic_seen_reads_only_through_the_rendered_reply() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let mention = |request: &str, body: &str| {
            let mut cmd = reply_cmd(request, "m1", body);
            cmd["mentions"] = json!(["acc-bob"]);
            cmd
        };
        exec_validated(&db, &alice(), mention("r1", "first")).unwrap();
        exec(&db, &carol(), mention("r2", "second")).unwrap();
        let thread = snap(&db, &bob()).threads[0].clone();
        let (first, second) = (thread.replies[0].id.clone(), thread.replies[1].id.clone());
        let question = InboxItem {
            id: "wf_question".into(),
            chat_id: CHAT.into(),
            message_id: "m1".into(),
            kind: "question".into(),
            title: "Which checkpoint?".into(),
            thread_id: Some(thread.id.clone()),
            ..Default::default()
        };
        db.with(|conn| {
            add_inbox(
                conn,
                &mut Effects::default(),
                "acc-bob",
                question,
                "wf_question",
            )
        })
        .unwrap();
        let run = ask(&db, &alice(), "a1", "m1");
        let mut waiting = run.clone();
        waiting.status = RUN_WAITING.into();
        waiting.approval = approval("ap1");
        update(&db, &waiting, None).unwrap();
        control(&db, &bob(), "takeover", &run, "ap1").unwrap();
        assert_eq!(
            unread_kinds(&db, &bob()),
            ["approval", "mention", "mention", "question"]
        );

        let fx = exec(
            &db,
            &bob(),
            seen_cmd("s1", &thread.id, json!({"through_reply_id": first})),
        )
        .unwrap();
        assert!(fx.changed);
        assert_eq!(
            unread_kinds(&db, &bob()),
            ["approval", "mention", "question"]
        );
        assert_eq!(
            snap(&db, &bob()).threads[0].unread,
            2,
            "the second reply and the question stay unread"
        );
        let again = exec(
            &db,
            &bob(),
            seen_cmd("s2", &thread.id, json!({"through_reply_id": first})),
        )
        .unwrap();
        assert!(!again.changed, "an unmoved cursor changes nothing");

        exec_validated(&db, &alice(), reply_cmd("r3", "m2", "elsewhere")).unwrap();
        let other = snap(&db, &bob()).threads[1].replies[0].id.clone();
        let foreign = exec(
            &db,
            &bob(),
            seen_cmd("s3", &thread.id, json!({"through_reply_id": other})),
        )
        .unwrap_err();
        assert!(foreign.starts_with("not_found:"), "{foreign}");
        let mut elsewhere = ctx(&bob(), seen_cmd("s4", &thread.id, json!({})));
        elsewhere.chat_id = "other-chat".into();
        assert!(run_ctx(&db, elsewhere)
            .unwrap_err()
            .starts_with("not_found:"));
        let both = exec(
            &db,
            &bob(),
            seen_cmd(
                "s5",
                &thread.id,
                json!({"all": true, "through_reply_id": first}),
            ),
        );
        assert!(both.is_err());

        exec(&db, &bob(), seen_cmd("s6", &thread.id, json!({}))).unwrap();
        assert_eq!(
            unread_kinds(&db, &bob()),
            ["approval", "question"],
            "approvals and workflow items need their own action"
        );
        assert_eq!(snap(&db, &bob()).threads[0].unread, 0);

        exec(&db, &carol(), mention("r4", "third")).unwrap();
        let fx = exec(
            &db,
            &bob(),
            seen_cmd("s7", &thread.id, json!({"through_reply_id": second})),
        )
        .unwrap();
        assert!(!fx.changed, "a cursor never moves back");
        assert_eq!(snap(&db, &bob()).threads[0].unread, 1);
        assert_eq!(
            unread_kinds(&db, &bob()),
            ["approval", "mention", "question"],
            "a later delivery stays unread"
        );

        exec(
            &db,
            &bob(),
            seen_cmd("s8", &thread.id, json!({"all": true})),
        )
        .unwrap();
        assert!(
            unread_kinds(&db, &bob()).is_empty(),
            "marking the thread read clears everything"
        );
        assert_eq!(snap(&db, &bob()).threads[0].unread, 0);
        assert_eq!(
            snap(&db, &alice()).threads[0].unread,
            1,
            "other members keep their own cursor"
        );
    }

    #[test]
    fn reactions_never_carry_over_to_a_rewritten_or_removed_message() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let react = |request: &str, target: &str, emoji: &str, add: bool| json!({"type": "react", "request_id": request, "message_id": target, "emoji": emoji, "add": add});
        react_main(&db, &alice(), react("x1", "m1", "👍", true), "v1").unwrap();
        react_main(&db, &bob(), react("x2", "m1", "🎉", true), "v1").unwrap();
        exec_validated(&db, &carol(), reply_cmd("r1", "m2", "on another message")).unwrap();
        let reply_id = snap(&db, &carol()).threads[0].replies[0].id.clone();
        exec(&db, &alice(), react("x3", &reply_id, "👀", true)).unwrap();
        let (reactions, digests) = stored_reactions(&db);
        assert_eq!(
            digests,
            [Some("v1".to_string()), Some("v1".to_string()), None]
        );
        let current = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(id, digest)| (id.to_string(), digest.to_string()))
                .collect()
        };
        let emojis = |reactions: &[Reaction]| -> Vec<String> {
            reactions
                .iter()
                .map(|reaction| reaction.emoji.clone())
                .collect()
        };
        let mut unchanged = reactions.clone();
        retain_current_reactions(
            &mut unchanged,
            &digests,
            &current(&[("m1", "v1"), ("m2", "w1")]),
        );
        assert_eq!(emojis(&unchanged), ["👍", "🎉", "👀"]);
        let mut rewritten = reactions.clone();
        retain_current_reactions(&mut rewritten, &digests, &current(&[("m1", "v2")]));
        assert_eq!(
            emojis(&rewritten),
            ["👀"],
            "a same-id rewrite drops reactions to the old body"
        );
        let mut removed = reactions.clone();
        retain_current_reactions(&mut removed, &digests, &current(&[]));
        assert_eq!(
            emojis(&removed),
            ["👀"],
            "a removed message keeps no reactions"
        );

        let silent = react_main(&db, &bob(), react("x4", "m1", "🎉", false), "v2").unwrap();
        assert!(
            silent.post.is_empty(),
            "removing a reaction to an earlier version notifies nobody"
        );
        let readded = react_main(&db, &alice(), react("x5", "m1", "👍", true), "v2").unwrap();
        assert!(
            matches!(
                &readded.post[..],
                [Post::Reaction {
                    add: true,
                    ..
                }]
            ),
            "the same emoji on the new version is a new reaction"
        );
        let (reactions, digests) = stored_reactions(&db);
        assert_eq!(emojis(&reactions), ["👀", "👍"]);
        assert_eq!(digests, [None, Some("v2".to_string())]);
        assert!(
            !db.with(|conn| locked_ids(conn, CHAT))
                .unwrap()
                .contains("m1"),
            "reactions never lock"
        );

        let unversioned = exec_validated(&db, &carol(), react("x6", "m1", "👍", true)).unwrap_err();
        assert!(unversioned.starts_with("unavailable:"), "{unversioned}");
    }

    #[test]
    fn message_digests_follow_content_not_metadata() {
        use crate::call_validation::ChatMessage;
        let mut original = ChatMessage::new("assistant".into(), "Evaluate fern-27".into());
        original.message_id = "m1".into();
        let mut annotated = original.clone();
        annotated.finish_reason = Some("stop".into());
        annotated
            .extra
            .insert("author".into(), json!({"id": "acc-alice"}));
        assert_eq!(message_digest(&original), message_digest(&annotated));
        let mut edited = original.clone();
        edited.content =
            refact_core::chat_types::ChatContent::SimpleText("Evaluate fern-28".into());
        assert_ne!(message_digest(&original), message_digest(&edited));
        let mut retyped = original.clone();
        retyped.role = "user".into();
        assert_ne!(message_digest(&original), message_digest(&retyped));
        let mut tool = ChatMessage::new("tool".into(), "output".into());
        tool.message_id = "m2".into();
        let ids = HashSet::from(["m1".to_string(), "m2".to_string(), "m3".to_string()]);
        let digests = digests_of(&[original.clone(), tool, edited.clone()], &ids);
        assert_eq!(digests.len(), 1, "tool rows never anchor and m3 is gone");
        assert_eq!(
            digests["m1"],
            message_digest(&edited),
            "the last row with an id wins"
        );
    }

    #[test]
    fn a_version_one_store_gains_reaction_versions_and_keeps_old_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_DIR).join(DB_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE reactions(seq INTEGER PRIMARY KEY AUTOINCREMENT, chat_id TEXT NOT NULL,
                 target_id TEXT NOT NULL, emoji TEXT NOT NULL, actor_id TEXT NOT NULL,
                 actor TEXT NOT NULL, UNIQUE(chat_id, target_id, emoji, actor_id));
                 PRAGMA user_version=1;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO reactions(chat_id, target_id, emoji, actor_id, actor) VALUES(?1, 'm1', '👍', 'acc-alice', ?2)",
                params![CHAT, encode(&alice()).unwrap()],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let (reactions, digests) = stored_reactions(&db);
        assert_eq!((reactions.len(), digests), (1, vec![None]));
        let react = json!({"type": "react", "request_id": "x1", "message_id": "m1", "emoji": "🎉", "add": true});
        react_main(&db, &bob(), react, "v1").unwrap();
        assert_eq!(stored_reactions(&db).1, [None, Some("v1".to_string())]);
        let version: i64 = db
            .with(|conn| {
                conn.query_row("PRAGMA user_version", [], |row| row.get(0))
                    .db()
            })
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// A workflow command run by the real workflow engine.
    fn flow(db: &Db, actor: &Actor, cmd: Value, validated: bool) -> R<Effects> {
        let mut ctx = ctx(actor, cmd);
        ctx.workflow = super::super::workflow::apply;
        if validated {
            ctx.validated = ctx.cmd["message_id"].as_str().map(str::to_string);
        }
        run_ctx(db, ctx)
    }

    fn row_anchor() -> Anchor {
        Anchor {
            kind: "table".into(),
            resource: "message:m1/table:ab12".into(),
            revision: "r1".into(),
            selection: "row 3".into(),
        }
    }

    fn assign_cmd(request: &str, assignee: &str, anchor: Option<Anchor>) -> Value {
        json!({"type": "assign", "request_id": request, "message_id": "m1", "body": "Check row 3",
               "assignee_id": assignee, "kind": "review", "anchor": anchor})
    }

    fn respond_cmd(request: &str, assignment: &str, status: &str, body: Option<&str>) -> Value {
        json!({"type": "respond", "request_id": request, "assignment_id": assignment,
               "status": status, "body": body})
    }

    /// Bodies of `author`'s replies in the thread with `anchor` on m1.
    fn published(db: &Db, anchor: Option<&Anchor>, author: &Actor) -> Vec<String> {
        snap(db, &alice())
            .threads
            .into_iter()
            .filter(|thread| thread.anchor.as_ref() == anchor)
            .flat_map(|thread| thread.replies)
            .filter(|reply| reply.author == *author)
            .map(|reply| reply.body)
            .collect()
    }

    #[test]
    fn an_agent_answer_lands_once_in_the_typed_thread_its_assignment_opened() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        exec_validated(&db, &bob(), reply_cmd("r0", "m1", "plain context")).unwrap();
        let typed = assign_cmd("g1", "chat-fern", Some(row_anchor()));
        let plan = db
            .with(|conn| plan_command(conn, CHAT, cmds::ASSIGN, &typed))
            .unwrap();
        assert!(
            plan.validate && plan.lock,
            "a new typed thread is a first contribution"
        );
        let unvalidated = flow(&db, &alice(), typed.clone(), false).unwrap_err();
        assert!(unvalidated.starts_with("conflict:"), "{unvalidated}");
        let fx = flow(&db, &alice(), typed, true).unwrap();
        let Some(Post::Dispatch {
            assignment, ..
        }) = fx.post.into_iter().next()
        else {
            panic!("an assignment to an agent is dispatched");
        };
        assert_eq!(assignment.anchor, Some(row_anchor()));
        let threads = snap(&db, &alice()).threads;
        assert_eq!(threads.len(), 2, "only the named typed thread is opened");
        let thread_id = threads[1].id.clone();
        assert_eq!(threads[1].anchor, Some(row_anchor()));
        let mut aside = reply_cmd("r1", "m1", "row 3 looks off");
        aside["anchor"] = serde_json::to_value(row_anchor()).unwrap();
        exec(&db, &bob(), aside).unwrap();
        let follow = json!({"type": "follow", "request_id": "f1", "thread_id": thread_id, "following": true});
        exec(&db, &alice(), follow).unwrap();

        // Mail's default answer finishes the pending assignment.
        let done = respond_cmd(
            "mail-1-done",
            &assignment.id,
            "done",
            Some("Row 3 double counts"),
        );
        flow(&db, &fern_actor(), done.clone(), false).unwrap();
        let snapshot = snap(&db, &alice());
        assert_eq!(snapshot.assignments[0].status, ASSIGNMENT_DONE);
        assert_eq!(
            snapshot.assignments[0].reply.as_deref(),
            Some("Row 3 double counts")
        );
        assert_eq!(
            published(&db, Some(&row_anchor()), &fern_actor()),
            ["Row 3 double counts"]
        );
        assert!(published(&db, None, &fern_actor()).is_empty());
        let answer = snapshot.threads[1].replies.last().unwrap();
        assert_eq!((answer.run_id.as_deref(), answer.ask), (None, None));
        let told = inbox_of(&db, &alice());
        assert_eq!(
            told.iter()
                .map(|item| (item.kind.as_str(), item.thread_id.as_deref()))
                .collect::<Vec<_>>(),
            [("assignment_response", Some(thread_id.as_str()))],
            "the author is told once, at the exact thread"
        );
        let followed = inbox_of(&db, &bob());
        assert_eq!(followed.len(), 1, "{followed:?}");
        assert_eq!(
            (followed[0].kind.as_str(), followed[0].thread_id.as_deref()),
            ("reply", Some(thread_id.as_str())),
            "followers see the answer"
        );
        assert!(
            followed[0].title.starts_with("fern-27: "),
            "{}",
            followed[0].title
        );

        // A replay, a repeat and a restart never publish it again.
        assert!(
            flow(&db, &fern_actor(), done.clone(), false)
                .unwrap()
                .replay
        );
        let repeat = respond_cmd(
            "mail-1-again",
            &assignment.id,
            "done",
            Some("Row 3 double counts"),
        );
        let refused = flow(&db, &fern_actor(), repeat, false).unwrap_err();
        assert!(refused.contains("cannot become done"), "{refused}");
        drop(db);
        let db = open(&dir);
        assert!(flow(&db, &fern_actor(), done, false).unwrap().replay);
        assert_eq!(published(&db, Some(&row_anchor()), &fern_actor()).len(), 1);
    }

    #[test]
    fn agent_answers_publish_once_per_content_and_nobody_else_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        flow(&db, &alice(), assign_cmd("g1", "chat-fern", None), true).unwrap();
        flow(&db, &alice(), assign_cmd("g2", "acc-bob", None), false).unwrap();
        let assignments = snap(&db, &alice()).assignments;
        let (to_fern, to_bob) = (assignments[0].id.clone(), assignments[1].id.clone());
        let ghost = Actor::agent("chat-ghost", "ghost");
        for stranger in [ghost, carol()] {
            let hijack = respond_cmd("x1", &to_fern, "replied", Some("hijack"));
            let refused = flow(&db, &stranger, hijack, false).unwrap_err();
            assert!(refused.contains("only fern-27"), "{refused}");
        }
        let blank = respond_cmd("x2", &to_fern, "replied", Some(" "));
        assert!(flow(&db, &fern_actor(), blank, false).is_err());
        flow(
            &db,
            &fern_actor(),
            respond_cmd("x3", &to_fern, "accepted", None),
            false,
        )
        .unwrap();
        let twice = respond_cmd("x4", &to_fern, "accepted", Some("again"));
        assert!(flow(&db, &fern_actor(), twice, false).is_err());
        assert!(published(&db, None, &fern_actor()).is_empty());

        for (request, body) in [
            ("y1", "Checkpoint 4"),
            ("y2", "Checkpoint 4"),
            ("y3", "Checkpoint 5"),
        ] {
            let answer = respond_cmd(request, &to_fern, "replied", Some(body));
            flow(&db, &fern_actor(), answer, false).unwrap();
        }
        assert_eq!(
            published(&db, None, &fern_actor()),
            ["Checkpoint 4", "Checkpoint 5"],
            "the same answer is one reply, a changed one another"
        );
        let responses = inbox_of(&db, &alice())
            .into_iter()
            .filter(|item| item.kind == "assignment_response")
            .count();
        assert_eq!(responses, 3);

        let answer = respond_cmd("z1", &to_bob, "replied", Some("Checkpoint 3"));
        flow(&db, &bob(), answer, false).unwrap();
        assert_eq!(
            snap(&db, &alice()).assignments[1].reply.as_deref(),
            Some("Checkpoint 3")
        );
        assert!(
            published(&db, None, &bob()).is_empty(),
            "a person's answer stays on the assignment"
        );
    }

    #[test]
    fn racing_agent_answers_from_separate_connections_publish_one_reply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_DIR).join(DB_FILE);
        let db = Db::open(&path).unwrap();
        flow(&db, &alice(), assign_cmd("g1", "chat-fern", None), true).unwrap();
        let id = snap(&db, &alice()).assignments[0].id.clone();
        let workers: Vec<_> = ["mail-1-replied", "mail-1-replied", "mail-2-replied"]
            .into_iter()
            .map(|request| (request, Db::open(&path).unwrap(), id.clone()))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(request, db, id)| {
                std::thread::spawn(move || {
                    let answer = respond_cmd(request, &id, "replied", Some("Checkpoint 4"));
                    flow(&db, &fern_actor(), answer, false).unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(published(&db, None, &fern_actor()), ["Checkpoint 4"]);
        assert_eq!(
            snap(&db, &alice()).assignments[0].status,
            ASSIGNMENT_REPLIED
        );
    }

    #[test]
    fn assignments_stored_before_anchors_answer_in_the_plain_thread() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let mut typed = reply_cmd("r1", "m1", "row 3");
        typed["anchor"] = serde_json::to_value(row_anchor()).unwrap();
        exec_validated(&db, &bob(), typed).unwrap();
        exec_validated(&db, &bob(), reply_cmd("r2", "m1", "plain")).unwrap();
        let legacy = json!({"id": "asg_legacy", "message_id": "m1", "body": "Review",
            "author": alice(), "assignee": fern_actor(), "kind": "review",
            "status": "pending", "created_at_ms": 1, "reply": null});
        db.with(|conn| {
            conn.execute(
                "INSERT INTO records(chat_id, kind, id, document) VALUES(?1, ?2, ?3, ?4)",
                params![CHAT, KIND_ASSIGNMENT, "asg_legacy", legacy.to_string()],
            )
            .db()
        })
        .unwrap();
        assert_eq!(snap(&db, &alice()).assignments[0].anchor, None);
        let done = respond_cmd("mail-legacy-done", "asg_legacy", "done", Some("Reviewed"));
        flow(&db, &fern_actor(), done, false).unwrap();
        assert_eq!(published(&db, None, &fern_actor()), ["Reviewed"]);
        assert!(published(&db, Some(&row_anchor()), &fern_actor()).is_empty());
    }
}
