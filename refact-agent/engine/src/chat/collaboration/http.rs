//! HTTP surface of collaboration: the chat collaboration and inbox routes, the caller's actor,
//! per-request access checks and the account directory a snapshot shows.
//!
//! Every route is authorized twice. The multi-user middleware admits its route class (a chat
//! member resolves the chat through the resource guard, an inbox reader must belong to the
//! project) and the handler checks again here: the chat must belong to this project for every
//! caller, and before any mutation the caller's session and access must still be current. Actors
//! are always derived from the verified request identity; a body never names its own author.
//!
//! Routes (mounted by `crate::http::routers::v1`):
//! - `GET  /v1/chats/:chat_id/collaboration` returns the caller's [`Snapshot`].
//! - `POST /v1/chats/:chat_id/collaboration` applies one command and returns a fresh snapshot.
//! - `GET  /v1/collaboration/inbox` returns the caller's [`InboxResponse`] across the chats the
//!   caller can open now.
//!
//! Every non-2xx response carries `{error}` and `Cache-Control: no-store`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Bytes;
use axum::extract::{Path as RoutePath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use refact_auth_core::{AccountState, AccountSummary};
use refact_runtime_api::caller::{Account, AccountId, AccountRole, Caller, MultiUserMode};
use refact_runtime_api::route_access::role_policy::{decide_route_access, RoleDecision};
use refact_runtime_api::route_access::{route_access_class, RouteMethod};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::app_state::AppState;
use crate::chat::trajectories::TrajectoryEvent;
use crate::global_context::GlobalContext;
use crate::http::multiuser::RequestIdentity;
use crate::http::resource_guard;
use crate::knowledge_graph::kg_structs::KnowledgeFrontmatter;

use super::types::{commands, Actor, Decision, ErrorBody, InboxResponse, Snapshot, DECISION_ACCEPTED};

/// Stable actor id of the single local operator while multi-user mode is off (IDE included).
pub const LOCAL_OWNER_ID: &str = "local-owner";
/// Command promoting an accepted decision to project knowledge. Handled here, not by the store:
/// it needs the caller's knowledge write permission, which only the request identity carries.
pub const SAVE_KNOWLEDGE: &str = "save_knowledge";

const MAX_BODY_BYTES: usize = 1 << 20;
const MAX_REQUEST_ID_CHARS: usize = 128;
/// Body fields that would claim an identity. The server assigns every actor.
const ACTOR_CLAIMS: [&str; 6] = [
    "actor",
    "author",
    "author_id",
    "requester_id",
    "owner_id",
    "me",
];
/// Knowledge writes follow the policy of the existing knowledge write route.
const KNOWLEDGE_WRITE_ROUTE: &str = "/knowledge/update-memory";
const DECISION_KEY_PREFIX: &str = "collaboration-decision";
/// Upper bound on reusing a cached access computation whose recorded sources did not change.
const CACHE_TTL: Duration = Duration::from_secs(10);
const CACHE_ENTRIES: usize = 256;
/// Chats whose access is checked at once while reading an inbox.
const INBOX_ACCESS_BATCH: usize = 8;

#[derive(Debug, PartialEq)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    /// Machine-readable reason, sent as `code` next to `error` when present (anchor errors).
    pub code: Option<&'static str>,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = match self.code {
            Some(code) => serde_json::json!({"error": self.message, "code": code}),
            None => serde_json::json!(ErrorBody {
                error: self.message,
            }),
        };
        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            Json(body),
        )
            .into_response()
    }
}

/// Map a collaboration error string to a status. An anchor error in its wire form
/// (`"{code}: {message}"`, see [`super::history::AnchorError`]) keeps its own status (invalid
/// 400, stale 409, unavailable 503) and `code`, so a client keeps the draft of a stale reply.
/// Otherwise `forbidden:` 403, `not_found:` 404, `conflict:` 409, `unavailable:` 503 and
/// anything else 400. The prefix is not repeated.
pub fn store_error(error: String) -> ApiError {
    if let Some(anchor) = super::history::AnchorError::from_wire(&error) {
        return ApiError {
            status: StatusCode::from_u16(anchor.http_status()).unwrap_or(StatusCode::BAD_REQUEST),
            message: anchor.message().to_owned(),
            code: Some(anchor.code()),
        };
    }
    for (prefix, status) in [
        ("forbidden:", StatusCode::FORBIDDEN),
        ("not_found:", StatusCode::NOT_FOUND),
        ("conflict:", StatusCode::CONFLICT),
        ("unavailable:", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        if let Some(rest) = error.strip_prefix(prefix) {
            let message = rest.trim();
            let message = if message.is_empty() {
                prefix.trim_end_matches(':').replace('_', " ")
            } else {
                message.to_owned()
            };
            return ApiError::new(status, message);
        }
    }
    ApiError::bad_request(error)
}

fn private_json<T: Serialize>(value: T) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
}

fn reply<T: Serialize>(result: Result<T, ApiError>) -> Response {
    match result {
        Ok(value) => private_json(value),
        Err(error) => error.into_response(),
    }
}

fn identity_of(identity: Option<Extension<RequestIdentity>>) -> Result<RequestIdentity, ApiError> {
    identity
        .map(|Extension(identity)| identity)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "sign in to collaborate"))
}

/// The single local operator of an engine running without multi-user mode.
pub fn local_owner() -> Actor {
    let name = ["USER", "USERNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|name| name.trim().to_owned())
        .find(|name| {
            !name.is_empty()
                && name.chars().count() <= 64
                && !name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '[' | ']'))
        })
        .unwrap_or_else(|| "owner".to_owned());
    Actor::user(LOCAL_OWNER_ID, name)
}

/// The actor of a verified request: the local owner while multi-user mode is off, otherwise the
/// signed-in account (the host owner acts as its owner account).
pub fn actor_for(identity: &RequestIdentity) -> Result<Actor, ApiError> {
    match (identity.mode, &identity.caller) {
        (MultiUserMode::Off, Caller::Owner) => Ok(local_owner()),
        (MultiUserMode::On, Caller::Owner | Caller::Account(_)) => {
            let summary = identity
                .account()
                .ok_or_else(|| ApiError::unavailable("the signed-in account could not be read"))?;
            if let Caller::Account(account) = &identity.caller {
                if account.id.as_str() != summary.id().as_str() {
                    return Err(ApiError::forbidden(
                        "the session does not match its account",
                    ));
                }
            }
            Ok(Actor::user(
                summary.id().as_str(),
                summary.username().as_str(),
            ))
        }
        _ => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "sign in to collaborate",
        )),
    }
}

fn is_member(caller: &Caller) -> bool {
    matches!(caller, Caller::Account(account) if account.role == AccountRole::User)
}

/// Project roots a request may reach: the identified single project, or every workspace root for
/// the local owner, the host owner and admins of a multi-root workspace. Members need the single
/// identified project.
async fn request_roots(app: &AppState, identity: &RequestIdentity) -> Vec<PathBuf> {
    if let Some(root) = &identity.root {
        return vec![root.clone()];
    }
    if is_member(&identity.caller) || identity.caller == Caller::Unauthenticated {
        return Vec::new();
    }
    crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await
}

