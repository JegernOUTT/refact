//! Prompts through the real queue, generation loop and a loopback provider: every accepted prompt
//! gets exactly one outcome, and a stop reaches it in every phase.
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use hyper::{Body, Request, StatusCode};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AMutex, Notify};
use tokio_util::task::AbortOnDropHandle;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::chat::generation::preamble_hooks::{self, Point};
use crate::chat::generation_retry_fixture::{generation_fixture_with_tools, read_provider_request};
use crate::chat::queue::COMMAND_TAKEN_GATE;
use crate::chat::trajectories::{
    block_live_writers_for_test, maybe_save_trajectory_background, process_trajectory_change,
};
use crate::chat::types::{ChatSession, ReviewReadinessContinuation, SessionState};

const LIMIT: Duration = Duration::from_secs(30);

/// A project's own mode in which a tool that the model calls directly needs the user's approval.
const ASKING_MODE: &str =
    "schema_version: 1\nid: asking\ntools: [python, get_goal, ask_questions]\n\
    tool_confirm:\n  rules:\n    - match: get_goal\n      action: ask\n";

async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// One request the provider received; it stays open until the test answers it.
struct Call {
    body: Value,
    reply: oneshot::Sender<String>,
}

impl Call {
    fn answer(self, events: &[Value]) {
        let mut body: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        body.push_str("data: [DONE]\n\n");
        self.raw("200 OK", "text/event-stream", &body);
    }

    fn raw(self, status: &str, content_type: &str, body: &str) {
        let _ = self.reply.send(format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
    }

    fn text(self, text: &str) {
        self.finish(text, "stop");
    }

    fn finish(self, text: &str, finish_reason: &str) {
        self.answer(&[
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":finish_reason}]}),
        ]);
    }

    fn tool(self, id: &str, name: &str, arguments: Value) {
        self.tools(&[(id, name, arguments)]);
    }

    /// Several calls in one step.
    fn tools(self, calls: &[(&str, &str, Value)]) {
        let calls: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(index, (id, name, arguments))| {
                json!({"index":index,"id":id,"type":"function",
                    "function":{"name":name,"arguments":arguments.to_string()}})
            })
            .collect();
        self.answer(&[
            json!({"choices":[{"index":0,"finish_reason":null,"delta":{"tool_calls":calls}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
    }

    fn mentions(&self, text: &str) -> bool {
        self.body["messages"].to_string().contains(text)
    }
}

struct Chat {
    app: AppState,
    id: String,
    session: Arc<AMutex<ChatSession>>,
    calls: mpsc::UnboundedReceiver<Call>,
    events: broadcast::Receiver<Arc<String>>,
    seen: Vec<Value>,
    _provider: AbortOnDropHandle<()>,
    workspace: tempfile::TempDir,
}

impl Chat {
    async fn open(id: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, calls) = mpsc::unbounded_channel();
        let provider = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let sender = sender.clone();
                tokio::spawn(async move {
                    let body = read_provider_request(&mut socket).await;
                    let (reply, answer) = oneshot::channel();
                    let body = serde_json::from_slice(&body).unwrap();
                    if sender
                        .send(Call {
                            body,
                            reply,
                        })
                        .is_ok()
                    {
                        if let Ok(answer) = answer.await {
                            let _ = socket.write_all(answer.as_bytes()).await;
                        }
                    }
                });
            }
        });
        let (app, seed) = generation_fixture_with_tools(address, true).await;
        let workspace = tempfile::tempdir().unwrap();
        let modes = workspace.path().join(".refact/modes");
        std::fs::create_dir_all(&modes).unwrap();
        std::fs::write(modes.join("asking.yaml"), ASKING_MODE).unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![workspace.path().to_path_buf()];
        crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &app.gcx,
            workspace.path(),
        )
        .await;
        let mut session = ChatSession::new(id.into());
        session.thread.model = seed.lock().await.thread.model.clone();
        session.thread.mode = "agent".into();
        session.thread.include_project_info = false;
        session.thread.auto_enrichment_enabled = Some(false);
        session.thread.code_mode_enabled = Some(false);
        session.thread.is_title_generated = true;
        session.thread.title = "Prompt outcomes".into();
        let events = session.subscribe();
        let session = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), session.clone());
        Self {
            app,
            id: id.into(),
            session,
            calls,
            events,
            seen: Vec::new(),
            _provider: AbortOnDropHandle::new(provider),
            workspace,
        }
    }

    async fn command(&self, body: Value) -> (StatusCode, Value) {
        let response = crate::chat::handlers::handle_v1_chat_command(
            State(self.app.clone()),
            Path(self.id.clone()),
            body.to_string().into(),
        )
        .await
        .unwrap();
        response_json(response).await
    }

    async fn send(&self, id: &str, text: &str) {
        let (status, body) = self
            .command(json!({"type":"user_message","client_request_id":id,"content":text}))
            .await;
        assert_eq!(
            (status, &body["status"]),
            (StatusCode::ACCEPTED, &json!("queued")),
            "{body}"
        );
    }

    async fn stop(&self, id: &str) {
        let (status, body) = self
            .command(json!({"type":"abort","client_request_id":id}))
            .await;
        assert_eq!(
            (status, body),
            (StatusCode::OK, json!({"status":"aborted"}))
        );
    }

    /// `DELETE /chats/{id}/queue/{prompt}`, with what follows it.
    async fn delete(&self, prompt: &str, query: &str) -> (StatusCode, Value) {
        let request = Request::delete(format!("/v1/chats/{}/queue/{prompt}{query}", self.id))
            .body(Body::empty())
            .unwrap();
        let router = crate::http::routers::make_refact_http_server(self.app.clone());
        response_json(router.oneshot(request).await.unwrap()).await
    }

    async fn stop_exactly(&self, prompt: &str, status: &str) {
        let answer = self.delete(prompt, "?scope=prompt").await;
        assert_eq!(
            answer,
            (StatusCode::OK, json!({"status":status})),
            "{prompt}"
        );
    }

    fn collect(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.seen.push(serde_json::from_str(&event).unwrap());
        }
    }

    /// Only what comes from here on counts.
    fn forget_events(&mut self) {
        self.collect();
        self.seen.clear();
    }

    /// The first event `pick` accepts, whether it came already or comes later.
    async fn event(&mut self, what: &str, pick: impl Fn(&Value) -> bool) -> Value {
        self.collect();
        let mut from = 0;
        loop {
            if let Some(event) = self.seen[from..].iter().find(|event| pick(event)) {
                return event.clone();
            }
            from = self.seen.len();
            let Ok(event) = tokio::time::timeout(LIMIT, self.events.recv()).await else {
                let messages = &self.session.lock().await.messages;
                panic!("timed out: {what}; the chat holds {messages:#?}");
            };
            self.seen
                .push(serde_json::from_str(&event.unwrap()).unwrap());
        }
    }

    async fn outcome(&mut self, prompt: &str) -> Value {
        let event = self
            .event(&format!("the outcome of {prompt}"), |event| {
                of(event, "submission_finished", prompt)
            })
            .await;
        event["event"]["outcome"].clone()
    }

    /// Answers every model request the same way until the prompt has its outcome.
    async fn outcome_answering(&mut self, prompt: &str, answer: impl Fn(Call)) -> Value {
        let calls = &mut self.calls;
        let events = &mut self.events;
        let seen = &mut self.seen;
        within("the outcome", async {
            loop {
                tokio::select! {
                    call = calls.recv() => answer(call.unwrap()),
                    event = events.recv() => {
                        let event: Value = serde_json::from_str(&event.unwrap()).unwrap();
                        seen.push(event);
                        let event = seen.last().unwrap();
                        if of(event, "submission_finished", prompt) {
                            return event["event"]["outcome"].clone();
                        }
                    }
                }
            }
        })
        .await
    }

    async fn waits(&mut self, prompt: &str, waiting: Value) {
        self.event(&format!("{prompt} to wait: {waiting}"), |event| {
            of(event, "submission_waiting", prompt) && event["event"]["waiting"] == waiting
        })
        .await;
    }

    /// What the chat published about the prompt, in order.
    fn story(&mut self, prompt: &str) -> Vec<String> {
        self.collect();
        self.seen
            .iter()
            .filter(|event| event["event"]["request_id"] == prompt)
            .map(|event| {
                let event = &event["event"];
                let kind = event["kind"].as_str().unwrap().replace("submission_", "");
                match kind.as_str() {
                    "waiting" => format!("{kind} {}", event["waiting"]),
                    "finished" => format!("{kind} {}", event["outcome"]["kind"]),
                    _ => kind,
                }
                .replace('"', "")
            })
            .collect()
    }

    async fn row(&self, prompt: &str) -> Value {
        let rows = self.session.lock().await.submission_projections();
        let row = rows.iter().find(|row| row.request_id == prompt).unwrap();
        serde_json::to_value(row).unwrap()
    }

    /// Whether the chat has a message with this text.
    async fn holds(&self, text: &str) -> bool {
        let session = self.session.lock().await;
        let mut messages = session.messages.iter();
        messages.any(|message| message.content.content_text_only() == text)
    }

    /// The next model request.
    async fn call(&mut self) -> Call {
        within("a model request", self.calls.recv()).await.unwrap()
    }

    /// Holds the turn at `point` until the returned gate is opened.
    fn hold_at(&self, point: Point) -> Gate {
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let hook = preamble_hooks::set(&self.id, point, {
            let (entered, resume) = (entered.clone(), resume.clone());
            Arc::new(move || {
                let (entered, resume) = (entered.clone(), resume.clone());
                Box::pin(async move {
                    entered.notify_one();
                    resume.notified().await;
                })
            })
        });
        Gate {
            entered,
            resume,
            _hook: hook,
        }
    }

    /// Holds the next command the chat takes from its queue, before anything is done with it.
    async fn hold_next_command(&self) -> HeldCommand {
        static ONE_AT_A_TIME: AMutex<()> = AMutex::const_new(());
        let held = HeldCommand {
            taken: Arc::new(Notify::new()),
            resume: Arc::new(Notify::new()),
            _alone: ONE_AT_A_TIME.lock().await,
        };
        let gate = (self.id.clone(), held.taken.clone(), held.resume.clone());
        *COMMAND_TAKEN_GATE.lock().unwrap() = Some(gate);
        held
    }

    /// Installs a prompt hook that refuses every message with this word.
    #[cfg(unix)]
    fn refuse(&self, word: &str) {
        let command = format!("if grep -q {word}; then echo refused >&2; exit 2; fi");
        let hook = json!({"hooks":[{"type":"command","command":command}]});
        let hooks = json!({"hooks":{"UserPromptSubmit":[hook]}});
        std::fs::write(
            self.app.gcx.config_dir.join("hooks.yaml"),
            hooks.to_string(),
        )
        .unwrap();
    }

    /// Runs the queue of a chat whose turn was set up by hand.
    async fn run_the_queue(&self) {
        let running = self.session.lock().await.queue_processor_running.clone();
        running.store(true, std::sync::atomic::Ordering::SeqCst);
        let (app, session) = (self.app.clone(), self.session.clone());
        tokio::spawn(crate::chat::queue::process_command_queue(
            app, session, running,
        ));
    }

    async fn pursue_a_goal(&self) {
        let mut session = self.session.lock().await;
        session.install_goal("agent", "keep going", true, Default::default());
        session.goal_set_status(refact_chat_api::GoalStatus::Active);
    }

    /// The chat is saved, its engine dies without another word, and a new one opens the chat.
    async fn reopen(&mut self) {
        self.saved().await;
        self.open_after_a_crash().await;
    }

    /// Waits until the chat's file has everything.
    async fn saved(&self) {
        maybe_save_trajectory_background(self.app.clone(), self.session.clone());
        within("the chat to be saved", async {
            loop {
                let saved = {
                    let session = self.session.lock().await;
                    if !session.trajectory_dirty {
                        return;
                    }
                    let mut saved = Box::pin(session.state_changed.clone().notified_owned());
                    saved.as_mut().enable();
                    saved
                };
                saved.await;
            }
        })
        .await;
    }

    /// The engine died without another word, and a new one opens the chat from its file.
    async fn open_after_a_crash(&mut self) {
        self.app.chat.sessions.write().await.remove(&self.id);
        self.session = crate::chat::session::get_or_create_session_with_trajectory(
            self.app.clone(),
            &self.app.chat.sessions,
            &self.id,
        )
        .await
        .unwrap();
        self.events = self.session.lock().await.subscribe();
        self.seen.clear();
    }

    /// Waits until the processor has nothing left to do; a model request before that is a failure.
    async fn rest_without_model(&mut self) {
        let session = self.session.clone();
        let rest = async {
            loop {
                let changed = {
                    let session = session.lock().await;
                    if session.commands_taken == 0
                        && session.command_queue.is_empty()
                        && session.delivery_wake_sources.is_empty()
                        && session.turn_finished()
                    {
                        return;
                    }
                    let changed = session.state_changed.clone();
                    let mut changed = Box::pin(changed.notified_owned());
                    changed.as_mut().enable();
                    changed
                };
                // Not everything that ends work announces it.
                let _ = tokio::time::timeout(Duration::from_millis(50), changed).await;
            }
        };
        within("the chat to rest", async {
            tokio::select! {
                biased;
                call = self.calls.recv() => panic!("the model was asked: {}", call.unwrap().body),
                _ = rest => {}
            }
        })
        .await;
        assert!(self.calls.try_recv().is_err(), "the model was asked");
    }
}

