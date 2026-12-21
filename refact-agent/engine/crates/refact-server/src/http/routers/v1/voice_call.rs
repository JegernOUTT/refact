mod codex;
mod context;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{Extension, Json, Router};
use hyper::Body;
use parking_lot::Mutex;
use refact_chat_api::versioned_settings::SettingsRevision;
use refact_core::chat_types::{is_never_model_visible, ChatContent, ChatMessage};
use refact_lsp::http::multiuser::RequestIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::chat::delivery::{accepts_voice, deliver_voice_transcript, voice_question};
use crate::chat::types::{ChatSession, DeliveryOutcome, SessionState, CLIENT_MESSAGE_ID_EXTRA_KEY};

const CHANGED: &str = "This voice chat is no longer available. Reopen the chat to try again.";
const MAX_REPLY: usize = 4000;
const MAX_CALLS: usize = 4;
/// A reply code: the engine speaks this chat's automation counts, nothing else.
const AUTOMATION_STATUS: &str = "automation_status";
/// A reply code: the engine speaks the question this chat is waiting on, by its tool call id.
const QUESTION: &str = "question:";
/// A reply code: the question a spoken answer was meant for is no longer open.
const QUESTION_CLOSED: &str = "question_closed";
const ANSWER_IN_REFACT: &str = "Refact is waiting for the caller to answer a question in the \
    Refact window. Ask them to answer it there; voice cannot pass it on.";
const VOICE: &str = "openai_codex/voice";
/// Longest wait for an answered turn to end before its spoken reply is refused.
const TURN_END: Duration = Duration::from_secs(30);

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/voice/call/subscribe", post(subscribe))
        .route("/voice/call/reply", post(reply))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(Extension(Calls::default()))
        .layer(Extension(Arc::new(context::Captions::default())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    chat_id: String,
    settings_revision: SettingsRevision,
    sdp: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponseBody {
    session: Uuid,
    id: String,
    text: String,
    client_message_id: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Event {
    Answer {
        sdp: String,
    },
    Transcript {
        role: String,
        text: String,
        done: bool,
    },
    Task {
        id: String,
        text: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        answer: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        question: Option<Asked>,
    },
    Error {
        message: String,
    },
    Closed,
    Ping,
}

struct Reply {
    id: String,
    text: String,
}

/// A question voice asked the caller; the next spoken request answers exactly this instance.
#[derive(Serialize, Debug, Clone, PartialEq)]
struct Asked {
    tool_call_id: String,
    asked_at_ms: u64,
}

struct Pending {
    id: String,
    text: String,
    first_index: usize,
    question: Option<Asked>,
}

struct Call {
    chat_id: String,
    revision: SettingsRevision,
    identity: RequestIdentity,
    chat: Arc<AsyncMutex<ChatSession>>,
    replies: mpsc::Sender<Reply>,
    pending: Mutex<Option<Pending>>,
    started_ms: u64,
    offer: Mutex<Option<Asked>>,
    /// The question voice last read out in this call, which voice may repeat.
    asked: Mutex<Option<Asked>>,
    /// Once the caller keeps a reply private, later questions stay in Refact too.
    private: AtomicBool,
    captions: Arc<context::Captions>,
}

type Calls = Arc<Mutex<HashMap<Uuid, Arc<Call>>>>;

struct Lease(Calls, Uuid);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

fn authorize(
    app: &AppState,
    headers: &HeaderMap,
    identity: &RequestIdentity,
) -> Result<(), StatusCode> {
    crate::daemon_auth::authorize(app, headers).map_err(|_| StatusCode::UNAUTHORIZED)?;
    if !identity.is_host_owner() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

impl Call {
    async fn current(&self, app: &AppState) -> bool {
        self.identity.revalidate().await && self.still_bound(app).await
    }

    async fn still_bound(&self, app: &AppState) -> bool {
        if app.gcx.shutdown_flag.load(Ordering::Relaxed) {
            return false;
        }
        let chat = self.chat.lock().await;
        app.chat
            .sessions
            .is_committed_owner(&self.chat_id, &self.chat)
            && accepts_voice(&chat, self.revision, self.identity.account())
    }

    async fn publish(&self, app: &AppState, event: &mut Event) -> Result<(), &'static str> {
        match event {
            Event::Transcript {
                role,
                text,
                done: true,
            } if !text.trim().is_empty() => {
                if !self.current(app).await {
                    return Err(CHANGED);
                }
                let saved = deliver_voice_transcript(
                    app.clone(),
                    self.chat.clone(),
                    &self.chat_id,
                    self.revision,
                    self.identity.account().cloned(),
                    role,
                    text.clone(),
                )
                .await;
                if !matches!(
                    saved,
                    Ok(DeliveryOutcome::Delivered | DeliveryOutcome::Queued)
                ) {
                    return Err(
                        "Could not save the voice transcript. Check the chat before retrying.",
                    );
                }
                self.captions.record(&self.chat_id, role, text);
            }
            Event::Task {
                id,
                text,
                answer,
                question,
            } => {
                if !self.current(app).await {
                    return Err(CHANGED);
                }
                let first_index = self.chat.lock().await.messages.len();
                let mut pending = self.pending.lock();
                if pending.is_some() {
                    return Err("Unexpected concurrent voice request.");
                }
                // A reply stays bound to the question voice asked, even once that question closed.
                let offer = self.offer.lock().take().filter(|_| *answer);
                question.clone_from(&offer);
                *pending = Some(Pending {
                    id: id.clone(),
                    text: text.clone(),
                    first_index,
                    question: offer,
                });
            }
            Event::Transcript {
                ..
            } if !self.still_bound(app).await => return Err(CHANGED),
            Event::Answer {
                ..
            }
            | Event::Ping
                if !self.current(app).await =>
            {
                return Err(CHANGED)
            }
            _ => {}
        }
        Ok(())
    }
}

fn matches_answer(chat: &ChatSession, task: &Pending, client: &str, text: &str) -> bool {
    if !chat.turn_finished()
        || !matches!(
            chat.runtime.state,
            SessionState::Idle | SessionState::Completed
        )
        || chat.draft_message.is_some()
        || chat.has_pending_tool_result_window()
        || chat.runtime.interruption.is_some()
        || !chat.runtime.python_approvals.is_empty()
    {
        return false;
    }
    let Some(messages) = chat.messages.get(task.first_index..) else {
        return false;
    };
    let mut turn = messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role.as_str(), "assistant" | "user"));
    let Some(answer) = turn.next() else {
        return false;
    };
    let ChatContent::SimpleText(content) = &answer.content else {
        return false;
    };
    if answer.role != "assistant"
        || is_never_model_visible(answer)
        || answer.summarized_range.is_some()
        || answer
            .tool_calls
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        || !matches!(
            answer.finish_reason.as_deref(),
            Some("stop" | "end_turn" | "completed")
        )
        || !content.chars().take(MAX_REPLY).eq(text.chars())
    {
        return false;
    }
    started_by(turn, task, client)
}

/// Whether the question the chat waits on came from the turn this voice request started.
fn asked_in_turn(chat: &ChatSession, task: &Pending, client: &str, tool_call_id: &str) -> bool {
    let Some(messages) = chat.messages.get(task.first_index..) else {
        return false;
    };
    let mut turn = messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role.as_str(), "assistant" | "user"));
    turn.next().is_some_and(|ask| {
        ask.role == "assistant"
            && ask
                .tool_calls
                .iter()
                .flatten()
                .any(|call| call.id == tool_call_id)
    }) && started_by(turn, task, client)
}

