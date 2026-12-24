//! Random games between a client and an engine, in virtual time. Whatever happens, every request gets
//! one response, no message, no answer and no goal is sent twice or out of order, `end_turn` is said
//! only of what the engine completed and after its answer, or when the last words are a question,
//! nothing fails without a reason, no stop takes what was sent after it, nothing runs that was
//! cancelled before it was sent, in another mode than the one it was written for, or silently without
//! what the client lends, only the user decides, nothing is asked for ever, and Refact is started only
//! for somebody who waits. An answer goes to the question that the user had before their eyes, and a
//! message to the agent. `/compact` is carried out in its place among the messages and once, nothing
//! disturbs it, and the user learns whether it worked. Everything that a child agent says is told once,
//! then its end, and only then that of the prompt. Of a game that breaks this, only the steps are
//! reported that it needs.
//!
//! `SEED=1 GAMES=15000 cargo test -p refact-acp --all-features random`

mod children;
mod questions;
mod turns;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::children::{is_of_a_child, Child};
use self::questions::{is_own, words, Question, Said, Stand};
use super::air::{air, another, of};
use super::compact::{refused, APPLY, PREVIEW};
use super::*;
use crate::backend::{
    Backend, BackendError, Closed, EngineCall, EngineReply, OpenedChat, Project, Subscription,
    Topic, Workspace,
};
use crate::testing::{reply, FakeBackend, Outage, Start, TempFolder};

const LEASES: &str = "/chats/*/mcp-leases";
const COMPACT: &str = "/compact";
const PERMISSION: &str = "session/request_permission";
const FORM: &str = "elicitation/create";
const ANSWER: &str = "submit_question_response";
/// The code of the error in the answer to a request that was cancelled.
const CANCELLED: i32 = -32800;
/// The engine works on a summary, and answers when that is over.
const BEGUN: u16 = 202;
/// More requests than any game needs.
const TOO_MANY: usize = 1000;
/// Of the streams, now and then. Every wait that the games take for a long one is longer than two.
const LAG: Duration = Duration::from_millis(20);
/// Rows that the engine sends without being asked for older ones.
const LATEST: usize = 8;
/// What the client gets instead when more came while the stream was interrupted.
const INCOMPLETE: &str = "Some of what happened in this chat cannot be shown here";

type Answer = Result<EngineReply, BackendError>;

/// Loses answers after the engine did what it was asked for, or requests before that.
struct Lossy {
    inner: Arc<FakeBackend>,
    asked: Arc<AtomicUsize>,
    loses: Arc<AtomicBool>,
    refuses: Arc<AtomicBool>,
    lags: Arc<AtomicBool>,
    clock: Clock,
    done: Done,
    ran: Ran,
    compactions: Arc<Compactions>,
    lent: Arc<Mutex<Lent>>,
}

/// Counts what happens in a game, to tell what came first.
#[derive(Clone, Default)]
struct Clock(Arc<AtomicUsize>);

impl Clock {
    fn now(&self) -> usize {
        self.0.fetch_add(1, Ordering::SeqCst)
    }
}

/// The request ids of the commands that the engine carried out.
type Done = Arc<Mutex<Vec<Value>>>;

/// The mode that the chat has, and what it got.
type Ran = Arc<Mutex<(String, Vec<Arrival>)>>;

/// What the client heard, and when.
type Heard = Arc<Mutex<Vec<(usize, Value)>>>;

struct Compaction {
    begun: usize,
    ended: Option<usize>,
    worked: bool,
    mode: String,
    /// The client asked for it, and not somebody else.
    own: bool,
    request: Option<oneshot::Sender<Answer>>,
}

/// The engine works on each of them until the game, or a disturbance, ends it.
#[derive(Default)]
struct Compactions {
    clock: Clock,
    chat: OnceLock<FakeChat>,
    all: Mutex<Vec<Compaction>>,
    disturbed: AtomicBool,
}

impl Compactions {
    fn chat(&self) -> &FakeChat {
        self.chat.get().expect("a session")
    }

    fn is_at_work(&self) -> bool {
        let all = self.all.lock().unwrap();
        all.last().is_some_and(|last| last.ended.is_none())
    }

    /// Returns its position.
    fn begin(&self, mode: &str, request: Option<oneshot::Sender<Answer>>) -> usize {
        let mut all = self.all.lock().unwrap();
        all.push(Compaction {
            begun: self.clock.now(),
            ended: None,
            worked: false,
            mode: mode.to_owned(),
            own: request.is_some(),
            request,
        });
        all.len() - 1
    }

    /// The chat shows it already.
    fn end(&self, answer: Answer) {
        let mut all = self.all.lock().unwrap();
        let last = all.last_mut().filter(|last| last.ended.is_none());
        if let Some(last) = last {
            last.ended = Some(self.clock.now());
            last.worked = answer
                .as_ref()
                .is_ok_and(|reply| reply.body["applied"] == true);
            if let Some(request) = last.request.take() {
                let _ = request.send(answer);
            }
        }
    }

    fn fail(&self, answer: Answer) {
        if self.is_at_work() {
            self.chat().compaction_phase("failed");
            self.end(answer);
        }
    }