/// The gate behind it is one for the whole process.
struct HeldCommand {
    taken: Arc<Notify>,
    resume: Arc<Notify>,
    _alone: tokio::sync::MutexGuard<'static, ()>,
}

impl HeldCommand {
    /// The command was taken; it runs after the returned notification.
    async fn taken(self) -> Arc<Notify> {
        within("a command to be taken", self.taken.notified()).await;
        self.resume.clone()
    }
}

impl Drop for HeldCommand {
    fn drop(&mut self) {
        *COMMAND_TAKEN_GATE.lock().unwrap() = None;
    }
}

struct Gate {
    entered: Arc<Notify>,
    resume: Arc<Notify>,
    _hook: preamble_hooks::Installed,
}

impl Gate {
    async fn entered(&self) {
        within("the gate to be reached", self.entered.notified()).await;
    }

    fn open(&self) {
        self.resume.notify_one();
    }
}

fn of(event: &Value, kind: &str, prompt: &str) -> bool {
    event["type"] == "send_event"
        && event["event"]["kind"] == kind
        && event["event"]["request_id"] == prompt
}

async fn response_json<B>(response: hyper::Response<B>) -> (StatusCode, Value)
where
    B: hyper::body::HttpBody,
    B::Error: std::fmt::Debug,
{
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let text = || String::from_utf8_lossy(&body).into_owned().into();
    let body = serde_json::from_slice(&body).unwrap_or_else(|_| text());
    (status, body)
}

#[tokio::test]
async fn a_finished_reply_completes_its_prompt_once() {
    let mut chat = Chat::open("prompt-reply").await;
    chat.send("p1", "hello").await;
    let call = chat.call().await;
    assert!(call.mentions("hello"));
    call.text("hi there");
    let outcome = chat.outcome("p1").await;
    let (asked, reply) = {
        let session = chat.session.lock().await;
        let reply = session.messages.last().unwrap();
        assert_eq!(reply.content.content_text_only(), "hi there");
        let asked = session.messages.iter().rfind(|m| m.role == "user").unwrap();
        (asked.message_id.clone(), reply.message_id.clone())
    };
    let expected = json!({"kind":"completed","finish_reason":"stop","last_message_id":reply});
    assert_eq!(outcome, expected);
    chat.rest_without_model().await;
    assert_eq!(
        chat.story("p1"),
        ["accepted", "saved", "finished completed"]
    );
    assert_eq!(
        chat.row("p1").await,
        json!({"request_id":"p1","state":"saved","message_id":asked,"outcome":expected})
    );
    // Nothing that belongs to the prompt follows its outcome.
    let finished = |event: &Value| of(event, "submission_finished", "p1");
    let last = chat.seen.iter().position(finished).unwrap();
    let after = &chat.seen[last..];
    assert!(!after.iter().any(|event| event["type"] == "message_added"));
}

#[tokio::test]
async fn an_unfinished_reply_never_completes_its_prompt() {
    for (name, text, finish_reason, kind) in [
        ("empty-refusal", "", "content_filter", "refused"),
        ("cut-off-refusal", "I can", "content_filter", "refused"),
        ("empty", "", "stop", "failed"),
        ("length", "and then", "length", "max_tokens"),
        (
            "full-context",
            "and then",
            "model_context_window_exceeded",
            "max_tokens",
        ),
        ("paused", "and then", "pause_turn", "failed"),
    ] {
        let mut chat = Chat::open(&format!("prompt-{name}")).await;
        chat.send("p1", "hello").await;
        let outcome = chat
            .outcome_answering("p1", |call| call.finish(text, finish_reason))
            .await;
        assert_eq!(outcome["kind"], kind, "{name}: {outcome}");
        assert_eq!(outcome["finish_reason"], finish_reason, "{name}: {outcome}");
        chat.rest_without_model().await;
        assert_eq!(chat.story("p1").len(), 3, "{name}: {:?}", chat.story("p1"));
    }
}

#[tokio::test]
async fn a_provider_error_fails_the_prompt_with_its_reason() {
    let mut chat = Chat::open("prompt-provider-error").await;
    chat.send("p1", "hello").await;
    let refusal = json!({"error":{"message":"no such model","type":"invalid_request_error"}});
    let outcome = chat
        .outcome_answering("p1", |call| {
            call.raw("400 Bad Request", "application/json", &refusal.to_string())
        })
        .await;
    assert_eq!(outcome["kind"], "failed", "{outcome}");
    assert!(outcome["code"].is_string(), "{outcome}");
    assert!(
        outcome["message"]
            .as_str()
            .unwrap()
            .contains("no such model"),
        "{outcome}"
    );
}