/// Whether a turn, read back from its end, was started by this voice request's own message with
/// nothing but tool calls since.
fn started_by<'a>(
    mut turn: impl Iterator<Item = &'a ChatMessage>,
    task: &Pending,
    client: &str,
) -> bool {
    turn.find(|m| m.role == "user" || m.tool_calls.as_ref().is_none_or(Vec::is_empty))
        .is_some_and(|message| {
            let content = message.content.content_text_only();
            message.role == "user"
                && message
                    .extra
                    .get(CLIENT_MESSAGE_ID_EXTRA_KEY)
                    .and_then(|v| v.as_str())
                    == Some(client)
                && match &task.question {
                    None => content == task.text,
                    Some(offer) => {
                        context::answers_question(&content, &offer.tool_call_id, &task.text)
                    }
                }
        })
}

/// Counts read from one chat at reply time. Workflow labels, control values and
/// watch names stay in Refact; only numbers and on/off reach the voice session.
fn automation_status(progress: Option<Value>, feeds: &Value, desktop: bool) -> String {
    let workflow = match progress {
        None => "no workflow running".to_owned(),
        Some(progress) => match (progress["done"].as_u64(), progress["total"].as_u64()) {
            (Some(done), Some(total)) => format!("workflow {done} of {total} done"),
            (Some(done), None) => format!("workflow {done} done, total unknown"),
            (None, _) => "workflow running, progress unknown".to_owned(),
        },
    };
    let (mut running, mut paused) = (0usize, 0usize);
    for feed in feeds.as_array().into_iter().flatten() {
        if feed["chat"] == "off" {
            continue;
        }
        match feed["state"].as_str() {
            Some("arming" | "running") => running += 1,
            Some("paused") => paused += 1,
            _ => {}
        }
    }
    let desktop = if desktop { "on" } else { "off" };
    format!(
        "Refact status for this chat: {workflow}; watches: {running} running, {paused} paused; computer use: {desktop}."
    )
}

/// The GUI sees an answer as soon as its stream ends, but the engine releases the turn only
/// after its tool and goal bookkeeping. Wait for that release, never for new work.
async fn turn_end(app: &AppState, chat: &AsyncMutex<ChatSession>) {
    let changed = chat.lock().await.state_changed.clone();
    let settle = async {
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let chat = chat.lock().await;
                if chat.turn_finished()
                    || !matches!(
                        chat.runtime.state,
                        SessionState::Idle | SessionState::Completed
                    )
                {
                    return;
                }
            }
            tokio::select! {
                _ = app.gcx.shutdown.cancelled() => return,
                _ = notified => {}
            }
        }
    };
    let _ = tokio::time::timeout(TURN_END, settle).await;
}

async fn reply(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Extension(calls): Extension<Calls>,
    headers: HeaderMap,
    Json(body): Json<ResponseBody>,
) -> Result<StatusCode, StatusCode> {
    authorize(&app, &headers, &identity)?;
    if body.id.len() > 128 || body.text.trim().is_empty() || body.text.chars().count() > MAX_REPLY {
        return Err(StatusCode::BAD_REQUEST);
    }
    let call = calls
        .lock()
        .get(&body.session)
        .cloned()
        .ok_or(StatusCode::CONFLICT)?;
    if identity.mode != call.identity.mode
        || identity.account().map(|a| a.id()) != call.identity.account().map(|a| a.id())
    {
        return Err(StatusCode::CONFLICT);
    }
    let answer = body.client_message_id.is_some()
        && call
            .pending
            .lock()
            .as_ref()
            .is_some_and(|p| p.id == body.id);
    if answer {
        turn_end(&app, &call.chat).await;
    }
    if !call.current(&app).await {
        return Err(StatusCode::CONFLICT);
    }
    let chat = call.chat.lock().await;
    let _owner = app
        .chat
        .sessions
        .owner_guard(&call.chat_id)
        .filter(|owner| owner.is_owner(&call.chat))
        .ok_or(StatusCode::CONFLICT)?;
    if !accepts_voice(&chat, call.revision, identity.account()) {
        return Err(StatusCode::CONFLICT);
    }
    let mut pending = call.pending.lock();
    let task = pending
        .as_ref()
        .filter(|p| p.id == body.id)
        .ok_or(StatusCode::CONFLICT)?;
    let mut offer = None;
    let text = match body.client_message_id {
        Some(client) if client.is_empty() => return Err(StatusCode::CONFLICT),
        Some(client) if matches_answer(&chat, task, &client, &body.text) => {
            if !shareable(&app, &chat) {
                return Err(StatusCode::FORBIDDEN);
            }
            body.text
        }
        Some(client) => {
            let tool_call_id = body
                .text
                .strip_prefix(QUESTION)
                .ok_or(StatusCode::CONFLICT)?;
            let client = Some(client.as_str());
            let (text, question) = ask(&app, &call, &chat, task, client, tool_call_id)?;
            offer = question;
            text
        }
        None if body.text == AUTOMATION_STATUS => automation_status(
            app.runtime.automation.snapshot(&call.chat_id),
            &app.runtime.feeds.list_json(&call.chat_id, 0, false),
            app.runtime.desktop.is_enabled(&call.chat_id),
        ),
        None => match body.text.strip_prefix(QUESTION) {
            Some(tool_call_id) => {
                let (text, question) = ask(&app, &call, &chat, task, None, tool_call_id)?;
                offer = question;
                text
            }
            None => match body.text.as_str() {
                "declined" => "The user declined this request. Do not retry.",
                "private" => {
                    call.private.store(true, Ordering::Relaxed);
                    "The user chose to keep the result in Refact. Do not guess it."
                }
                "unavailable" => {
                    "No result is available. Ask the user to check Refact. Do not retry."
                }
                QUESTION_CLOSED => {
                    "Refact's question was already answered or closed in the Refact window, so \
                     this answer was not sent. Tell the caller."
                }
                _ => return Err(StatusCode::BAD_REQUEST),
            }
            .to_owned(),
        },
    };
    if !calls.lock().contains_key(&body.session) {
        return Err(StatusCode::CONFLICT);
    }
    call.replies
        .try_send(Reply {
            id: body.id,
            text,
        })
        .map_err(|_| StatusCode::CONFLICT)?;
    *pending = None;
    if offer.is_some() {
        call.asked.lock().clone_from(&offer);
    }
    *call.offer.lock() = offer;
    Ok(StatusCode::NO_CONTENT)
}