/// The single project root, as the multi-user middleware identifies it.
async fn single_root(app: &AppState) -> Option<PathBuf> {
    match crate::files_correction::get_unscoped_project_dirs(app.gcx.clone())
        .await
        .as_slice()
    {
        [root] => Some(root.clone()),
        _ => None,
    }
}

/// Check the chat belongs to this project and the caller may open it now; before a mutation,
/// also that the caller's session still stands. Returns the caller's actor.
async fn admit(
    app: &AppState,
    identity: &RequestIdentity,
    chat_id: &str,
    mutation: bool,
) -> Result<Actor, ApiError> {
    crate::chat::trajectories::validate_trajectory_id(chat_id)
        .map_err(|_| ApiError::bad_request("invalid chat id"))?;
    let actor = actor_for(identity)?;
    if mutation && !identity.revalidate().await {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "your session is no longer valid",
        ));
    }
    let member = is_member(&identity.caller);
    if member && !mutation {
        // The middleware resolved this chat for this member on this same request.
        return Ok(actor);
    }
    for root in request_roots(app, identity).await {
        match resource_guard::project_chat(app, &root, chat_id).await {
            Ok(choice) => {
                if member {
                    let allowed = resource_guard::readers(
                        &choice,
                        &root,
                        std::slice::from_ref(&identity.caller),
                    )
                    .await
                    .map_err(|_| ApiError::unavailable("chat access could not be checked"))?;
                    if allowed.first() != Some(&true) {
                        return Err(ApiError::forbidden(
                            "you no longer have access to this chat",
                        ));
                    }
                }
                return Ok(actor);
            }
            Err(StatusCode::FORBIDDEN) => continue,
            Err(_) => return Err(ApiError::unavailable("chat access could not be checked")),
        }
    }
    Err(if member {
        ApiError::forbidden("you do not have access to this chat")
    } else {
        ApiError::new(StatusCode::NOT_FOUND, "chat is not part of this project")
    })
}

/// Validate the shape every command shares and refuse identity claims. The store validates the
/// command itself.
pub fn parse_command(body: &[u8]) -> Result<Value, ApiError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "command is too large",
        ));
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| ApiError::bad_request(format!("command is not valid JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::bad_request("command must be a JSON object"))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("command `type` is required"))?;
    if kind != SAVE_KNOWLEDGE && !commands::ALL.contains(&kind) {
        return Err(ApiError::bad_request(format!(
            "unknown collaboration command `{kind}`"
        )));
    }
    let request_id = object
        .get("request_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("command `request_id` is required"))?;
    if request_id.trim().is_empty()
        || request_id.chars().count() > MAX_REQUEST_ID_CHARS
        || request_id.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(format!(
            "`request_id` must be 1-{MAX_REQUEST_ID_CHARS} printable characters"
        )));
    }
    if let Some(claim) = ACTOR_CLAIMS
        .iter()
        .find(|claim| object.contains_key(**claim))
    {
        return Err(ApiError::bad_request(format!(
            "`{claim}` is assigned by the server"
        )));
    }
    Ok(value)
}

/// `GET /v1/chats/:chat_id/collaboration`
pub async fn handle_get(
    State(app): State<AppState>,
    identity: Option<Extension<RequestIdentity>>,
    RoutePath(chat_id): RoutePath<String>,
) -> Response {
    reply(read_snapshot(&app, identity, &chat_id).await)
}

/// `POST /v1/chats/:chat_id/collaboration`
pub async fn handle_post(
    State(app): State<AppState>,
    identity: Option<Extension<RequestIdentity>>,
    RoutePath(chat_id): RoutePath<String>,
    body: Bytes,
) -> Response {
    reply(apply_command(&app, identity, &chat_id, &body).await)
}

/// `GET /v1/collaboration/inbox`
pub async fn handle_inbox(
    State(app): State<AppState>,
    identity: Option<Extension<RequestIdentity>>,
) -> Response {
    reply(read_inbox(&app, identity).await)
}

async fn read_snapshot(
    app: &AppState,
    identity: Option<Extension<RequestIdentity>>,
    chat_id: &str,
) -> Result<Snapshot, ApiError> {
    let identity = identity_of(identity)?;
    let actor = admit(app, &identity, chat_id, false).await?;
    super::snapshot(app, chat_id, &actor)
        .await
        .map_err(store_error)
}

async fn apply_command(
    app: &AppState,
    identity: Option<Extension<RequestIdentity>>,
    chat_id: &str,
    body: &[u8],
) -> Result<Snapshot, ApiError> {
    let identity = identity_of(identity)?;
    let command = parse_command(body)?;
    let actor = admit(app, &identity, chat_id, true).await?;
    if command["type"] == SAVE_KNOWLEDGE {
        return save_knowledge(app, &identity, chat_id, &actor, &command).await;
    }
    super::command(app, chat_id, &actor, command)
        .await
        .map_err(store_error)
}

async fn read_inbox(
    app: &AppState,
    identity: Option<Extension<RequestIdentity>>,
) -> Result<InboxResponse, ApiError> {
    let identity = identity_of(identity)?;
    let actor = actor_for(&identity)?;
    let roots = request_roots(app, &identity).await;
    let allowed = readable_inbox_chats(app, &identity.caller, &actor, &roots).await?;
    let items = super::inbox(app, &actor, &allowed)
        .await
        .map_err(store_error)?;
    Ok(InboxResponse {
        items,
    })
}

/// The chats of the caller's own inbox rows that the caller may open now. Only the chats of the
/// rows the inbox scans are checked, newest first and only until their items fill the inbox, each
/// the way a request for that chat is. The project's other chats and tasks are never read: on a
/// large project that took longer than a client waits, even for an empty inbox.
async fn readable_inbox_chats(
    app: &AppState,
    caller: &Caller,
    actor: &Actor,
    roots: &[PathBuf],
) -> Result<HashSet<String>, ApiError> {
    if *caller == Caller::Unauthenticated || roots.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = super::store::inbox_chats(app, actor)
        .await
        .map_err(store_error)?;
    let mut decided = HashMap::new();
    loop {
        let next = super::store::inbox_chats_to_check(&rows, &decided, INBOX_ACCESS_BATCH);
        if next.is_empty() {
            break;
        }
        let readable = futures::future::try_join_all(
            next.iter()
                .map(|chat_id| may_open(app, caller, roots, chat_id)),
        )
        .await
        .map_err(|_| ApiError::unavailable("chat access could not be read"))?;
        decided.extend(next.into_iter().zip(readable));
    }
    Ok(decided
        .into_iter()
        .filter_map(|(chat_id, readable)| readable.then_some(chat_id))
        .collect())
}