#[tokio::test]
async fn stop_while_the_reply_is_prepared_sends_nothing_to_the_model() {
    for (point, exactly) in [
        (Point::BeforeInstall, false),
        (Point::BeforeInstall, true),
        (Point::BeforeDispatch, false),
        (Point::BeforeDispatch, true),
        (Point::BeforeProviderAdmission, false),
        (Point::BeforeProviderAdmission, true),
    ] {
        let mut chat = Chat::open("prompt-stop-in-preparation").await;
        // As in every ordinary chat: until a request was sent, each message prepares the
        // instructions again.
        chat.session.lock().await.thread.include_project_info = true;
        let gate = chat.hold_at(point);
        chat.send("p1", "hello").await;
        gate.entered().await;
        assert!(chat
            .session
            .lock()
            .await
            .messages
            .iter()
            .any(|m| m.role == "user"));
        if exactly {
            chat.stop_exactly("p1", "stopping").await;
        } else {
            chat.stop("stop").await;
        }
        gate.open();
        let outcome = chat.outcome("p1").await;
        assert_eq!(
            (&outcome["kind"], &outcome["code"]),
            (&json!("cancelled"), &json!("stopped"))
        );
        chat.rest_without_model().await;
        drop(gate);
        // The stop does not reach the next prompt.
        chat.send("p2", "again").await;
        chat.call().await.text("here");
        assert_eq!(chat.outcome("p2").await["kind"], "completed");
    }
}

