mod codex;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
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
use refact_core::chat_types::{is_never_model_visible, ChatContent};
use refact_lsp::http::multiuser::RequestIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::chat::delivery::{accepts_voice, deliver_voice_transcript};
use crate::chat::types::{ChatSession, DeliveryOutcome, SessionState, CLIENT_MESSAGE_ID_EXTRA_KEY};

const CHANGED: &str = "This voice chat is no longer available. Reopen the chat to try again.";
const MAX_REPLY: usize = 4000;
const MAX_CALLS: usize = 4;
/// A reply code: the engine speaks this chat's automation counts, nothing else.
const AUTOMATION_STATUS: &str = "automation_status";
/// Longest wait for an answered turn to end before its spoken reply is refused.
const TURN_END: Duration = Duration::from_secs(30);

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/voice/call/subscribe", post(subscribe))
        .route("/voice/call/reply", post(reply))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(Extension(Calls::default()))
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

struct Pending {
    id: String,
    text: String,
    first_index: usize,
}

struct Call {
    chat_id: String,
    revision: SettingsRevision,
    identity: RequestIdentity,
    chat: Arc<AsyncMutex<ChatSession>>,
    replies: mpsc::Sender<Reply>,
    pending: Mutex<Option<Pending>>,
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

    async fn publish(&self, app: &AppState, event: &Event) -> Result<(), &'static str> {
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
            }
            Event::Task {
                id,
                text,
            } => {
                if !self.current(app).await {
                    return Err(CHANGED);
                }
                let first_index = self.chat.lock().await.messages.len();
                let mut pending = self.pending.lock();
                if pending.is_some() {
                    return Err("Unexpected concurrent voice request.");
                }
                *pending = Some(Pending {
                    id: id.clone(),
                    text: text.clone(),
                    first_index,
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
    for message in turn {
        if message.role == "user" {
            return message
                .extra
                .get(CLIENT_MESSAGE_ID_EXTRA_KEY)
                .and_then(|v| v.as_str())
                == Some(client)
                && message.content.content_text_only() == task.text;
        }
        if message.tool_calls.as_ref().is_none_or(Vec::is_empty) {
            return false;
        }
    }
    false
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
    let text = match body.client_message_id {
        Some(client) => {
            if client.is_empty() || !matches_answer(&chat, task, &client, &body.text) {
                return Err(StatusCode::CONFLICT);
            }
            crate::privacy::filename_filter::check_messages(
                &app.gcx,
                &chat.messages,
                "openai_codex/voice",
            )
            .map_err(|_| StatusCode::FORBIDDEN)?;
            body.text
        }
        None if body.text == AUTOMATION_STATUS => automation_status(
            app.runtime.automation.snapshot(&call.chat_id),
            &app.runtime.feeds.list_json(&call.chat_id, 0, false),
            app.runtime.desktop.is_enabled(&call.chat_id),
        ),
        None => match body.text.as_str() {
            "declined" => "The user declined this request. Do not retry.",
            "private" => "The user chose to keep the result in Refact. Do not guess it.",
            "unavailable" => "No result is available. Ask the user to check Refact. Do not retry.",
            _ => return Err(StatusCode::BAD_REQUEST),
        }
        .to_owned(),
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
    Ok(StatusCode::NO_CONTENT)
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
    });
    if !call.current(&app).await || call.chat.lock().await.settings_revision() != call.revision {
        return Err(StatusCode::CONFLICT);
    }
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
        codex::run(offer.sdp, tx, rx, roots)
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
                if let Err(message) = call.publish(&app, &event).await {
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
    use refact_core::chat_types::ChatMessage;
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
        let delta = Event::Transcript {
            role: "user".into(),
            text: "partial".into(),
            done: false,
        };
        call.publish(&app, &delta).await.unwrap();
        let other = Arc::new(AsyncMutex::new(ChatSession::new(call.chat_id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(call.chat_id.clone(), other);
        assert_eq!(call.publish(&app, &delta).await, Err(CHANGED));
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
        let task = Event::Task {
            id: "one".into(),
            text: "Test request".into(),
        };
        call.chat.lock().await.messages.extend(turn());
        call.publish(&app, &task).await.unwrap();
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
        };
        call.publish(&app, &task("one")).await.unwrap();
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

        call.publish(&app, &task("two")).await.unwrap();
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
        };
        call.publish(&app, &task("one")).await.unwrap();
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

        call.publish(&app, &task("two")).await.unwrap();
        let replacement = Arc::new(AsyncMutex::new(ChatSession::new(call.chat_id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(call.chat_id.clone(), replacement);
        assert_eq!(send("two", None).await, Err(StatusCode::CONFLICT));
        assert!(rx.try_recv().is_err());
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
        assert_eq!(call.chat.lock().await.messages.len(), 1);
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