    /// What this command does to the one at work.
    fn on_command(&self, body: &Value) {
        let is_own = |last: &Compaction| last.own && last.ended.is_none();
        let is_own = self.all.lock().unwrap().last().is_some_and(is_own);
        match body["type"].as_str() {
            Some("abort") => self.end(reply(200, refused("Context reconstruction cancelled"))),
            Some("set_params" | "set_params_versioned") => {
                self.disturbed.fetch_or(is_own, Ordering::SeqCst);
                self.fail(reply(
                    200,
                    refused("Context rebuild canceled: session changed"),
                ));
            }
            Some("user_message" | "set_goal") => {
                self.disturbed.fetch_or(is_own, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

/// The request for the compaction with this position. Without it the engine stops.
struct Connection<'a>(&'a Compactions, usize);

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        let Self(compactions, position) = self;
        if compactions.all.lock().unwrap()[*position].ended.is_none() {
            compactions.fail(lost());
        }
    }
}

fn lost() -> Answer {
    Err(BackendError::OutcomeUnknown("the connection broke".into()))
}

/// A message, a goal or an answer.
struct Arrival {
    at: usize,
    body: Value,
    /// At that time, like what was lent.
    mode: String,
    /// The requests of the leases, unless the agent cannot know yet that they are gone.
    lent: Option<Vec<Value>>,
}

/// The leases that the engine granted since it started, with what was asked for.
#[derive(Default)]
struct Lent {
    leases: BTreeMap<String, Value>,
    granted: usize,
    forgot: Option<Instant>,
}

impl Lent {
    fn forget(&mut self) {
        self.leases.clear();
        self.forgot = Some(Instant::now());
    }

    fn answer(&mut self, path: &str, body: &Value, reply: &mut EngineReply) {
        let Some((_, lease)) = path.split_once("/mcp-leases") else {
            return;
        };
        match lease.trim_start_matches('/').split_once('/') {
            Some((lease, "renew")) => match self.leases.get_mut(lease) {
                Some(known) => known["skill_roots"] = body["skill_roots"].clone(),
                None => reply.status = 404,
            },
            Some((lease, _)) => {
                self.leases.remove(lease);
            }
            None if reply.is_success() => {
                self.granted += 1;
                let lease = format!("lease-{}", self.granted);
                reply.body["lease_id"] = json!(lease);
                self.leases.insert(lease, body.clone());
            }
            None => {}
        }
    }

    /// After an opening the agent hears nothing for up to a second, not even that they are gone.
    fn known(&self) -> Option<Vec<Value>> {
        let just_now = |at: Instant| at.elapsed() < Duration::from_secs(1);
        let known = || self.leases.values().cloned().collect();
        (!self.forgot.is_some_and(just_now)).then(known)
    }
}

#[async_trait]
impl Backend for Lossy {
    fn version(&self) -> &str {
        self.inner.version()
    }

    async fn start(&self) -> Result<(), BackendError> {
        self.inner.start().await
    }

    async fn open_workspace(&self, cwd: &Path) -> Result<Workspace, BackendError> {
        self.inner.open_workspace(cwd).await
    }

    async fn find_workspace(&self, cwd: &Path) -> Result<Option<Workspace>, BackendError> {
        self.inner.find_workspace(cwd).await
    }

    async fn projects(&self) -> Result<Vec<Project>, BackendError> {
        self.inner.projects().await
    }

    async fn open_chat(&self, project: &str, chat: &str) -> Result<OpenedChat, BackendError> {
        self.inner.open_chat(project, chat).await
    }

    async fn call(&self, project: &str, call: EngineCall) -> Answer {
        if self.asked.fetch_add(1, Ordering::SeqCst) > TOO_MANY {
            // Or it would go on for ever.
            std::future::pending::<()>().await;
        }
        if self.refuses.load(Ordering::SeqCst) {
            return Err(BackendError::NotSent("Refact is not running".into()));
        }
        let body = call.body.clone().unwrap_or_default();
        let path = call.path.clone();
        let mut answer = self.inner.call(project, call).await;
        let is_begun = |reply: &EngineReply| reply.status == BEGUN && path.ends_with("/apply");
        if answer.as_ref().is_ok_and(is_begun) {
            let mode = self.ran.lock().unwrap().0.clone();
            let (request, ended) = oneshot::channel();
            let position = self.compactions.begin(&mode, Some(request));
            let _connection = Connection(&self.compactions, position);
            answer = ended.await.unwrap_or_else(|_| lost());
        }
        if let Ok(reply) = &mut answer {
            self.lent.lock().unwrap().answer(&path, &body, reply);
        }
        if answer.as_ref().is_ok_and(EngineReply::is_success) {
            let request = &body["client_request_id"];
            self.done.lock().unwrap().push(request.clone());
            self.compactions.on_command(&body);
            let (mode, arrivals) = &mut *self.ran.lock().unwrap();
            if let Some(chosen) = body["mutation"]["patch"]["mode"].as_str() {
                chosen.clone_into(mode);
            }
            if matches!(
                body["type"].as_str(),
                Some("user_message" | "set_goal" | ANSWER)
            ) {
                arrivals.push(Arrival {
                    at: self.clock.now(),
                    body,
                    mode: mode.clone(),
                    lent: self.lent.lock().unwrap().known(),
                });
            }
        }
        match answer {
            Ok(_) if self.loses.load(Ordering::SeqCst) => lost(),
            answer => answer,
        }
    }

    async fn open_stream(
        &self,
        project: &str,
        call: EngineCall,
    ) -> Result<BoxStream<'static, Result<Value, BackendError>>, BackendError> {
        self.inner.open_stream(project, call).await
    }

    /// The answers to requests come on other connections, and can overtake what this one says.
    fn subscribe(&self, project: &str, topic: Topic) -> Subscription {
        let lags = self.lags.clone();
        let frames = self.inner.subscribe(project, topic);
        let frames = frames.ready_chunks(LATEST).then(move |frames| {
            let is_late = lags.load(Ordering::SeqCst);
            async move {
                if is_late {
                    tokio::time::sleep(LAG).await;
                }
                futures::stream::iter(frames)
            }
        });
        Subscription::new(frames.flatten())
    }

    fn chat_url(&self, project: &str, chat: &str) -> Option<String> {
        self.inner.chat_url(project, chat)
    }

    fn state_dir(&self) -> Option<PathBuf> {
        self.inner.state_dir()
    }

    async fn show_setup(&self) -> Result<(), BackendError> {
        self.inner.show_setup().await
    }
}

struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % sides
    }

    fn step(&mut self) -> Step {
        let mut left = self.roll(MOVES.iter().map(|(_, weight)| weight).sum());
        let picked = MOVES.iter().find(|(_, weight)| {
            let hit = left < *weight;
            left = left.saturating_sub(*weight);
            hit
        });
        Step {
            what: picked.expect("a move").0,
            pause: PAUSES[self.roll(PAUSES.len() as u64) as usize],
            choice: self.roll(6) as usize,
        }
    }
}

/// With how often each is made.
const MOVES: [(&str, u64); 54] = [
    ("prompt", 5),
    ("prompt with folders", 3),
    ("prompt with a picture", 3),
    ("reply", 4),
    ("set a goal", 2),
    ("change the goal", 1),
    ("compact", 3),
    ("summary ends", 4),
    ("others compact", 1),
    ("hold looks", 1),
    ("release looks", 1),
    ("cancel", 2),
    ("cancel request", 1),
    ("resume", 1),
    ("resume with a server", 1),
    ("load", 1),
    ("give up opening", 1),
    ("close", 1),
    ("choose a mode", 2),
    ("answer dialog", 3),
    ("save", 5),
    ("complete", 3),
    ("ask", 4),
    ("child asks", 3),
    ("agents work", 2),
    ("child works", 3),
    ("child speaks", 3),
    ("child is done", 3),
    ("answered elsewhere", 1),
    ("answers wait", 1),
    ("pause", 3),
    ("gap", 1),
    ("restart", 1),
    ("down", 2),
    ("back", 2),
    ("back without a word", 2),
    ("allow the start", 1),
    ("streams lag", 2),
    ("streams keep up", 1),
    ("lose answers", 2),
    ("answers arrive", 2),
    ("lose requests", 1),
    ("requests arrive", 2),
    ("hold leases", 1),
    ("release leases", 1),
    ("hold settings", 1),
    ("release settings", 1),
    ("hold stops", 1),
    ("release stops", 1),
    ("stopped elsewhere", 1),
    ("others work", 1),
    ("others write", 2),
    ("others are done", 1),
    ("deleted elsewhere", 1),
];

/// After them the agent has to look for the chat first.
const DISTURBING: [&str; 13] = [
    "resume",
    "resume with a server",
    "load",
    "close",
    "gap",
    "restart",
    "down",
    "back",
    "back without a word",
    "answers arrive",
    "requests arrive",
    "release leases",
    "deleted elsewhere",
];

/// Nothing ends as cancelled without one of them.
const STOPPING: [&str; 4] = ["cancel", "cancel request", "close", "stopped elsewhere"];

/// Whatever fails after one of them, there can be a reason.
const TROUBLE: [&str; 10] = [
    "close",
    "restart",
    "down",
    "lose answers",
    "lose requests",
    "hold leases",
    "hold settings",
    "hold stops",
    "hold looks",
    "deleted elsewhere",
];

/// After that the agent has looked once more for a chat that was not there.
const LOOKS_AGAIN: Duration = Duration::from_secs(5);