/// Whether `caller` may open `chat_id` now, decided the way a request for the chat is: the chat
/// must belong to one of `roots` (a missing or deleted chat belongs to none) and the root chat or
/// task governing it must admit the caller under the caller's current grant.
async fn may_open(
    app: &AppState,
    caller: &Caller,
    roots: &[PathBuf],
    chat_id: &str,
) -> Result<bool, StatusCode> {
    for root in roots {
        let choice = match resource_guard::listed_chat(app, root, chat_id).await {
            Ok(choice) => choice,
            Err(StatusCode::FORBIDDEN) => continue,
            Err(status) => return Err(status),
        };
        let allowed = resource_guard::readers(&choice, root, std::slice::from_ref(caller)).await?;
        if allowed.first() == Some(&true) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the caller may write project knowledge, by the policy of the knowledge write route.
pub fn may_write_knowledge(mode: MultiUserMode, caller: &Caller) -> bool {
    let class = route_access_class(RouteMethod::Post, KNOWLEDGE_WRITE_ROUTE);
    class.is_some()
        && decide_route_access(mode, caller, Some(RouteMethod::Post), class, None)
            == RoleDecision::Allow
}

async fn save_knowledge(
    app: &AppState,
    identity: &RequestIdentity,
    chat_id: &str,
    actor: &Actor,
    command: &Value,
) -> Result<Snapshot, ApiError> {
    if !may_write_knowledge(identity.mode, &identity.caller) {
        return Err(ApiError::forbidden(
            "saving knowledge needs knowledge write permission",
        ));
    }
    if let Some(field) = command
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .find(|field| !matches!(field.as_str(), "type" | "request_id" | "decision_id"))
    {
        return Err(ApiError::bad_request(format!(
            "`{field}` is not a save_knowledge field"
        )));
    }
    let decision_id = command["decision_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| ApiError::bad_request("`decision_id` is required"))?;
    let snapshot = super::snapshot(app, chat_id, actor)
        .await
        .map_err(store_error)?;
    let decision = snapshot
        .decisions
        .iter()
        .find(|decision| decision.id == decision_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "decision not found in this chat"))?;
    save_decision(app.gcx.clone(), chat_id, decision)
        .await
        .map_err(store_error)?;
    Ok(snapshot)
}

#[derive(Debug, PartialEq)]
pub enum SavedDecision {
    Created(PathBuf),
    Existing(PathBuf),
}

impl SavedDecision {
    pub fn path(&self) -> &Path {
        match self {
            SavedDecision::Created(path) | SavedDecision::Existing(path) => path,
        }
    }
}

/// Durable key of the knowledge entry saved for one decision of one chat.
pub fn decision_key(chat_id: &str, decision_id: &str) -> String {
    format!("{DECISION_KEY_PREFIX}:{chat_id}:{decision_id}")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decision_entry(chat_id: &str, decision: &Decision, key: &str) -> (KnowledgeFrontmatter, String) {
    let body = refact_core::string_utils::redact_sensitive(decision.body.trim());
    let mut title: String = one_line(&body).chars().take(80).collect();
    if title.is_empty() {
        title = "Decision".to_owned();
    }
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let frontmatter = KnowledgeFrontmatter {
        title: Some(format!("Decision: {}", title.replace(['"', '\\'], "'"))),
        kind: Some("decision".to_owned()),
        status: Some("active".to_owned()),
        tags: vec!["decision".to_owned(), "collaboration".to_owned()],
        created: Some(today.clone()),
        updated: Some(today),
        created_at: Some(chrono::Utc::now().to_rfc3339()),
        source_chat_id: Some(chat_id.to_owned()),
        source_tool: Some("collaboration".to_owned()),
        source_id: Some(format!("decision:{}", decision.id)),
        signal_key: Some(key.to_owned()),
        occurrences: 1,
        ..Default::default()
    };
    let sources = if decision.sources.is_empty() {
        "none".to_owned()
    } else {
        decision
            .sources
            .iter()
            .map(|source| one_line(source))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let content = format!(
        "{body}\n\nDecision {} (scope: {}) accepted in chat {chat_id} on message {}.\nSources: {sources}",
        one_line(&decision.id),
        one_line(&decision.scope),
        one_line(&decision.message_id),
    );
    (frontmatter, content)
}

async fn knowledge_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let roots = crate::files_correction::get_project_dirs(gcx).await;
    let root = roots
        .first()
        .ok_or("conflict: no workspace folder is open to save knowledge in")?;
    Ok(root.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME))
}

async fn indexed_entry(gcx: &GlobalContext, key: &str) -> Option<PathBuf> {
    let path = gcx
        .knowledge_index
        .lock()
        .await
        .first_path_for_signal_key(key)
        .cloned()?;
    tokio::fs::try_exists(&path)
        .await
        .unwrap_or(false)
        .then_some(path)
}

/// The durable fallback while the in-memory index does not know the key (for example right after
/// a restart, before the index is rebuilt): the entry's own frontmatter.
async fn stored_entry(dir: &Path, key: &str) -> Result<Option<PathBuf>, String> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("unavailable: knowledge folder unreadable: {error}")),
    };
    let wanted = key.trim().to_lowercase();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| format!("unavailable: knowledge folder unreadable: {error}"))?
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md")
            || !entry.file_type().await.is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let (frontmatter, _) = KnowledgeFrontmatter::parse(&text);
        if frontmatter
            .signal_key
            .is_some_and(|stored| stored.trim().to_lowercase() == wanted)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Save an accepted decision as project knowledge exactly once. A retry, including one after a
/// restart, finds the entry by its durable key instead of writing another.
pub async fn save_decision(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    decision: &Decision,
) -> Result<SavedDecision, String> {
    if decision.status != DECISION_ACCEPTED {
        return Err("conflict: only an accepted decision can be saved as knowledge".to_owned());
    }
    if decision.body.trim().is_empty() {
        return Err("conflict: the decision has no text to save".to_owned());
    }
    let key = decision_key(chat_id, &decision.id);
    let dir = knowledge_dir(gcx.clone()).await?;
    crate::memories::with_memory_mutation_lock(async {
        if let Some(path) = indexed_entry(&gcx, &key).await {
            return Ok(SavedDecision::Existing(path));
        }
        if let Some(path) = stored_entry(&dir, &key).await? {
            return Ok(SavedDecision::Existing(path));
        }
        let (frontmatter, content) = decision_entry(chat_id, decision, &key);
        crate::memories::memories_add(gcx.clone(), &frontmatter, &content)
            .await
            .map(SavedDecision::Created)
            .map_err(|error| format!("unavailable: knowledge could not be saved: {error}"))
    })
    .await
}

async fn account_state(app: &AppState) -> Result<AccountState, String> {
    let store = crate::http::multiuser::account_store(app)
        .map_err(|_| "unavailable: the account store is unavailable".to_owned())?;
    tokio::task::spawn_blocking(move || store.state())
        .await
        .map_err(|_| "unavailable: the account store could not be read".to_owned())?
        .map_err(|_| "unavailable: the account store could not be read".to_owned())
}

fn account_caller(summary: &AccountSummary) -> Option<Caller> {
    Some(Caller::Account(Account {
        id: AccountId::new(summary.id().as_str())?,
        role: match summary.role() {
            refact_auth_core::AccountRole::Admin => AccountRole::Admin,
            refact_auth_core::AccountRole::User => AccountRole::User,
        },
    }))
}

fn is_admin(caller: &Caller) -> bool {
    matches!(caller, Caller::Account(account) if account.role == AccountRole::Admin)
}

