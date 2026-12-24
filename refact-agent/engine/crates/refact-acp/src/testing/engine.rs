//! An engine with chats that a test, or a script, drives step by step. What it sends has the shape of
//! `refact-chat-api`'s types.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

use super::{reply, FakeBackend, PROJECT};
use crate::backend::{BackendError, Closed, EngineCall, EngineReply, Frame, Method, Topic};
use crate::ids::SessionId;

pub const MODEL: &str = "demo/large";
pub const OTHER_MODEL: &str = "demo/small";

/// Of a long chat a subscriber gets the latest rows, and the older ones in pages of this size.
const PAGE: usize = 256;

type Answer = Result<EngineReply, BackendError>;
type Script = Arc<dyn Fn(FakeChat, Prompt) + Send + Sync>;

/// A message the engine accepted.
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub request_id: String,
    pub content: Value,
}

pub struct FakeEngine {
    pub backend: Arc<FakeBackend>,
    shared: Arc<Shared>,
}

struct Shared {
    backend: Arc<FakeBackend>,
    root: PathBuf,
    page: AtomicUsize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    chats: Vec<FakeChat>,
    created: usize,
    script: Option<Script>,
    /// Child agents that the client cancelled.
    cancelled: Vec<String>,
    /// Those that run.
    processes: HashMap<String, Process>,
    /// The folders that clients lend, by chat and lease.
    skills: BTreeMap<(String, String), Vec<Value>>,
    file: Option<PathBuf>,
}

struct Process {
    chat: String,
    output: Vec<Value>,
}