/// What the last turn left in the background shares its mark, and is ended from outside when the chat
/// gets another worktree.
#[tokio::test]
async fn a_job_that_was_ended_does_not_stop_the_next_message() {
    let mut chat = Chat::open("prompt-after-an-ended-job").await;
    {
        let mut session = chat.session.lock().await;
        // The instructions are prepared again, as after a compaction.
        session.thread.include_project_info = true;
        let mark = &session.execution_abort;
        mark.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    chat.send("p1", "hello").await;
    chat.call().await.text("hello");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
}

#[tokio::test]
async fn an_exact_stop_ends_the_running_prompt_and_not_the_next_one() {
    let mut chat = Chat::open("prompt-stop-running").await;
    chat.send("p1", "first").await;
    let first = chat.call().await;
    chat.send("p2", "second").await;
    chat.stop_exactly("p1", "stopping").await;
    first.text("too late");
    assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
    let second = chat.call().await;
    assert!(second.mentions("second"));
    second.text("done");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
    assert_eq!(chat.row("p1").await["joined_to"], Value::Null);

    // A stop that comes late reports what happened and touches nothing.
    chat.send("p3", "third").await;
    let third = chat.call().await;
    let (status, answer) = chat.delete("p2", "?scope=prompt").await;
    assert_eq!(
        (status, &answer["status"]),
        (StatusCode::OK, &json!("finished"))
    );
    assert_eq!(answer["outcome"], chat.row("p2").await["outcome"]);
    third.text("still here");
    assert_eq!(chat.outcome("p3").await["kind"], "completed");
}

#[tokio::test]
async fn stopping_the_chat_ends_the_queued_prompts_too() {
    let mut chat = Chat::open("prompt-stop-all").await;
    chat.send("p1", "first").await;
    let _running = chat.call().await;
    chat.send("p2", "second").await;
    chat.stop("stop").await;
    for prompt in ["p1", "p2"] {
        assert_eq!(chat.outcome(prompt).await["kind"], "cancelled", "{prompt}");
    }
    chat.rest_without_model().await;
}

#[tokio::test]
async fn a_queued_prompt_is_dequeued_and_an_unscoped_delete_never_stops_a_running_one() {
    let mut chat = Chat::open("prompt-dequeue").await;
    chat.send("p1", "first").await;
    let first = chat.call().await;
    chat.send("p2", "second").await;
    chat.stop_exactly("p2", "dequeued").await;
    assert_eq!(chat.outcome("p2").await["kind"], "cancelled");
    assert_eq!(
        chat.story("p2"),
        ["accepted", "cancelled", "finished cancelled"]
    );
    let missing = (StatusCode::NOT_FOUND, json!({"status":"not_found"}));
    assert_eq!(chat.delete("p1", "").await, missing);
    assert_eq!(chat.delete("nobody", "?scope=prompt").await, missing);
    assert_eq!(
        chat.delete("p1", "?scope=chat").await.0,
        StatusCode::BAD_REQUEST
    );
    first.text("undisturbed");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
    chat.rest_without_model().await;
}

#[tokio::test]
async fn a_prompt_sent_while_a_tool_runs_joins_the_turn() {
    let mut chat = Chat::open("prompt-steering").await;
    chat.send("p1", "first").await;
    let call = chat.call().await;
    chat.send("p2", "second").await;
    call.tool("t1", "get_goal", json!({}));
    let call = chat.call().await;
    assert!(call.mentions("first") && call.mentions("second"));
    assert_eq!(chat.row("p1").await["joined_to"], "p2");
    assert_eq!(chat.row("p1").await["outcome"], Value::Null);
    call.text("both answered");
    let outcome = chat.outcome("p1").await;
    assert_eq!(outcome["kind"], "completed");
    assert_eq!(chat.outcome("p2").await, outcome);
    chat.rest_without_model().await;
    assert_eq!(
        chat.story("p1"),
        ["accepted", "saved", "finished completed"]
    );
    assert_eq!(
        chat.story("p2"),
        ["accepted", "saved", "finished completed"]
    );
}

#[tokio::test]
async fn stopping_one_of_two_joined_prompts() {
    for (stopped, status) in [("p1", "finished"), ("p2", "stopping")] {
        let mut chat = Chat::open(&format!("prompt-joined-{stopped}")).await;
        chat.send("p1", "first").await;
        let call = chat.call().await;
        chat.send("p2", "second").await;
        call.tool("t1", "get_goal", json!({}));
        let call = chat.call().await;
        let (code, answer) = chat.delete(stopped, "?scope=prompt").await;
        assert_eq!((code, &answer["status"]), (StatusCode::OK, &json!(status)));
        call.text("answered");
        assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
        // The turn belongs to the later prompt.
        let later = if stopped == "p1" {
            "completed"
        } else {
            "cancelled"
        };
        assert_eq!(chat.outcome("p2").await["kind"], later);
        chat.rest_without_model().await;
    }
}

#[tokio::test]
async fn a_prompt_queued_behind_a_finished_reply_is_answered_on_its_own() {
    let mut chat = Chat::open("prompt-after-reply").await;
    chat.send("p1", "first").await;
    let call = chat.call().await;
    chat.send("p2", "second").await;
    call.text("one");
    let first = chat.outcome("p1").await;
    assert_eq!(first["kind"], "completed");
    chat.call().await.text("two");
    let second = chat.outcome("p2").await;
    assert_eq!(second["kind"], "completed");
    assert_ne!(first["last_message_id"], second["last_message_id"]);
    assert_eq!(chat.row("p1").await["joined_to"], Value::Null);
}

/// The turn of `p1` has yielded to `p2`, which is taken up and prepared only after the returned
/// notification.
async fn steer_with_a_second_prompt(chat: &mut Chat) -> Arc<Notify> {
    chat.send("p1", "first").await;
    let call = chat.call().await;
    let second = chat.hold_next_command().await;
    chat.send("p2", "second").await;
    call.tool("t1", "get_goal", json!({}));
    second.taken().await
}

#[tokio::test]
async fn a_turn_whose_steering_prompt_is_withdrawn_goes_on() {
    let mut chat = Chat::open("prompt-steering-withdrawn").await;
    let resume = steer_with_a_second_prompt(&mut chat).await;
    chat.stop_exactly("p2", "stopping").await;
    resume.notify_one();
    assert_eq!(chat.outcome("p2").await["kind"], "cancelled");
    let call = chat.call().await;
    assert!(call.mentions("first") && !call.mentions("second"));
    call.text("done");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
}

/// An editor's cancel stops all its prompts at once, so they can come in any order. Somebody else
/// may have stopped the chat before.
#[tokio::test]
async fn a_turn_whose_prompts_are_all_stopped_while_one_is_prepared_is_over() {
    for (name, prompts, stop_the_chat) in [
        ("last-first", ["p2", "p1"], false),
        ("first-first", ["p1", "p2"], false),
        ("after-all", ["p2", "p1"], true),
    ] {
        let mut chat = Chat::open(&format!("prompt-steering-stop-{name}")).await;
        let resume = steer_with_a_second_prompt(&mut chat).await;
        if stop_the_chat {
            chat.stop("stop").await;
        }
        for prompt in prompts {
            let answer = chat.delete(prompt, "?scope=prompt").await;
            assert_eq!(answer.0, StatusCode::OK, "{name}: {}", answer.1);
        }
        resume.notify_one();
        for prompt in prompts {
            assert_eq!(chat.outcome(prompt).await["kind"], "cancelled", "{name}");
        }
        chat.rest_without_model().await;
        // Nothing of the stop is left for a turn that belongs to no prompt.
        let again = json!({"type":"regenerate","client_request_id":"r1"});
        assert_eq!(chat.command(again).await.0, StatusCode::ACCEPTED);
        assert!(chat.call().await.mentions("first"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_turn_that_made_way_for_a_refused_prompt_goes_on_only_for_its_own() {
    for stopped in [true, false] {
        let mut chat = Chat::open(&format!("prompt-steering-refused-{stopped}")).await;
        chat.refuse("second");
        let resume = steer_with_a_second_prompt(&mut chat).await;
        if stopped {
            assert_eq!(chat.delete("p1", "?scope=prompt").await.0, StatusCode::OK);
        }
        resume.notify_one();
        assert_eq!(chat.outcome("p2").await["kind"], "not_started");
        if stopped {
            assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
        } else {
            let call = chat.call().await;
            assert!(call.mentions("first") && !call.mentions("second"));
            call.text("done");
            assert_eq!(chat.outcome("p1").await["kind"], "completed");
        }
        chat.rest_without_model().await;
    }
}

#[tokio::test]
async fn a_priority_prompt_supersedes_the_running_one() {
    let mut chat = Chat::open("prompt-priority").await;
    chat.send("p1", "first").await;
    let first = chat.call().await;
    let urgent = json!({"type":"user_message","client_request_id":"p2","content":"second",
        "priority":true});
    assert_eq!(chat.command(urgent).await.0, StatusCode::ACCEPTED);
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["code"]),
        (&json!("cancelled"), &json!("superseded"))
    );
    first.text("too late");
    let second = chat.call().await;
    assert!(second.mentions("second"));
    second.text("done");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
    assert_eq!(chat.story("p1").len(), 3);
}

/// Has the model call a tool that needs the user's approval; returns the `pause_id`.
async fn ask_for_approval(chat: &mut Chat) -> String {
    chat.session.lock().await.thread.mode = "asking".into();
    chat.send("p1", "what is the goal?").await;
    chat.call().await.tool("t1", "get_goal", json!({}));
    let asked = chat
        .event("the approval", |event| event["type"] == "pause_required")
        .await;
    chat.waits("p1", json!("tool_approval")).await;
    let pause = asked["pause_id"].as_str().unwrap().to_owned();
    assert_eq!(
        chat.session.lock().await.runtime.pause_id.as_ref(),
        Some(&pause)
    );
    pause
}

fn decide(id: &str, accepted: bool, pause: &str) -> Value {
    json!({"type":"tool_decisions","client_request_id":id,"expected_pause_id":pause,
        "decisions":[{"tool_call_id":"t1","accepted":accepted}]})
}

#[tokio::test]
async fn an_approval_answers_only_the_pause_it_was_given_for_and_the_prompt_goes_on() {
    let mut chat = Chat::open("prompt-approval").await;
    let pause = ask_for_approval(&mut chat).await;
    let (status, refused) = chat.command(decide("late", true, "an earlier pause")).await;
    assert_eq!(
        (status, &refused["code"]),
        (StatusCode::CONFLICT, &json!("pause_changed"))
    );
    {
        let session = chat.session.lock().await;
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert!(session.command_queue.is_empty());
    }
    let (status, _) = chat.command(decide("yes", true, &pause)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let call = chat.call().await;
    assert_eq!(chat.row("p1").await["waiting"], Value::Null);
    assert!(chat.session.lock().await.runtime.pause_id.is_none());
    call.text("there is none");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
    chat.rest_without_model().await;
    assert_eq!(
        chat.story("p1"),
        [
            "accepted",
            "saved",
            "waiting tool_approval",
            "waiting null",
            "finished completed"
        ]
    );
    let (status, refused) = chat.command(decide("again", true, &pause)).await;
    assert_eq!(
        (status, &refused["code"]),
        (StatusCode::CONFLICT, &json!("pause_changed"))
    );
}

#[tokio::test]
async fn a_rejected_tool_call_declines_the_prompt() {
    let mut chat = Chat::open("prompt-declined").await;
    let pause = ask_for_approval(&mut chat).await;
    assert_eq!(
        chat.command(decide("no", false, &pause)).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(chat.outcome("p1").await["kind"], "declined");
    chat.rest_without_model().await;
}

#[tokio::test]
async fn a_stopped_approval_can_not_be_given_any_more() {
    for exactly in [true, false] {
        let mut chat = Chat::open("prompt-stop-approval").await;
        let pause = ask_for_approval(&mut chat).await;
        if exactly {
            chat.stop_exactly("p1", "stopping").await;
        } else {
            chat.stop("stop").await;
        }
        assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
        assert_eq!(
            chat.command(decide("late", true, &pause)).await.0,
            StatusCode::CONFLICT
        );
        chat.rest_without_model().await;
        let session = chat.session.lock().await;
        let result = session
            .messages
            .iter()
            .find(|m| m.tool_call_id == "t1")
            .unwrap();
        assert!(result.content.content_text_only().contains("cancelled"));
    }
}

fn question() -> Value {
    json!({"questions":[{"id":"q","type":"free_text","text":"Which one?"}]})
}

async fn ask_a_question(chat: &mut Chat) {
    chat.send("p1", "which one?").await;
    chat.call().await.tool("t1", "ask_questions", question());
    chat.waits("p1", json!("question")).await;
}

fn answer(question: &str) -> Value {
    json!({"type":"answer_questions","client_request_id":format!("answer-{question}"),
        "tool_call_id":question,"answers":[{"id":"q","answer":"the blue one"}]})
}

/// The question that `call` asked keeps `p1` open until the answer to it is worked on.
async fn answer_the_open_question(chat: &mut Chat, call: &str) {
    let next = chat
        .event("the question or the outcome", |event| {
            of(event, "submission_finished", "p1")
                || of(event, "submission_waiting", "p1") && event["event"]["waiting"] == "question"
        })
        .await;
    assert_eq!(next["event"]["waiting"], "question", "{next}");
    let (status, body) = chat.command(answer(call)).await;
    assert!(status.is_success(), "{body}");
    let step = chat.call().await;
    assert!(step.mentions("the blue one"));
    assert_eq!(chat.row("p1").await["outcome"], Value::Null);
    step.text("blue it is");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
    assert!(chat.story(&format!("answer-{call}")).is_empty());
}

#[tokio::test]
async fn a_question_asked_next_to_an_approved_call_keeps_the_prompt_open() {
    let mut chat = Chat::open("prompt-question-approval").await;
    chat.session.lock().await.thread.mode = "asking".into();
    chat.send("p1", "look and ask me").await;
    chat.call().await.tools(&[
        ("t1", "get_goal", json!({})),
        ("t2", "ask_questions", question()),
    ]);
    let asked = chat
        .event("the approval", |event| event["type"] == "pause_required")
        .await;
    let approval = decide("yes", true, asked["pause_id"].as_str().unwrap());
    assert_eq!(chat.command(approval).await.0, StatusCode::ACCEPTED);
    answer_the_open_question(&mut chat, "t2").await;
}

#[tokio::test]
async fn a_question_asked_next_to_a_new_goal_keeps_the_prompt_open() {
    let mut chat = Chat::open("prompt-question-goal").await;
    // The goals of this mode start paused, so nothing but the answer continues the chat.
    chat.session.lock().await.thread.mode = "plan".into();
    chat.send("p1", "plan it and ask me").await;
    chat.call().await.tools(&[
        ("t1", "set_goal", json!({"content":"Paint the shed"})),
        ("t2", "ask_questions", question()),
    ]);
    answer_the_open_question(&mut chat, "t2").await;
}

#[tokio::test]
async fn a_question_stays_open_while_the_model_talks_about_something_else() {
    let mut chat = Chat::open("prompt-question-news").await;
    ask_a_question(&mut chat).await;
    deliver_news(&chat).await;
    let call = chat.call().await;
    assert!(call.mentions(NEWS));
    call.text("good to know");
    chat.rest_without_model().await;
    answer_the_open_question(&mut chat, "t1").await;
}

/// To answer one question is not to send a message instead of answering the other.
#[tokio::test]
async fn a_prompt_stays_open_until_each_of_its_questions_is_answered() {
    for (first, last) in [("t1", "t2"), ("t2", "t1")] {
        let mut chat = Chat::open(&format!("prompt-two-questions-{first}")).await;
        ask_a_question(&mut chat).await;
        deliver_news(&chat).await;
        let call = chat.call().await;
        chat.forget_events();
        call.tool("t2", "ask_questions", question());
        chat.waits("p1", json!("question")).await;
        let (status, body) = chat.command(answer(first)).await;
        assert!(status.is_success(), "{body}");
        let call = chat.call().await;
        chat.forget_events();
        call.text("noted");
        answer_the_open_question(&mut chat, last).await;
    }
}

/// What continues a turn may have to make way for a message before the model is asked.
#[tokio::test]
async fn a_continued_turn_that_makes_way_for_a_message_ends_together_with_it() {
    for continued_by in ["answer", "news"] {
        let mut chat = Chat::open(&format!("prompt-makes-way-{continued_by}")).await;
        if continued_by == "answer" {
            ask_a_question(&mut chat).await;
        } else {
            park(&mut chat, "agents").await;
        }
        let continued = chat.hold_next_command().await;
        if continued_by == "answer" {
            let (status, body) = chat.command(answer("t1")).await;
            assert!(status.is_success(), "{body}");
        } else {
            deliver_news(&chat).await;
        }
        let resume = continued.taken().await;
        chat.send("p2", "second").await;
        resume.notify_one();
        let call = chat.call().await;
        assert!(call.mentions("second"));
        let row = chat.row("p1").await;
        assert_eq!(row["outcome"], Value::Null, "{continued_by}");
        call.text("done with both");
        let outcome = chat.outcome("p2").await;
        assert_eq!(outcome["kind"], "completed");
        assert_eq!(chat.outcome("p1").await, outcome, "{continued_by}");
    }
}

/// The refused message stays in the chat, hidden from the model.
#[cfg(unix)]
#[tokio::test]
async fn a_refused_message_leaves_the_question_open() {
    let mut chat = Chat::open("prompt-question-refused").await;
    chat.refuse("second");
    ask_a_question(&mut chat).await;
    chat.send("p2", "second").await;
    assert_eq!(chat.outcome("p2").await["kind"], "not_started");
    answer_the_open_question(&mut chat, "t1").await;
}

/// The turn of `p1` waits for agents to finish or for its timer, which is up to others to tell.
async fn park(chat: &mut Chat, waiting: &str) {
    ask_a_question(chat).await;
    {
        let mut session = chat.session.lock().await;
        session.cancel_pending_questions();
        if waiting == "agents" {
            session.waiting_for_card_ids = vec!["T-1".into()];
        } else {
            session.wake_up_at = Some(chrono::Utc::now() + chrono::Duration::hours(1));
        }
        session.queue_notify.notify_one();
    }
    chat.waits("p1", json!(waiting)).await;
}

const NEWS: &str = "an agent has finished";

/// What wakes a chat at the end of a wait, or in the middle of anything.
async fn deliver_news(chat: &Chat) {
    let news = crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        "test",
        json!({}),
        NEWS,
    );
    let delivery = refact_core::chat_types::PendingDelivery::new(
        vec![news],
        refact_core::chat_types::PushMode::Append,
        "test",
        true,
    );
    crate::chat::delivery::deliver_to_chat(chat.app.clone(), &chat.id, delivery)
        .await
        .unwrap();
}

/// The wait is over, and the work that follows still belongs to `p1`.
async fn wake(chat: &mut Chat) {
    deliver_news(chat).await;
    let call = chat.call().await;
    assert!(call.mentions(NEWS));
    let row = chat.row("p1").await;
    assert_eq!(
        (&row["outcome"], &row["waiting"]),
        (&json!(null), &json!(null))
    );
    call.text("all done");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
}

#[tokio::test]
async fn a_prompt_that_waits_for_agents_or_a_timer_ends_with_the_work_that_follows() {
    for waiting in ["agents", "timer"] {
        let mut chat = Chat::open(&format!("prompt-waits-for-{waiting}")).await;
        park(&mut chat, waiting).await;
        chat.rest_without_model().await;
        wake(&mut chat).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_message_that_is_never_answered_leaves_the_wait_as_it_was() {
    for (waiting, refused) in [
        ("agents", true),
        ("agents", false),
        ("timer", true),
        ("timer", false),
    ] {
        let mut chat = Chat::open(&format!("prompt-waits-on-{waiting}-{refused}")).await;
        if refused {
            chat.refuse("second");
        }
        park(&mut chat, waiting).await;
        let wait = |session: &ChatSession| {
            let cards = session.waiting_for_card_ids.clone();
            (session.runtime.state, session.wake_up_at, cards)
        };
        let before = wait(&*chat.session.lock().await);
        let second = chat.hold_next_command().await;
        chat.send("p2", "second").await;
        let resume = second.taken().await;
        if !refused {
            chat.stop_exactly("p2", "stopping").await;
        }
        resume.notify_one();
        let ended = if refused { "not_started" } else { "cancelled" };
        assert_eq!(chat.outcome("p2").await["kind"], ended);
        assert_eq!(wait(&*chat.session.lock().await), before, "{waiting}");
        wake(&mut chat).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_stopped_prompt_leaves_no_timer_behind() {
    let mut chat = Chat::open("prompt-timer-stopped").await;
    chat.refuse("second");
    park(&mut chat, "timer").await;
    let second = chat.hold_next_command().await;
    chat.send("p2", "second").await;
    let resume = second.taken().await;
    assert_eq!(chat.delete("p1", "?scope=prompt").await.0, StatusCode::OK);
    resume.notify_one();
    assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
    assert_eq!(chat.outcome("p2").await["kind"], "not_started");
    chat.rest_without_model().await;
    assert!(chat.session.lock().await.wake_up_at.is_none());
}

/// The planner may pause a worker whose last step is just ending.
#[test]
fn a_completed_run_does_not_wait_for_the_planner() {
    let mut session = ChatSession::new("prompt-planner-pause".into());
    session.begin_prompt_for_test("p1");
    let reply = crate::call_validation::ChatMessage::new("assistant".into(), "done".into());
    session.note_prompt_reply(None, Some(&reply));
    session.set_planner_pause(chrono::Utc::now().to_rfc3339(), None);
    assert!(!session.settle_prompts());
    let waiting = session.submission_projections()[0].waiting;
    assert_eq!(waiting, Some(refact_chat_api::PromptWait::PlannerPause));
    session.set_runtime_state(SessionState::Completed, None);
    assert!(session.settle_prompts());
    let outcome = session.submission_projections()[0].outcome.clone().unwrap();
    assert_eq!(outcome.kind, refact_chat_api::PromptOutcomeKind::Completed);
}

/// The engine also pauses a turn it cannot go on with: nobody is asked, and nothing resumes it.
#[test]
fn a_pause_that_asks_for_nothing_is_no_wait() {
    for asks in [true, false] {
        let mut session = ChatSession::new("prompt-pause".into());
        session.begin_prompt_for_test("p1");
        session.set_runtime_state(SessionState::Paused, Some("Session busy".into()));
        if asks {
            session.runtime.pause_reasons = vec![crate::chat::types::PauseReason {
                reason_type: "confirmation".into(),
                tool_name: "rm".into(),
                command: "rm".into(),
                rule: "ask".into(),
                tool_call_id: "t1".into(),
                integr_config_path: None,
            }];
        }
        assert_eq!(session.settle_prompts(), !asks);
        let row = serde_json::to_value(&session.submission_projections()[0]).unwrap();
        if asks {
            assert_eq!(row["waiting"], "tool_approval");
        } else {
            let outcome = &row["outcome"];
            assert_eq!(
                (&outcome["kind"], &outcome["message"]),
                (&json!("not_started"), &json!("Session busy"))
            );
        }
    }
}

fn review_receipt(chat: &str) -> crate::tool_jobs::JobReceipt {
    serde_json::from_value(json!({"job_id":"j","chat_id":chat,"tool_call_id":"",
        "tool_name":"review_readiness","model":"","turn_id":"n","status":"running",
        "result_url":"","cancel_url":""}))
    .unwrap()
}

/// The turn of these prompts waits until Review is prepared, as a generation leaves it.
async fn wait_for_review(chat: &mut Chat, prompts: &[&str]) {
    {
        let mut session = chat.session.lock().await;
        for prompt in prompts {
            session.begin_prompt_for_test(prompt);
            session.add_message(crate::call_validation::ChatMessage::new(
                "user".into(),
                format!("the text of {prompt}"),
            ));
        }
        session.review_readiness_pending = Some(ReviewReadinessContinuation {
            turn_nonce: "n".into(),
            receipt: review_receipt(&chat.id),
            command: session.active_command.clone(),
            goal_wake: None,
            recovery: None,
            turn_settings: None,
            trajectory_version: session.trajectory_version,
            thread_fingerprint: serde_json::to_value(&session.thread).unwrap(),
            cancelled: Default::default(),
            ready: false,
        });
    }
    chat.run_the_queue().await;
    for prompt in prompts {
        chat.waits(prompt, json!("readiness")).await;
    }
}

#[tokio::test]
async fn stopping_an_overtaken_prompt_leaves_the_later_one_waiting_for_review() {
    let mut chat = Chat::open("prompt-review-overtaken").await;
    wait_for_review(&mut chat, &["p1", "p2"]).await;
    assert_eq!(chat.delete("p1", "?scope=prompt").await.0, StatusCode::OK);
    assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
    {
        let mut session = chat.session.lock().await;
        session.review_readiness_pending.as_mut().unwrap().ready = true;
        session.queue_notify.notify_one();
    }
    chat.call().await.text("reviewed");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
}

#[tokio::test]
async fn a_message_joins_a_prompt_that_waits_for_review() {
    let mut chat = Chat::open("prompt-review-joined").await;
    wait_for_review(&mut chat, &["p1"]).await;
    chat.send("p2", "second").await;
    let call = chat.call().await;
    assert!(call.mentions("the text of p1") && call.mentions("second"));
    call.text("reviewed");
    let outcome = chat.outcome("p2").await;
    assert_eq!(outcome["kind"], "completed");
    assert_eq!(chat.outcome("p1").await, outcome);
}

#[cfg(unix)]
#[tokio::test]
async fn a_prompt_that_waited_for_review_goes_on_without_a_message_that_is_given_up() {
    for refused in [true, false] {
        let mut chat = Chat::open(&format!("prompt-review-kept-{refused}")).await;
        if refused {
            chat.refuse("second");
        }
        wait_for_review(&mut chat, &["p1"]).await;
        let second = chat.hold_next_command().await;
        chat.send("p2", "second").await;
        let resume = second.taken().await;
        if !refused {
            chat.stop_exactly("p2", "stopping").await;
        }
        resume.notify_one();
        let ended = if refused { "not_started" } else { "cancelled" };
        assert_eq!(chat.outcome("p2").await["kind"], ended);
        let call = chat.call().await;
        assert!(call.mentions("the text of p1") && !call.mentions("second"));
        call.text("reviewed");
        assert_eq!(chat.outcome("p1").await["kind"], "completed");
    }
}

/// A turn may have to wait for a preparation before it asks the model. This one fails at once: the
/// crate that does the work is not part of these tests.
#[tokio::test]
async fn a_prompt_whose_preparation_fails_has_not_started() {
    let mut chat = Chat::open("prompt-readiness").await;
    {
        let mut session = chat.session.lock().await;
        session.begin_prompt_for_test("p1");
        session.start_stream().unwrap();
    }
    chat.run_the_queue().await;
    let (app, session) = (chat.app.clone(), chat.session.clone());
    let receipt = review_receipt(&chat.id);
    crate::chat::generation::park_review_readiness(app, session, receipt, "n".into(), None).await;
    let outcome = chat.outcome("p1").await;
    assert_eq!(outcome["kind"], "not_started", "{outcome}");
    chat.waits("p1", json!("readiness")).await;
    chat.rest_without_model().await;
}

/// Nobody can tell what became of such a turn, except that it is over.
#[tokio::test]
async fn a_turn_that_panics_ends_its_prompt_and_not_the_chat() {
    let mut chat = Chat::open("prompt-panic").await;
    let bug = Arc::new(|| {
        let bug: futures::future::BoxFuture<'static, ()> =
            Box::pin(async { panic!("a bug in the turn") });
        bug
    });
    let bug = preamble_hooks::set(&chat.id, Point::BeforeDispatch, bug);
    chat.send("p1", "hello").await;
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["code"]),
        (&json!("unknown"), &json!("turn_interrupted"))
    );
    chat.rest_without_model().await;
    drop(bug);
    chat.send("p2", "again").await;
    chat.call().await.text("here");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
}

#[tokio::test]
async fn a_turn_that_compacts_the_chat_still_answers_its_prompt() {
    let mut chat = Chat::open("prompt-compaction").await;
    chat.send("p1", "look around").await;
    let full = json!({"error":{"message":"context_length_exceeded: maximum context length exceeded",
        "code":"context_length_exceeded"}});
    let call = chat.call().await;
    call.raw("400 Bad Request", "application/json", &full.to_string());
    chat.call().await.text(
        "<summary>Earlier work reviewed.</summary>\
         <handoff_message>Continue the current task.</handoff_message>",
    );
    let call = chat.call().await;
    assert!(call.mentions("Earlier work reviewed."));
    assert_eq!(chat.row("p1").await["outcome"], Value::Null);
    call.text("looked around");
    let outcome = chat.outcome("p1").await;
    let session = chat.session.lock().await;
    assert_eq!(
        (&outcome["kind"], &outcome["last_message_id"]),
        (
            &json!("completed"),
            &json!(session.messages.last().unwrap().message_id)
        )
    );
}

#[tokio::test]
async fn an_exact_stop_withdraws_the_open_question_and_pauses_the_goal() {
    let mut chat = Chat::open("prompt-question-stop").await;
    ask_a_question(&mut chat).await;
    chat.pursue_a_goal().await;
    chat.stop_exactly("p1", "stopping").await;
    assert_eq!(chat.outcome("p1").await["kind"], "cancelled");
    nothing_is_asked_or_pursued(&chat).await;
}

/// Whoever shows the question has to take it away.
#[tokio::test]
async fn the_clients_hear_that_an_exact_stop_withdrew_the_question() {
    let mut chat = Chat::open("prompt-question-stop-told").await;
    ask_a_question(&mut chat).await;
    chat.stop_exactly("p1", "stopping").await;
    chat.event("a snapshot without an open question", |event| {
        event["type"] == "snapshot" && event["pending_questions"][0]["status"] == "cancelled"
    })
    .await;
}

async fn nothing_is_asked_or_pursued(chat: &Chat) {
    let session = chat.session.lock().await;
    assert_eq!(
        session.goal_status,
        Some(refact_chat_api::GoalStatus::Stopped)
    );
    let pending = refact_chat_api::PendingQuestionStatus::Pending;
    assert!(session
        .pending_questions
        .iter()
        .all(|set| set.status != pending));
}

/// An editor's cancel stops all its prompts at once, so they can come in any order.
#[tokio::test]
async fn stopping_all_prompts_while_one_is_prepared_withdraws_the_open_question() {
    for prompts in [["p2", "p1"], ["p1", "p2"]] {
        let mut chat = Chat::open(&format!("prompt-question-stop-{}", prompts[0])).await;
        ask_a_question(&mut chat).await;
        chat.pursue_a_goal().await;
        let second = chat.hold_next_command().await;
        chat.send("p2", "second").await;
        let resume = second.taken().await;
        for prompt in prompts {
            let answer = chat.delete(prompt, "?scope=prompt").await;
            assert_eq!(answer.0, StatusCode::OK, "{prompts:?}: {}", answer.1);
        }
        nothing_is_asked_or_pursued(&chat).await;
        resume.notify_one();
        for prompt in prompts {
            assert_eq!(chat.outcome(prompt).await["kind"], "cancelled");
        }
        chat.rest_without_model().await;
        // The stop does not reach what comes after it.
        chat.send("p3", "something else").await;
        chat.call().await.text("here");
        assert_eq!(chat.outcome("p3").await["kind"], "completed");
    }
}

#[tokio::test]
async fn a_message_sent_instead_of_an_answer_joins_the_waiting_prompt() {
    let mut chat = Chat::open("prompt-question-next").await;
    ask_a_question(&mut chat).await;
    chat.send("p2", "the blue one").await;
    let call = chat.call().await;
    assert_eq!(chat.row("p1").await["joined_to"], "p2");
    assert_eq!(chat.row("p1").await["waiting"], Value::Null);
    call.text("blue it is");
    let outcome = chat.outcome("p2").await;
    assert_eq!(outcome["kind"], "completed");
    assert_eq!(chat.outcome("p1").await, outcome);
}

/// `p1` led to the question and is over, because the engine that worked on it is gone.
async fn ask_and_reopen(id: &str) -> Chat {
    let mut chat = Chat::open(id).await;
    ask_a_question(&mut chat).await;
    chat.reopen().await;
    assert_eq!(chat.row("p1").await["outcome"]["kind"], "unknown");
    chat
}

/// The answer to `t1`, which the model gets.
async fn answer_alone(chat: &mut Chat) -> Call {
    let (status, body) = chat.command(answer("t1")).await;
    assert!(status.is_success(), "{body}");
    let step = chat.call().await;
    assert!(step.mentions("the blue one"));
    step
}

#[tokio::test]
async fn an_answer_that_no_prompt_waits_for_has_an_outcome_of_its_own() {
    let mut chat = ask_and_reopen("prompt-answer-alone").await;
    let step = answer_alone(&mut chat).await;
    // Whoever sees the answer in the chat knows by then that an outcome follows.
    chat.collect();
    let mut events = chat.seen.iter();
    let first = events.find(|event| {
        of(event, "submission_accepted", "answer-t1") || event["type"] == "message_added"
    });
    assert_eq!(first.unwrap()["type"], "send_event", "{first:?}");
    let row = chat.row("answer-t1").await;
    assert_eq!(
        (&row["state"], &row["outcome"]),
        (&json!("saved"), &json!(null))
    );
    step.text("blue it is");
    let outcome = chat.outcome("answer-t1").await;
    let reply = chat.session.lock().await.messages.last().unwrap().clone();
    assert_eq!(
        (&outcome["kind"], &outcome["last_message_id"]),
        (&json!("completed"), &json!(reply.message_id))
    );
    chat.rest_without_model().await;
    assert_eq!(
        chat.story("answer-t1"),
        ["accepted", "saved", "finished completed"]
    );
}

#[tokio::test]
async fn an_answer_to_the_question_of_a_goal_has_an_outcome_of_its_own() {
    let mut chat = Chat::open("prompt-answer-goal").await;
    chat.pursue_a_goal().await;
    chat.send("p1", "start").await;
    chat.call().await.text("one step done");
    chat.outcome("p1").await;
    let step = chat.call().await;
    step.tool("t1", "ask_questions", question());
    chat.rest_without_model().await;
    answer_alone(&mut chat).await.text("blue it is");
    let outcome = chat.outcome("answer-t1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["continuation"]),
        (&json!("completed"), &json!("goal"))
    );
    chat.stop("stop").await;
    assert_eq!(
        chat.story("answer-t1"),
        ["accepted", "saved", "finished completed"]
    );
}

#[tokio::test]
async fn an_answer_keeps_its_one_outcome_when_the_engine_restarts_again() {
    for (id, is_over, kind) in [
        ("prompt-answer-reopen-over", true, "completed"),
        ("prompt-answer-reopen-open", false, "unknown"),
    ] {
        let mut chat = ask_and_reopen(id).await;
        let step = answer_alone(&mut chat).await;
        let _cut_off = match is_over {
            true => {
                step.text("blue it is");
                chat.outcome("answer-t1").await;
                None
            }
            false => Some(step),
        };
        chat.reopen().await;
        assert_eq!(chat.row("answer-t1").await["outcome"]["kind"], kind);
        chat.rest_without_model().await;
        assert!(chat.story("answer-t1").is_empty());
    }
}

#[tokio::test]
async fn an_exact_stop_reaches_the_turn_of_an_answer() {
    let mut chat = ask_and_reopen("prompt-answer-stop").await;
    let _step = answer_alone(&mut chat).await;
    chat.stop_exactly("answer-t1", "stopping").await;
    assert_eq!(chat.outcome("answer-t1").await["kind"], "cancelled");
    chat.rest_without_model().await;
}

#[tokio::test]
async fn removing_the_message_of_a_waiting_prompt_ends_it() {
    let mut chat = Chat::open("prompt-message-removed").await;
    ask_a_question(&mut chat).await;
    {
        let mut session = chat.session.lock().await;
        let asked = session
            .messages
            .iter()
            .rposition(|m| m.role == "user")
            .unwrap();
        session.truncate_messages(asked);
    }
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["code"]),
        (&json!("cancelled"), &json!("superseded"))
    );
}

/// `p1` waits for an answer in a chat that rests: only then the engine takes over what another one
/// did to the chat's file, which is returned.
async fn rest_with_an_open_question(chat: &mut Chat) -> std::path::PathBuf {
    ask_a_question(chat).await;
    deliver_news(chat).await;
    chat.call().await.text("good to know");
    chat.rest_without_model().await;
    chat.saved().await;
    chat.session.lock().await.saved_path_for_test().unwrap()
}

#[tokio::test]
async fn a_question_answered_in_another_engine_keeps_no_prompt_open() {
    let mut chat = Chat::open("prompt-answered-elsewhere").await;
    chat.send("p0", "hello").await;
    chat.call().await.text("hi");
    chat.outcome("p0").await;
    // An engine takes over the changes of another one if it opened the chat from its file.
    chat.reopen().await;
    let file = rest_with_an_open_question(&mut chat).await;
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["pending_questions"][0]["status"] = json!("answered");
    saved["messages"].as_array_mut().unwrap().extend([
        json!({"role":"user","content":"the blue one","message_id":"their-answer"}),
        json!({"role":"assistant","content":"blue it is","message_id":"their-reply"}),
    ]);
    std::fs::write(&file, saved.to_string()).unwrap();
    process_trajectory_change(chat.app.gcx.clone(), &chat.id, false).await;
    assert!(chat.holds("blue it is").await);
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["last_message_id"]),
        (&json!("completed"), &json!("their-reply"))
    );
}

/// Its message is gone with the chat, and nothing of the chat is written back.
#[tokio::test]
async fn a_prompt_of_a_chat_that_another_engine_deletes_is_over() {
    let mut chat = Chat::open("prompt-deleted-elsewhere").await;
    let file = rest_with_an_open_question(&mut chat).await;
    std::fs::remove_file(&file).unwrap();
    process_trajectory_change(chat.app.gcx.clone(), &chat.id, true).await;
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["code"]),
        (&json!("cancelled"), &json!("superseded"))
    );
    chat.saved().await;
    assert!(!file.exists());
}