/// Asks the caller the question the chat waits on, or tells voice it stays in Refact: one this
/// voice request's own turn did not ask and voice has not read out already, one asked before this
/// call or after a reply was kept private, from a chat voice may not share, or too long to read
/// out completely.
fn ask(
    app: &AppState,
    call: &Call,
    chat: &ChatSession,
    task: &Pending,
    client: Option<&str>,
    tool_call_id: &str,
) -> Result<(String, Option<Asked>), StatusCode> {
    let set = voice_question(chat)
        .filter(|set| set.tool_call_id == tool_call_id)
        .ok_or(StatusCode::CONFLICT)?;
    let asked = Asked {
        tool_call_id: set.tool_call_id.clone(),
        asked_at_ms: set.asked_at_ms,
    };
    let linked = call.asked.lock().as_ref() == Some(&asked)
        || client.is_some_and(|client| {
            chat.question_origin(tool_call_id) == Some(client)
                && asked_in_turn(chat, task, client, tool_call_id)
        });
    let spoken = linked
        && set.asked_at_ms >= call.started_ms
        && !call.private.load(Ordering::Relaxed)
        && shareable(app, chat);
    Ok(match spoken.then(|| context::question(set)).flatten() {
        Some(text) => (text, Some(asked)),
        None => (ANSWER_IN_REFACT.to_owned(), None),
    })
}

fn shareable(app: &AppState, chat: &ChatSession) -> bool {
    crate::privacy::filename_filter::check_messages(&app.gcx, &chat.messages, VOICE).is_ok()
}

/// What voice heard in this chat's earlier calls, only from a chat whose answers voice may share.
fn opening(app: &AppState, chat: &ChatSession, captions: &context::Captions) -> Vec<Value> {
    if shareable(app, chat) {
        context::opening(chat, captions)
    } else {
        Vec::new()
    }
}

async fn excluded_roots(app: &AppState, call: &Call) -> Vec<std::path::PathBuf> {
    let mut roots = crate::files_correction::get_raw_project_dirs(app.gcx.clone()).await;
    roots.extend(crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await);
    let managed = app.gcx.cache_dir.join("worktrees");
    if managed.exists() {
        roots.push(managed);
    }
    if let Some(worktree) = &call.chat.lock().await.thread.worktree {
        roots.extend([
            worktree.root.clone(),
            worktree.source_workspace_root.clone(),
            worktree.repo_root.clone(),
        ]);
    }
    roots.sort();
    roots.dedup();
    roots
}

async fn subscribe(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Extension(calls): Extension<Calls>,
    Extension(captions): Extension<Arc<context::Captions>>,
    headers: HeaderMap,
    Json(offer): Json<Offer>,
) -> Result<Response<Body>, StatusCode> {
    authorize(&app, &headers, &identity)?;
    if crate::chat::trajectories::validate_trajectory_id(&offer.chat_id).is_err()
        || offer.sdp.len() > 65536
        || !offer.sdp.starts_with("v=0")
        || !offer.sdp.lines().any(|line| line.starts_with("m=audio "))
        || offer.sdp.lines().any(|line| line.starts_with("m=video "))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let chat = app
        .chat
        .sessions
        .committed_session(&offer.chat_id)
        .ok_or(StatusCode::CONFLICT)?;
    let (replies, rx) = mpsc::channel(1);
    let call = Arc::new(Call {
        chat_id: offer.chat_id,
        revision: offer.settings_revision,
        chat,
        identity,
        replies,
        pending: Mutex::new(None),
        started_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
        offer: Mutex::new(None),
        asked: Mutex::new(None),
        private: AtomicBool::new(false),
        captions,
    });
    if !call.current(&app).await {
        return Err(StatusCode::CONFLICT);
    }
    let items = {
        let chat = call.chat.lock().await;
        if chat.settings_revision() != call.revision {
            return Err(StatusCode::CONFLICT);
        }
        opening(&app, &chat, &call.captions)
    };
    let roots = excluded_roots(&app, &call).await;
    let id = Uuid::new_v4();
    {
        let mut active = calls.lock();
        if active.len() >= MAX_CALLS || active.values().any(|c| c.chat_id == call.chat_id) {
            return Err(StatusCode::CONFLICT);
        }
        active.insert(id, call.clone());
    }
    let lease = Lease(calls, id);
    Ok(stream(app, call, lease, move |tx| {
        codex::run(offer.sdp, tx, rx, roots, items)
    }))
}