impl Process {
    /// What a new subscriber gets.
    fn state(&self, id: &str, status: &str, code: Option<i32>) -> Value {
        json!({
            "process": {"process_id": id, "status": status, "exit_code": code},
            "output": {"start": 0, "next": self.output.len(), "chunks": self.output},
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn model(name: &str, enabled: bool) -> Value {
    json!({
        "type": "chat", "name": name, "display_name": name, "n_ctx": 200_000, "enabled": enabled,
        "supports_tools": true, "supports_agent": true, "reasoning_effort_options": ["low", "high"],
        "supports_thinking_budget": false,
    })
}

pub fn caps(enabled: bool) -> Value {
    json!({"schema_version": 1, "sections": {"caps": {
        "chat_models": {MODEL: model("Large", enabled), OTHER_MODEL: model("Small", enabled)},
        "chat_default_model": MODEL,
    }}})
}

/// What the `subagent` tool writes into the chat that it starts.
pub fn assignment(id: &str, task: &str) -> Value {
    let content = format!(
        "# Role\nYou are a background child agent started by a parent chat through the `subagent` \
        tool.\n\n# Your Task\n{task}\n\n# Expected Result\nA short report.\n\n# Active peers\nNone\
        \n\n# Rules\n- Complete the task.\n\n# Final report\nEnd with your status.\n\n\
        ## Configured child role instructions\nYou are careful."
    );
    json!({"message_id": id, "role": "event", "content": content, "event": {
        "subkind": "system_notice", "source": "agents.spawn",
        "payload": {"config_name": "subagent"}}})
}

impl FakeEngine {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let backend = FakeBackend::new(&root);
        let shared = Arc::new(Shared {
            backend: backend.clone(),
            root,
            page: AtomicUsize::new(PAGE),
            state: Mutex::default(),
        });
        let mode = |id: &str, title: &str| json!({"id": id, "title": title, "description": "", "thread_defaults": {}});
        backend.publish(Topic::project("catalog.caps"), Frame::Snapshot(caps(true)));
        backend.publish(
            Topic::project("catalog.modes"),
            Frame::Snapshot(json!({"schema_version": 1, "sections": {"modes": {
                "modes": [mode("agent", "Agent"), mode("plan", "Plan")]}}})),
        );
        backend.publish(
            Topic::project("catalog.commands"),
            Frame::Snapshot(json!({
                "commands": [{"name": "ship", "description": "Land it", "argument_hint": "[branch]"}],
                "skills": [],
            })),
        );
        let engine = Self {
            backend,
            shared,
        };
        engine.publish_list();
        engine.route(Method::Post, "/chats", |shared, _| shared.create());
        engine.chat_route(Method::Get, "/trajectories/*", FakeChat::transcript);
        engine.route(Method::Get, "/trajectories/all", |shared, call| {
            let displayable = ("displayable_only".into(), "true".into());
            let mut rows = shared.rows(call.query.contains(&displayable));
            if let Some((_, only)) = call.query.iter().find(|(name, _)| name == "id") {
                rows.retain(|row| row["id"] == **only);
            }
            reply(200, json!(rows))
        });
        engine.route(Method::Delete, "/trajectories/*", |shared, call| {
            let id = segment(call, 2);
            let if_empty = call.query.contains(&("if_empty".into(), "true".into()));
            if if_empty && shared.chat(&id).is_some_and(|chat| !chat.is_empty()) {
                return reply(409, json!({"code": "chat_not_empty"}));
            }
            let mut state = lock(&shared.state);
            let before = state.chats.len();
            state.chats.retain(|chat| chat.id != id);
            if state.chats.len() == before {
                return reply(404, json!({"error": "no such chat"}));
            }
            drop(state);
            shared.backend.remove_chat(&id);
            shared.publish_list();
            reply(200, json!({"status": "deleted"}))
        });
        engine.chat_route(Method::Post, "/trajectories/*/archive", |chat, call| {
            let archived = &call.body.as_ref().expect("a body")["archived"];
            chat.lock().archived = archived == &json!(true);
            chat.engine.publish_list();
            reply(200, json!({"id": chat.id, "archived": archived}))
        });
        engine.chat_route(Method::Post, "/chats/*/commands", FakeChat::command);
        engine.chat_route(Method::Delete, "/chats/*/queue/*", |chat, call| {
            chat.stop(&segment(call, 4))
        });
        engine.chat_route(
            Method::Post,
            "/chats/*/trajectory/llm-compress/preview",
            |chat, _| chat.preview_compaction(),
        );
        engine.chat_route(
            Method::Post,
            "/chats/*/trajectory/llm-compress/apply",
            FakeChat::compact,
        );
        engine.chat_route(Method::Get, "/chats/*/history", FakeChat::older);
        engine.chat_route(Method::Get, "/chats/*/messages/*", |chat, call| {
            let id = segment(call, 4);
            let messages = chat.lock().messages.clone();
            match messages.into_iter().find(|row| row["message_id"] == *id) {
                Some(message) => reply(200, message),
                None => reply(404, json!({"error": "no such message"})),
            }
        });
        engine.route(
            Method::Post,
            "/background-agents/*/cancel",
            |shared, call| {
                lock(&shared.state).cancelled.push(segment(call, 2));
                reply(200, json!({"status": "cancelled"}))
            },
        );
        engine.route(Method::Post, "/exec/*/kill", |shared, call| {
            let id = segment(call, 2);
            let owner = lock(&shared.state)
                .processes
                .get(&id)
                .map(|process| process.chat.clone());
            let Some(owner) = owner else {
                return reply(404, json!({"error": "process not found"}));
            };
            if !call.query.contains(&("chat_id".into(), owner)) {
                return reply(403, json!({"error": "process access denied"}));
            }
            shared.end_process(&id, "killed", None);
            reply(200, json!({"process_id": id, "status": "killed"}))
        });
        engine.route(Method::Post, "/chats/*/mcp-leases", |shared, call| {
            let servers = call.body.as_ref().and_then(|body| body["servers"].as_array());
            let connected: Vec<_> = servers
                .into_iter()
                .flatten()
                .map(|server| {
                    json!({"name": server["name"], "status": "connected", "tool_count": 1})
                })
                .collect();
            let server = connected.first().and_then(|server| server["name"].as_str());
            let folder = call.body.as_ref().and_then(|body| body["skill_roots"][0].as_str());
            let lent = server.or_else(|| folder?.rsplit('/').next());
            let id = format!("lease-of-{}", lent.unwrap_or("nothing"));
            shared.lend_skills(call, id.clone());
            reply(
                201,
                json!({"lease_id": id, "token": "t1", "expires_in_ms": 45_000, "servers": connected}),
            )
        });
        engine.route(
            Method::Post,
            "/chats/*/mcp-leases/*/renew",
            |shared, call| {
                shared.lend_skills(call, segment(call, 4));
                reply(200, json!({"expires_in_ms": 45_000}))
            },
        );
        engine.route(
            Method::Post,
            "/chats/*/mcp-leases/*/release",
            |shared, call| {
                let lease = (segment(call, 2), segment(call, 4));
                lock(&shared.state).skills.remove(&lease);
                reply(200, json!({"revoked": true, "cleanup": "complete"}))
            },
        );
        engine.route(Method::Post, "/at-command-completion", |shared, call| {
            let chat = call.body.as_ref().expect("a body")["chat_id"].clone();
            let mut names = Vec::new();
            let mut details = json!({});
            for ((owner, _), folders) in &lock(&shared.state).skills {
                for folder in folders.iter().filter(|_| chat == **owner) {
                    let skill = folder.as_str().and_then(|folder| folder.rsplit('/').next());
                    let name = format!("/ide:{}", skill.unwrap_or_default());
                    details[&name] = json!({"description": "From the editor", "kind": "skill",
                        "source": "editor"});
                    names.push(name);
                }
            }
            reply(
                200,
                json!({"completions": names, "replace": [0, 5], "is_cmd_executable": false,
                    "completion_details": details}),
            )
        });
        engine
    }

    fn route(
        &self,
        method: Method,
        pattern: &str,
        handler: impl Fn(&Arc<Shared>, &EngineCall) -> Answer + Send + Sync + 'static,
    ) {
        let shared = Arc::downgrade(&self.shared);
        self.backend
            .route(method, pattern, move |call| match shared.upgrade() {
                Some(shared) => handler(&shared, call),
                None => Err(BackendError::NotSent("the engine is gone".into())),
            });
    }

    fn chat_route(
        &self,
        method: Method,
        pattern: &str,
        handler: impl Fn(&FakeChat, &EngineCall) -> Answer + Send + Sync + 'static,
    ) {
        self.route(method, pattern, move |shared, call| {
            match shared.chat(&segment(call, 2)) {
                Some(chat) => handler(&chat, call),
                None => reply(404, json!({"error": "no such chat"})),
            }
        });
    }

    /// Runs for every accepted message.
    pub fn on_prompt(&self, script: impl Fn(FakeChat, Prompt) + Send + Sync + 'static) {
        lock(&self.shared.state).script = Some(Arc::new(script));
    }

    /// Makes every chat with more rows a long one.
    pub fn send_at_once(&self, rows: usize) {
        self.shared.page.store(rows, Ordering::Relaxed);
    }

    /// Adds a chat that exists already.
    pub fn add_chat(&self, id: &str, messages: Vec<Value>) -> FakeChat {
        let chat = self.shared.add(id.to_owned(), json!({}));
        chat.lock().messages = messages;
        chat.snapshot();
        chat
    }

    /// Keeps the chats in the file from now on, for another run. Returns those that it had already
    /// and that were at work, with what they worked on.
    pub fn keep_chats_in(&self, file: PathBuf) -> Vec<(FakeChat, Prompt)> {
        let kept = std::fs::read(&file).unwrap_or_default();
        let kept: Value = serde_json::from_slice(&kept).unwrap_or_default();
        let rows = |key: &str| kept[key].as_array().cloned().unwrap_or_default();
        for root in rows("directories") {
            self.backend
                .open_root(Path::new(root.as_str().unwrap_or_default()));
        }
        let running = kept["processes"].clone();
        let kept = rows("chats");
        let mut at_work = Vec::new();
        for kept in &kept {
            let id = kept["id"].as_str().unwrap_or_default();
            let chat = self.shared.add(id.to_owned(), kept["thread"].clone());
            chat.restore(kept);
            chat.snapshot();
            chat.end_background();
            at_work.extend(chat.open_prompt().map(|prompt| (chat, prompt)));
        }
        for (process, chat) in running.as_object().into_iter().flatten() {
            self.shared
                .start_process(process, chat.as_str().unwrap_or_default());
        }
        let mut state = lock(&self.shared.state);
        state.created = kept.len();
        state.file = Some(file);
        drop(state);
        self.publish_list();
        at_work
    }

    /// The commands that run, with their chats.
    pub fn processes(&self) -> Vec<(FakeChat, String)> {
        let state = lock(&self.shared.state);
        let chat = |id: &str| state.chats.iter().find(|chat| chat.id == id).cloned();
        let running = state.processes.iter();
        running
            .filter_map(|(id, process)| Some((chat(&process.chat)?, id.clone())))
            .collect()
    }

    /// The chats in the order of their creation.
    pub fn chat(&self, index: usize) -> FakeChat {
        lock(&self.shared.state).chats[index].clone()
    }

    fn publish_list(&self) {
        self.shared.publish_list();
    }
}

fn output_of(process: &str, chat: &str) -> Topic {
    Topic {
        chat_id: Some(chat.to_owned()),
        ..Topic::resource("exec.process", process).variant("transcript")
    }
}

/// Whether this is the question of a child agent about a command.
fn is_approval(question: &str) -> bool {
    question.starts_with("agent-approval:")
}

fn segment(call: &EngineCall, index: usize) -> String {
    call.path
        .split('/')
        .nth(index)
        .unwrap_or_default()
        .to_owned()
}

impl Shared {
    /// Where the page begins that ends with these rows. It has a call and its results together.
    fn page_start(&self, rows: &[Value]) -> usize {
        let page = self.page.load(Ordering::Relaxed);
        let mut start = rows.len();
        while start > 0 {
            let is_result = |row: &Value| row["role"] == "tool";
            let first = rows[..start].iter().rposition(|row| !is_result(row));
            let first = first.unwrap_or(0);
            if start < rows.len() && rows.len() - first > page {
                break;
            }
            start = first;
        }
        start
    }

    fn chat(&self, id: &str) -> Option<FakeChat> {
        let state = lock(&self.state);
        state.chats.iter().find(|chat| chat.id == id).cloned()
    }

    fn create(self: &Arc<Self>) -> Answer {
        let id = {
            let mut state = lock(&self.state);
            state.created += 1;
            format!("new-{}", state.created)
        };
        let chat = self.add(id.clone(), json!({}));
        chat.snapshot();
        reply(
            200,
            json!({"status": "created", "chat_id": id, "settings_revision": "r1"}),
        )
    }

    fn add(self: &Arc<Self>, id: String, thread: Value) -> FakeChat {
        let mut settings = json!({
            "id": id, "title": "New Chat", "model": MODEL, "mode": "agent", "tool_use": "agent",
            "auto_approve_editing_tools": false, "auto_approve_dangerous_commands": false,
        });
        merge(&mut settings, &thread);
        let chat = FakeChat {
            id: id.clone(),
            engine: self.clone(),
            data: Arc::new(Mutex::new(Data {
                seq: 1,
                revision: 1,
                thread: settings,
                runtime: json!({
                    "state": "idle", "paused": false, "error": null, "queue_size": 0,
                    "pause_reasons": [], "queued_items": [], "recovery": null,
                    "python_approvals": [],
                }),
                ..Data::default()
            })),
        };
        lock(&self.state).chats.push(chat.clone());
        self.backend.add_chat(&id, Some("r1"));
        self.publish_list();
        chat
    }

    /// The chats of child agents are not displayable.
    fn rows(&self, displayable: bool) -> Vec<Value> {
        let state = lock(&self.state);
        let shown = |chat: &&FakeChat| {
            let data = chat.lock();
            !displayable
                || data.thread["parent_id"].is_null()
                || data.thread["link_type"] == "branch"
        };
        state
            .chats
            .iter()
            .filter(shown)
            .map(FakeChat::row)
            .collect()
    }

    /// A renewal without the key changes nothing.
    fn lend_skills(&self, call: &EngineCall, lease: String) {
        let body = call.body.as_ref();
        if let Some(folders) = body.and_then(|body| body["skill_roots"].as_array()) {
            let key = (segment(call, 2), lease);
            lock(&self.state).skills.insert(key, folders.clone());
        }
    }

    fn start_process(&self, id: &str, chat: &str) {
        let process = Process {
            chat: chat.to_owned(),
            output: Vec::new(),
        };
        let now = process.state(id, "running", None);
        lock(&self.state).processes.insert(id.to_owned(), process);
        self.backend
            .publish(output_of(id, chat), Frame::Snapshot(now));
    }

    fn end_process(&self, id: &str, status: &str, code: Option<i32>) -> bool {
        let Some(ended) = lock(&self.state).processes.remove(id) else {
            return false;
        };
        let now = ended.state(id, status, code);
        let change = json!({"type": "status", "process": now["process"]});
        self.backend
            .publish_change(output_of(id, &ended.chat), change, now);
        self.save();
        true
    }

    fn save(&self) {
        let state = lock(&self.state);
        if let Some(file) = &state.file {
            let chats: Vec<_> = state.chats.iter().map(FakeChat::kept).collect();
            let running = state.processes.iter();
            let running: HashMap<_, _> = running.map(|(id, own)| (id, &own.chat)).collect();
            let kept = json!({"directories": self.backend.roots(), "chats": chats,
                "processes": running});
            let new = file.with_extension("new");
            let written = std::fs::write(&new, kept.to_string());
            let _ = written.and_then(|()| std::fs::rename(&new, file));
        }
    }

    fn publish_list(&self) {
        self.save();
        let rows = self.rows(true);
        let head = json!({
            "pagination": {"next_cursor": null, "has_more": false, "total_count": rows.len()},
            "trajectories": rows,
        });
        self.backend
            .publish(Topic::project("history.list"), Frame::Snapshot(head));
    }
}

fn merge(target: &mut Value, patch: &Value) {
    if let (Value::Object(target), Value::Object(patch)) = (target, patch) {
        for (key, value) in patch {
            target.insert(key.clone(), value.clone());
        }
    }
}

#[derive(Default)]
struct Data {
    seq: u64,
    revision: u64,
    /// Another one when rows that were there are not any more.
    history: u64,
    thread: Value,
    runtime: Value,
    messages: Vec<Value>,
    /// The message that is being written: its id and its text so far.
    draft: Option<(String, String)>,
    submissions: Vec<Value>,
    questions: Vec<Value>,
    agents: Vec<Value>,
    goal: Value,
    archived: bool,
    /// A cancel is confirmed by [`FakeChat::finish`] instead of at once.
    slow_stop: bool,
    /// Answers wait in the queue for [`FakeChat::take_answers`], as they do behind a message.
    slow_answers: bool,
    queued_answers: Vec<Value>,
    /// Like an engine that gives an answer without a prompt no outcome.
    silent_answers: bool,
}

impl Data {
    /// The messages and answers that wait for the engine to take them.
    fn queue(&self) -> Vec<&str> {
        let items = self.runtime["queued_items"].as_array().into_iter();
        items
            .flatten()
            .filter_map(|item| item["client_request_id"].as_str())
            .collect()
    }
}

#[derive(Clone)]
pub struct FakeChat {
    pub id: String,
    engine: Arc<Shared>,
    data: Arc<Mutex<Data>>,
}

impl FakeChat {
    fn lock(&self) -> MutexGuard<'_, Data> {
        lock(&self.data)
    }

    fn is_empty(&self) -> bool {
        let data = self.lock();
        data.messages.is_empty() && data.submissions.is_empty() && data.goal.is_null()
    }

    pub fn session(&self) -> SessionId {
        SessionId::new(&self.id, PROJECT).expect("a valid chat id")
    }

    pub fn topic(&self) -> Topic {
        Topic::chat("chat.thread", &self.id)
    }

    fn row(&self) -> Value {
        let data = self.lock();
        json!({
            "id": self.id, "title": data.thread["title"], "model": data.thread["model"],
            "mode": data.thread["mode"], "created_at": "2026-01-01T00:00:00Z",
            "updated_at": format!("2026-01-01T10:00:{:02}Z", data.seq % 60),
            "message_count": data.messages.len(), "session_state": data.runtime["state"],
            "root_chat_id": self.id, "worktree": data.thread["worktree"],
            "parent_id": data.thread["parent_id"], "link_type": data.thread["link_type"],
            "archived": data.archived,
        })
    }

    /// What was said, as far as it is saved.
    fn transcript(&self, call: &EngineCall) -> Answer {
        let messages = self.lock().messages.clone();
        let mut transcript = json!({"revision": format!("v{}", messages.len())});
        if call.query.contains(&("transcript".into(), "text".into())) {
            let spoken = |row: &&Value| row["role"] == "user" || row["role"] == "assistant";
            let said = messages.iter().filter(spoken);
            let said = said.map(|row| json!({"role": row["role"], "text": row["content"]}));
            transcript["messages"] = said.collect();
            transcript["truncated"] = json!(false);
        }
        reply(200, transcript)
    }

    fn state(&self, data: &Data) -> Value {
        let mut messages = data.messages.clone();
        let is_writing = data.runtime["state"] == "generating";
        if let Some((id, text)) = data.draft.as_ref().filter(|_| is_writing) {
            messages.push(json!({"message_id": id, "role": "assistant", "content": text}));
        }
        let start = self.engine.page_start(&messages);
        json!({
            "type": "snapshot", "chat_id": self.id, "seq": data.seq.to_string(),
            "thread": data.thread, "settings_revision": format!("r{}", data.revision),
            "runtime": data.runtime, "messages": messages[start..],
            "history": {"start": start, "revision": data.history.to_string()},
            "submissions": data.submissions, "pending_questions": data.questions,
            "background_agents": data.agents, "goal": data.goal,
        })
    }

    fn older(&self, call: &EngineCall) -> Answer {
        let data = self.lock();
        let revision = data.history.to_string();
        if !call.query.contains(&("revision".into(), revision.clone())) {
            return reply(409, Value::Null);
        }
        let mut query = call.query.iter();
        let before = query.find(|(name, _)| name == "before");
        let before = before.and_then(|(_, before)| before.parse().ok());
        let Some(rows) = before.and_then(|before: usize| data.messages.get(..before)) else {
            return reply(400, Value::Null);
        };
        let start = self.engine.page_start(rows);
        reply(
            200,
            json!({"start": start, "revision": revision, "messages": rows[start..]}),
        )
    }

    /// What another run needs.
    fn kept(&self) -> Value {
        let data = self.lock();
        json!({"id": self.id, "thread": data.thread, "runtime": data.runtime,
            "messages": data.messages, "submissions": data.submissions, "agents": data.agents,
            "questions": data.questions, "goal": data.goal, "archived": data.archived})
    }

    fn restore(&self, kept: &Value) {
        let rows = |key: &str| kept[key].as_array().cloned().unwrap_or_default();
        let mut data = self.lock();
        merge(&mut data.runtime, &kept["runtime"]);
        data.questions = rows("questions");
        data.messages = rows("messages");
        data.submissions = rows("submissions");
        data.agents = rows("agents");
        data.goal = kept["goal"].clone();
        data.archived = kept["archived"] == true;
    }

    /// Commands in the background have ended, unless the file says that they run.
    fn end_background(&self) {
        for row in &self.lock().messages {
            if row["exec"]["status"] == "running" {
                let id = row["exec"]["process_id"].as_str().unwrap_or_default();
                let process = json!({"process_id": id, "status": "exited", "exit_code": 0});
                let output = json!({"start": 0, "next": 0, "chunks": []});
                let snapshot = json!({"process": process, "output": output});
                let backend = &self.engine.backend;
                backend.publish(output_of(id, &self.id), Frame::Snapshot(snapshot));
            }
        }
    }

    /// The first message or answer whose turn has not ended.
    pub fn open_request(&self) -> Option<String> {
        let data = self.lock();
        let mut open = data.submissions.iter();
        let row = open.find(|row| row["outcome"].is_null())?;
        Some(row["request_id"].as_str()?.to_owned())
    }

    fn open_prompt(&self) -> Option<Prompt> {
        let request_id = self.open_request()?;
        let data = self.lock();
        let mut messages = data.messages.iter();
        let sent = messages.find(|sent| sent["client_message_id"] == *request_id)?;
        Some(Prompt {
            content: sent["content"].clone(),
            request_id,
        })
    }

    /// Whether this message or answer waits for the engine to take it.
    pub fn is_queued(&self, request_id: &str) -> bool {
        self.lock().queue().contains(&request_id)
    }

    /// The prompts that the chat works on, the current one last. They end together.
    pub fn turn(&self) -> Vec<String> {
        let data = self.lock();
        let queue = data.queue();
        let open = data.submissions.iter();
        open.filter(|row| row["outcome"].is_null())
            .filter_map(|row| row["request_id"].as_str())
            .filter(|id| !queue.contains(id))
            .map(str::to_owned)
            .collect()
    }

    pub fn messages(&self) -> Vec<Value> {
        self.lock().messages.clone()
    }

    pub fn is_busy(&self) -> bool {
        self.lock().runtime["state"] != "idle"
    }

    /// For the user or for child agents.
    pub fn is_waiting(&self) -> bool {
        self.lock().runtime["state"] == "waiting_user_input"
    }

    /// Whether every open turn waits for something, and nothing else goes on.
    pub fn stands_still(&self) -> bool {
        let data = self.lock();
        let mut open = data.submissions.iter();
        let is_at_rest = |row: &Value| !row["outcome"].is_null() || !row["waiting"].is_null();
        let state = data.runtime["state"].as_str();
        matches!(state, Some("idle" | "waiting_user_input"))
            && data.runtime["compression_phase"] != "running"
            && open.all(is_at_rest)
    }

    /// Whether answers wait for the engine to take them.
    pub fn has_answers(&self) -> bool {
        !self.lock().queued_answers.is_empty()
    }

    /// Whether questions wait for their answers.
    pub fn is_asking(&self) -> bool {
        !self.lock().questions.is_empty()
    }

    pub fn asks(&self, question: &str) -> bool {
        let data = self.lock();
        let mut questions = data.questions.iter();
        questions.any(|set| set["tool_call_id"] == question)
    }

    pub fn snapshot(&self) {
        {
            let data = self.lock();
            let state = self.state(&data);
            let snapshot = Frame::Snapshot(state);
            self.engine.backend.publish(self.topic(), snapshot);
        }
        self.engine.save();
    }

    /// Changes the chat and sends the event that says so.
    fn change(&self, event: Value, change: impl FnOnce(&mut Data)) {
        self.publish_change(event, change);
        self.engine.save();
    }

    fn publish_change(&self, event: Value, change: impl FnOnce(&mut Data)) {
        let mut data = self.lock();
        change(&mut data);
        data.seq += 1;
        let mut event = event;
        event["seq"] = json!(data.seq.to_string());
        event["chat_id"] = json!(self.id);
        let now = self.state(&data);
        self.engine.backend.publish_change(self.topic(), event, now);
    }

    pub fn event(&self, event: Value) {
        self.change(event, |_| {});
    }

    pub fn stale(&self) {
        self.engine
            .backend
            .publish(self.topic(), Frame::Stale("a gap".into()));
    }

    pub fn close(&self, reason: Closed) {
        self.engine
            .backend
            .publish(self.topic(), Frame::Closed(reason));
    }

    /// The engine forgets what it did not save, and the chat has to be opened again.
    pub fn restart(&self) {
        let mut data = self.lock();
        data.history += 1;
        data.submissions.clear();
        data.draft = None;
        data.runtime["state"] = json!("idle");
        data.runtime["compression_phase"] = Value::Null;
        data.runtime["pause_reasons"] = json!([]);
        data.runtime["queued_items"] = json!([]);
        data.queued_answers.clear();
        // The commands of child agents are gone with the engine that ran them.
        let is_kept = |set: &Value| !is_approval(set["tool_call_id"].as_str().unwrap_or_default());
        data.questions.retain(is_kept);
        let state = self.state(&data);
        self.close(Closed::NotFound);
        self.engine
            .backend
            .publish(self.topic(), Frame::Snapshot(state));
    }

    // Conversation.

    pub fn run(&self, state: &str) {
        self.change(json!({"type": "runtime_updated", "state": state}), |data| {
            data.runtime["state"] = json!(state);
            data.runtime["compression_phase"] = Value::Null;
            data.draft.take_if(|_| state != "generating");
        });
        let mut row = self.row();
        if row["parent_id"].is_null() {
            row["type"] = json!("updated");
            let list = Topic::project("history.list");
            self.engine.backend.publish(list, Frame::Delta(row));
        }
    }

    pub fn write(&self, message_id: &str, text: &str) {
        let event = json!({"type": "stream_delta", "message_id": message_id,
            "ops": [{"op": "append_content", "text": text}]});
        self.change(event, |data| match &mut data.draft {
            Some((id, written)) if id == message_id => written.push_str(text),
            draft => *draft = Some((message_id.to_owned(), text.to_owned())),
        });
    }

    pub fn add(&self, message: Value) {
        let index = self.lock().messages.len();
        let event = json!({"type": "message_added", "message": message, "index": index});
        self.change(event, |data| {
            let is_written = |(id, _): &(String, String)| message["message_id"] == **id;
            if data.draft.as_ref().is_some_and(is_written) {
                data.draft = None;
            }
            data.messages.push(message);
        });
    }

    /// Removes everything after the first messages.
    pub fn cut(&self, keep: usize) {
        let revision = self.lock().history + 1;
        let event = json!({"type": "messages_truncated", "from_index": keep,
            "history_revision": revision.to_string()});
        self.change(event, |data| {
            data.history = revision;
            data.messages.truncate(keep);
        });
    }

    pub fn answer(&self, message_id: &str, text: &str) {
        self.add(
            json!({"message_id": message_id, "role": "assistant", "content": text,
            "finish_reason": "stop"}),
        );
    }

    /// An assistant message with calls of `(id, tool, arguments)`.
    pub fn call_tools(&self, message_id: &str, calls: &[(&str, &str, Value)]) {
        let calls: Vec<_> = calls
            .iter()
            .map(|(id, name, arguments)| {
                json!({"id": id, "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}})
            })
            .collect();
        self.add(
            json!({"message_id": message_id, "role": "assistant", "content": "",
            "tool_calls": calls, "finish_reason": "tool_calls"}),
        );
    }

    pub fn tool_result(&self, call: &str, text: &str) {
        self.add(
            json!({"message_id": format!("{call}-result"), "role": "tool", "content": text,
            "tool_call_id": call}),
        );
    }

    // Compaction.

    fn preview_compaction(&self) -> Answer {
        let data = self.lock();
        let reason = if data.runtime["state"] == "generating" {
            Some("The chat must be open with no active assistant response to rebuild context.")
        } else if data.runtime["compression_phase"] == "running" {
            Some("Another context operation is pending. Try again after it finishes.")
        } else if data.messages.is_empty() {
            Some("There is no completed context to rebuild before the pending turn.")
        } else {
            None
        };
        let version = reason.is_none().then_some(data.messages.len());
        reply(
            200,
            json!({"eligible": reason.is_none(), "trajectory_version": version, "reason": reason}),
        )
    }

    fn compact(&self, call: &EngineCall) -> Answer {
        let refusal = self.begin_compaction(call);
        if refusal.is_none() {
            self.finish_compaction();
        }
        reply(
            200,
            json!({"applied": refusal.is_none(), "reason": refusal, "stats": {}}),
        )
    }

    /// Returns why it does not begin, if so.
    pub fn begin_compaction(&self, call: &EngineCall) -> Option<&'static str> {
        {
            let data = self.lock();
            let options = call.body.as_ref().map(|body| &body["options"]);
            let version = options.map(|options| &options["expected_trajectory_version"]);
            if version != Some(&json!(data.messages.len())) {
                return Some("Chat changed since preview; preview again");
            }
            if data.runtime["state"] != "idle" {
                return Some("Rebuild requires an idle session with no active stream");
            }
            if data.runtime["compression_phase"] == "running" {
                return Some("Another context operation is pending");
            }
        }
        self.compaction_phase("checking");
        self.compaction_phase("running");
        None
    }

    /// `checking`, `running`, `applied`, `failed` or `skipped`.
    pub fn compaction_phase(&self, phase: &str) {
        let state = self.lock().runtime["state"].clone();
        let event = json!({"type": "runtime_updated", "state": state,
            "is_compressing": matches!(phase, "checking" | "running"),
            "compression_phase": phase, "compression_reason": null});
        self.change(event, |data| {
            data.runtime["compression_phase"] = json!(phase);
        });
    }

    /// The report arrives with the whole chat, while the phase still is `running`.
    pub fn finish_compaction(&self) {
        {
            let mut data = self.lock();
            let id = format!("report-{}", data.messages.len());
            data.messages.push(
                json!({"message_id": id, "role": "compression_report", "content": "Shorter",
                "compression_report": {"trigger": "manual",
                    "metrics": {"tokens_before": 9000, "tokens_after": 1000}}}),
            );
        }
        self.snapshot();
        self.compaction_phase("applied");
    }

    // Prompts.

    /// The accepted message with this position.
    pub fn prompt(&self, index: usize) -> Prompt {
        let calls = self.commands("user_message");
        let body = &calls[index];
        Prompt {
            request_id: body["client_request_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            content: body["content"].clone(),
        }
    }

    /// The bodies of the commands of one type that arrived.
    pub fn commands(&self, kind: &str) -> Vec<Value> {
        let path = format!("/chats/{}/commands", self.id);
        let calls = self.engine.backend.calls_to(Method::Post, &path);
        let bodies = calls.into_iter().filter_map(|call| call.body);
        bodies.filter(|body| body["type"] == kind).collect()
    }

    fn submission(&self, request_id: &str, event: Value, change: impl FnOnce(&mut Value)) {
        let mut event = event;
        event["request_id"] = json!(request_id);
        let envelope = json!({"type": "send_event", "topic": "chat.submission",
            "incarnation": "1", "send_seq": 1, "event": event});
        self.change(envelope, |data| {
            let known = data
                .submissions
                .iter_mut()
                .find(|row| row["request_id"] == request_id);
            if let Some(row) = known {
                change(row);
            }
        });
    }

    /// The message is in the conversation, and the turn starts.
    pub fn save(&self, request_id: &str) {
        let id = format!("user-{request_id}");
        let content = {
            let sent = self.commands("user_message").into_iter();
            sent.rev()
                .find(|body| body["client_request_id"] == request_id)
                .map(|body| body["content"].clone())
        };
        self.add(
            json!({"message_id": id, "role": "user", "content": content.unwrap_or_default(),
            "client_message_id": request_id}),
        );
        self.saved(request_id, &id);
        self.run("generating");
    }

    fn saved(&self, request_id: &str, message_id: &str) {
        self.take(request_id);
        let event = json!({"kind": "submission_saved", "message_id": message_id});
        self.submission(request_id, event, |row| {
            row["state"] = json!("saved");
            row["message_id"] = json!(message_id);
        });
    }

    /// The message waits in the queue.
    pub fn admit(&self, request_id: &str) {
        self.enqueue(request_id, "user_message");
        self.accept_row(request_id);
    }

    fn enqueue(&self, request_id: &str, kind: &str) {
        let item = json!({"client_request_id": request_id, "priority": false,
            "command_type": kind, "preview": ""});
        self.change_queue(|queue| queue.push(item));
    }

    /// The engine takes a message or an answer from the queue. Hooks look at a message before it is in
    /// the conversation, and until then its row does not change.
    pub fn take(&self, request_id: &str) {
        if self.is_queued(request_id) {
            self.change_queue(|queue| queue.retain(|item| item["client_request_id"] != request_id));
        }
    }

    fn accept_row(&self, request_id: &str) {
        let row = json!({"request_id": request_id, "state": "queued"});
        let envelope = json!({"type": "send_event", "topic": "chat.submission",
            "incarnation": "1", "send_seq": 1,
            "event": {"kind": "submission_accepted", "request_id": request_id}});
        self.change(envelope, |data| data.submissions.push(row));
    }

    pub fn wait_on(&self, request_id: &str, waiting: Option<&str>) {
        let event = json!({"kind": "submission_waiting", "waiting": waiting});
        self.submission(request_id, event, |row| row["waiting"] = json!(waiting));
    }

    pub fn finish(&self, request_id: &str, outcome: Value) {
        self.run("idle");
        self.settle(request_id, outcome);
    }

    /// The same without a word about the chat itself.
    pub fn settle(&self, request_id: &str, outcome: Value) {
        self.take(request_id);
        let event = json!({"kind": "submission_finished", "outcome": outcome});
        self.submission(request_id, event, |row| {
            row["waiting"] = Value::Null;
            row["outcome"] = outcome;
        });
    }

    pub fn complete(&self, request_id: &str) {
        self.finish(
            request_id,
            json!({"kind": "completed", "finish_reason": "stop"}),
        );
    }

    /// Cancels are confirmed by [`FakeChat::finish`] only.
    pub fn stop_slowly(&self) {
        self.lock().slow_stop = true;
    }

    pub fn is_paused(&self) -> bool {
        self.lock().runtime["paused"] == true
    }

    /// Whether the engine tells what becomes of this message or answer.
    pub fn knows(&self, request_id: &str) -> bool {
        let data = self.lock();
        let mut rows = data.submissions.iter();
        rows.any(|row| row["request_id"] == request_id)
    }

    /// Whether the engine still works on the message, or will.
    pub fn is_open(&self, request_id: &str) -> bool {
        self.lock()
            .submissions
            .iter()
            .any(|row| row["request_id"] == request_id && row["outcome"].is_null())
    }

    fn stop(&self, request_id: &str) -> Answer {
        let row = {
            let data = self.lock();
            let mut rows = data.submissions.iter();
            rows.find(|row| row["request_id"] == request_id).cloned()
        };
        let Some(row) = row else {
            return reply(404, json!({"status": "not_found"}));
        };
        if !row["outcome"].is_null() {
            return reply(
                200,
                json!({"status": "finished", "outcome": row["outcome"]}),
            );
        }
        if self.is_queued(request_id) {
            let event = json!({"kind": "submission_cancelled"});
            self.submission(request_id, event, |row| {
                row["state"] = json!("cancelled");
                row["outcome"] = json!({"kind": "cancelled"});
            });
            self.take(request_id);
            return reply(200, json!({"status": "dequeued"}));
        }
        if !self.lock().slow_stop {
            if self.turn().last().is_some_and(|last| last == request_id) {
                // Child agents go on, and still need what they ask for.
                let is_kept =
                    |set: &Value| is_approval(set["tool_call_id"].as_str().unwrap_or_default());
                let mut data = self.lock();
                let before = data.questions.len();
                data.questions.retain(is_kept);
                let withdrawn = data.questions.len() < before;
                drop(data);
                if withdrawn {
                    self.snapshot();
                }
                self.stop_turn();
            } else {
                // The turn goes on for the prompt that joined it later.
                self.settle(request_id, json!({"kind": "cancelled"}));
            }
        }
        reply(200, json!({"status": "stopping"}))
    }

    /// What Stop does in Refact's own UI: it also gives up the messages that wait. Questions stay open.
    pub fn abort(&self) {
        self.stop_turn();
        while let Some(request) = self.open_request() {
            self.settle(&request, json!({"kind": "cancelled"}));
        }
    }

    fn stop_turn(&self) {
        let turn = self.turn();
        self.unpause();
        self.run("idle");
        for request in turn {
            self.finish(&request, json!({"kind": "cancelled"}));
        }
    }

    // Processes.

    pub fn output_of(&self, process: &str) -> Topic {
        output_of(process, &self.id)
    }

    /// Starts a process for a call: `foreground` or `background`.
    pub fn start_process(&self, id: &str, call: &str, purpose: &str, mode: &str) {
        self.engine.start_process(id, &self.id);
        self.event(
            json!({"type": "exec_process_spawned", "process": {"processId": id,
            "commandPreview": purpose, "mode": mode, "tty": false, "status": "running",
            "startedAt": 1, "toolCallId": call}}),
        );
    }

    pub fn print(&self, process: &str, text: &str) {
        let mut state = lock(&self.engine.state);
        let Some(own) = state.processes.get_mut(process) else {
            return;
        };
        let seq = own.output.len();
        let chunk = json!({"seq": seq, "stream": "stdout", "text": text});
        own.output.push(chunk.clone());
        let now = own.state(process, "running", None);
        let change = json!({"type": "output", "next": seq + 1, "chunks": [chunk]});
        let backend = &self.engine.backend;
        backend.publish_change(output_of(process, &self.id), change, now);
    }

    /// `status` is `exited`, `failed`, `killed` or `timed_out`. False when it does not run.
    pub fn end_process(&self, process: &str, status: &str, code: Option<i32>) -> bool {
        self.engine.end_process(process, status, code)
    }

    /// A shell call whose process goes on when the call returns.
    pub fn run_in_background(&self, process: &str, call: &str, purpose: &str, command: &str) {
        let arguments =
            json!({"command": command, "description": purpose, "run_in_background": true});
        self.call_tools(&format!("{call}-message"), &[(call, "shell", arguments)]);
        self.start_process(process, call, purpose, "background");
        self.add(
            json!({"message_id": format!("{call}-result"), "role": "tool",
            "tool_call_id": call,
            "content": format!("Process started in background\nprocess_id: {process}\n"),
            "exec": {"process_id": process, "status": "running", "exit_code": null,
                "command": command, "cwd": self.engine.root, "mode": "background",
                "duration_ms": 1}}),
        );
    }

    /// A script that goes on when its call returns.
    pub fn run_script(&self, call: &str, purpose: &str) {
        let arguments =
            json!({"code": "await build()", "description": purpose, "run_in_background": true});
        self.call_tools(&format!("{call}-message"), &[(call, "python", arguments)]);
        let run = json!({"tool_call_id": call, "run_id": "r1", "status": "background",
            "started_at_ms": 1, "calls": [], "stdout_tail": ""});
        self.script_update(
            call,
            json!({"kind": "started", "background": true}),
            json!([run]),
        );
        self.add(
            json!({"message_id": format!("{call}-result"), "role": "tool", "tool_call_id": call,
            "content": "Accepted background tool job",
            "tool_job": {"job_id": "j1", "tool_call_id": call, "tool_name": "python"}}),
        );
    }

    /// The running script starts a command that outlives it. No row names the process.
    pub fn run_from_script(&self, script: &str, process: &str, purpose: &str, command: &str) {
        let mut run = self.lock().runtime["python_runs"][0].clone();
        let earlier = run["calls"].as_array().cloned().unwrap_or_default();
        let call = format!("py_r1_{}", earlier.len() + 1);
        let arguments = json!({"command": command, "description": purpose}).to_string();
        for (kind, status) in [("call_started", "running"), ("call_finished", "ok")] {
            let record = json!({"seq": earlier.len() + 1, "call_id": call, "tool": "shell",
                "args_preview": arguments, "status": status, "summary": ""});
            run["calls"] = json!([&earlier[..], &[record.clone()]].concat());
            let update = json!({"kind": kind, "record": record});
            self.script_update(script, update, json!([run]));
            if status == "running" {
                self.start_process(process, &call, purpose, "background");
            }
        }
    }

    /// Its result comes in a message of its own.
    pub fn end_script(&self, call: &str, status: &str) {
        let calls = self.lock().runtime["python_runs"][0]["calls"].clone();
        self.script_update(
            call,
            json!({"kind": "finished", "status": status}),
            json!([]),
        );
        self.add(
            json!({"message_id": "tool_job:j1:2:0", "role": "event", "content": "Built",
            "event": {"subkind": "system_notice", "source": "tool_job.completed", "payload": {}},
            "tool_job_result": {"job_id": "j1", "tool_call_id": call, "original_role": "tool"},
            "python": {"schema": 1, "run_id": "r1", "status": status, "background": true,
                "calls": calls}}),
        );
    }

    pub fn script_update(&self, call: &str, update: Value, runs: Value) {
        let event = json!({"type": "python_run_update", "tool_call_id": call, "run_id": "r1",
            "update": update});
        self.change(event, |data| data.runtime["python_runs"] = runs);
    }

    /// The engine does not know the process any more.
    pub fn forget_process(&self, process: &str) {
        let topic = self.output_of(process);
        let backend = &self.engine.backend;
        backend.publish(topic, Frame::Closed(Closed::NotFound));
    }

    // Approvals and questions.

    /// Pauses for calls of `(id, tool, command, rule)`.
    pub fn pause(&self, pause_id: &str, calls: &[(&str, &str, &str, &str)]) {
        let reasons: Vec<_> = calls
            .iter()
            .map(|(id, tool, command, rule)| {
                json!({"type": "confirmation", "tool_call_id": id, "tool_name": tool,
                    "command": command, "rule": rule, "integr_config_path": null})
            })
            .collect();
        self.set_pause(Some(pause_id.to_owned()), reasons);
    }

    fn set_pause(&self, pause_id: Option<String>, reasons: Vec<Value>) {
        let event = json!({"type": "pause_required", "reasons": reasons, "pause_id": pause_id});
        self.change(event, |data| {
            data.runtime["state"] = json!("paused");
            data.runtime["paused"] = json!(true);
            data.runtime["pause_id"] = json!(pause_id);
            data.runtime["pause_reasons"] = json!(reasons);
        });
    }

    pub fn unpause(&self) {
        if self.lock().runtime["paused"] != true {
            return;
        }
        self.change(json!({"type": "pause_cleared"}), |data| {
            data.runtime["paused"] = json!(false);
            data.runtime["pause_id"] = Value::Null;
            data.runtime["pause_reasons"] = json!([]);
        });
        self.run("executing_tools");
    }

    /// A call of a running script waits for a decision.
    pub fn ask_for_script(&self, request: Value) {
        let event = json!({"type": "python_approval_requested", "request": request});
        self.change(event, |data| {
            data.runtime["python_approvals"] = json!([request]);
        });
    }

    pub fn ask(&self, call: &str, asked_at_ms: u64, questions: Value) {
        {
            let mut data = self.lock();
            // The turn does not wait for the user when a child agent asks.
            if !is_approval(call) {
                data.runtime["state"] = json!("waiting_user_input");
            }
            data.questions
                .push(json!({"tool_call_id": call, "questions": questions,
                "asked_at_ms": asked_at_ms, "status": "pending", "response_protocol_version": 2}));
        }
        self.snapshot();
    }

    /// The chat of a child agent, whose agent id is the chat's id.
    pub fn start_child(&self, id: &str, task: &str) -> FakeChat {
        let child = self
            .engine
            .add(id.to_owned(), json!({"parent_id": self.id}));
        child.snapshot();
        child.add(assignment(&format!("{id}-task"), task));
        child
    }

    pub fn children(&self) -> Vec<FakeChat> {
        let chats = lock(&self.engine.state).chats.clone();
        let is_child = |chat: &FakeChat| {
            let data = chat.lock();
            data.thread["parent_id"] == self.id && data.thread["link_type"] != "branch"
        };
        chats.into_iter().filter(is_child).collect()
    }

    pub fn was_cancelled(&self) -> bool {
        lock(&self.engine.state).cancelled.contains(&self.id)
    }

    pub fn set_agents(&self, agents: Vec<Value>) {
        for agent in &agents {
            self.change(
                json!({"type": "background_agent_updated", "agent": agent}),
                |data| data.agents.clone_from(&agents),
            );
        }
    }

    pub fn goal(&self) -> Value {
        self.lock().goal.clone()
    }

    pub fn set_goal(&self, goal: Value) {
        let mut event = json!({"type": "runtime_updated", "goal_projection": {"goal": goal}});
        for key in ["state", "compression_phase"] {
            event[key] = self.lock().runtime[key].clone();
        }
        if !goal.is_null() {
            event["goal_active"] = goal["active"].clone();
            event["goal_status"] = goal["status"].clone();
            for key in ["turns_used", "tokens_used"] {
                event[format!("goal_{key}")] = goal["progress"][key].clone();
            }
        }
        self.change(event, |data| data.goal = goal);
    }

    // Commands.

    pub fn command(&self, call: &EngineCall) -> Answer {
        let body = call.body.clone().unwrap_or_default();
        let request_id = body["client_request_id"].as_str().unwrap_or_default();
        match body["type"].as_str().unwrap_or_default() {
            "user_message" => self.accept(request_id, &body),
            "set_params" => {
                self.patch(&body["patch"]);
                reply(200, json!({"status": "applied"}))
            }
            "set_params_versioned" => {
                self.patch(&body["mutation"]["patch"]);
                reply(200, json!({"status": "applied"}))
            }
            "tool_decisions" => self.decide(&body),
            "submit_question_response" => self.answer_questions(body),
            "abort" => {
                self.abort();
                reply(200, json!({"status": "aborted"}))
            }
            "branch_from_chat" => {
                let source = body["source_chat_id"].as_str().unwrap_or_default();
                let Some(source) = self.engine.chat(source) else {
                    return reply(404, json!({"error": "no such chat"}));
                };
                let mut messages = source.lock().messages.clone();
                let mut ids = messages.iter().map(|message| &message["message_id"]);
                let Some(last) = ids.position(|id| *id == body["up_to_message_id"]) else {
                    return reply(404, json!({"error": "no such message"}));
                };
                messages.truncate(last + 1);
                let worktree = source.lock().thread["worktree"].clone();
                {
                    let mut data = self.lock();
                    data.messages = messages;
                    data.history += 1;
                    let link = json!({"parent_id": source.id, "link_type": "branch",
                        "worktree": worktree});
                    merge(&mut data.thread, &link);
                }
                self.snapshot();
                self.engine.publish_list();
                reply(202, json!({"status": "queued"}))
            }
            "set_goal" => {
                self.set_goal(json!({
                    "content": body["content"], "version": 1, "revision": 1, "active": true,
                    "status": "active", "tasks": [],
                    "progress": {"turns_used": 0, "started_at_ms": 1_767_225_600_000_u64},
                }));
                reply(202, json!({"status": "queued"}))
            }
            "goal_control" => {
                let mut goal = self.lock().goal.clone();
                if goal.is_null() {
                    return reply(400, json!({"error": "This chat has no goal"}));
                }
                match body["action"].as_str() {
                    Some("clear") => goal = Value::Null,
                    Some("pause") => goal["status"] = json!("paused"),
                    Some("resume") if goal["status"] == "active" => {
                        return reply(400, json!({"error": "The goal is not paused"}));
                    }
                    Some("resume") => goal["status"] = json!("active"),
                    _ => return reply(400, json!({"error": "unknown action"})),
                }
                self.set_goal(goal);
                reply(202, json!({"status": "queued"}))
            }
            other => reply(400, json!({"error": format!("unknown command {other}")})),
        }
    }

    fn accept(&self, request_id: &str, body: &Value) -> Answer {
        self.admit(request_id);
        let script = lock(&self.engine.state).script.clone();
        if let Some(script) = script {
            let prompt = Prompt {
                request_id: request_id.to_owned(),
                content: body["content"].clone(),
            };
            script(self.clone(), prompt);
        }
        reply(
            202,
            json!({"status": "queued", "client_request_id": request_id}),
        )
    }

    /// Answers stay in the queue until [`FakeChat::take_answers`].
    pub fn take_answers_slowly(&self) {
        self.lock().slow_answers = true;
    }

    pub fn answers_have_no_outcome(&self) {
        self.lock().silent_answers = true;
    }

    fn answer_questions(&self, body: Value) -> Answer {
        let question = body["tool_call_id"].as_str().unwrap_or_default();
        if is_approval(question) {
            if !self.withdraw_question(question) {
                return reply(400, json!({"error": "user approval request: NotFound"}));
            }
            return reply(200, json!({"applied": true}));
        }
        let request = body["client_request_id"].as_str().unwrap_or_default();
        let waits = {
            let data = self.lock();
            data.slow_answers || !data.queue().is_empty()
        };
        self.enqueue(request, "submit_question_response");
        self.lock().queued_answers.push(body);
        if !waits {
            self.take_answers();
        }
        reply(202, json!({"status": "accepted"}))
    }

    fn change_queue(&self, change: impl FnOnce(&mut Vec<Value>)) {
        let mut queue = self.lock().runtime["queued_items"].as_array().cloned();
        change(queue.get_or_insert_default());
        let event = json!({"type": "queue_updated", "queued_items": queue});
        self.change(event, |data| data.runtime["queued_items"] = json!(queue));
    }

    pub fn take_answers(&self) {
        let answers = std::mem::take(&mut self.lock().queued_answers);
        for answer in answers {
            let request = answer["client_request_id"].as_str().unwrap_or_default();
            self.take(request);
            self.take_answer(request, &answer);
        }
    }

    fn take_answer(&self, request: &str, answer: &Value) {
        let question = &answer["tool_call_id"];
        let open = self.turn();
        let (is_asked, is_silent) = {
            let data = self.lock();
            let mut questions = data.questions.iter();
            let is_asked = questions.any(|set| set["tool_call_id"] == *question);
            (is_asked, data.silent_answers)
        };
        if !is_asked {
            let error = json!({"error": "question set is no longer pending"});
            let refusal = json!({"type": "ack", "client_request_id": request, "accepted": false,
                "result": error});
            self.event(refusal);
            return self.snapshot();
        }
        // An answer goes on with an open prompt. Without one it counts as a prompt.
        let is_prompt = open.is_empty() && !is_silent;
        if is_prompt {
            self.accept_row(request);
        }
        let id = format!("user-{request}");
        let content = json!({"type": "ask_questions_answer", "tool_call_id": question,
            "answers": answer["response"]["answers"],
            "overall_comments": answer["response"]["overall_comments"]});
        self.lock()
            .questions
            .retain(|set| set["tool_call_id"] != *question);
        self.add(
            json!({"message_id": id, "role": "user", "content": content.to_string(),
            "client_message_id": request}),
        );
        if is_prompt {
            self.saved(request, &id);
        }
        self.run("generating");
        for prompt in open {
            self.wait_on(&prompt, None);
        }
    }

    /// Somebody writes in Refact's own UI.
    pub fn write_as(&self, request: &str, text: &str) {
        let id = format!("user-{request}");
        self.admit(request);
        self.add(json!({"message_id": id, "role": "user", "content": text,
            "client_message_id": request}));
        self.saved(request, &id);
        self.run("generating");
    }

    /// Somebody answers in Refact's own UI.
    pub fn answer_as(&self, request: &str, question: &str) {
        let answer = json!({"tool_call_id": question, "response": {"answers": []}});
        self.take_answer(request, &answer);
    }

    /// Takes a question back without an answer. False if it is not open.
    pub fn withdraw_question(&self, question: &str) -> bool {
        let withdrawn = {
            let mut data = self.lock();
            let before = data.questions.len();
            data.questions.retain(|set| set["tool_call_id"] != question);
            data.questions.len() < before
        };
        if withdrawn {
            self.snapshot();
        }
        withdrawn
    }

    /// Changes settings, the way `set_params` does.
    pub fn patch(&self, patch: &Value) {
        let mut patch = patch.clone();
        if let Some(id) = patch["worktree_id"].as_str() {
            let root = self.engine.root.join(".worktrees").join(id);
            patch = json!({"worktree": {"id": id, "root": root}});
        }
        let revision = self.lock().revision + 1;
        let mut event = patch.clone();
        event["type"] = json!("thread_updated");
        event["settings_revision"] = json!(format!("r{revision}"));
        self.change(event, |data| {
            data.revision = revision;
            merge(&mut data.thread, &patch);
        });
        if patch.get("title").is_some() {
            self.engine.publish_list();
        }
    }

    fn decide(&self, body: &Value) -> Answer {
        let (pause_id, reasons) = {
            let data = self.lock();
            let reasons = data.runtime["pause_reasons"].as_array().cloned();
            (
                data.runtime["pause_id"].clone(),
                reasons.unwrap_or_default(),
            )
        };
        if body["expected_pause_id"].is_string() && body["expected_pause_id"] != pause_id {
            return reply(409, json!({"code": "pause_changed"}));
        }
        let decided = body["decisions"].as_array().cloned().unwrap_or_default();
        let rest: Vec<_> = reasons
            .into_iter()
            .filter(|reason| {
                let mut decisions = decided.iter();
                decisions.all(|decision| decision["tool_call_id"] != reason["tool_call_id"])
            })
            .collect();
        if rest.is_empty() {
            self.unpause();
        } else {
            self.set_pause(pause_id.as_str().map(str::to_owned), rest);
        }
        reply(202, json!({"status": "accepted"}))
    }
}