#[tokio::test]
async fn a_forked_skill_that_answers_completes_its_prompt() {
    let mut chat = Chat::open("prompt-forked-skill").await;
    let skill = chat.workspace.path().join(".refact/skills/local-fork");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: local-fork\ndescription: fixture\ncontext: fork\nagent: subagent\n---\n\
        Look around: $1\n",
    )
    .unwrap();
    chat.send("p1", "/local-fork here").await;
    let call = chat.call().await;
    assert!(call.mentions("Look around: here"), "{}", call.body);
    call.text("the answer of the fork");
    let outcome = chat.outcome("p1").await;
    let reply = {
        let session = chat.session.lock().await;
        let reply = session.messages.last().unwrap();
        assert_eq!(
            (reply.role.as_str(), reply.content.content_text_only()),
            ("assistant", "the answer of the fork".to_owned())
        );
        reply.message_id.clone()
    };
    assert_eq!(
        (&outcome["kind"], &outcome["last_message_id"]),
        (&json!("completed"), &json!(reply)),
        "{outcome}"
    );
}

#[tokio::test]
async fn a_goal_goes_on_after_the_prompt_and_outside_it() {
    let mut chat = Chat::open("prompt-goal").await;
    chat.pursue_a_goal().await;
    chat.send("p1", "start").await;
    chat.call().await.text("one step done");
    let outcome = chat.outcome("p1").await;
    assert_eq!(
        (&outcome["kind"], &outcome["continuation"]),
        (&json!("completed"), &json!("goal"))
    );
    let own = outcome["last_message_id"].clone();
    chat.call().await.text("another step done");
    chat.event("the goal's own reply", |event| {
        event["type"] == "message_added"
            && event["message"]["role"] == "assistant"
            && event["message"]["message_id"] != own
    })
    .await;
    assert_eq!(
        chat.story("p1"),
        ["accepted", "saved", "finished completed"]
    );
    chat.stop("stop").await;
}

