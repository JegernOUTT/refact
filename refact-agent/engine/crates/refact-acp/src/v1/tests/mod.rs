//! An editor on one side of the real connection, a scripted engine on the other.

mod air;
mod air_files;
mod air_index;
mod air_requests;
mod air_tasks;
mod asks;
mod catch_up;
mod closing;
mod compact;
mod findings;
mod loans;
mod mentions;
mod prompts;
mod random;
mod review_prompts;
mod sessions;
mod settings;
mod shown;
mod starting;

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use agent_client_protocol::{Error, Lines};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::backend::Method;
use crate::features::OpenFiles;
use crate::testing::engine::{FakeChat, FakeEngine};

/// Time for what the agent does at once.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

const ROOT: &str = "/work/demo";
const COMMANDS: &str = "/chats/*/commands";
const STOPS: &str = "/chats/*/queue/*";

/// Virtual time: longer than anything the agent waits for.
const PATIENCE: Duration = Duration::from_secs(300);

struct Editor {
    engine: FakeEngine,
    to_agent: Option<mpsc::UnboundedSender<io::Result<String>>>,
    from_agent: mpsc::UnboundedReceiver<String>,
    /// Everything the agent sent, in order.
    log: Vec<Value>,
    requests: u64,
    served: JoinHandle<Result<(), Error>>,
}

impl Editor {
    /// Connects without a word.
    fn connect(engine: FakeEngine) -> Self {
        let (to_agent, incoming) = mpsc::unbounded();
        let (outgoing, from_agent) = mpsc::unbounded();
        let outgoing = outgoing.sink_map_err(|error| io::Error::other(error.to_string()));
        let transport = Lines::new(outgoing, incoming);
        let serving = crate::serve(engine.backend.clone(), OpenFiles::default(), transport);
        Self {
            served: tokio::spawn(serving),
            engine,
            to_agent: Some(to_agent),
            from_agent,
            log: Vec::new(),
            requests: 0,
        }
    }

    async fn start(capabilities: Value) -> Self {
        Self::start_with(FakeEngine::new(ROOT), capabilities).await
    }

    async fn start_with(engine: FakeEngine, capabilities: Value) -> Self {
        Self::start_as("test-editor", engine, capabilities).await
    }

    async fn start_as(name: &str, engine: FakeEngine, capabilities: Value) -> Self {
        let mut editor = Self::connect(engine);
        let answer = editor
            .call(
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": capabilities,
                    "clientInfo": {"name": name, "version": "1"}}),
            )
            .await;
        assert_eq!(answer["result"]["protocolVersion"], 1, "{answer}");
        editor
    }

    /// An editor without any optional capability, with one new session.
    async fn with_session() -> (Self, String, FakeChat) {
        Self::with_session_and(json!({})).await
    }

    async fn with_session_and(capabilities: Value) -> (Self, String, FakeChat) {
        let mut editor = Self::start(capabilities).await;
        let answer = editor.call("session/new", new_session()).await;
        let id = answer["result"]["sessionId"].as_str();
        let id = id
            .unwrap_or_else(|| panic!("no session: {answer}"))
            .to_owned();
        let chat = editor.engine.chat(0);
        editor.quiet().await;
        (editor, id, chat)
    }

    fn send(&self, message: Value) {
        let to_agent = self.to_agent.as_ref().unwrap();
        to_agent.unbounded_send(Ok(message.to_string())).unwrap();
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        self.requests += 1;
        let id = self.requests;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.response(id).await
    }

    fn prompt(&mut self, session: &str, text: &str) -> u64 {
        let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]});
        self.request("session/prompt", prompt)
    }

    fn answer(&self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}));
    }

    fn choose(&self, request: &Value, option: &str) {
        self.answer(
            request,
            json!({"outcome": {"outcome": "selected", "optionId": option}}),
        );
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(PATIENCE, self.from_agent.next()).await;
        let line = line
            .unwrap_or_else(|_| panic!("the agent is silent after {:#?}", self.log))
            .unwrap_or_else(|| panic!("the agent is gone after {:#?}", self.log));
        let message: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["jsonrpc"], "2.0");
        self.log.push(message.clone());
        message
    }

    async fn until(&mut self, found: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.next().await;
            if found(&message) {
                return message;
            }
        }
    }

    async fn response(&mut self, id: u64) -> Value {
        self.until(|message| message["id"] == id && message.get("method").is_none())
            .await
    }

    /// The agent's next request of this kind.
    async fn asked(&mut self, method: &str) -> Value {
        self.until(|message| message["method"] == method && message.get("id").is_some())
            .await
    }

    async fn update(&mut self, kind: &str) -> Value {
        let update = self
            .until(|message| message["params"]["update"]["sessionUpdate"] == kind)
            .await;
        update["params"]["update"].clone()
    }

    /// Reads what is on its way, until the agent has nothing more to say for now. After the response
    /// that opens a session it is silent for a second.
    async fn quiet(&mut self) {
        let pause = Duration::from_millis(1100);
        while let Ok(Some(line)) = tokio::time::timeout(pause, self.from_agent.next()).await {
            self.log.push(serde_json::from_str(&line).unwrap());
        }
    }

    /// The updates since `from` in the log, as `(kind, update)`.
    fn updates(&self, from: usize) -> Vec<(String, Value)> {
        self.log[from..]
            .iter()
            .filter(|message| message["method"] == "session/update")
            .map(|message| {
                let update = message["params"]["update"].clone();
                (update["sessionUpdate"].as_str().unwrap().to_owned(), update)
            })
            .collect()
    }

    /// The agent's text since `from` in the log.
    fn text(&self, from: usize) -> String {
        self.updates(from)
            .into_iter()
            .filter(|(kind, _)| kind == "agent_message_chunk")
            .filter_map(|(_, update)| update["content"]["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// The body of the command of this kind and position, once it arrived.
    async fn command(&self, chat: &FakeChat, kind: &str, index: usize) -> Value {
        let mut calls = 0;
        loop {
            if let Some(body) = chat.commands(kind).into_iter().nth(index) {
                return body;
            }
            let backend = &self.engine.backend;
            backend.wait_for_call(Method::Post, COMMANDS, calls).await;
            calls += 1;
        }
    }

    /// The request id of the prompt with this position, once the engine has it.
    async fn sent(&self, chat: &FakeChat, index: usize) -> String {
        let body = self.command(chat, "user_message", index).await;
        body["client_request_id"].as_str().unwrap().to_owned()
    }

    /// The editor closes the connection.
    async fn leave(mut self) -> FakeEngine {
        self.to_agent = None;
        tokio::time::timeout(PATIENCE, self.served)
            .await
            .expect("the agent stops in bounded time")
            .unwrap()
            .unwrap();
        self.engine
    }

    fn deleted(&self) -> usize {
        deletions(&self.engine)
    }
}

fn deletions(engine: &FakeEngine) -> usize {
    engine
        .backend
        .calls_to(Method::Delete, "/trajectories/*")
        .len()
}

fn new_session() -> Value {
    json!({"cwd": PathBuf::from(ROOT), "mcpServers": []})
}

fn existing(session: &str) -> Value {
    json!({"sessionId": session, "cwd": ROOT, "mcpServers": []})
}

fn error(answer: &Value) -> (i64, &str) {
    (
        answer["error"]["code"].as_i64().unwrap_or_default(),
        answer["error"]["message"].as_str().unwrap_or_default(),
    )
}