/// In milliseconds, after a move.
const PAUSES: [u64; 5] = [0, 1, 50, 1500, 40_000];

/// With what each of them can do.
fn clients() -> [(&'static str, Value); 3] {
    [
        ("plain", json!({})),
        ("with forms", another()),
        ("Air", air()),
    ]
}

#[derive(Clone, Copy)]
struct Step {
    what: &'static str,
    pause: u64,
    choice: usize,
}

/// A prompt or a goal of the client.
struct Sent {
    request: u64,
    at: usize,
    text: String,
    is_goal: bool,
    shows_a_picture: bool,
    /// Nothing was on its way then.
    settled: bool,
    /// The session was not open yet. A prompt ends with an opening that fails.
    is_early: bool,
    /// The questions that an answer could reach then.
    open: Vec<String>,
    /// The mode that the user chose for it, unless that failed before, or it can be the next one too.
    mode: Option<String>,
    /// Up to where the client had said what it lends: its folders and its servers.
    folders: usize,
    servers: usize,
}

impl Sent {
    /// Something to read for the agent, unless it answers a question.
    fn is_message(&self) -> bool {
        !self.is_goal && self.text != COMPACT
    }
}

/// What the user chose in a dialog.
struct Choice {
    call: Value,
    accepted: bool,
    /// For every call of the pause.
    edits: bool,
}

struct Game {
    /// Of the notes about what the client has seen.
    _notes: TempFolder,
    editor: Editor,
    session: String,
    chat: FakeChat,
    /// Only JetBrains Air changes goals.
    has_goals: bool,
    /// Nobody else shows turns that no prompt waits for.
    has_tasks: bool,
    asked: Arc<AtomicUsize>,
    loses: Arc<AtomicBool>,
    refuses: Arc<AtomicBool>,
    lags: Arc<AtomicBool>,
    clock: Clock,
    heard: Heard,
    done: Done,
    ran: Ran,
    compactions: Arc<Compactions>,
    lent: Arc<Mutex<Lent>>,
    /// What the client lends, each time with the request that said so.
    folders: Vec<(u64, Value)>,
    servers: Vec<(u64, Value)>,
    held: Option<CancellationToken>,
    held_settings: Option<CancellationToken>,
    held_stops: Option<CancellationToken>,
    held_looks: Option<CancellationToken>,
    /// The stream lost something, and a snapshot has to follow.
    gap: bool,
    deleted: bool,
    last_close: u64,
    disturbed: Option<Instant>,
    /// Something of the user has reached the engine, and nothing has interrupted the chat since.
    listens: bool,
    /// But the agent did not follow the chat.
    is_deaf: bool,
    /// A turn that no prompt waits for was shown while nothing went on, or the other way round.
    shown_too_long: bool,
    hidden: bool,
    settled: bool,
    started_alone: bool,
    requests: Vec<u64>,
    openings: Vec<u64>,
    /// The request and what it asked for.
    modes: Vec<(u64, &'static str)>,
    prompts: Vec<Sent>,
    dialogs: Vec<Value>,
    choices: Vec<Choice>,
    /// Decisions that were looked at when a cancel took the choices back.
    looked_at: usize,
    undecided: bool,
    /// A child agent asked, and the user could not answer.
    kept_quiet: bool,
    questions: Vec<Question>,
    stands: Vec<Stand>,
    said: Vec<Said>,
    /// When the user pressed Stop, and whether nothing was on its way then.
    cancels: Vec<(usize, bool)>,
    /// When anybody stopped something.
    stops: Vec<usize>,
    /// Answers in the queue of the engine that it lost, or that the agent forgot.
    dropped: Vec<Value>,
    /// Texts that were cancelled before they were sent.
    withdrawn: Vec<String>,
    /// When somebody else stopped a turn, and the agent could not hear of it.
    unheard_stops: Vec<usize>,
    /// When the engine was done with a request.
    completed: Vec<(String, usize)>,
    /// When the user loaded the session, with which the client starts over.
    loads: Vec<usize>,
    children: Vec<Child>,
}

fn is_response(message: &Value, request: u64) -> bool {
    message["id"] == request && message.get("method").is_none()
}

/// What the agent says there. Air gets notices and failures as records.
fn said(holder: &Value) -> &str {
    let text = holder["content"]["text"].as_str();
    let title = of(holder)["sessionFailure"]["title"].as_str();
    text.or(title).unwrap_or_default()
}

/// The user stopped it, or took it back.
fn is_cancelled(response: &Value) -> bool {
    response["result"]["stopReason"] == "cancelled" || response["error"]["code"] == CANCELLED
}

/// For Air a failure can be a record in a response that is otherwise a good one.
fn is_success(response: &Value) -> bool {
    let result = &response["result"];
    let is_good = matches!(result["stopReason"].as_str(), None | Some("end_turn"));
    result.is_object() && is_good && of(result)["sessionFailure"].is_null()
}

fn release(held: &mut Option<CancellationToken>) {
    if let Some(held) = held.take() {
        held.cancel();
    }
}

/// The last words of a turn.
fn result_of(name: &str) -> String {
    format!("Done {name}.")
}

impl Game {
    async fn start(client: &str) -> Self {
        let engine = FakeEngine::new(ROOT);
        engine.send_at_once(LATEST);
        let notes = TempFolder::new();
        engine.backend.keep_state_in(&notes.0);
        let asked = Arc::new(AtomicUsize::new(0));
        let loses = Arc::new(AtomicBool::new(false));
        let refuses = Arc::new(AtomicBool::new(false));
        let lags = Arc::new(AtomicBool::new(false));
        let (clock, heard) = (Clock::default(), Heard::default());
        let compactions = Arc::new(Compactions {
            clock: clock.clone(),
            ..Compactions::default()
        });
        let done = Done::default();
        let ran = Ran::default();
        ran.lock().unwrap().0 = "agent".into();
        let lent = Arc::new(Mutex::new(Lent::default()));
        let backend = Lossy {
            inner: engine.backend.clone(),
            asked: asked.clone(),
            loses: loses.clone(),
            refuses: refuses.clone(),
            lags: lags.clone(),
            clock: clock.clone(),
            done: done.clone(),
            ran: ran.clone(),
            compactions: compactions.clone(),
            lent: lent.clone(),
        };
        let (to_agent, incoming) = mpsc::unbounded();
        let (outgoing, from_agent) = mpsc::unbounded();
        let outgoing = outgoing.sink_map_err(|error| io::Error::other(error.to_string()));
        let (times, hears) = (clock.clone(), heard.clone());
        let outgoing = outgoing.with(move |line: String| {
            let message = serde_json::from_str(&line).unwrap();
            hears.lock().unwrap().push((times.now(), message));
            futures::future::ready(Ok::<_, io::Error>(line))
        });
        let transport = Lines::new(outgoing, incoming);
        let mut editor = Editor {
            served: tokio::spawn(crate::serve(
                Arc::new(backend),
                OpenFiles::default(),
                transport,
            )),
            engine,
            to_agent: Some(to_agent),
            from_agent,
            log: Vec::new(),
            requests: 0,
        };
        let (_, capabilities) = clients()
            .into_iter()
            .find(|(name, _)| *name == client)
            .unwrap();
        let has_goals = !of(&capabilities).is_null();
        let hello = json!({"protocolVersion": 1, "clientCapabilities": capabilities});
        editor.call("initialize", hello).await;
        let answer = editor.call("session/new", new_session()).await;
        let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
        let chat = editor.engine.chat(0);
        let _ = compactions.chat.set(chat.clone());
        let own = chat.clone();
        let backend = &editor.engine.backend;
        backend.route(Method::Post, APPLY, move |call| {
            match own.begin_compaction(call) {
                Some(reason) => reply(200, refused(reason)),
                None => reply(BEGUN, Value::Null),
            }
        });
        // Used once, so that closing does not delete it.
        let first = editor.prompt(&session, "first");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        for row in 0..LATEST {
            chat.answer(&format!("earlier-{row}"), "Once upon a time");
        }
        chat.complete(&id);
        editor.response(first).await;
        Self {
            _notes: notes,
            editor,
            session,
            chat,
            has_goals,
            has_tasks: has_goals,
            asked,
            loses,
            refuses,
            lags,
            clock,
            heard,
            done,
            ran,
            compactions,
            lent,
            folders: vec![(0, json!([]))],
            servers: vec![(0, json!([]))],
            held: None,
            held_settings: None,
            held_stops: None,
            held_looks: None,
            gap: false,
            deleted: false,
            last_close: 0,
            disturbed: None,
            listens: false,
            is_deaf: false,
            shown_too_long: false,
            hidden: false,
            settled: true,
            started_alone: false,
            requests: Vec::new(),
            openings: Vec::new(),
            modes: Vec::new(),
            prompts: Vec::new(),
            dialogs: Vec::new(),
            choices: Vec::new(),
            looked_at: 0,
            undecided: false,
            kept_quiet: false,
            questions: Vec::new(),
            stands: Vec::new(),
            said: Vec::new(),
            cancels: Vec::new(),
            stops: Vec::new(),
            dropped: Vec::new(),
            withdrawn: Vec::new(),
            unheard_stops: Vec::new(),
            completed: Vec::new(),
            loads: Vec::new(),
            children: Vec::new(),
        }
    }

    /// The messages and the goals that the engine got, as `(id, text)`.
    fn arrived(&self) -> Vec<(String, String)> {
        let id = |body: &Value| body["client_request_id"].as_str().map(str::to_owned);
        let kinds = ["user_message", "set_goal"].into_iter();
        let sent = kinds.flat_map(|kind| self.chat.commands(kind));
        sent.map(|body| (id(&body).unwrap_or_default(), words(&body).to_owned()))
            .collect()
    }

    fn prompt(&mut self, text: String, meta: Value) {
        let mut params = json!({"prompt": [{"type": "text", "text": text}]});
        if !meta.is_null() {
            params["_meta"] = meta;
        }
        self.send("session/prompt", text, params);
    }

    fn send(&mut self, method: &str, text: String, mut params: Value) {
        params["sessionId"] = json!(self.session);
        let mode = match self.modes.last() {
            None => Some("agent"),
            Some((request, mode)) => {
                let answers = self.editor.log.iter();
                let mut answers = answers.filter(|line| is_response(line, *request));
                let failed = answers.any(|line| line["error"].is_object());
                Some(*mode).filter(|_| !failed)
            }
        };
        let mode = mode.map(str::to_owned);
        // Between two openings that wait for each other, a prompt can go with either.
        let openings = self.openings.iter().filter(|opening| self.is_open(opening));
        let openings = openings.count();
        let servers = match openings {
            0 | 1 => self.servers.len() - 1,
            _ => 0,
        };
        let open = self.open_questions();
        let shows_a_picture = params["prompt"][1]["type"] == "image";
        let request = self.request(method, params);
        self.prompts.push(Sent {
            request,
            at: self.clock.now(),
            text,
            is_goal: method != "session/prompt",
            shows_a_picture,
            // Much can happen before the end of an opening.
            settled: self.settled && openings == 0,
            is_early: openings > 0,
            open,
            mode,
            folders: self.folders.len() - 1,
            servers,
        });
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let request = self.editor.request(method, params);
        self.requests.push(request);
        request
    }

    fn open(&mut self, method: &str, servers: Value) {
        let mut params = existing(&self.session);
        let names = json!([servers[0]["name"]]);
        params["mcpServers"] = servers;
        let request = self.request(method, params);
        self.openings.push(request);
        self.servers.push((request, names));
    }

    fn cancel(&mut self) {
        // One that is being sent at this moment may still arrive, and is stopped then.
        if self.settled {
            let ran = self.ran.lock().unwrap();
            let arrived = self.arrived();
            let answers = self.senders(&ran.1);
            let is_sent = |prompt: &Sent| {
                let mut answers = answers.iter().flatten();
                arrived.iter().any(|(_, text)| *text == prompt.text)
                    || answers.any(|answer| answer.request == prompt.request)
            };
            let waiting = self
                .prompts
                .iter()
                .filter(|prompt| self.is_open(&prompt.request) && !is_sent(prompt));
            let waiting: Vec<_> = waiting.map(|prompt| prompt.text.clone()).collect();
            drop(ran);
            self.withdrawn.extend(waiting);
            self.look_at_decisions();
            self.choices.clear();
        }
        self.cancels.push((self.clock.now(), self.settled));
        self.editor
            .notify("session/cancel", json!({"sessionId": self.session}));
    }

    /// Every decision has to be the user's, and none of those that a cancel took back.
    fn look_at_decisions(&mut self) {
        let decisions = self.chat.commands("tool_decisions");
        for body in &decisions[self.looked_at..] {
            for decision in body["decisions"].as_array().into_iter().flatten() {
                let is_chosen = |choice: &Choice| {
                    let covers = choice.edits || choice.call == decision["tool_call_id"];
                    covers && decision["accepted"] == choice.accepted
                };
                self.undecided |= !self.choices.iter().any(is_chosen);
            }
        }
        self.looked_at = decisions.len();
    }

    /// The engine takes the next message when it has nothing else to do, or when its turn waits, and an
    /// answer at any time.
    fn take_next(&self) {
        let chat = &self.chat;
        let ran = self.ran.lock().unwrap();
        let mut queued = ran.1.iter().filter_map(|arrival| {
            let id = arrival.body["client_request_id"].as_str()?;
            chat.is_queued(id).then_some((arrival, id))
        });
        let is_answer = |arrival: &Arrival| arrival.body["type"] == ANSWER;
        let is_next = |id: &str| chat.is_waiting() || chat.open_request().as_deref() == Some(id);
        match queued.find(|(arrival, id)| is_answer(arrival) || is_next(id)) {
            Some((arrival, _)) if is_answer(arrival) => chat.take_answers(),
            Some((_, id)) => {
                chat.save(id);
                self.go_on();
            }
            None => {}
        }
    }

    /// The turn does not wait any more.
    fn go_on(&self) {
        let rows = self.chat.messages();
        let calls = rows.iter().map(|row| &row["tool_calls"][0]);
        for call in calls.filter(|call| call["function"]["name"] == "wait") {
            if !rows.iter().any(|row| row["tool_call_id"] == call["id"]) {
                let id = call["id"].as_str().unwrap_or_default();
                self.chat.tool_result(id, "They are done");
            }
        }
        for id in self.chat.turn() {
            self.chat.wait_on(&id, None);
        }
    }

    /// The turn ends, for all of its prompts.
    fn complete(&mut self, name: &str) {
        let chat = &self.chat;
        if let Some(id) = chat.open_request().filter(|id| chat.is_queued(id)) {
            chat.save(&id);
        }
        chat.unpause();
        self.go_on();
        chat.answer(name, &result_of(name));
        for id in chat.turn() {
            chat.complete(&id);
            self.completed.push((id, self.clock.now()));
        }
    }

    /// Whether the agent has the stream of the chat. After a long interruption it gets it back when the
    /// user wants something, and not before.
    fn hears(&self) -> bool {
        let backend = &self.editor.engine.backend;
        backend.subscribers(&self.chat.topic()) > 0
    }

    /// How much of what the user wrote and decided has reached the engine.
    fn got(&self) -> usize {
        self.ran.lock().unwrap().1.len() + self.chat.commands("tool_decisions").len()
    }

    fn is_undisturbed_for(&self, time: Duration) -> bool {
        self.disturbed.is_none_or(|at| at.elapsed() >= time)
    }

    /// Whether the agent hears at once of what happens in the chat.
    fn is_followed(&self) -> bool {
        let is_lossy = [&self.loses, &self.refuses].map(|flag| flag.load(Ordering::SeqCst));
        let mut openings = self.openings.iter();
        self.hears()
            && !self.gap
            && !self.deleted
            && self.held.is_none()
            && self.held_stops.is_none()
            && !is_lossy.contains(&true)
            && self.is_undisturbed_for(Duration::from_secs(2))
            && !openings.any(|opening| self.is_open(opening))
    }

    fn play(&mut self, index: usize, step: Step) {
        let backend = self.editor.engine.backend.clone();
        let (chat, name) = (self.chat.clone(), format!("m{index}"));
        if DISTURBING.contains(&step.what) {
            self.disturbed = Some(Instant::now());
            self.listens = false;
        }
        if STOPPING.contains(&step.what) {
            self.stops.push(self.clock.now());
        }
        let hold = |kinds: &'static [&'static str]| {
            backend.hold_if(Method::Post, COMMANDS, move |call| {
                let kind = call.body.as_ref().and_then(|body| body["type"].as_str());
                kind.is_some_and(|kind| kinds.contains(&kind))
            })
        };
        match step.what {
            "prompt" => self.prompt(name, Value::Null),
            "prompt with a picture" => {
                let picture =
                    json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="});
                let prompt = json!([{"type": "text", "text": name}, picture]);
                self.send("session/prompt", name, json!({"prompt": prompt}));
            }
            "reply" => {
                let word = ["approve", "reject", "yes", "no"][step.choice % 4];
                // The spaces tell one from another, and mean nothing.
                self.prompt(format!("{word}{}", " ".repeat(index + 1)), Value::Null);
            }
            "set a goal" if self.has_goals => {
                let goal = json!({"action": "set", "objective": name});
                self.send("_session/goal", name, goal);
            }
            "change the goal" if self.has_goals => {
                let action = ["pause", "resume", "clear"][step.choice % 3];
                let change = json!({"sessionId": self.session, "action": action});
                self.request("_session/goal", change);
            }
            "compact" => self.prompt(COMPACT.into(), Value::Null),
            "prompt with folders" => {
                let folders = [json!([]), json!(["/skills/a"]), json!(["/skills/b"])];
                let folders = &folders[step.choice % 3];
                let request = self.editor.requests + 1;
                self.folders.push((request, folders.clone()));
                self.prompt(name, json!({"additionalRoots": folders}));
            }
            "cancel" => self.cancel(),
            "cancel request" => {
                if let Some(prompt) = self.prompts.iter().rev().nth(step.choice % 3) {
                    let params = json!({"requestId": prompt.request});
                    self.editor.notify("$/cancel_request", params);
                }
            }
            "resume" => self.open("session/resume", json!([])),
            "resume with a server" => {
                let server = json!({"name": "a", "command": "/bin/true", "args": [], "env": []});
                self.open("session/resume", json!([server]));
            }
            "load" => {
                self.loads.push(self.clock.now());
                self.open("session/load", json!([]));
            }
            "give up opening" => {
                if let Some(opening) = self.openings.last() {
                    let params = json!({"requestId": opening});
                    self.editor.notify("$/cancel_request", params);
                }
            }
            "choose a mode" => {
                let mode = ["plan", "agent"][step.choice % 2];
                let params = json!({"sessionId": self.session, "modeId": mode});
                let request = self.request("session/set_mode", params);
                self.modes.push((request, mode));
                // A running turn gets it at once, and what waits for the end of that turn after it.
                let is_open = |sent: &Sent| sent.text == COMPACT && self.is_open(&sent.request);
                if let Some(first) = self.prompts.iter().position(is_open) {
                    for prompt in &mut self.prompts[first..] {
                        prompt.mode = None;
                    }
                }
            }
            "allow the start" => {
                backend.allow_start(match step.choice % 3 {
                    0 => Start::AtOnce,
                    1 => Start::Fails("the disk is full"),
                    _ => {
                        let runs = CancellationToken::new();
                        let soon = runs.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(20)).await;
                            soon.cancel();
                        });
                        Start::When(runs)
                    }
                });
            }
            "close" => {
                let request = self.request("session/close", json!({"sessionId": self.session}));
                self.last_close = request;
                self.servers.push((request, json!([])));
                self.folders.push((request, json!([])));
            }
            "answer dialog" => {
                let open = self.editor.log.iter().rev().find(|message| {
                    (message["method"] == PERMISSION || message["method"] == FORM)
                        && !self.dialogs.contains(&message["id"])
                });
                let Some(request) = open.cloned() else {
                    return;
                };
                self.dialogs.push(request["id"].clone());
                if request["method"] == FORM {
                    return self.fill_in(&request, step.choice);
                }
                let offered = request["params"]["options"].to_string();
                let option = match step.choice {
                    0 | 1 if offered.contains("allow_edits") => "allow_edits",
                    0 | 1 => "allow_once",
                    2 | 3 => "reject_once",
                    _ => {
                        let closed = json!({"outcome": {"outcome": "cancelled"}});
                        return self.editor.answer(&request, closed);
                    }
                };
                self.editor.choose(&request, option);
                self.choices.push(Choice {
                    call: request["params"]["toolCall"]["toolCallId"].clone(),
                    accepted: option != "reject_once",
                    edits: option == "allow_edits",
                });
            }
            "gap" => {
                self.gap = true;
                chat.stale();
            }
            "restart" => {
                self.lent.lock().unwrap().forget();
                self.compactions.end(lost());
                self.forget_questions();
                chat.restart();
                self.end_children();
            }
            "down" => {
                self.gap = true;
                self.lent.lock().unwrap().forget();
                backend.take_down(Outage::NotRunning);
                if self.compactions.is_at_work() {
                    self.compactions.end(lost());
                    chat.run("idle");
                }
                self.end_children();
            }
            "back" => {
                self.gap = false;
                backend.bring_back();
                self.send_snapshots();
            }
            // It answers, but the stream of the chat is not there yet.
            "back without a word" => backend.bring_back(),
            "streams lag" => self.lags.store(true, Ordering::SeqCst),
            "streams keep up" => self.lags.store(false, Ordering::SeqCst),
            "lose answers" => self.loses.store(true, Ordering::SeqCst),
            "answers arrive" => self.loses.store(false, Ordering::SeqCst),
            "lose requests" => self.refuses.store(true, Ordering::SeqCst),
            "requests arrive" => self.refuses.store(false, Ordering::SeqCst),
            "hold leases" if self.held.is_none() => {
                self.held = Some(backend.hold(Method::Post, LEASES));
            }
            "release leases" => release(&mut self.held),
            "hold settings" if self.held_settings.is_none() => {
                self.held_settings = Some(hold(&["set_params", "set_params_versioned"]));
            }
            "release settings" => release(&mut self.held_settings),
            "hold stops" if self.held_stops.is_none() => {
                self.held_stops = Some(hold(&["abort"]));
            }
            "release stops" => release(&mut self.held_stops),
            "hold looks" if self.held_looks.is_none() => {
                self.held_looks = Some(backend.hold(Method::Post, PREVIEW));
            }
            "release looks" => release(&mut self.held_looks),
            "deleted elsewhere" => {
                self.deleted = true;
                backend.remove_chat(&chat.id);
                chat.close(Closed::NotFound);
                self.compactions.end(lost());
            }
            "summary ends" => self.end_summary(step.choice),
            "stopped elsewhere" if self.compactions.is_at_work() => {
                chat.run("idle");
                let reason = "Context reconstruction cancelled";
                self.compactions.end(reply(200, refused(reason)));
            }
            "child speaks" => self.let_a_child_speak(&name),
            "child is done" => self.end_a_child(step.choice),
            // The engine begins nothing else before the summary is done.
            _ if self.compactions.is_at_work() => {}
            "save" => self.take_next(),
            "answered elsewhere" => self.answer_elsewhere(&name),
            "answers wait" => chat.take_answers_slowly(),
            "others write" if chat.open_request().is_none() || self.waits_for_answer() => {
                chat.write_as(&format!("other-{name}"), "And be quick");
                self.go_on();
            }
            // The turn goes on only with an answer.
            "ask" | "agents work" | "pause" | "complete" if self.waits_for_answer() => {}
            what => match (what, chat.open_request()) {
                ("stopped elsewhere", Some(_)) => {
                    if self.gap {
                        self.unheard_stops.push(self.clock.now());
                    }
                    chat.abort();
                }
                ("complete", Some(_)) => self.complete(&name),
                ("ask" | "agents work", Some(id)) if chat.is_queued(&id) || chat.is_paused() => {}
                ("ask", _) => self.ask(&name, index),
                ("child asks", _) => self.ask_for_a_child(&name, index),
                ("child works", Some(id)) if !chat.is_queued(&id) && !self.gap => {
                    self.start_child(&name);
                }
                ("agents work", Some(_)) => {
                    self.stand(&name, "wait", "agents");
                    chat.run("waiting_user_input");
                }
                ("pause", Some(_)) if step.choice % 2 == 0 => {
                    self.go_on();
                    chat.call_tools(&name, &[(&name, "shell", json!({"command": "make"}))]);
                    chat.pause(&name, &[(&name, "shell", "make", "ask")]);
                }
                ("pause", Some(_)) => {
                    self.go_on();
                    let other = format!("{name}-too");
                    let arguments = || json!({"patch": "x"});
                    chat.call_tools(
                        &name,
                        &[
                            (&name, "apply_patch", arguments()),
                            (&other, "apply_patch", arguments()),
                        ],
                    );
                    let call = |id| (id, "apply_patch", "apply_patch", "ask");
                    chat.pause(&name, &[call(name.as_str()), call(other.as_str())]);
                }
                ("others compact", None) if !chat.is_busy() && !self.gap => {
                    chat.compaction_phase("running");
                    self.compactions.begin("", None);
                }
                ("others work", None) => chat.run("generating"),
                ("others are done", None) => chat.run("idle"),
                _ => {}
            },
        }
    }

    fn end_summary(&self, choice: usize) {
        if !self.compactions.is_at_work() {
            return;
        }
        match choice {
            0..=2 => {
                self.chat.finish_compaction();
                let done = json!({"applied": true, "reason": null, "stats": {}});
                self.compactions.end(reply(200, done));
            }
            3 | 4 => {
                let reason = "Reconstruction produced no useful completed context";
                self.compactions.fail(reply(200, refused(reason)));
            }
            // The daemon does not wait any longer.
            _ => self.compactions.fail(lost()),
        }
    }

    fn is_open(&self, request: &u64) -> bool {
        let mut log = self.editor.log.iter();
        !log.any(|line| is_response(line, *request))
    }

    /// Whether the user has closed the session, and no opening has worked since.
    fn is_closed(&self) -> bool {
        let mut openings = self.openings.iter().rev();
        let works = |opening: &u64| {
            let mut log = self.editor.log.iter();
            log.any(|line| is_response(line, *opening) && line["result"].is_object())
        };
        self.last_close
            > openings
                .find(|opening| works(opening))
                .copied()
                .unwrap_or(0)
    }

    /// Whether a request of the user is open.
    fn somebody_waits(&self) -> bool {
        self.requests.iter().any(|request| self.is_open(request))
    }

    /// Everything works again, the engine finishes what it has, and the user comes back.
    async fn end(&mut self) {
        release(&mut self.held);
        release(&mut self.held_settings);
        release(&mut self.held_stops);
        release(&mut self.held_looks);
        self.editor.engine.backend.bring_back();
        self.loses.store(false, Ordering::SeqCst);
        self.refuses.store(false, Ordering::SeqCst);
        self.end_children();
        if self.is_closed() && !self.deleted {
            self.open("session/resume", json!([]));
        }
        for round in 0..30 {
            if round >= 6 && !self.somebody_waits() {
                return;
            }
            self.end_summary(0);
            self.chat.unpause();
            // Answers that waited can still arrive.
            if round >= 2 {
                self.withdraw_questions();
            }
            for turn in 0.. {
                self.take_next();
                if self.waits_for_answer() || self.chat.open_request().is_none() {
                    break;
                }
                self.complete(&format!("end-{round}-{turn}"));
            }
            if self.chat.is_busy() && !self.waits_for_answer() {
                self.chat.run("idle");
            }
            if std::mem::take(&mut self.gap) {
                self.send_snapshots();
            }
            tokio::time::sleep(Duration::from_secs(100)).await;
            self.editor.quiet().await;
        }
    }

    /// Whether something was sent again that had arrived: decisions of one call, or answers to one
    /// question. Each has a key that names what it is about.
    fn repeats(&self, kind: &str, key: impl Fn(&Value) -> Vec<Value>) -> bool {
        let done = self.done.lock().unwrap();
        let sent = self.chat.commands(kind);
        let mut settled = Vec::new();
        for body in &sent {
            let about = key(body);
            if about.iter().any(|about| settled.contains(about)) {
                return true;
            }
            let request = &body["client_request_id"];
            if done.contains(request) && !self.dropped.contains(request) {
                settled.extend(about);
            }
        }
        false
    }

    /// Whether the prompt ran without something that the client had lent before, or still did. What
    /// came with a request that was refused or cancelled may count or not.
    fn lacked(&self, prompt: &Sent, leases: &[Value]) -> bool {
        let is_void = |request: u64| {
            let mut answers = self.editor.log.iter();
            answers.any(|line| {
                let is_cancelled = line["result"]["stopReason"] == "cancelled";
                is_response(line, request) && (line["error"].is_object() || is_cancelled)
            })
        };
        let lacks = |said: &[(u64, Value)], until: usize, has: &dyn Fn(&Value) -> bool| {
            let mut before = (0..=until).rev();
            let first = before.find(|index| !is_void(said[*index].0)).unwrap_or(0);
            let mut wanted = said[first..].iter().map(|(_, wanted)| wanted);
            !wanted.any(|wanted| !wanted[0].is_string() || has(wanted))
        };
        let has_server = |_: &Value| leases.iter().any(|lease| lease["servers"][0].is_object());
        let has_folders =
            |folders: &Value| leases.iter().any(|lease| lease["skill_roots"] == *folders);
        lacks(&self.servers, prompt.servers, &has_server)
            || lacks(&self.folders, prompt.folders, &has_folders)
    }

    /// How the request ended, and when the client heard of it.
    fn end_of(&self, sent: &Sent) -> Option<(usize, Value)> {
        let heard = self.heard.lock().unwrap();
        let mut lines = heard.iter();
        let end = lines.find(|(_, line)| is_response(line, sent.request));
        end.cloned()
    }

    /// Also about the order in which everything reached the engine.
    fn mistakes_with_compactions(
        &self,
        arrivals: &[Arrival],
        senders: &[Option<&Sent>],
    ) -> Vec<&'static str> {
        let mut found = Vec::new();
        let heard = self.heard.lock().unwrap();
        let all = self.compactions.all.lock().unwrap();
        let end_of = |sent: &Sent| {
            let mut lines = heard.iter();
            lines.find(|(_, line)| is_response(line, sent.request))
        };
        // Of several, only the first that waits is carried out.
        let owner = |one: &Compaction| {
            self.prompts.iter().position(|sent| {
                let is_open = end_of(sent).is_none_or(|(end, _)| *end > one.begun);
                sent.text == COMPACT && sent.at < one.begun && is_open
            })
        };
        let own: Vec<_> = all.iter().filter(|one| one.own).collect();
        let mut reached: Vec<_> = own.iter().map(|one| (one.begun, owner(one))).collect();
        if reached.iter().any(|(_, sent)| sent.is_none()) {
            found.push("compacted for nobody");
        }
        let arrivals = arrivals.iter().zip(senders);
        reached.extend(arrivals.filter_map(|(arrival, sender)| {
            let request = sender.as_ref()?.request;
            let mut prompts = self.prompts.iter();
            Some((arrival.at, prompts.position(|sent| sent.request == request)))
        }));
        reached.sort_unstable();
        if reached.windows(2).any(|two| two[0].1 >= two[1].1) {
            found.push("out of order");
        }
        if self.compactions.disturbed.load(Ordering::SeqCst) {
            found.push("disturbed a compaction");
        }
        for (index, sent) in self.prompts.iter().enumerate() {
            let Some((end, response)) = end_of(sent).filter(|_| sent.text == COMPACT) else {
                continue;
            };
            let during = sent.at..*end;
            let one = own.iter().find(|one| owner(one) == Some(index));
            if one.is_some_and(|one| sent.mode.as_ref().is_some_and(|mode| *mode != one.mode)) {
                found.push("compacted in another mode");
            }
            let mut words = heard
                .iter()
                .filter(|(at, _)| during.contains(at))
                .map(|(_, line)| said(&line["params"]["update"]))
                .collect::<String>();
            let is_told = words.contains("ompact");
            words += response["error"]["message"].as_str().unwrap_or_default();
            words += said(&response["result"]);
            let ended = |one: &Compaction| one.ended.is_some_and(|at| during.contains(&at));
            let worked = all.iter().any(|one| one.worked && ended(one));
            if is_success(response) && !is_told && !worked {
                found.push("invented a summary");
            }
            if one.is_some_and(|one| one.worked) && words.contains("not compacted") {
                found.push("denied a summary");
            }
        }
        found
    }

    fn mistakes(&mut self, steps: &[Step]) -> Vec<&'static str> {
        let mut found = Vec::new();
        self.look_at_decisions();
        if self.undecided {
            found.push("decided without the user");
        }
        let calls = |body: &Value| {
            let decisions = body["decisions"].as_array().into_iter().flatten();
            let pause = &body["expected_pause_id"];
            decisions
                .map(|decision| json!([pause, decision["tool_call_id"]]))
                .collect()
        };
        if self.repeats("tool_decisions", calls) {
            found.push("decided twice");
        }
        let question = |body: &Value| vec![body["tool_call_id"].clone()];
        if self.repeats(ANSWER, question) {
            found.push("answered twice");
        }
        let answers = self.chat.commands(ANSWER);
        let answers: Vec<_> = answers.iter().map(words).collect();
        let made = |moves: &[&str]| steps.iter().any(|step| moves.contains(&step.what));
        // A cancel that came too late does not wait forever for a stream with a gap.
        let may_miss_more = made(&["cancel", "cancel request"]) && made(&["gap", "down"]);
        let log = &self.editor.log;
        for request in &self.requests {
            match log
                .iter()
                .filter(|line| is_response(line, *request))
                .count()
            {
                0 => found.push("no response"),
                1 => {}
                _ => found.push("two responses"),
            }
        }
        let arrived = self.arrived();
        let mut messages = arrived.iter().map(|(_, text)| text);
        if messages.any(|text| text == COMPACT) || answers.contains(&COMPACT) {
            found.push("sent a command to the model");
        }
        for (index, (_, text)) in arrived.iter().enumerate() {
            if arrived[..index].iter().any(|(_, earlier)| earlier == text) {
                found.push("sent twice");
            }
            if self.withdrawn.contains(text) {
                found.push("ran after a cancel");
            }
            if answers.contains(&text.as_str()) {
                found.push("sent as an answer and as a message");
            }
        }
        if self.started_alone {
            found.push("started for nobody");
        }
        if self.is_deaf {
            found.push("did not listen to what comes of it");
        }
        if self.asked.load(Ordering::SeqCst) > TOO_MANY {
            found.push("asked for ever");
        }
        let ran = self.ran.lock().unwrap();
        let senders = self.senders(&ran.1);
        found.extend(self.mistakes_with_compactions(&ran.1, &senders));
        found.extend(self.mistakes_with_questions(&ran.1, &senders));
        found.extend(self.mistakes_with_turns());
        found.extend(self.mistakes_with_children());
        let is_told = log.iter().any(|line| {
            let text = said(&line["params"]["update"]);
            let missing = ["goes on without", "not available", "MCP server a:"];
            missing.iter().any(|words| text.contains(words))
        });
        for prompt in self.prompts.iter().filter(|sent| !sent.is_early) {
            let end = self.end_of(prompt);
            let end = end.filter(|(_, response)| is_cancelled(response));
            let mut stops = self.stops.iter();
            if end.is_some_and(|(end, _)| !stops.any(|stop| (prompt.at..end).contains(stop))) {
                found.push("cancelled for nobody");
            }
        }
        let rows = self.chat.messages();
        for prompt in self.prompts.iter().filter(|sent| sent.text != COMPACT) {
            let is_own = |sender: &Option<&Sent>| {
                sender.is_some_and(|sender| sender.request == prompt.request)
            };
            let arrival = senders.iter().position(is_own).map(|index| &ran.1[index]);
            if let Some(arrival) = arrival {
                if prompt
                    .mode
                    .as_ref()
                    .is_some_and(|mode| *mode != arrival.mode)
                {
                    found.push("ran in another mode");
                }
                let lent = arrival.lent.as_ref().filter(|_| !is_told);
                if lent.is_some_and(|lent| self.lacked(prompt, lent)) {
                    found.push("ran without what was lent");
                }
            }
            let end = self.end_of(prompt);
            let has_failed = end.as_ref().is_some_and(|(_, response)| {
                let says = |what: &str| response.to_string().contains(what);
                // Somebody else was faster, and the agent may not have heard of it yet.
                let is_late = says("nobody got your answer")
                    || (says("Your answer did not arrive") && made(&["answered elsewhere"]));
                !is_success(response) && !is_cancelled(response) && !is_late
            });
            // Only the chat confirms a goal.
            let is_blind = prompt.is_goal && made(&["gap"]);
            if has_failed && !is_blind && !made(&TROUBLE) {
                found.push("failed without a reason");
            }
            let Some((end, _)) = end.filter(|(_, response)| is_success(response)) else {
                continue;
            };
            let Some(arrival) = arrival.filter(|arrival| arrival.at < end) else {
                if !(made(&["lose answers"]) && self.came_too_late(prompt, end)) {
                    found.push("invented an answer");
                }
                continue;
            };
            // They begin no turn.
            if prompt.is_goal || arrival.decides() {
                continue;
            }
            let id = &arrival.body["client_request_id"];
            let row = rows.iter().position(|row| row["client_message_id"] == *id);
            if row.is_some_and(|row| self.ended_with_a_question(arrival, row, end)) {
                continue;
            }
            let leaves_a_child = || id.as_str().is_some_and(|id| self.leaves_a_child(id, end));
            if !may_miss_more && leaves_a_child() {
                found.push("ended before its child agent");
            }
            // An answer that went into the turn of somebody else has no outcome of its own.
            let is_known = id.as_str().is_some_and(|id| self.chat.knows(id));
            let mut stops = self.unheard_stops.iter();
            if !is_known && stops.any(|stop| (arrival.at..end).contains(stop)) {
                continue;
            }
            let after = row.map_or(&[][..], |row| &rows[row..]);
            let result = after.iter().find(|row| row["finish_reason"] == "stop");
            let Some(result) = result.and_then(|row| row["content"].as_str()) else {
                found.push("invented success");
                continue;
            };
            let heard = self.heard.lock().unwrap();
            let mut before = heard.iter().take_while(|(at, _)| *at < end);
            let told = before.any(|(_, line)| {
                let text = line["params"]["update"]["content"]["text"].as_str();
                let is_enough = |text: &str| text.contains(result) || text.contains(INCOMPLETE);
                !is_of_a_child(line) && text.is_some_and(is_enough)
            });
            if !told && !may_miss_more {
                found.push("ended before its answer");
            }
        }
        let is_left_open = |line: &&Value| {
            let withdraws = |other: &Value| {
                other["method"] == "$/cancel_request" && other["params"]["requestId"] == line["id"]
            };
            (line["method"] == PERMISSION || line["method"] == FORM)
                && !self.dialogs.contains(&line["id"])
                && !log.iter().any(withdraws)
        };
        // They can still be answered when Refact is there again.
        if !made(&["down"]) && log.iter().any(|line| is_left_open(&line)) {
            found.push("left a dialog open");
        }
        found.sort_unstable();
        found.dedup();
        found
    }
}