fn stream<F: std::future::Future<Output = Result<(), String>> + Send + 'static>(
    app: AppState,
    call: Arc<Call>,
    lease: Lease,
    start: impl FnOnce(mpsc::Sender<Event>) -> F,
) -> Response<Body> {
    let id = lease.1;
    let (tx, mut events) = mpsc::channel(32);
    let driver = start(tx.clone());
    let (output, mut lines) = mpsc::channel(32);
    let worker = AbortOnDropHandle::new(tokio::spawn(async move {
        let _lease = lease;
        let drive = async move {
            let end = match driver.await {
                Ok(()) => Event::Closed,
                Err(message) => Event::Error {
                    message,
                },
            };
            tx.send(end).await.map_err(|_| ())
        };
        let relay = async {
            let mut ping = tokio::time::interval(Duration::from_secs(5));
            loop {
                let mut event = tokio::select! {
                    biased;
                    _ = output.closed() => return Err(()),
                    _ = ping.tick() => Event::Ping,
                    event = events.recv() => event.ok_or(())?,
                };
                if let Err(message) = call.publish(&app, &mut event).await {
                    event = Event::Error {
                        message: message.into(),
                    };
                }
                let terminal = matches!(event, Event::Error { .. } | Event::Closed);
                let wire = match event {
                    Event::Answer {
                        sdp,
                    } => json!({"type":"answer", "session": id, "sdp": sdp}),
                    other => json!(other),
                };
                output.try_send(format!("{wire}\n")).map_err(|_| ())?;
                if terminal {
                    return Err(());
                }
            }
        };
        tokio::select! {
            _ = app.gcx.shutdown.cancelled() => {},
            _ = async { let _: Result<((), ()), ()> = tokio::try_join!(drive, relay); } => {},
            _ = tokio::time::sleep(Duration::from_secs(3600)) => {
                let _ = output.try_send("{\"type\":\"error\",\"message\":\"Voice time limit reached. Start a new call.\"}\n".into());
            }
        }
    }));
    let body = Body::wrap_stream(async_stream::stream! {
        let _worker = worker;
        while let Some(line) = lines.recv().await { yield Ok::<_, Infallible>(line); }
    });
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-ndjson"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", header::HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use hyper::body::HttpBody;
    use serde_json::Value;
    use tower::ServiceExt;

    async fn fixture() -> (AppState, Arc<Call>, mpsc::Receiver<Reply>) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let store =
            refact_auth_core::AccountStore::new(gcx.config_dir.join("multiuser.json")).unwrap();
        let identity = refact_lsp::http::multiuser::resolve(
            Arc::new(store),
            Some("127.0.0.1:4000".parse().unwrap()),
            &HeaderMap::new(),
            false,
        )
        .await
        .unwrap();
        assert!(identity.is_host_owner());
        let app = AppState::from_gcx(gcx).await;
        let id = Uuid::new_v4().to_string();
        let chat = Arc::new(AsyncMutex::new(ChatSession::new(id.clone())));
        let revision = chat.lock().await.settings_revision();
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), chat.clone());
        let (replies, rx) = mpsc::channel(1);
        (
            app,
            Arc::new(Call {
                chat_id: id,
                revision,
                identity,
                chat,
                replies,
                pending: Mutex::new(None),
                started_ms: 100,
                offer: Mutex::new(None),
                asked: Mutex::new(None),
                private: AtomicBool::new(false),
                captions: Default::default(),
            }),
            rx,
        )
    }

    #[tokio::test]
    async fn voice_requires_a_real_local_owner_and_same_origin_before_opening() {
        let (app, call, _rx) = fixture().await;
        let router = crate::http::routers::make_refact_http_server(app);
        for path in ["subscribe", "reply"] {
            for (peer, origin, expected) in [
                (
                    "192.0.2.1:4567",
                    "http://localhost:8001",
                    StatusCode::FORBIDDEN,
                ),
                (
                    "127.0.0.1:4567",
                    "http://localhost:8002",
                    StatusCode::FORBIDDEN,
                ),
                (
                    "127.0.0.1:4567",
                    "https://example.org",
                    StatusCode::FORBIDDEN,
                ),
                (
                    "127.0.0.1:4567",
                    "http://localhost:8001",
                    StatusCode::CONFLICT,
                ),
            ] {
                let body = if path == "subscribe" {
                    json!({"chat_id": call.chat_id, "settings_revision":call.revision.checked_next().unwrap(), "sdp":"v=0\r\nm=audio 9 test\r\n"})
                } else {
                    json!({"session":Uuid::new_v4(), "id":"stale", "text":"private"})
                };
                let req = Request::post(format!("/v1/voice/call/{path}"))
                    .extension(ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()))
                    .header(header::HOST, "localhost:8001")
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let response = router.clone().oneshot(req).await.unwrap();
                assert_eq!(response.status(), expected, "{peer} {origin} {path}");
            }
        }
    }

    #[tokio::test]
    async fn rejects_video_and_non_root_chats_without_launching_codex() {
        let (app, call, _rx) = fixture().await;
        let offer = |sdp: &str| {
            subscribe(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(Calls::default()),
                Extension(Arc::default()),
                HeaderMap::new(),
                Json(Offer {
                    sdp: sdp.into(),
                    chat_id: call.chat_id.clone(),
                    settings_revision: call.revision,
                }),
            )
        };
        for sdp in ["", "v=0\nm=video 9", "v=0\nm=audio 9\nm=video 9"] {
            assert_eq!(offer(sdp).await.unwrap_err(), StatusCode::BAD_REQUEST);
        }
        call.chat.lock().await.thread.parent_id = Some("other".into());
        assert_eq!(
            offer("v=0\nm=audio 9").await.unwrap_err(),
            StatusCode::CONFLICT
        );
        assert!(!call.current(&app).await);
    }

    #[tokio::test]
    async fn physical_checkouts_are_excluded_and_a_replaced_chat_gets_no_more_captions() {
        let (app, call, _rx) = fixture().await;
        let workspace = tempfile::tempdir().unwrap();
        let managed = app.gcx.cache_dir.join("worktrees");
        let linked = managed.join("project").join("chat");
        std::fs::create_dir_all(&linked).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let roots = excluded_roots(&app, &call).await;
        assert!(roots.contains(&workspace.path().to_path_buf()));
        assert!(roots.iter().any(|root| linked.starts_with(root)));
        let mut delta = Event::Transcript {
            role: "user".into(),
            text: "partial".into(),
            done: false,
        };
        call.publish(&app, &mut delta).await.unwrap();
        let other = Arc::new(AsyncMutex::new(ChatSession::new(call.chat_id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(call.chat_id.clone(), other);
        assert_eq!(call.publish(&app, &mut delta).await, Err(CHANGED));
        assert!(call.chat.lock().await.messages.is_empty());
    }

    fn turn() -> [ChatMessage; 2] {
        let mut user = ChatMessage::new("user".into(), "Test request".into());
        user.extra
            .insert(CLIENT_MESSAGE_ID_EXTRA_KEY.into(), "client".into());
        let mut answer = ChatMessage::new("assistant".into(), "Test answer".into());
        answer.finish_reason = Some("stop".into());
        [user, answer]
    }

    #[tokio::test]
    async fn voice_reply_only_accepts_its_own_completed_reviewed_answer_once() {
        let (app, call, mut rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let send = |task: &str, client: Option<&str>, text: &str| {
            reply(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(calls.clone()),
                HeaderMap::new(),
                Json(ResponseBody {
                    session: id,
                    id: task.to_owned(),
                    text: text.to_owned(),
                    client_message_id: client.map(str::to_owned),
                }),
            )
        };
        let mut task = Event::Task {
            id: "one".into(),
            text: "Test request".into(),
            answer: false,
            question: None,
        };
        call.chat.lock().await.messages.extend(turn());
        call.publish(&app, &mut task).await.unwrap();
        let share = || send("one", Some("client"), "Test answer");
        assert_eq!(share().await, Err(StatusCode::CONFLICT));
        assert_eq!(
            send("one", None, "secret").await,
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            send("one", None, &"a".repeat(4001)).await,
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            send("wrong", None, "private").await,
            Err(StatusCode::CONFLICT)
        );
        call.chat.lock().await.messages.extend(turn());
        assert_eq!(
            send("one", Some("other"), "Test answer").await,
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(
            send("one", Some("client"), "Test").await,
            Err(StatusCode::CONFLICT)
        );
        call.chat.lock().await.runtime.state = SessionState::Generating;
        assert_eq!(share().await, Err(StatusCode::CONFLICT));
        call.chat.lock().await.runtime.state = SessionState::Completed;
        call.chat
            .lock()
            .await
            .messages
            .push(ChatMessage::new("user".into(), "other".into()));
        assert_eq!(share().await, Err(StatusCode::CONFLICT));
        call.chat.lock().await.messages.pop();
        assert!(rx.try_recv().is_err());
        assert_eq!(share().await, Ok(StatusCode::NO_CONTENT));
        assert_eq!(rx.try_recv().unwrap().text, "Test answer");
        assert_eq!(share().await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn voice_reply_waits_for_its_answered_turn_to_end_but_never_for_new_work() {
        let (app, call, mut rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let share = |task: &str| {
            reply(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(calls.clone()),
                HeaderMap::new(),
                Json(ResponseBody {
                    session: id,
                    id: task.to_owned(),
                    text: "Test answer".to_owned(),
                    client_message_id: Some("client".to_owned()),
                }),
            )
        };
        let task = |id: &str| Event::Task {
            id: id.into(),
            text: "Test request".into(),
            answer: false,
            question: None,
        };
        call.publish(&app, &mut task("one")).await.unwrap();
        {
            let mut chat = call.chat.lock().await;
            chat.messages.extend(turn());
            chat.turn_depth = 1;
        }
        let settling = tokio::spawn(share("one"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!settling.is_finished());
        assert!(rx.try_recv().is_err());
        {
            let mut chat = call.chat.lock().await;
            chat.turn_depth = 0;
            chat.state_changed.notify_waiters();
        }
        let shared = tokio::time::timeout(Duration::from_secs(5), settling)
            .await
            .expect("the reply wakes as soon as its turn ends")
            .unwrap();
        assert_eq!(shared, Ok(StatusCode::NO_CONTENT));
        assert_eq!(rx.try_recv().unwrap().text, "Test answer");

        call.publish(&app, &mut task("two")).await.unwrap();
        {
            let mut chat = call.chat.lock().await;
            chat.messages.extend(turn());
            chat.turn_depth = 1;
            chat.runtime.state = SessionState::Generating;
        }
        let refused = tokio::time::timeout(Duration::from_secs(5), share("two"))
            .await
            .expect("a reply never waits for new work");
        assert_eq!(refused, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn automation_status_speaks_only_counts_of_watches_shown_in_chat() {
        let feeds = json!([
            {"id": "a", "name": "Checkout secret", "state": "running", "chat": "thread"},
            {"id": "b", "name": "Starting", "state": "arming", "chat": "latest"},
            {"id": "c", "name": "Console", "state": "paused", "chat": "each"},
            {"id": "d", "name": "Hidden", "state": "running", "chat": "off"},
            {"id": "e", "name": "Closing", "state": "ending", "chat": "thread"},
            {"id": "f", "name": "Old", "state": "ended", "chat": "thread"}
        ]);
        let progress = json!({
            "run_id": "deploy-run", "label": "Deploy secret project", "done": 7, "total": 42,
            "controls": {"branch": "private-branch"}
        });
        let spoken = automation_status(Some(progress), &feeds, true);
        assert_eq!(
            spoken,
            "Refact status for this chat: workflow 7 of 42 done; watches: 2 running, 1 paused; computer use: on."
        );
        for private in [
            "secret",
            "private-branch",
            "deploy-run",
            "Checkout",
            "Hidden",
            "Deploy",
        ] {
            assert!(!spoken.contains(private), "{private} leaked into {spoken}");
        }
        assert_eq!(
            automation_status(None, &json!([]), false),
            "Refact status for this chat: no workflow running; watches: 0 running, 0 paused; computer use: off."
        );
        assert_eq!(
            automation_status(
                Some(json!({"label": "Scan", "done": 3, "total": null})),
                &Value::Null,
                false
            ),
            "Refact status for this chat: workflow 3 done, total unknown; watches: 0 running, 0 paused; computer use: off."
        );
    }

    #[tokio::test]
    async fn voice_status_reply_reads_only_this_chat_once_and_starts_no_chat_turn() {
        let (app, call, mut rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let send = |task: &str, client: Option<&str>| {
            reply(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(calls.clone()),
                HeaderMap::new(),
                Json(ResponseBody {
                    session: id,
                    id: task.to_owned(),
                    text: AUTOMATION_STATUS.to_owned(),
                    client_message_id: client.map(str::to_owned),
                }),
            )
        };
        let other = Uuid::new_v4().to_string();
        app.runtime
            .automation
            .progress(
                &other,
                "other",
                &json!({"label": "Other chat", "done": 1, "total": 2}),
            )
            .unwrap();
        app.runtime
            .automation
            .progress(
                &call.chat_id,
                "run",
                &json!({
                    "label": "Deploy secret", "done": 7, "total": 42,
                    "controls": {"branch": "private"}
                }),
            )
            .unwrap();
        assert_eq!(send("one", None).await, Err(StatusCode::CONFLICT));
        let task = |id: &str| Event::Task {
            id: id.into(),
            text: "How far along is it?".into(),
            answer: false,
            question: None,
        };
        call.publish(&app, &mut task("one")).await.unwrap();
        assert_eq!(send("wrong", None).await, Err(StatusCode::CONFLICT));
        assert_eq!(send("one", Some("client")).await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
        assert_eq!(send("one", None).await, Ok(StatusCode::NO_CONTENT));
        let spoken = rx.try_recv().unwrap();
        assert_eq!(spoken.id, "one");
        assert_eq!(
            spoken.text,
            "Refact status for this chat: workflow 7 of 42 done; watches: 0 running, 0 paused; computer use: off."
        );
        assert_eq!(send("one", None).await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
        assert!(call.chat.lock().await.messages.is_empty());

        call.publish(&app, &mut task("two")).await.unwrap();
        let replacement = Arc::new(AsyncMutex::new(ChatSession::new(call.chat_id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(call.chat_id.clone(), replacement);
        assert_eq!(send("two", None).await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
    }

    /// Latches who started the chat's turn, the way the queue does when it takes `command`.
    fn started(chat: &mut ChatSession, request_id: &str, command: Value) {
        let request = crate::chat::test_command_request(request_id, command);
        crate::chat::queue::latch_turn_origin(chat, &request);
    }

    fn sent(chat: &mut ChatSession, client: &str) {
        let send = json!({"type": "user_message", "content": "", "client_message_id": client});
        started(chat, &format!("send-{client}"), send);
    }

    fn waiting_on(chat: &mut ChatSession, sets: Value) {
        chat.pending_questions.clear();
        for set in
            serde_json::from_value::<Vec<crate::chat::types::PendingQuestionSet>>(sets).unwrap()
        {
            chat.register_pending_questions(set).unwrap();
        }
        chat.runtime.state = SessionState::WaitingUserInput;
    }

    fn ask_set(asked_at_ms: u64, options: Value) -> Value {
        json!({"tool_call_id": "ask", "asked_at_ms": asked_at_ms, "status": "pending",
               "questions": [{"id": "area", "type": "single_select", "text": "Which part?",
                              "options": options}]})
    }

    fn asked_by(client: &str, text: &str, tool_call_id: &str) -> [ChatMessage; 3] {
        let mut request = ChatMessage::new("user".into(), text.into());
        request
            .extra
            .insert(CLIENT_MESSAGE_ID_EXTRA_KEY.into(), client.into());
        let mut ask = ChatMessage::new("assistant".into(), String::new());
        ask.tool_calls = Some(vec![serde_json::from_value(json!({
            "id": tool_call_id, "type": "function",
            "function": {"name": "ask_questions", "arguments": "{}"}
        }))
        .unwrap()]);
        let mut waiting = ChatMessage::new("tool".into(), "Waiting for the user".into());
        waiting.tool_call_id = tool_call_id.into();
        [request, ask, waiting]
    }

    #[test]
    fn a_question_belongs_only_to_the_voice_turn_that_asked_it() {
        let task = |text: &str, question: Option<Asked>| Pending {
            id: "task".into(),
            text: text.into(),
            first_index: 1,
            question,
        };
        let offered = Asked {
            tool_call_id: "ask".into(),
            asked_at_ms: 5,
        };
        let answer = |tool_call_id: &str, text: &str| {
            json!({
                "type": "ask_questions_answer", "tool_call_id": tool_call_id,
                "response_protocol_version": 2,
                "answers": [{"id": "q", "disposition": "custom", "answer": text}]
            })
            .to_string()
        };
        let [request, ask, waiting] = asked_by("voice", "Research the project", "ask");
        let [typed, _, _] = asked_by("typed", "Summarize the logs", "ask");
        let [replied, _, _] = asked_by("voice-answer:1", &answer("ask", "the engine"), "next");
        let [stray, _, _] = asked_by("voice-answer:1", &answer("other", "the engine"), "next");
        let [_, next, next_waiting] = asked_by("", "", "next");
        let mut working = ChatMessage::new("assistant".into(), "Reading files".into());
        working.tool_calls = ask.tool_calls.clone();
        let mut finished = ChatMessage::new("assistant".into(), "Here is a summary".into());
        finished.finish_reason = Some("stop".into());
        let earlier = ChatMessage::new("assistant".into(), "Earlier reply".into());
        let ordinary = task("Research the project", None);
        let answering = task("the engine", Some(offered));
        let linked = |messages: Vec<ChatMessage>, task: &Pending, client: &str, id: &str| {
            let mut chat = ChatSession::new("voice".into());
            chat.messages = messages;
            asked_in_turn(&chat, task, client, id)
        };
        let turn = vec![
            earlier.clone(),
            request.clone(),
            working.clone(),
            ChatMessage::new("tool".into(), "files".into()),
            ask.clone(),
            waiting.clone(),
        ];
        assert!(linked(turn.clone(), &ordinary, "voice", "ask"));
        assert!(!linked(turn.clone(), &ordinary, "voice", "other"));
        assert!(!linked(turn.clone(), &ordinary, "typed", "ask"));
        assert!(!linked(
            turn.clone(),
            &task("Research the tests", None),
            "voice",
            "ask"
        ));
        assert!(!linked(
            vec![request.clone(), ask.clone(), waiting.clone()],
            &ordinary,
            "voice",
            "ask"
        ));
        for messages in [
            vec![earlier.clone(), typed.clone(), ask.clone(), waiting.clone()],
            vec![
                earlier.clone(),
                request.clone(),
                finished.clone(),
                typed.clone(),
                ask.clone(),
                waiting.clone(),
            ],
            vec![
                earlier.clone(),
                request.clone(),
                finished.clone(),
                ask.clone(),
                waiting.clone(),
            ],
            vec![
                earlier.clone(),
                request.clone(),
                ask.clone(),
                waiting.clone(),
                typed.clone(),
            ],
        ] {
            assert!(!linked(messages, &ordinary, "voice", "ask"));
        }
        let chain = vec![
            earlier.clone(),
            replied.clone(),
            next.clone(),
            next_waiting.clone(),
        ];
        assert!(linked(chain.clone(), &answering, "voice-answer:1", "next"));
        assert!(!linked(chain, &ordinary, "voice-answer:1", "next"));
        assert!(!linked(
            vec![earlier, stray, next, next_waiting],
            &answering,
            "voice-answer:1",
            "next"
        ));
    }

    #[tokio::test]
    async fn voice_asks_only_what_its_own_turn_asked_and_binds_the_next_request_to_it() {
        let (app, call, mut rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let send = |task: &str, text: &str, client: Option<&str>| {
            reply(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(calls.clone()),
                HeaderMap::new(),
                Json(ResponseBody {
                    session: id,
                    id: task.to_owned(),
                    text: text.to_owned(),
                    client_message_id: client.map(str::to_owned),
                }),
            )
        };
        let publish = |id: &str, answer: bool| {
            let call = call.clone();
            let app = app.clone();
            let id = id.to_owned();
            async move {
                let mut task = Event::Task {
                    id,
                    text: "Research the project".into(),
                    answer,
                    question: None,
                };
                call.publish(&app, &mut task).await.unwrap();
                json!(task)
            }
        };
        let ask_in_turn = |client: &str, set: Value| {
            let call = call.clone();
            let client = client.to_owned();
            async move {
                let mut chat = call.chat.lock().await;
                chat.messages
                    .extend(asked_by(&client, "Research the project", "ask"));
                sent(&mut chat, &client);
                waiting_on(&mut chat, json!([set]));
            }
        };
        let read_out = "Refact needs the caller's answer before it can continue. Which part? One \
            of: engine; gui. Ask the caller, then pass on their reply with refact_task and answer \
            set to true.";
        let parts = json!(["engine", "gui"]);
        let offered = json!({"tool_call_id": "ask", "asked_at_ms": 200});
        publish("one", false).await;
        {
            let mut chat = call.chat.lock().await;
            chat.messages
                .extend(asked_by("c1", "Research the project", "ask"));
            sent(&mut chat, "c1");
            waiting_on(
                &mut chat,
                json!([
                    {"tool_call_id": "agent-approval:run", "asked_at_ms": 150, "status": "pending",
                     "questions": [{"id": "grant", "type": "yes_no", "text": "Allow escalation?"}]},
                    ask_set(200, parts.clone())
                ]),
            );
        }
        for client in [None, Some("c1")] {
            for code in [
                "question:ask",
                "question:agent-approval:run",
                "question:missing",
                "question:",
            ] {
                assert_eq!(
                    send("one", code, client).await,
                    Err(StatusCode::CONFLICT),
                    "{code}"
                );
            }
        }
        assert_eq!(
            send("one", "Not a code", Some("c1")).await,
            Err(StatusCode::CONFLICT)
        );
        let pause: crate::chat::types::PauseReason = serde_json::from_value(json!({
            "type": "confirmation", "tool_name": "shell", "command": "shell", "rule": "ask",
            "tool_call_id": "run", "integr_config_path": null
        }))
        .unwrap();
        {
            let mut chat = call.chat.lock().await;
            waiting_on(&mut chat, json!([ask_set(200, parts.clone())]));
            chat.runtime.pause_reasons.push(pause);
        }
        assert_eq!(
            send("one", "question:ask", Some("c1")).await,
            Err(StatusCode::CONFLICT)
        );
        {
            let mut chat = call.chat.lock().await;
            chat.runtime.pause_reasons.clear();
            chat.runtime.state = SessionState::Paused;
        }
        assert_eq!(
            send("one", "question:ask", Some("c1")).await,
            Err(StatusCode::CONFLICT)
        );
        assert!(rx.try_recv().is_err());

        call.chat.lock().await.runtime.state = SessionState::WaitingUserInput;
        assert_eq!(
            send("one", "question:ask", Some("typed")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none() && call.asked.lock().is_none());
        publish("typed", false).await;
        {
            let mut chat = call.chat.lock().await;
            chat.messages
                .extend(asked_by("typed", "Research the project", "ask"));
            sent(&mut chat, "typed");
            waiting_on(&mut chat, json!([ask_set(200, parts.clone())]));
        }
        assert_eq!(
            send("typed", "question:ask", Some("c2")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        publish("deleted", false).await;
        {
            let mut chat = call.chat.lock().await;
            let [request, working, result] = asked_by("vd", "Research the project", "read");
            chat.messages.extend([request, working, result]);
            sent(&mut chat, "vd");
            chat.messages
                .extend(asked_by("typed-d", "Summarize the logs", "ask"));
            sent(&mut chat, "typed-d");
            waiting_on(&mut chat, json!([ask_set(200, parts.clone())]));
            assert_eq!(chat.question_origin("ask"), Some("typed-d"));
            chat.messages.retain(|message| {
                message.extra.get(CLIENT_MESSAGE_ID_EXTRA_KEY) != Some(&json!("typed-d"))
            });
            let task = call.pending.lock();
            assert!(asked_in_turn(&chat, task.as_ref().unwrap(), "vd", "ask"));
        }
        assert_eq!(
            send("deleted", "question:ask", Some("vd")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none() && call.asked.lock().is_none());
        publish("woken", false).await;
        {
            let mut chat = call.chat.lock().await;
            let [request, working, result] = asked_by("vw", "Research the project", "read");
            chat.messages.extend([request, working, result]);
            sent(&mut chat, "vw");
            chat.messages.push(ChatMessage::new(
                "event".into(),
                "A watch delivered output".into(),
            ));
            started(&mut chat, "delivery-wake-1", json!({"type": "regenerate"}));
            let [_, ask, waiting] = asked_by("", "", "ask");
            chat.messages.extend([ask, waiting]);
            waiting_on(&mut chat, json!([ask_set(200, parts.clone())]));
            assert_eq!(chat.question_origin("ask"), None);
            let task = call.pending.lock();
            assert!(asked_in_turn(&chat, task.as_ref().unwrap(), "vw", "ask"));
        }
        assert_eq!(
            send("woken", "question:ask", Some("vw")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none() && call.asked.lock().is_none());
        publish("unsent", false).await;
        assert_eq!(
            send("unsent", "question:ask", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none() && call.asked.lock().is_none());

        publish("two", false).await;
        ask_in_turn("c2", ask_set(200, parts.clone())).await;
        assert_eq!(
            send("two", "question:ask", Some("c2")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        let spoken = rx.try_recv().unwrap();
        assert_eq!(spoken.id, "two");
        assert_eq!(spoken.text, read_out);
        assert_eq!(
            send("two", "question:ask", Some("c2")).await,
            Err(StatusCode::CONFLICT)
        );
        let task = publish("three", true).await;
        assert_eq!(task["answer"], true);
        assert_eq!(task["question"], offered);
        assert_eq!(
            call.pending.lock().as_ref().unwrap().question,
            Some(Asked {
                tool_call_id: "ask".into(),
                asked_at_ms: 200,
            })
        );
        assert_eq!(
            send("three", "unavailable", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().id, "three");
        let task = publish("four", true).await;
        assert!(task.get("question").is_none(), "{task}");

        assert_eq!(
            send("four", "question:ask", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, read_out);
        waiting_on(
            &mut *call.chat.lock().await,
            json!([ask_set(300, parts.clone())]),
        );
        assert_eq!(publish("five", true).await["question"], offered);
        assert_eq!(
            send("five", QUESTION_CLOSED, None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert!(rx
            .try_recv()
            .unwrap()
            .text
            .contains("this answer was not sent"));
        publish("ordinary", false).await;
        assert_eq!(
            send("ordinary", "question:ask", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        let task = publish("redirect", false).await;
        assert!(task.get("answer").is_none() && task.get("question").is_none());
        assert!(call.offer.lock().is_none());
        assert_eq!(call.pending.lock().as_ref().unwrap().question, None);
        assert_eq!(
            send("redirect", "unavailable", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        rx.try_recv().unwrap();

        let options: Vec<String> = (1..=9).map(|n| format!("option {n}")).collect();
        for set in [ask_set(50, parts.clone()), ask_set(400, json!(options))] {
            publish("six", false).await;
            ask_in_turn("c6", set).await;
            assert_eq!(
                send("six", "question:ask", Some("c6")).await,
                Ok(StatusCode::NO_CONTENT)
            );
            assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
            assert!(call.offer.lock().is_none());
        }

        publish("seven", false).await;
        assert_eq!(
            send("seven", "private", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        rx.try_recv().unwrap();
        publish("eight", false).await;
        ask_in_turn("c8", ask_set(500, parts.clone())).await;
        assert_eq!(
            send("eight", "question:ask", Some("c8")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none());

        call.private.store(false, Ordering::Relaxed);
        let mut said = ChatMessage::new("plain_text".into(), String::new());
        said.extra
            .insert("voice_transcript".into(), "What's in the engine?".into());
        said.extra.insert("voice_speaker".into(), "user".into());
        call.chat.lock().await.messages.push(said);
        call.captions
            .record(&call.chat_id, "user", "What's in the engine?");
        let heard = opening(&app, &*call.chat.lock().await, &call.captions);
        assert!(heard.contains(&json!({"role": "user", "text": "What's in the engine?"})));
        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(refact_privacy::PrivacyPolicy {
                enabled: Some(true),
                blocked: vec!["**/voice-private.txt".into()],
                ..Default::default()
            });
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        let file: ChatMessage = serde_json::from_value(json!({
            "role": "context_file", "tool_call_id": "manual_memory_enrichment",
            "content": [{"file_name": app.gcx.cache_dir.join("voice-private.txt"),
                         "file_content": "secret"}]
        }))
        .unwrap();
        call.chat.lock().await.messages.push(file);
        assert!(opening(&app, &*call.chat.lock().await, &call.captions).is_empty());
        publish("nine", false).await;
        ask_in_turn("c9", ask_set(600, parts.clone())).await;
        assert_eq!(
            send("nine", "question:ask", Some("c9")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert_eq!(rx.try_recv().unwrap().text, ANSWER_IN_REFACT);
        assert!(call.offer.lock().is_none());
    }

    #[tokio::test]
    async fn voice_relays_only_the_turn_its_answer_to_the_offered_question_started() {
        let (app, call, mut rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let send = |task: &str, text: &str, client: Option<&str>| {
            reply(
                State(app.clone()),
                Extension(call.identity.clone()),
                Extension(calls.clone()),
                HeaderMap::new(),
                Json(ResponseBody {
                    session: id,
                    id: task.to_owned(),
                    text: text.to_owned(),
                    client_message_id: client.map(str::to_owned),
                }),
            )
        };
        let share = |task: &str| send(task, "Engine summary", Some("voice-answer:1"));
        let task = |id: &str, text: &str, answer: bool| Event::Task {
            id: id.into(),
            text: text.into(),
            answer,
            question: None,
        };
        call.publish(&app, &mut task("relay", "Test request", false))
            .await
            .unwrap();
        {
            let mut chat = call.chat.lock().await;
            chat.messages
                .extend(asked_by("client", "Test request", "ask"));
            sent(&mut chat, "client");
            waiting_on(&mut chat, json!([ask_set(200, json!(["engine", "gui"]))]));
        }
        assert_eq!(
            send("relay", "question:ask", Some("client")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        rx.try_recv().unwrap();
        call.publish(&app, &mut task("answer", "the engine", true))
            .await
            .unwrap();
        let answered = |content: String| {
            let mut message = ChatMessage::new("user".into(), content);
            message
                .extra
                .insert(CLIENT_MESSAGE_ID_EXTRA_KEY.into(), "voice-answer:1".into());
            let mut summary = ChatMessage::new("assistant".into(), "Engine summary".into());
            summary.finish_reason = Some("stop".into());
            [message, summary]
        };
        let response = |tool_call_id: &str, answer: &str| {
            json!({
                "type": "ask_questions_answer", "tool_call_id": tool_call_id,
                "response_protocol_version": 2,
                "answers": [{"id": "area", "disposition": "custom", "answer": answer}],
                "overall_comments": ""
            })
            .to_string()
        };
        {
            let mut chat = call.chat.lock().await;
            chat.pending_questions[0].status = crate::chat::types::PendingQuestionStatus::Answered;
            chat.runtime.state = SessionState::Completed;
        }
        for content in [
            response("ask", "the gui"),
            response("other", "the engine"),
            "the engine".to_owned(),
        ] {
            call.chat
                .lock()
                .await
                .messages
                .extend(answered(content.clone()));
            assert_eq!(
                share("answer").await,
                Err(StatusCode::CONFLICT),
                "{content}"
            );
            call.chat.lock().await.messages.truncate(3);
        }
        assert!(rx.try_recv().is_err());
        call.chat
            .lock()
            .await
            .messages
            .extend(answered(response("ask", "the engine")));
        assert_eq!(share("answer").await, Ok(StatusCode::NO_CONTENT));
        assert_eq!(rx.try_recv().unwrap().text, "Engine summary");

        call.publish(&app, &mut task("unoffered", "the engine", true))
            .await
            .unwrap();
        call.chat
            .lock()
            .await
            .messages
            .extend(answered(response("ask", "the engine")));
        assert_eq!(share("unoffered").await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            send("unoffered", "unavailable", None).await,
            Ok(StatusCode::NO_CONTENT)
        );
        rx.try_recv().unwrap();

        let free = |tool_call_id: &str, asked_at_ms: u64, text: &str| {
            json!([{"tool_call_id": tool_call_id, "asked_at_ms": asked_at_ms, "status": "pending",
                    "questions": [{"id": "q", "type": "free_text", "text": text}]}])
        };
        call.publish(&app, &mut task("scope", "Check the tests", false))
            .await
            .unwrap();
        {
            let mut chat = call.chat.lock().await;
            chat.messages
                .extend(asked_by("client2", "Check the tests", "ask2"));
            sent(&mut chat, "client2");
            waiting_on(&mut chat, free("ask2", 300, "Which tests?"));
        }
        assert_eq!(
            send("scope", "question:ask2", Some("client2")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        rx.try_recv().unwrap();
        call.publish(&app, &mut task("tests", "Only unit tests", true))
            .await
            .unwrap();
        {
            let mut chat = call.chat.lock().await;
            let [_, next, next_waiting] = asked_by("", "", "next");
            let mut answer = ChatMessage::new("user".into(), response("ask2", "Only unit tests"));
            answer
                .extra
                .insert(CLIENT_MESSAGE_ID_EXTRA_KEY.into(), "voice-answer:2".into());
            chat.messages.extend([answer, next, next_waiting]);
            let answered =
                json!({"type": "answer_questions", "tool_call_id": "ask2", "answers": []});
            started(&mut chat, "voice-answer:2", answered);
            crate::chat::queue::latch_answer_turn(&mut chat, "voice-answer:2");
            waiting_on(&mut chat, free("next", 400, "Run them now?"));
        }
        assert_eq!(
            send("tests", "question:next", Some("voice-answer:2")).await,
            Ok(StatusCode::NO_CONTENT)
        );
        assert!(rx.try_recv().unwrap().text.contains("Run them now?"));
        assert_eq!(
            *call.offer.lock(),
            Some(Asked {
                tool_call_id: "next".into(),
                asked_at_ms: 400,
            })
        );
    }

    #[tokio::test]
    async fn voice_stream_saves_only_final_transcripts_drains_and_releases_the_call() {
        let (app, call, _rx) = fixture().await;
        let calls = Calls::default();
        let id = Uuid::new_v4();
        calls.lock().insert(id, call.clone());
        let response = stream(
            app,
            call.clone(),
            Lease(calls.clone(), id),
            |tx| async move {
                tx.send(Event::Answer {
                    sdp: "secret".into(),
                })
                .await
                .unwrap();
                for done in [false, true] {
                    tx.send(Event::Transcript {
                        role: "user".into(),
                        text: "one\nline".into(),
                        done,
                    })
                    .await
                    .unwrap();
                }
                Ok(())
            },
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store, no-transform"
        );
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|v| v["type"] != "ping")
            .collect();
        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[0],
            json!({"type":"answer","session":id,"sdp":"secret"})
        );
        assert_eq!(messages[1]["done"], false);
        assert_eq!(messages[2]["done"], true);
        assert_eq!(messages[3]["type"], "closed");
        assert!(calls.lock().is_empty());
        let chat = call.chat.lock().await;
        assert_eq!(chat.messages.len(), 1);
        let heard = context::opening(&chat, &call.captions);
        assert_eq!(heard.len(), 2);
        assert_eq!(heard[1], json!({"role": "user", "text": "one\nline"}));
        assert!(context::opening(&chat, &Default::default()).is_empty());
    }

    #[tokio::test]
    async fn voice_hangup_or_shutdown_drops_driver_and_invalidates_session() {
        for shutdown in [false, true] {
            let (app, call, _rx) = fixture().await;
            let calls = Calls::default();
            let id = Uuid::new_v4();
            calls.lock().insert(id, call.clone());
            let (dropped, mut cancelled) = mpsc::channel::<()>(1);
            app.gcx.shutdown_flag.store(shutdown, Ordering::Relaxed);
            let mut body = stream(app, call, Lease(calls.clone(), id), |tx| async move {
                let _guard = dropped;
                tx.send(Event::Answer {
                    sdp: "secret".into(),
                })
                .await
                .unwrap();
                std::future::pending().await
            })
            .into_body();
            let mut first;
            loop {
                first =
                    serde_json::from_slice::<Value>(&body.data().await.unwrap().unwrap()).unwrap();
                if first["type"] != "ping" {
                    break;
                }
            }
            assert_eq!(first["type"], if shutdown { "error" } else { "answer" });
            drop(body);
            tokio::time::timeout(Duration::from_secs(5), async {
                assert!(cancelled.recv().await.is_none());
                while !calls.lock().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("call resources released");
        }
    }
}