/// The stop is meant for the turn that is about to begin, not for the message that follows it.
#[tokio::test]
async fn a_stop_between_two_turns_of_a_goal_does_not_reach_the_next_prompt() {
    let mut chat = Chat::open("prompt-goal-between-turns").await;
    chat.pursue_a_goal().await;
    chat.send("p1", "start").await;
    let call = chat.call().await;
    let turn = chat.hold_next_command().await;
    call.text("one step done");
    let resume = turn.taken().await;
    assert!(chat.session.lock().await.goal_wake_awaiting_preparation);
    chat.stop("stop").await;
    resume.notify_one();
    chat.send("p2", "something else").await;
    let outcome = chat.outcome_answering("p2", |call| call.text("here")).await;
    assert_eq!(outcome["kind"], "completed", "{outcome}");
}

#[tokio::test]
async fn closing_the_chat_ends_its_prompts_without_claiming_success() {
    let mut chat = Chat::open("prompt-close").await;
    chat.send("p1", "first").await;
    let _open = chat.call().await;
    chat.send("p2", "second").await;
    chat.session.lock().await.close_event_channel();
    for (prompt, kind) in [("p1", "unknown"), ("p2", "not_started")] {
        let outcome = chat.outcome(prompt).await;
        assert_eq!(
            (&outcome["kind"], &outcome["code"]),
            (&json!(kind), &json!("worker_stopped"))
        );
    }
}