async fn mistakes_in(client: &str, steps: &[Step]) -> Vec<&'static str> {
    let mut game = Game::start(client).await;
    let backend = game.editor.engine.backend.clone();
    for (index, step) in steps.iter().enumerate() {
        let (starts, waits) = (backend.starts(), game.somebody_waits());
        let got = game.got();
        game.play(index, *step);
        let waits = waits || game.somebody_waits();
        game.settled = step.pause >= 50;
        if step.pause > 0 {
            tokio::time::sleep(Duration::from_millis(step.pause)).await;
        }
        let instant = Duration::from_millis(1);
        while let Ok(Some(line)) =
            tokio::time::timeout(instant, game.editor.from_agent.next()).await
        {
            game.editor.log.push(serde_json::from_str(&line).unwrap());
        }
        game.started_alone |= !waits && backend.starts() > starts;
        let is_closed = game.is_closed();
        if is_closed {
            game.forget_answers();
        }
        game.listens |= game.got() > got && !game.gap && !game.deleted && !is_closed;
        let had_time = step.pause >= 1500 && game.is_undisturbed_for(LOOKS_AGAIN);
        game.is_deaf |= had_time && game.listens && !game.hears();
        if game.settled && game.is_followed() {
            game.look_at_questions();
            if step.pause >= 40_000 {
                game.look_at_turns();
                game.look_for_children();
            }
        }
    }
    game.end().await;
    let found = game.mistakes(steps);
    game.editor.leave().await;
    found
}