/// Named accounts that can open `chat_id` now: the local owner while multi-user mode is off,
/// otherwise every current account whose role or grant opens the chat (admins and the owner
/// open every chat). Only `{id, name, kind}` is exposed, never roles or other accounts, and a
/// user who cannot open the chat gets an empty list. Revoked and deleted accounts drop out.
pub async fn members(app: &AppState, chat_id: &str, actor: &Actor) -> Result<Vec<Actor>, String> {
    let state = account_state(app).await?;
    if state.mode() == refact_auth_core::MultiUserMode::Off {
        return Ok(vec![local_owner()]);
    }
    let accounts: Vec<(Caller, Actor)> = state
        .accounts()
        .iter()
        .filter_map(|summary| {
            Some((
                account_caller(summary)?,
                Actor::user(summary.id().as_str(), summary.username().as_str()),
            ))
        })
        .collect();
    let mut listed = match single_root(app).await {
        Some(root) => audience(app, &root, chat_id, &accounts).await?,
        None => accounts
            .iter()
            .filter(|(caller, _)| is_admin(caller))
            .map(|(_, actor)| actor.clone())
            .collect(),
    };
    listed.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    if actor.is_user() && !listed.iter().any(|member| member.id == actor.id) {
        return Ok(Vec::new());
    }
    Ok(listed)
}

/// Chats `actor` may see now, for scoping mail, directory and inbox projections. `None` means
/// unrestricted: the local owner while multi-user mode is off, the host owner's account, and
/// agents (trusted under the host model). Every other account gets exactly the chats of this
/// project its role and current grant open; an unknown, deleted or revoked account gets none.
pub async fn visible_chats(
    app: &AppState,
    actor: &Actor,
) -> Result<Option<HashSet<String>>, String> {
    if actor.is_agent() {
        return Ok(None);
    }
    if !actor.is_user() {
        return Ok(Some(HashSet::new()));
    }
    let state = account_state(app).await?;
    if state.mode() == refact_auth_core::MultiUserMode::Off {
        return Ok((actor.id != LOCAL_OWNER_ID).then(HashSet::new));
    }
    if state
        .owner()
        .is_some_and(|owner| owner.as_str() == actor.id)
    {
        return Ok(None);
    }
    let Some(caller) = state
        .accounts()
        .iter()
        .find(|summary| summary.id().as_str() == actor.id)
        .and_then(account_caller)
    else {
        return Ok(Some(HashSet::new()));
    };
    let roots: Vec<PathBuf> = single_root(app).await.into_iter().collect();
    chats_for(app, &caller, &roots)
        .await
        .map(Some)
        .map_err(|_| "unavailable: chat access could not be read".to_owned())
}

/// File identity used to notice a replaced grant file without reading it: `None` while the
/// project has no grant file.
type Stamp = Option<(u64, u64, SystemTime)>;

/// Fails (and so disables caching) whenever the grant file's identity cannot be established:
/// an unreadable entry, a link or other non-regular file, or a missing modification time.
async fn grant_stamp(root: &Path) -> Result<Stamp, ()> {
    let metadata = match tokio::fs::symlink_metadata(root.join(".refact/access.json")).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if !metadata.file_type().is_file() {
        return Err(());
    }
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    let modified = metadata.modified().map_err(|_| ())?;
    Ok(Some((inode, metadata.len(), modified)))
}

/// What an access computation depended on, captured before it ran so that a change during the
/// computation invalidates it, like the event-bus admission does.
struct Sources {
    at: Instant,
    chat_revision: u64,
    task_events_seq: u64,
    trajectories: broadcast::Receiver<TrajectoryEvent>,
    /// `None` when any grant file could not be identified: never cached, never reused.
    grants: Option<Vec<Stamp>>,
}

impl Sources {
    async fn capture(app: &AppState, roots: &[PathBuf]) -> Self {
        let trajectories = app.chat.trajectory_events_tx.subscribe();
        let chat_revision = app.chat.sessions.access_revision();
        let task_events_seq = app.chat.task_events_seq.load(Ordering::Acquire);
        let mut grants = Some(Vec::with_capacity(roots.len()));
        for root in roots {
            match (grant_stamp(root).await, grants.as_mut()) {
                (Ok(stamp), Some(stamps)) => stamps.push(stamp),
                (Ok(_), None) => {}
                (Err(()), _) => grants = None,
            }
        }
        Self {
            at: Instant::now(),
            chat_revision,
            task_events_seq,
            trajectories,
            grants,
        }
    }

    fn cacheable(&self) -> bool {
        self.grants.is_some()
    }

    fn unchanged(&self, current: &Sources) -> bool {
        self.cacheable()
            && current.cacheable()
            && self.at.elapsed() < CACHE_TTL
            && self.chat_revision == current.chat_revision
            && self.task_events_seq == current.task_events_seq
            && self.trajectories.is_empty()
            && self.grants == current.grants
    }
}

struct Cache<T> {
    entries: Mutex<HashMap<String, (Sources, T)>>,
}