/// Refact closes every chat before it restarts. What it still knows by then, the next one reads.
#[tokio::test]
async fn an_orderly_shutdown_saves_how_the_prompts_ended() {
    let mut chat = Chat::open("prompt-shutdown").await;
    ask_a_question(&mut chat).await;
    let second = chat.hold_next_command().await;
    chat.send("p2", "second").await;
    let _held = second.taken().await;
    chat.saved().await;
    let file = chat.session.lock().await.saved_path_for_test().unwrap();
    let app = chat.app.clone();
    app.gcx.request_shutdown();
    within("the shutdown", async {
        crate::chat::close_all_chat_sessions(app.clone())
            .await
            .unwrap();
        crate::chat::trajectories::flush_all_trajectories(app)
            .await
            .unwrap();
    })
    .await;
    let saved: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let prompts = saved["persistence"]["prompts"].as_array().unwrap();
    let ended: Vec<_> = prompts
        .iter()
        .map(|prompt| (&prompt["request_id"], &prompt["outcome"]["kind"]))
        .collect();
    assert_eq!(
        ended,
        [
            (&json!("p1"), &json!("unknown")),
            (&json!("p2"), &json!("not_started"))
        ]
    );
}

#[tokio::test]
async fn a_script_that_asks_for_approval_suspends_the_prompt() {
    let mut chat = Chat::open("prompt-script-approval").await;
    chat.send("p1", "run it").await;
    let call = chat.call().await;
    let request = serde_json::from_value(json!({"request_id":"r","tool_call_id":"t",
        "run_id":"run","call_id":"c","tool_name":"rm","args_preview":"{}","rule":"ask",
        "editing_tool":false,"created_at_ms":1}))
    .unwrap();
    {
        let mut session = chat.session.lock().await;
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session.runtime.python_approvals.push(request);
        session.note_prompt_running();
    }
    chat.waits("p1", json!("tool_approval")).await;
    {
        let mut session = chat.session.lock().await;
        session.runtime.python_approvals.clear();
        session.note_prompt_running();
        session.set_runtime_state(SessionState::Generating, None);
    }
    chat.waits("p1", Value::Null).await;
    call.text("done");
    assert_eq!(chat.outcome("p1").await["kind"], "completed");
}