/// Leaves out every step that the game does not need to fail.
async fn shortest(client: &str, mut steps: Vec<Step>) -> Vec<Step> {
    let mut index = 0;
    while index < steps.len() {
        let mut fewer = steps.clone();
        fewer.remove(index);
        if mistakes_in(client, &fewer).await.is_empty() {
            index += 1;
        } else {
            (steps, index) = (fewer, 0);
        }
    }
    steps
}

#[tokio::test(start_paused = true)]
async fn whatever_happens_the_promises_hold() {
    let number = |name: &str, default: u64| {
        let set = std::env::var(name).ok();
        set.map_or(default, |set| set.parse().expect("a number"))
    };
    let from = number("SEED", 0);
    let mut kinds: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for seed in from..from + number("GAMES", 200) {
        let mut dice = Dice::new(seed);
        let (client, _) = clients()[(seed / 8 % 3) as usize];
        // It begins with a compaction, a question, a user who comes back to one, a visit to another
        // session, a question from before a long interruption or of a child agent, just a turn, or
        // one with a child agent.
        let first = match seed % 8 {
            0 => vec!["compact"],
            1 => vec!["prompt", "save", "ask"],
            2 => vec!["ask", "close", "resume"],
            3 => vec!["close", "load", "prompt", "save"],
            4 => vec!["ask", "down", "back"],
            5 => vec!["child asks"],
            6 => vec!["prompt", "save", "child works", "child speaks"],
            _ => vec!["prompt", "save"],
        };
        let first = first.into_iter().map(|what| Step {
            what,
            pause: if what == "down" { 40_000 } else { 50 },
            choice: 0,
        });
        let steps: Vec<_> = first.chain((0..12).map(|_| dice.step())).collect();
        if mistakes_in(client, &steps).await.is_empty() {
            continue;
        }
        let steps = shortest(client, steps).await;
        let moves: Vec<_> = steps.iter().map(|step| step.what).collect();
        let timed = steps
            .iter()
            .map(|step| format!("{} ({}) +{}", step.what, step.choice, step.pause));
        let timed: Vec<_> = timed.collect();
        let found = mistakes_in(client, &steps).await;
        let kind = format!("{client}: {found:?}: {}", moves.join(", "));
        let known = kinds.entry(kind).or_insert((0, timed.join(", ")));
        known.0 += 1;
    }
    assert!(kinds.is_empty(), "{kinds:#?}");
}