impl<T: Clone> Cache<T> {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str, current: &Sources) -> Option<T> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (sources, value) = entries.get(key)?;
        sources.unchanged(current).then(|| value.clone())
    }

    fn put(&self, key: String, sources: Sources, value: T) {
        if !sources.cacheable() {
            return;
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if entries.len() >= CACHE_ENTRIES {
            entries.retain(|_, (sources, _)| sources.at.elapsed() < CACHE_TTL);
            if entries.len() >= CACHE_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(key, (sources, value));
    }
}

static CHATS: LazyLock<Cache<HashSet<String>>> = LazyLock::new(Cache::new);
static AUDIENCES: LazyLock<Cache<Vec<Actor>>> = LazyLock::new(Cache::new);

fn roots_key(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|root| root.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\u{1}")
}

fn caller_key(caller: &Caller) -> String {
    match caller {
        Caller::Owner => "owner".to_owned(),
        Caller::Unauthenticated => "unauthenticated".to_owned(),
        Caller::Account(account) => format!("account:{:?}:{}", account.role, account.id.as_str()),
    }
}

/// Every chat of `roots` the caller can open now (all of them for the owner and admins).
async fn chats_for(
    app: &AppState,
    caller: &Caller,
    roots: &[PathBuf],
) -> Result<HashSet<String>, StatusCode> {
    if *caller == Caller::Unauthenticated || roots.is_empty() {
        return Ok(HashSet::new());
    }
    let key = format!("{}\u{0}{}", caller_key(caller), roots_key(roots));
    let sources = Sources::capture(app, roots).await;
    if let Some(chats) = CHATS.get(&key, &sources) {
        return Ok(chats);
    }
    let mut chats = HashSet::new();
    for root in roots {
        let access = resource_guard::access_for(app, caller, root).await?;
        chats.extend(access.chat_ids().map(str::to_owned));
    }
    CHATS.put(key, sources, chats.clone());
    Ok(chats)
}

fn accounts_digest(accounts: &[(Caller, Actor)]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (caller, actor) in accounts {
        caller_key(caller).hash(&mut hasher);
        actor.name.hash(&mut hasher);
    }
    hasher.finish()
}

/// Which accounts can open one chat of the project under `root` now, in account order.
async fn audience(
    app: &AppState,
    root: &Path,
    chat_id: &str,
    accounts: &[(Caller, Actor)],
) -> Result<Vec<Actor>, String> {
    let roots = [root.to_path_buf()];
    let key = format!(
        "{}\u{0}{chat_id}\u{0}{:x}",
        roots_key(&roots),
        accounts_digest(accounts)
    );
    let sources = Sources::capture(app, &roots).await;
    if let Some(members) = AUDIENCES.get(&key, &sources) {
        return Ok(members);
    }
    let choice = match resource_guard::project_chat(app, root, chat_id).await {
        Ok(choice) => choice,
        Err(StatusCode::FORBIDDEN) => {
            return Err(format!(
                "not_found: chat {chat_id} is not part of this project"
            ))
        }
        Err(_) => return Err("unavailable: chat access could not be read".to_owned()),
    };
    let callers: Vec<Caller> = accounts.iter().map(|(caller, _)| caller.clone()).collect();
    let allowed = resource_guard::readers(&choice, root, &callers)
        .await
        .map_err(|_| "unavailable: chat access could not be read".to_owned())?;
    let members: Vec<Actor> = accounts
        .iter()
        .zip(allowed)
        .filter(|(_, allowed)| *allowed)
        .map(|((_, actor), _)| actor.clone())
        .collect();
    AUDIENCES.put(key, sources, members.clone());
    Ok(members)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::time::UNIX_EPOCH;

    use refact_auth_core::{AccountStore, InviteAccess, InviteExpiry, InviteRole, ProjectId};
    use refact_runtime_api::resource_access::Grant;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::chat::collaboration::types::InboxItem;
    use crate::event_bus_core::grant_store::GrantStore;
    use crate::event_bus_core::project_access::ProjectAccess;

    const PASSWORD: &str = "temporary fixture passphrase";

    struct Fixture {
        _temp: TempDir,
        app: AppState,
        root: PathBuf,
        accounts: Arc<AccountStore>,
        project: ProjectId,
    }

    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let project_dir = temp.path().join("project");
            fs::create_dir(&project_dir).unwrap();
            let root = dunce::canonicalize(project_dir).unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                temp.path().join("cache"),
                temp.path().join("config"),
            )
            .await;
            gcx.documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .push(root.clone());
            let app = AppState::from_gcx(gcx).await;
            let accounts = crate::http::multiuser::account_store(&app).unwrap();
            Self {
                _temp: temp,
                app,
                root,
                accounts,
                project: ProjectId::parse("collaboration-test").unwrap(),
            }
        }

        fn grants(&self) -> GrantStore {
            GrantStore::new(&self.root).unwrap()
        }

        fn identity(&self, host_owner: bool, token: Option<&str>) -> RequestIdentity {
            RequestIdentity::for_test(
                self.accounts.clone(),
                self.root.clone(),
                self.project.clone(),
                host_owner,
                token,
            )
        }

        /// Multi-user mode on: Alice owns the engine, Bob and Carol are invited members.
        async fn accounts_on(&self) -> (RequestIdentity, RequestIdentity, RequestIdentity) {
            let accounts = self.accounts.clone();
            let project = self.project.clone();
            let root = self.root.clone();
            let (bob, carol) = tokio::task::spawn_blocking(move || {
                accounts.bootstrap_first_admin("Alice", PASSWORD).unwrap();
                let grants = GrantStore::new(&root).unwrap();
                let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
                let mut tokens = Vec::new();
                for name in ["Bob", "Carol"] {
                    let role = InviteRole::User(InviteAccess::Selected {
                        keys: BTreeSet::new(),
                    });
                    let invite = accounts
                        .issue_invite(&project, role, 1, InviteExpiry::OneDay, now)
                        .unwrap();
                    let accepted = ProjectAccess::new(&accounts, &project, &grants)
                        .accept_invite(invite.code().as_str(), name, PASSWORD, now)
                        .unwrap();
                    tokens.push(accepted.session().token().as_str().to_owned());
                }
                (tokens[0].clone(), tokens[1].clone())
            })
            .await
            .unwrap();
            (
                self.identity(true, None),
                self.identity(false, Some(&bob)),
                self.identity(false, Some(&carol)),
            )
        }

        fn save(&self, id: &str, owner: Option<&str>) {
            self.save_in(".refact/trajectories", id, owner, None);
        }

        /// Saves chat `id` in `dir` of the project. Its `root` chat, or the task whose
        /// trajectories hold it, governs access to it.
        fn save_in(&self, dir: &str, id: &str, owner: Option<&str>, root: Option<&str>) {
            let dir = self.root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            let mut data = json!({"id":id, "title":format!("Title {id}"), "created_by":owner,
                "model":"test", "mode":"agent", "tool_use":"agent", "messages":[],
                "created_at":"2025-01-01T00:00:00Z", "updated_at":"2025-01-01T00:00:00Z"});
            if let Some(root) = root {
                data["root_chat_id"] = json!(root);
            }
            fs::write(
                dir.join(format!("{id}.json")),
                serde_json::to_vec(&data).unwrap(),
            )
            .unwrap();
        }

        /// Delivers `items` to the inbox of `account`, oldest first.
        async fn deliver(&self, account: &str, items: &[InboxItem]) {
            for item in items {
                crate::chat::collaboration::store::deliver(&self.app, account, item.clone())
                    .await
                    .unwrap();
            }
        }

        /// Ids of the items the inbox route returns to `identity`, in order.
        async fn inbox(&self, identity: &RequestIdentity) -> Vec<String> {
            read_inbox(&self.app, Some(Extension(identity.clone())))
                .await
                .unwrap()
                .items
                .into_iter()
                .map(|item| item.id)
                .collect()
        }
    }

    fn account_id(identity: &RequestIdentity) -> String {
        actor_for(identity).unwrap().id
    }

    fn selected(keys: &[String]) -> Grant {
        Grant::Selected {
            keys: keys.iter().map(|key| key.parse().unwrap()).collect(),
        }
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn item(id: &str, chat_id: &str, kind: &str) -> InboxItem {
        InboxItem {
            id: id.into(),
            chat_id: chat_id.into(),
            message_id: "m1".into(),
            kind: kind.into(),
            title: format!("In {chat_id}"),
            ..Default::default()
        }
    }

    #[test]
    fn commands_need_a_known_type_a_request_id_and_no_identity_claims() {
        let ok =
            parse_command(br#"{"type":"reply","request_id":"r1","message_id":"m","body":"hi"}"#)
                .unwrap();
        assert_eq!(ok["body"], "hi");
        for kind in commands::ALL.iter().chain([&SAVE_KNOWLEDGE]) {
            let body = json!({"type":kind, "request_id":"r"}).to_string();
            assert!(parse_command(body.as_bytes()).is_ok(), "{kind}");
        }
        let long = "x".repeat(MAX_REQUEST_ID_CHARS + 1);
        for (body, status) in [
            ("not json".to_owned(), StatusCode::BAD_REQUEST),
            ("[]".to_owned(), StatusCode::BAD_REQUEST),
            (
                json!({"request_id":"r"}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"type":7, "request_id":"r"}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"type":"edit_message", "request_id":"r"}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (json!({"type":"reply"}).to_string(), StatusCode::BAD_REQUEST),
            (
                json!({"type":"reply", "request_id":"  "}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"type":"reply", "request_id":"a\nb"}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"type":"reply", "request_id":long}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"type":"reply", "request_id":5}).to_string(),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(
                parse_command(body.as_bytes()).unwrap_err().status,
                status,
                "{body}"
            );
        }
        for claim in ACTOR_CLAIMS {
            let mut body = json!({"type":"reply", "request_id":"r", "message_id":"m", "body":"x"});
            body[claim] = json!({"id":"someone-else", "name":"Mallory", "kind":"user"});
            let error = parse_command(body.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{claim}");
            assert!(error.message.contains(claim), "{claim}");
        }
        let huge = json!({"type":"reply", "request_id":"r", "body":"x".repeat(MAX_BODY_BYTES)});
        assert_eq!(
            parse_command(huge.to_string().as_bytes())
                .unwrap_err()
                .status,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn store_errors_map_to_statuses_by_prefix() {
        for (error, status, message) in [
            ("forbidden: not yours", StatusCode::FORBIDDEN, "not yours"),
            ("not_found: no thread", StatusCode::NOT_FOUND, "no thread"),
            (
                "conflict: anchor changed",
                StatusCode::CONFLICT,
                "anchor changed",
            ),
            (
                "unavailable: store busy",
                StatusCode::SERVICE_UNAVAILABLE,
                "store busy",
            ),
            ("conflict:", StatusCode::CONFLICT, "conflict"),
            ("body is empty", StatusCode::BAD_REQUEST, "body is empty"),
            (
                "Forbidden: case matters",
                StatusCode::BAD_REQUEST,
                "Forbidden: case matters",
            ),
        ] {
            assert_eq!(
                store_error(error.to_owned()),
                ApiError::new(status, message),
                "{error}"
            );
        }
        let response = ApiError::forbidden("no").into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn anchor_errors_keep_their_status_and_code_on_the_wire() {
        use crate::chat::collaboration::history::{
            AnchorError, ANCHOR_UNAVAILABLE_CODE, INVALID_ANCHOR_CODE, STALE_ANCHOR_CODE,
        };
        for (error, status, code) in [
            (
                AnchorError::Stale("The message was edited".into()),
                StatusCode::CONFLICT,
                STALE_ANCHOR_CODE,
            ),
            (
                AnchorError::Invalid("A notice cannot start a discussion".into()),
                StatusCode::BAD_REQUEST,
                INVALID_ANCHOR_CODE,
            ),
            (
                AnchorError::Unavailable("The message is still streaming".into()),
                StatusCode::SERVICE_UNAVAILABLE,
                ANCHOR_UNAVAILABLE_CODE,
            ),
        ] {
            let message = error.message().to_owned();
            let mapped = store_error(String::from(error));
            assert_eq!(
                mapped,
                ApiError {
                    status,
                    message: message.clone(),
                    code: Some(code),
                }
            );
            let response = mapped.into_response();
            assert_eq!(response.status(), status);
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"error": message, "code": code})
            );
        }
        // Text that merely mentions a code is not an anchor error.
        assert_eq!(store_error("see stale_anchor docs".to_owned()).code, None);
    }

    #[test]
    fn only_owners_and_admins_may_write_knowledge() {
        let account = |role| {
            Caller::Account(Account {
                id: AccountId::new("acct").unwrap(),
                role,
            })
        };
        assert!(may_write_knowledge(MultiUserMode::Off, &Caller::Owner));
        assert!(may_write_knowledge(MultiUserMode::On, &Caller::Owner));
        assert!(may_write_knowledge(
            MultiUserMode::On,
            &account(AccountRole::Admin)
        ));
        assert!(!may_write_knowledge(
            MultiUserMode::On,
            &account(AccountRole::User)
        ));
        assert!(!may_write_knowledge(
            MultiUserMode::On,
            &Caller::Unauthenticated
        ));
    }

    #[tokio::test]
    async fn local_owner_is_the_stable_actor_and_sole_member_without_multi_user_mode() {
        let f = Fixture::new().await;
        f.save("solo", None);
        let identity = f.identity(true, None);
        assert_eq!(identity.mode, MultiUserMode::Off);
        let actor = actor_for(&identity).unwrap();
        assert_eq!(
            (actor.id.as_str(), actor.kind.as_str()),
            (LOCAL_OWNER_ID, "user")
        );
        assert_eq!(actor, local_owner());
        assert_eq!(
            admit(&f.app, &identity, "solo", true).await,
            Ok(actor.clone())
        );
        assert_eq!(
            admit(&f.app, &identity, "elsewhere", false)
                .await
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            admit(&f.app, &identity, "../solo", false)
                .await
                .unwrap_err()
                .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            members(&f.app, "solo", &actor).await.unwrap(),
            vec![actor.clone()]
        );
        assert_eq!(visible_chats(&f.app, &actor).await.unwrap(), None);
        let stranger = Actor::user("someone", "Someone");
        assert_eq!(
            visible_chats(&f.app, &stranger).await.unwrap(),
            Some(HashSet::new())
        );
        assert_eq!(
            chats_for(&f.app, &identity.caller, &[f.root.clone()])
                .await
                .unwrap(),
            set(&["solo"])
        );
    }

    #[tokio::test]
    async fn members_are_current_named_readers_and_revocation_removes_them() {
        let f = Fixture::new().await;
        let (alice, bob, carol) = f.accounts_on().await;
        let (alice_id, bob_id, carol_id) =
            (account_id(&alice), account_id(&bob), account_id(&carol));
        f.save("shared", Some(&alice_id));
        f.save("private", Some(&alice_id));
        f.save("bobs", Some(&bob_id));
        let bob_account = AccountId::new(&bob_id).unwrap();
        f.grants()
            .replace(&bob_account, Some(selected(&["chat:shared".to_owned()])))
            .unwrap();
        let alice_actor = actor_for(&alice).unwrap();
        let bob_actor = actor_for(&bob).unwrap();
        assert_eq!(
            (alice_actor.name.as_str(), bob_actor.name.as_str()),
            ("Alice", "Bob")
        );

        let names = |members: Vec<Actor>| members.into_iter().map(|m| m.name).collect::<Vec<_>>();
        assert_eq!(
            names(members(&f.app, "shared", &alice_actor).await.unwrap()),
            ["Alice", "Bob"]
        );
        assert_eq!(
            names(members(&f.app, "shared", &bob_actor).await.unwrap()),
            ["Alice", "Bob"]
        );
        assert_eq!(
            names(members(&f.app, "bobs", &bob_actor).await.unwrap()),
            ["Alice", "Bob"]
        );
        assert_eq!(
            names(members(&f.app, "private", &alice_actor).await.unwrap()),
            ["Alice"]
        );
        // A member never learns who reads a chat they cannot open.
        assert!(members(&f.app, "private", &bob_actor)
            .await
            .unwrap()
            .is_empty());
        let agent = Actor::agent("agent-1", "fern-27");
        assert_eq!(
            names(members(&f.app, "private", &agent).await.unwrap()),
            ["Alice"]
        );
        let listed = members(&f.app, "shared", &alice_actor).await.unwrap();
        assert!(listed.iter().all(|m| m.kind == "user" && m.id != carol_id));
        assert_eq!(
            serde_json::to_value(&listed[1]).unwrap(),
            json!({"id": bob_id, "name": "Bob", "kind": "user"})
        );
        assert!(members(&f.app, "missing", &alice_actor)
            .await
            .unwrap_err()
            .starts_with("not_found:"));

        assert_eq!(
            admit(&f.app, &bob, "shared", true).await,
            Ok(bob_actor.clone())
        );
        assert_eq!(
            admit(&f.app, &bob, "private", true)
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            admit(&f.app, &bob, "missing", true)
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            admit(&f.app, &alice, "private", true).await,
            Ok(alice_actor.clone())
        );
        assert_eq!(
            admit(&f.app, &alice, "missing", false)
                .await
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );

        f.grants()
            .replace(&bob_account, Some(selected(&[])))
            .unwrap();
        assert_eq!(
            names(members(&f.app, "shared", &alice_actor).await.unwrap()),
            ["Alice"]
        );
        assert!(members(&f.app, "shared", &bob_actor)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            admit(&f.app, &bob, "shared", true)
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn visible_chats_follow_current_grants_and_trust_only_owner_and_agents() {
        let f = Fixture::new().await;
        let (alice, bob, carol) = f.accounts_on().await;
        let (alice_id, bob_id) = (account_id(&alice), account_id(&bob));
        f.save("shared", Some(&alice_id));
        f.save("private", Some(&alice_id));
        f.save("bobs", Some(&bob_id));
        let bob_account = AccountId::new(&bob_id).unwrap();
        f.grants()
            .replace(&bob_account, Some(selected(&["chat:shared".to_owned()])))
            .unwrap();
        let bob_actor = actor_for(&bob).unwrap();
        assert_eq!(
            visible_chats(&f.app, &actor_for(&alice).unwrap())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            visible_chats(&f.app, &Actor::agent("agent-1", "fern"))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            visible_chats(&f.app, &bob_actor).await.unwrap(),
            Some(set(&["shared", "bobs"]))
        );
        assert_eq!(
            visible_chats(&f.app, &actor_for(&carol).unwrap())
                .await
                .unwrap(),
            Some(HashSet::new())
        );
        for stranger in [
            Actor::user("ffffffffffffffffffffffffffffffff", "Gone"),
            Actor::user(LOCAL_OWNER_ID, "owner"),
            Actor {
                id: bob_id.clone(),
                name: "Bob".into(),
                kind: "robot".into(),
            },
        ] {
            assert_eq!(
                visible_chats(&f.app, &stranger).await.unwrap(),
                Some(HashSet::new())
            );
        }
        assert_eq!(
            chats_for(&f.app, &alice.caller, &[f.root.clone()])
                .await
                .unwrap(),
            set(&["shared", "private", "bobs"])
        );
        f.grants()
            .replace(&bob_account, Some(selected(&[])))
            .unwrap();
        assert_eq!(
            visible_chats(&f.app, &bob_actor).await.unwrap(),
            Some(set(&["bobs"]))
        );
        f.grants().replace(&bob_account, None).unwrap();
        assert_eq!(
            chats_for(&f.app, &bob.caller, &[f.root.clone()])
                .await
                .unwrap(),
            set(&["bobs"])
        );
    }

    #[tokio::test]
    async fn inbox_uses_the_busy_live_owner_even_for_an_archived_child() {
        use crate::chat::types::{ChatOwnerId, ChatSession};
        use tokio::sync::Mutex;

        let f = Fixture::new().await;
        let (_, bob, carol) = f.accounts_on().await;
        let bob_id = account_id(&bob);
        f.save("parent", Some(&bob_id));
        f.save_in(".refact/trajectories", "child", None, Some("parent"));
        f.deliver(&bob_id, &[item("mention", "child", "mention")])
            .await;
        let owner = || {
            let mut session = ChatSession::new("parent".into());
            session.work_project_root = Some(f.root.clone());
            session.thread.created_by = ChatOwnerId::parse(&bob_id);
            Arc::new(Mutex::new(session))
        };
        let live = owner();
        let sessions = &f.app.chat.sessions;
        sessions.write().await.insert("parent".into(), live.clone());
        let held = live.lock().await;
        let read = || tokio::time::timeout(Duration::from_secs(3), f.inbox(&bob));
        assert_eq!(
            read().await.expect("busy parent blocked inbox"),
            ["mention"]
        );
        drop(held);

        let replacement = owner();
        let mut held = replacement.lock().await;
        held.thread.created_by = ChatOwnerId::parse(&account_id(&carol));
        sessions
            .write()
            .await
            .insert("parent".into(), replacement.clone());
        assert!(read()
            .await
            .expect("unpublished owner blocked inbox")
            .is_empty());
        drop(held);
        assert!(f.inbox(&bob).await.is_empty());
    }

    #[tokio::test]
    async fn the_inbox_checks_only_the_chats_of_its_rows_never_the_whole_project() {
        let f = Fixture::new().await;
        let (alice, bob, carol) = f.accounts_on().await;
        let (alice_id, bob_id) = (account_id(&alice), account_id(&bob));
        f.save("shared", Some(&alice_id));
        f.save("bobs", Some(&bob_id));
        for n in 0..20 {
            f.save(&format!("unrelated-{n}"), Some(&alice_id));
        }
        f.grants()
            .replace(
                &AccountId::new(&bob_id).unwrap(),
                Some(selected(&["chat:shared".to_owned()])),
            )
            .unwrap();
        // A part of the project no inbox row points at is unreadable, so the access inventory of
        // the whole project, which every inbox read once built (too slowly on a large project,
        // even for an empty inbox), cannot be built at all.
        fs::write(f.root.join(".refact/tasks"), "not a directory").unwrap();
        assert_eq!(
            resource_guard::access_for(&f.app, &bob.caller, &f.root)
                .await
                .unwrap_err(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let store = crate::chat::collaboration::store::store_file(&f.app).await;
        for identity in [&alice, &bob, &carol] {
            assert!(f.inbox(identity).await.is_empty());
        }
        assert!(
            !store.exists(),
            "reading an empty inbox never creates the store"
        );

        f.deliver(
            &bob_id,
            &[item("b1", "bobs", "mention"), item("s1", "shared", "reply")],
        )
        .await;
        f.deliver(&alice_id, &[item("a1", "shared", "mention")])
            .await;
        assert_eq!(f.inbox(&bob).await, ["s1", "b1"]);
        assert_eq!(f.inbox(&alice).await, ["a1"]);
        assert!(f.inbox(&carol).await.is_empty());
    }

    #[tokio::test]
    async fn the_inbox_follows_current_access_to_each_chat_its_root_and_its_task() {
        let f = Fixture::new().await;
        let (alice, bob, carol) = f.accounts_on().await;
        let (alice_id, bob_id, carol_id) =
            (account_id(&alice), account_id(&bob), account_id(&carol));
        f.save("shared", Some(&alice_id));
        f.save("private", Some(&alice_id));
        f.save("bobs", Some(&bob_id));
        // Bob's thread of Alice's chat and his chat in a task: the root chat and the task decide
        // who reads them, not their author.
        f.save_in(
            ".refact/trajectories",
            "aside",
            Some(&bob_id),
            Some("shared"),
        );
        let task = crate::tasks::storage::create_task(f.app.gcx.clone(), "Project task")
            .await
            .unwrap();
        let planner = format!(".refact/tasks/{}/trajectories/planner", task.id);
        f.save_in(&planner, "planning", Some(&bob_id), None);
        f.deliver(
            &bob_id,
            &[
                item("s1", "shared", "reply"),
                item("p1", "private", "mention"),
                item("b1", "bobs", "approval"),
                item("a1", "aside", "mention"),
                item("t1", "planning", "mention"),
                item("g1", "gone", "mention"),
                item("s2", "shared", "mention"),
            ],
        )
        .await;
        f.deliver(
            &alice_id,
            &[
                item("x1", "private", "mention"),
                item("x2", "gone", "reply"),
            ],
        )
        .await;
        f.deliver(&carol_id, &[item("c1", "shared", "mention")])
            .await;
        let bob_account = AccountId::new(&bob_id).unwrap();
        f.grants()
            .replace(&bob_account, Some(selected(&["chat:shared".to_owned()])))
            .unwrap();

        // Unread approvals first, then the rest newest first; a chat that is gone shows nothing.
        assert_eq!(f.inbox(&bob).await, ["b1", "s2", "a1", "s1"]);
        assert_eq!(f.inbox(&alice).await, ["x1"]);
        assert!(f.inbox(&carol).await.is_empty());
        let both = ["chat:shared".to_owned(), format!("task:{}", task.id)];
        f.grants()
            .replace(&bob_account, Some(selected(&both)))
            .unwrap();
        assert_eq!(f.inbox(&bob).await, ["b1", "s2", "t1", "a1", "s1"]);

        // A revocation applies to the very next read: Bob keeps only the chat he owns.
        f.grants()
            .replace(&bob_account, Some(selected(&[])))
            .unwrap();
        assert_eq!(f.inbox(&bob).await, ["b1"]);
        fs::remove_file(f.root.join(".refact/trajectories/bobs.json")).unwrap();
        assert!(f.inbox(&bob).await.is_empty(), "a deleted chat drops out");
        f.grants()
            .replace(&bob_account, Some(selected(&both)))
            .unwrap();
        assert_eq!(f.inbox(&bob).await, ["s2", "t1", "a1", "s1"]);

        // Access that cannot be read fails the read closed instead of showing anything.
        fs::write(f.root.join(".refact/access.json"), "not json").unwrap();
        let refused = read_inbox(&f.app, Some(Extension(bob.clone())))
            .await
            .unwrap_err();
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(f.inbox(&alice).await, ["x1"], "the owner needs no grant");
    }

    #[tokio::test]
    async fn unidentifiable_grant_files_disable_access_caching() {
        let f = Fixture::new().await;
        let roots = [f.root.clone()];
        assert_eq!(grant_stamp(&f.root).await, Ok(None));
        let cache = Cache::new();
        let fresh = Sources::capture(&f.app, &roots).await;
        assert!(fresh.cacheable());
        cache.put("key".to_owned(), fresh, 1);
        assert_eq!(
            cache.get("key", &Sources::capture(&f.app, &roots).await),
            Some(1)
        );

        let grants = f.root.join(".refact/access.json");
        fs::create_dir_all(grants.parent().unwrap()).unwrap();
        fs::write(&grants, b"{}").unwrap();
        let stamp = grant_stamp(&f.root).await.unwrap();
        assert!(stamp.is_some());
        // A replaced grant file is a different source.
        assert_eq!(
            cache.get("key", &Sources::capture(&f.app, &roots).await),
            None
        );

        fs::remove_file(&grants).unwrap();
        fs::create_dir(&grants).unwrap();
        assert_eq!(grant_stamp(&f.root).await, Err(()));
        let broken = Sources::capture(&f.app, &roots).await;
        assert!(!broken.cacheable());
        cache.put("broken".to_owned(), broken, 2);
        assert_eq!(
            cache.get("broken", &Sources::capture(&f.app, &roots).await),
            None
        );
        #[cfg(unix)]
        {
            fs::remove_dir(&grants).unwrap();
            std::os::unix::fs::symlink(f.root.join("elsewhere.json"), &grants).unwrap();
            assert_eq!(grant_stamp(&f.root).await, Err(()));
        }
    }

    #[tokio::test]
    async fn accepted_decisions_are_saved_once_even_after_the_index_is_lost() {
        let f = Fixture::new().await;
        let mut decision = Decision {
            id: "dec-1".into(),
            message_id: "msg-1".into(),
            body: "Evaluate checkpoint fern-27\nwith the new tokenizer".into(),
            author: Actor::user("acct", "Alice"),
            sources: vec!["reply-1".into(), "reply-2".into()],
            scope: "project".into(),
            status: "proposed".into(),
            created_at_ms: 1,
            ..Default::default()
        };
        let gcx = f.app.gcx.clone();
        assert!(save_decision(gcx.clone(), "chat-1", &decision)
            .await
            .unwrap_err()
            .starts_with("conflict:"));
        let dir = knowledge_dir(gcx.clone()).await.unwrap();
        assert!(!dir.exists());
        decision.status = DECISION_ACCEPTED.into();
        let first = save_decision(gcx.clone(), "chat-1", &decision)
            .await
            .unwrap();
        let SavedDecision::Created(path) = &first else {
            panic!("expected a new entry, got {first:?}");
        };
        let again = save_decision(gcx.clone(), "chat-1", &decision)
            .await
            .unwrap();
        assert_eq!(again, SavedDecision::Existing(path.clone()));
        *gcx.knowledge_index.lock().await = Default::default();
        let after_restart = save_decision(gcx.clone(), "chat-1", &decision)
            .await
            .unwrap();
        assert_eq!(after_restart, SavedDecision::Existing(path.clone()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let text = fs::read_to_string(path).unwrap();
        let (frontmatter, _) = KnowledgeFrontmatter::parse(&text);
        assert_eq!(
            frontmatter.signal_key.as_deref(),
            Some(decision_key("chat-1", "dec-1").as_str())
        );
        assert_eq!(frontmatter.source_chat_id.as_deref(), Some("chat-1"));
        assert_eq!(frontmatter.kind.as_deref(), Some("decision"));
        assert_eq!(
            frontmatter.title.as_deref(),
            Some("Decision: Evaluate checkpoint fern-27 with the new tokenizer")
        );
        assert!(text.contains("Evaluate checkpoint fern-27\nwith the new tokenizer"));
        assert!(text
            .contains("Decision dec-1 (scope: project) accepted in chat chat-1 on message msg-1."));
        assert!(text.contains("Sources: reply-1, reply-2"));

        let other = save_decision(gcx.clone(), "chat-2", &decision)
            .await
            .unwrap();
        assert!(matches!(other, SavedDecision::Created(ref p) if p != path));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }
}