#[tokio::test]
async fn a_reopened_chat_remembers_its_prompts_and_runs_none_of_them_again() {
    let mut chat = Chat::open("prompt-reopen").await;
    chat.send("p1", "first").await;
    chat.call().await.text("one");
    let first = chat.outcome("p1").await;
    chat.send("p2", "second").await;
    let _cut_off = chat.call().await;
    chat.reopen().await;
    assert_eq!(chat.row("p1").await["outcome"], first);
    let second = chat.row("p2").await;
    assert_eq!(
        (&second["outcome"]["kind"], &second["outcome"]["code"]),
        (&json!("unknown"), &json!("worker_stopped"))
    );
    let messages = chat.session.lock().await.messages.len();
    for (prompt, text) in [("p1", "first"), ("p2", "second")] {
        let again = json!({"type":"user_message","client_request_id":prompt,"content":text});
        let (status, answer) = chat.command(again).await;
        assert_eq!(
            (status, &answer["status"]),
            (StatusCode::OK, &json!("duplicate")),
            "{answer}"
        );
        let other = json!({"type":"user_message","client_request_id":prompt,"content":"other"});
        assert_eq!(chat.command(other).await.0, StatusCode::CONFLICT);
    }
    chat.rest_without_model().await;
    assert_eq!(chat.session.lock().await.messages.len(), messages);
}

fn nobody_knows_how_it_ended(row: &Value) {
    let outcome = &row["outcome"];
    assert_eq!(
        (&outcome["kind"], &outcome["code"]),
        (&json!("unknown"), &json!("worker_stopped")),
        "{row}"
    );
    let told = outcome["message"].as_str().unwrap();
    assert!(told.contains("cannot tell how far it got"), "{told}");
}

/// The chat was last saved while the prompt still waited in the queue. Its file does not tell what
/// happened after that.
#[tokio::test]
async fn a_prompt_that_ran_after_the_last_save_is_not_said_to_have_not_started() {
    let mut chat = Chat::open("prompt-reopen-unsaved").await;
    chat.send("p1", "first").await;
    let call = chat.call().await;
    chat.send("p2", "second").await;
    chat.saved().await;
    let _nothing_is_saved = block_live_writers_for_test(&chat.app).await;
    call.text("one");
    let ran = chat.call().await;
    assert!(ran.mentions("second"));
    chat.open_after_a_crash().await;
    nobody_knows_how_it_ended(&chat.row("p2").await);
    assert!(!chat.holds("second").await);
    chat.rest_without_model().await;

    // Nothing of it is left, so whoever sends it once more decides that.
    chat.send("p2", "second").await;
    chat.call().await.text("two");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
}

/// Its message never reached the chat, so nothing of it is left to be repeated.
#[tokio::test]
async fn a_prompt_that_was_still_queued_when_the_engine_died_can_be_sent_again() {
    let mut chat = Chat::open("prompt-reopen-queued").await;
    chat.send("p1", "first").await;
    let _cut_off = chat.call().await;
    chat.send("p2", "second").await;
    chat.reopen().await;
    chat.rest_without_model().await;
    // Another engine takes the chat over before anybody comes back to the prompt.
    chat.send("p3", "third").await;
    chat.call().await.text("three");
    chat.outcome("p3").await;
    chat.reopen().await;
    for prompt in ["p1", "p2"] {
        nobody_knows_how_it_ended(&chat.row(prompt).await);
    }
    let again = json!({"type":"user_message","client_request_id":"p1","content":"first"});
    assert_eq!(chat.command(again).await.1["status"], "duplicate");
    chat.rest_without_model().await;

    chat.send("p2", "second").await;
    let call = chat.call().await;
    assert_eq!(
        call.body["messages"].to_string().matches("second").count(),
        1
    );
    assert_eq!(chat.row("p2").await["outcome"], Value::Null);
    call.text("two");
    assert_eq!(chat.outcome("p2").await["kind"], "completed");
    let rows = chat.session.lock().await.submission_projections();
    assert_eq!(rows.iter().filter(|row| row.request_id == "p2").count(), 1);
    let again = json!({"type":"user_message","client_request_id":"p2","content":"second"});
    assert_eq!(chat.command(again).await.1["status"], "duplicate");
}

#[tokio::test]
async fn an_approval_does_not_outlive_the_engine_that_asked_for_it() {
    let mut chat = Chat::open("prompt-reopen-approval").await;
    let pause = ask_for_approval(&mut chat).await;
    chat.reopen().await;
    let row = chat.row("p1").await;
    assert_eq!(
        (&row["outcome"]["kind"], &row["outcome"]["code"]),
        (&json!("unknown"), &json!("worker_stopped"))
    );
    assert_eq!(row["waiting"], Value::Null);
    assert_eq!(
        chat.command(decide("late", true, &pause)).await.0,
        StatusCode::CONFLICT
    );
    let again =
        json!({"type":"user_message","client_request_id":"p1","content":"what is the goal?"});
    assert_eq!(chat.command(again).await.1["status"], "duplicate");
    chat.rest_without_model().await;
}

/// Its child agents died with it, but the question about what they wanted to do is saved.
#[tokio::test]
async fn a_reopened_chat_does_not_ask_for_children_of_another_engine() {
    use refact_chat_api::{PendingQuestion, PendingQuestionSet, PendingQuestionStatus};

    let mut chat = Chat::open("prompt-reopen-children").await;
    ask_a_question(&mut chat).await;
    let now = crate::agents::approval::now_ms();
    let alive = refact_work_core::PendingApproval {
        id: "alive".into(),
        child_work_id: "child".into(),
        parent_chat_id: chat.id.clone(),
        run_generation: 1,
        tool_call_id: "call".into(),
        tool_name: "shell".into(),
        args: json!({}),
        requires_human: false,
        digest: None,
        created_at: now,
        expires_at: now + 60_000,
        execution: None,
    };
    chat.app.agent_approvals.register(alive, now).unwrap();
    for id in ["alive", "gone"] {
        let mut session = chat.session.lock().await;
        let question = PendingQuestion {
            id: id.into(),
            question_type: "single_select".into(),
            text: "Run it?".into(),
            options: Some(vec!["approve".into(), "reject".into()]),
        };
        let asked = PendingQuestionSet {
            tool_call_id: format!("agent-approval:{id}"),
            questions: vec![question],
            asked_at_ms: now,
            status: PendingQuestionStatus::Pending,
            answers: vec![],
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        };
        session.register_pending_questions(asked).unwrap();
    }
    chat.reopen().await;
    let session = chat.session.lock().await;
    let sets = session.pending_questions.iter();
    let sets: Vec<_> = sets
        .map(|set| (&*set.tool_call_id, set.status.clone()))
        .collect();
    assert_eq!(
        sets,
        [
            ("t1", PendingQuestionStatus::Pending),
            ("agent-approval:alive", PendingQuestionStatus::Pending),
            ("agent-approval:gone", PendingQuestionStatus::Cancelled),
        ]
    );
}

#[tokio::test]
async fn the_handshake_names_what_the_editor_agent_can_use() {
    let chat = Chat::open("prompt-handshake").await;
    let request = Request::get("/v1/acp").body(Body::empty()).unwrap();
    let router = crate::http::routers::make_refact_http_server(chat.app.clone());
    let answer = response_json(router.oneshot(request).await.unwrap()).await;
    let features = json!([
        "prompt_outcome",
        "prompt_cancel",
        "pause_id",
        "goal_clear",
        "chat_archive",
        "chat_transcript",
        "chat_mcp",
        "editor_link"
    ]);
    assert_eq!(
        answer,
        (StatusCode::OK, json!({"version":1,"features":features}))
    );
}
