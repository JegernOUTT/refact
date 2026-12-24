//! `refact acp` and its backend against a real daemon. Every test is a user of its own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use axum::{Json, Router};
use futures::StreamExt;
use refact_acp::backend::{
    Backend, BackendError, Closed, EngineCall, Frame, Subscription, Topic as Followed,
};
use refact_app::acp::DaemonBackend;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;

use super::{fake_worker_cmd, open_project};
use crate::e2e_helpers::{
    e2e_enabled, make_project, read_json_file, refact_bin, watch_file, DaemonProcess, E2eDirs,
    TestBus,
};

/// Longer than anything here takes on a busy machine.
const PATIENCE: Duration = Duration::from_secs(120);

fn user_dirs(dirs: &E2eDirs) -> [(&'static str, PathBuf); 4] {
    [
        ("REFACT_DAEMON_DIR", dirs.daemon_dir.clone()),
        ("HOME", dirs.home_dir.clone()),
        ("XDG_CACHE_HOME", dirs.home_dir.join(".cache")),
        ("XDG_CONFIG_HOME", dirs.home_dir.join(".config")),
    ]
}

async fn start_daemon(dirs: &E2eDirs, extra: &[(&str, &str)]) -> DaemonProcess {
    dirs.write_daemon_config(1800);
    let config = dirs.home_dir.join(".config");
    let mut env = vec![("XDG_CONFIG_HOME", config.to_str().unwrap())];
    env.extend_from_slice(extra);
    DaemonProcess::start_with_extra_env(dirs, &env).await
}

/// Makes this process act for the user of `dirs`, as `refact acp` does.
struct ActingAs(Vec<(&'static str, Option<OsString>)>);

impl ActingAs {
    fn user(dirs: &E2eDirs) -> Self {
        Self(
            user_dirs(dirs)
                .into_iter()
                .map(|(name, value)| {
                    let previous = std::env::var_os(name);
                    std::env::set_var(name, value);
                    (name, previous)
                })
                .collect(),
        )
    }
}

impl Drop for ActingAs {
    fn drop(&mut self) {
        for (name, previous) in self.0.drain(..) {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// An ACP v1 editor and the `refact acp` it started.
struct Editor {
    agent: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    requests: u64,
}

impl Editor {
    fn start(dirs: &E2eDirs, args: &[&str]) -> Self {
        let mut command = Command::new(refact_bin());
        command.arg("acp").args(args);
        Self::launch(dirs, command)
    }

    fn launch(dirs: &E2eDirs, mut command: Command) -> Self {
        let mut agent = command
            .current_dir(&dirs.home_dir)
            .envs(user_dirs(dirs))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: agent.stdin.take(),
            output: BufReader::new(agent.stdout.take().unwrap()).lines(),
            agent,
            requests: 0,
        }
    }

    /// The next message. Whatever else happens, stdout carries only JSON-RPC.
    async fn next(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(PATIENCE, self.output.next_line())
            .await
            .expect("refact acp neither answers nor ends")
            .unwrap()?;
        let message: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("not JSON-RPC on stdout: {line}"));
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        Some(message)
    }

    async fn write(&mut self, message: Value) {
        let input = self.input.as_mut().unwrap();
        input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        self.requests += 1;
        let id = self.requests;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    /// Allows once what the agent asks for next, and returns the question.
    async fn allow(&mut self) -> Value {
        let question = loop {
            let message = self.next().await.expect("refact acp ended");
            if message["method"] == "session/request_permission" {
                break message;
            }
        };
        let options = question["params"]["options"].as_array().unwrap();
        let once = options.iter().find(|option| option["kind"] == "allow_once");
        let once = &once.unwrap_or_else(|| panic!("{question}"))["optionId"];
        let result = json!({"outcome": {"outcome": "selected", "optionId": once}});
        self.write(json!({"jsonrpc": "2.0", "id": question["id"], "result": result}))
            .await;
        question
    }

    async fn response(&mut self, id: u64) -> Value {
        loop {
            let message = self.next().await.expect("refact acp ended");
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        self.response(id).await
    }

    async fn initialize(&mut self) {
        self.initialize_as("test").await;
    }

    async fn initialize_as(&mut self, client: &str) {
        self.introduce(client, json!({})).await;
    }

    async fn introduce(&mut self, client: &str, capabilities: Value) {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": capabilities,
            "clientInfo": {"name": client, "version": "1"},
        });
        let answer = self.request("initialize", params).await;
        assert_eq!(answer["result"]["protocolVersion"], 1, "{answer}");
    }

    async fn list_sessions(&mut self) -> Value {
        self.initialize().await;
        self.request("session/list", json!({})).await
    }

    async fn new_session(&mut self, cwd: &Path) -> Value {
        self.request("session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await
    }

    async fn resume(&mut self, session: &Value, cwd: &Path) {
        let id = &session["result"]["sessionId"];
        let params = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
        let answer = self.request("session/resume", params).await;
        assert!(answer["result"].is_object(), "{answer}");
    }

    async fn prompt(&mut self, session: &Value, text: &str) -> u64 {
        let prompt = json!([{"type": "text", "text": text}]);
        let params = json!({"sessionId": session["result"]["sessionId"], "prompt": prompt});
        self.send("session/prompt", params).await
    }

    /// Where the sessions work that JetBrains Air shows for a directory.
    async fn listed_in_air(&mut self, cwd: &Path, worktrees: bool, archived: &str) -> Vec<PathBuf> {
        let list = json!({"limit": 50, "includeWorktrees": worktrees, "archived": archived});
        let list = json!({"jetbrains": {"air": {"version": 1, "list": list}}});
        let params = json!({"cwd": cwd, "_meta": list});
        let answer = self.request("session/list", params).await;
        let rows = answer["result"]["sessions"].as_array();
        let rows = rows.unwrap_or_else(|| panic!("{answer}")).iter();
        rows.map(|row| PathBuf::from(row["cwd"].as_str().unwrap()))
            .collect()
    }

    /// Closes the connection and waits until the agent is gone.
    async fn leave(mut self) -> ExitStatus {
        self.input = None;
        while self.next().await.is_some() {}
        tokio::time::timeout(PATIENCE, self.agent.wait())
            .await
            .expect("refact acp outlives its editor")
            .unwrap()
    }
}

/// Lets the model answer: with this Python code, or without any that it is done.
type Reply = oneshot::Sender<&'static str>;

/// The user's only model. It answers when the test says so.
struct Model {
    requests: mpsc::UnboundedReceiver<(Value, Reply)>,
    _server: AbortOnDropHandle<()>,
}

impl Model {
    fn set_up(dirs: &E2eDirs) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (asked, requests) = mpsc::unbounded_channel();
        let answer = |code: &str| {
            let (delta, reason) = if code.is_empty() {
                (json!({"content": "Done"}), "stop")
            } else {
                let arguments = json!({"code": code, "description": "Try it"}).to_string();
                let function = json!({"name": "python", "arguments": arguments});
                let call =
                    json!({"index": 0, "id": "c1", "type": "function", "function": function});
                (json!({"tool_calls": [call]}), "tool_calls")
            };
            let choice = json!({"index": 0, "delta": delta, "finish_reason": reason});
            let chunk = json!({"choices": [choice]});
            (
                [("content-type", "text/event-stream")],
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        };
        let app = Router::new().fallback(move |Json(request): Json<Value>| async move {
            // Side tasks, such as a title, get no tools.
            if !request["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
            {
                return answer("");
            }
            let (reply, told) = oneshot::channel();
            let _ = asked.send((request, reply));
            answer(told.await.unwrap_or_default())
        });
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(app.into_make_service());
        let providers = dirs.home_dir.join(".config/refact/providers.d");
        std::fs::create_dir_all(&providers).unwrap();
        let provider = [
            "base_provider: custom",
            "display_name: Local stub",
            "enabled: true",
            "api_key: local-only",
            &format!("chat_endpoint: http://{address}/v1/chat/completions"),
            "wire_format: openai_chat_completions",
            "enabled_models: [fixture]",
            "custom_models:",
            "  fixture:",
            "    n_ctx: 32768",
            "    supports_tools: true",
            "    max_output_tokens: 2048",
            "",
        ];
        std::fs::write(providers.join("localstub.yaml"), provider.join("\n")).unwrap();
        let default = "chat:\n  model: localstub/fixture\n";
        std::fs::write(providers.join("defaults.yaml"), default).unwrap();
        Self {
            requests,
            _server: AbortOnDropHandle::new(tokio::spawn(async move {
                let _ = server.await;
            })),
        }
    }

    /// Waits for the turn that `prompt` starts. The model works until the sender is used.
    async fn asked(&mut self, prompt: &str) -> Reply {
        self.request(prompt).await.1
    }

    async fn request(&mut self, prompt: &str) -> (Value, Reply) {
        let (request, reply) = tokio::time::timeout(PATIENCE, self.requests.recv())
            .await
            .expect("the model is not asked")
            .unwrap();
        let messages = request["messages"].as_array().unwrap();
        let is_asked = |message: &Value| {
            message["role"] == "user" && message["content"].to_string().contains(prompt)
        };
        assert!(messages.iter().any(is_asked), "{messages:#?}");
        (request, reply)
    }

    /// An answered prompt, from `editor` to the model and back.
    async fn serves(&mut self, editor: &mut Editor, session: &Value, prompt: &str) {
        let id = editor.prompt(session, prompt).await;
        self.asked(prompt).await.send("").unwrap();
        let answer = editor.response(id).await;
        assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    }
}

/// What the daemon at the published address says about itself.
async fn greeting(info: &Value) -> TestBus {
    TestBus::connect(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("{}/daemon/v1/event-bus", address(info)),
        info["auth_token"].as_str().unwrap(),
    )
    .await
    .expect("the daemon answers")
}

fn address(info: &Value) -> String {
    format!("http://127.0.0.1:{}", info["port"])
}

/// A daemon that `refact acp` started, so it is nobody's child.
struct StartedDaemon {
    info: Value,
    bus: TestBus,
    running: bool,
}

impl StartedDaemon {
    async fn find(dirs: &E2eDirs) -> Self {
        let info = read_json_file(&dirs.daemon_dir.join("daemon.json"))
            .await
            .expect("a daemon was started");
        Self::at(info).await
    }

    /// The one that takes over from the daemon `old`.
    async fn after(dirs: &E2eDirs, old: &Value) -> Self {
        let path = dirs.daemon_dir.join("daemon.json");
        let (_watch, mut changes) = watch_file(&path);
        let info = tokio::time::timeout(PATIENCE, async {
            loop {
                match read_json_file(&path).await {
                    Some(info) if info["pid"] != old["pid"] => return info,
                    _ => changes.changed().await.unwrap(),
                }
            }
        });
        Self::at(info.await.expect("the daemon does not come back")).await
    }

    async fn at(info: Value) -> Self {
        Self {
            bus: greeting(&info).await,
            info,
            running: true,
        }
    }

    async fn stop(mut self) {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{}/daemon/v1/shutdown", address(&self.info)))
            .bearer_auth(self.info["auth_token"].as_str().unwrap())
            .json(&json!({"reason": "test"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        tokio::time::timeout(PATIENCE, async {
            while self.bus.next_data().await.is_ok() {}
        })
        .await
        .expect("the daemon ends");
        self.running = false;
    }
}

impl Drop for StartedDaemon {
    fn drop(&mut self) {
        if self.running {
            kill(self.info["pid"].as_u64().unwrap());
        }
    }
}

fn kill(pid: u64) {
    send_signal("-KILL", pid);
}

fn send_signal(signal: &str, pid: u64) {
    let sent = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .status();
    assert!(sent.unwrap().success(), "process {pid} was not there");
}

async fn next(frames: &mut Subscription) -> Frame {
    tokio::time::timeout(PATIENCE, frames.next())
        .await
        .expect("the subscription is silent")
        .expect("the subscription ended without a reason")
}

/// The id of a ready engine other than `previous`.
async fn ready_engine(health: &mut Subscription, previous: Option<&str>) -> String {
    loop {
        if let Frame::Snapshot(state) = next(health).await {
            let id = state["instance_id"].as_str();
            if state["state"] == "ready" && id.is_some() && id != previous {
                return id.unwrap().to_owned();
            }
        }
    }
}

fn open_chat(chat_id: &str, engine: Option<&str>) -> EngineCall {
    let mut command = json!({"type": "open_chat", "client_request_id": "open"});
    if let Some(engine) = engine {
        command["resume_worker"] = json!(engine);
    }
    EngineCall::post(format!("/chats/{chat_id}/commands"), command)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn editors_share_one_daemon_and_leave_it_running() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);

    let mut careful = Editor::start(&dirs, &["--no-start"]);
    let refused = careful.list_sessions().await;
    let reason = refused["error"].to_string();
    assert!(reason.contains("Refact is not running"), "{refused}");
    assert!(careful.leave().await.success());
    assert!(!dirs.daemon_dir.join("daemon.json").exists());

    let (mut first, mut second) = (Editor::start(&dirs, &[]), Editor::start(&dirs, &[]));
    let lists = tokio::join!(first.list_sessions(), second.list_sessions());
    let daemon = StartedDaemon::find(&dirs).await;
    for list in [lists.0, lists.1] {
        assert!(list["result"]["sessions"].is_array(), "{list}");
    }

    // Without an open folder, editors work in the home directory.
    let refused = first.new_session(&dirs.home_dir).await;
    let reason = refused["error"]["message"].to_string();
    assert!(reason.contains("Open the folder"), "{refused}");
    let home = json!({"cwd": dirs.home_dir});
    let list = first.request("session/list", home).await;
    assert_eq!(list["result"]["sessions"], json!([]), "{list}");
    let projects = std::fs::read_to_string(dirs.daemon_dir.join("projects.json"));
    let home = dirs.home_dir.to_str().unwrap();
    assert!(!projects.unwrap_or_default().contains(home));
    assert!(first.leave().await.success());
    assert!(second.leave().await.success());

    let log = std::fs::read_to_string(dirs.daemon_dir.join("logs/acp.log")).unwrap();
    let attached: Vec<_> = log
        .lines()
        .filter(|line| line.contains("attached to the daemon"))
        .collect();
    assert_eq!(attached.len(), 2, "{log}");
    let pid = format!("pid={}", daemon.info["pid"]);
    assert!(
        attached
            .iter()
            .all(|line| line.split_whitespace().any(|word| word == pid)),
        "{log}"
    );
    let info = read_json_file(&dirs.daemon_dir.join("daemon.json")).await;
    assert_eq!(info.as_ref(), Some(&daemon.info));
    let identity = greeting(&daemon.info).await.hello.identity;
    assert_eq!(identity, daemon.bus.hello.identity);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_running_daemon_is_used_whatever_its_version() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-older-daemon");
    let engine = open_project(&daemon, project.path()).await["worker"]["pid"].clone();
    assert!(engine.is_u64());
    let path = dirs.daemon_dir.join("daemon.json");
    let mut info = read_json_file(&path).await.unwrap();
    info["version"] = json!("0.0.1");
    info["executable_sha256"] = json!("0".repeat(64));
    std::fs::write(&path, info.to_string()).unwrap();

    let mut editor = Editor::start(&dirs, &[]);
    let list = editor.list_sessions().await;
    assert!(list["result"]["sessions"].is_array(), "{list}");
    assert!(editor.leave().await.success());

    assert_eq!(read_json_file(&path).await.unwrap(), info);
    let identity = greeting(&info).await.hello.identity;
    assert_eq!(identity, daemon.bus.hello.identity);
    let still = open_project(&daemon, project.path()).await;
    assert_eq!(still["worker"]["pid"], engine);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn the_agent_ends_with_its_editor() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let launcher = |script: &str| {
        let mut shell = Command::new("sh");
        shell.args(["-c", script]).arg(refact_bin());
        shell
    };

    // A launcher that waits for its child, as npm's does.
    let mut editor = Editor::launch(&dirs, launcher(r#""$0" acp --no-start; exit $?"#));
    editor.initialize().await;
    assert!(editor.leave().await.success());

    for signal in ["-TERM", "-HUP"] {
        let mut editor = Editor::start(&dirs, &["--no-start"]);
        editor.initialize().await;
        send_signal(signal, editor.agent.id().unwrap().into());
        while editor.next().await.is_some() {}
        let status = editor.agent.wait().await.unwrap();
        assert!(status.success(), "{signal}: {status}");
    }

    // Killing the launcher leaves the agent without a parent and with an open stdin.
    let script = r#"exec 3<&0; "$0" acp --no-start <&3 & wait"#;
    let mut editor = Editor::launch(&dirs, launcher(script));
    editor.initialize().await;
    editor.agent.kill().await.unwrap();
    while editor.next().await.is_some() {}
    assert!(editor.input.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_followed_chat_survives_the_death_of_its_engine() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let _user = ActingAs::user(&dirs);
    let daemon = start_daemon(&dirs, &[("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1")]).await;
    let project = make_project("acp-recovery");
    let opened = open_project(&daemon, project.path()).await;
    let id = opened["project_id"].as_str().unwrap();
    let backend = DaemonBackend::new(false);
    let mut health = backend.subscribe(id, Followed::project("worker.health"));
    let first = ready_engine(&mut health, None).await;

    let chat_id = uuid::Uuid::new_v4().to_string();
    let created = backend.call(id, open_chat(&chat_id, None)).await.unwrap();
    assert_eq!(created.status, 200, "{created:?}");
    let topic = Followed::chat("chat.thread", &chat_id);
    let mut chat = backend.subscribe(id, topic.clone());
    let Frame::Snapshot(state) = next(&mut chat).await else {
        panic!("a subscription starts with a snapshot")
    };
    assert_eq!(state["chat_id"], json!(chat_id));

    kill(opened["worker"]["pid"].as_u64().unwrap());
    // First the client learns that what it knows may be old. The new engine has not loaded the chat.
    assert!(matches!(next(&mut chat).await, Frame::Stale(_)));
    let second = ready_engine(&mut health, Some(&first)).await;
    let end = loop {
        match next(&mut chat).await {
            Frame::Stale(_) => {}
            other => break other,
        }
    };
    assert_eq!(end, Frame::Closed(Closed::NotFound));

    let outdated = backend.call(id, open_chat(&chat_id, Some(&first))).await;
    let outdated = outdated.unwrap();
    assert_eq!(
        (outdated.status, &outdated.body["code"]),
        (409, &json!("worker_changed"))
    );
    assert_ne!(first, second);
    let reopened = backend.call(id, open_chat(&chat_id, None)).await.unwrap();
    assert_eq!(reopened.status, 200, "{reopened:?}");
    let mut chat = backend.subscribe(id, topic);
    assert!(matches!(next(&mut chat).await, Frame::Snapshot(_)));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn an_unknown_chat_is_refused_and_not_created() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let _user = ActingAs::user(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-unknown-chat");
    let backend = DaemonBackend::new(false);
    let workspace = backend.open_workspace(project.path()).await.unwrap();
    let id = workspace.project.id.as_str();

    let chat_id = uuid::Uuid::new_v4().to_string();
    let refused = backend.open_chat(id, &chat_id).await;
    assert_eq!(refused, Err(BackendError::ChatNotFound(chat_id.clone())));
    let mut chat = backend.subscribe(id, Followed::chat("chat.thread", &chat_id));
    assert_eq!(next(&mut chat).await, Frame::Closed(Closed::NotFound));

    let created = backend.call(id, open_chat(&chat_id, None)).await.unwrap();
    assert_eq!(created.body["status"], "created", "{created:?}");
    backend.open_chat(id, &chat_id).await.unwrap();
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_lost_answer_is_unknown_and_never_asked_for_again() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let _user = ActingAs::user(&dirs);
    let received = dirs.daemon_dir.join("received");
    let worker = fake_worker_cmd().expect("install Python 3 and set PYTHON3");
    let env = [
        ("REFACT_DAEMON_WORKER_CMD", worker.as_str()),
        ("FAKE_WORKER_LOST_REQUESTS", received.to_str().unwrap()),
        ("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1"),
    ];
    let daemon = start_daemon(&dirs, &env).await;
    let project = make_project("acp-lost-answer");
    let backend = DaemonBackend::new(false);
    let workspace = backend.open_workspace(project.path()).await.unwrap();

    let lost = EngineCall::post("/lost", json!({"type": "user_message"}));
    let answer = backend.call(&workspace.project.id, lost).await;
    assert!(
        matches!(answer, Err(BackendError::OutcomeUnknown(_))),
        "{answer:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&received).unwrap(),
        "POST /v1/lost\n"
    );
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_project_the_user_stopped_stays_stopped() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let _user = ActingAs::user(&dirs);
    let worker = fake_worker_cmd().expect("install Python 3 and set PYTHON3");
    let daemon = start_daemon(&dirs, &[("REFACT_DAEMON_WORKER_CMD", worker.as_str())]).await;
    let project = make_project("acp-stopped");
    let backend = DaemonBackend::new(false);
    let id = backend
        .open_workspace(project.path())
        .await
        .unwrap()
        .project
        .id;
    assert!(backend.projects().await.unwrap()[0].awake);

    let stop = format!("/daemon/v1/projects/{id}/stop");
    let stopped = daemon.post_json(&stop, json!({})).await;
    assert!(stopped.status().is_success(), "{}", stopped.status());
    let opened = backend.open_workspace(project.path()).await;
    assert!(
        matches!(opened, Err(BackendError::ProjectStopped(_))),
        "{opened:?}"
    );
    let called = backend.call(&id, EngineCall::get("/acp")).await;
    assert!(
        matches!(called, Err(BackendError::ProjectStopped(_))),
        "{called:?}"
    );
    let projects = backend.projects().await.unwrap();
    assert_eq!(
        projects
            .iter()
            .map(|project| (project.stopped, project.awake))
            .collect::<Vec<_>>(),
        [(true, false)]
    );
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_prompt_ends_when_the_user_stops_its_project() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-stopped-prompt");
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.initialize().await;
    let session = editor.new_session(project.path()).await;
    let id = session["result"]["_meta"]["refact"]["projectId"].as_str();
    let id = id.unwrap_or_else(|| panic!("{session}"));
    let prompt = editor.prompt(&session, "Work for long").await;
    let _working = model.asked("Work for long").await;

    let stop = format!("/daemon/v1/projects/{id}/stop");
    let stopped = daemon.post_json(&stop, json!({})).await;
    assert!(stopped.status().is_success(), "{}", stopped.status());
    let since = Instant::now();
    let answer = editor.response(prompt).await;
    // Not only when it looks for an engine that is silent.
    assert!(since.elapsed() < Duration::from_secs(15), "{answer}");
    let name = project.path().file_name().unwrap().to_str().unwrap();
    let reason =
        format!("You stopped the project {name} in Refact. Open it there to work on it again");
    assert_eq!(
        answer["error"]["message"],
        format!("{reason}. Refact has the message: look at the chat for what became of it")
    );

    let refused = editor.prompt(&session, "Go on").await;
    let refused = editor.response(refused).await;
    assert_eq!(refused["error"]["message"], reason);
    let _user = ActingAs::user(&dirs);
    let projects = DaemonBackend::new(false).projects().await.unwrap();
    assert_eq!(projects.len(), 1);
    assert!(projects[0].stopped && !projects[0].awake, "{projects:?}");

    open_project(&daemon, project.path()).await;
    model.serves(&mut editor, &session, "Now go on").await;
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_prompt_learns_how_it_ended_when_refact_restarts() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let old = read_json_file(&dirs.daemon_dir.join("daemon.json")).await;
    let old = old.unwrap();
    let project = make_project("acp-restarted-prompt");
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.initialize().await;
    let session = editor.new_session(project.path()).await;
    let prompt = editor.prompt(&session, "Work for long").await;
    let _working = model.asked("Work for long").await;

    let restarting = daemon.post_json("/daemon/v1/restart", json!({})).await;
    assert!(restarting.status().is_success(), "{}", restarting.status());
    let daemon = tokio::join!(StartedDaemon::after(&dirs, &old), daemon.ended()).0;
    // Nobody else needs the engine, which knows how it ended.
    let answer = editor.response(prompt).await;
    assert_eq!(
        answer["error"]["message"],
        "Refact closed or restarted this chat before the prompt's turn ended.",
        "{answer}"
    );
    model.serves(&mut editor, &session, "Go on").await;
    assert!(editor.leave().await.success());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn refact_is_started_again_only_on_purpose() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let mut model = Model::set_up(&dirs);
    let project = make_project("acp-started-again");
    let mut editor = Editor::start(&dirs, &[]);
    editor.initialize().await;
    let session = editor.new_session(project.path()).await;
    model.serves(&mut editor, &session, "One").await;

    // An open session, and one that has to be opened again.
    for is_open in [true, false] {
        if !is_open {
            let close = json!({"sessionId": session["result"]["sessionId"]});
            let closed = editor.request("session/close", close).await;
            assert!(closed["result"].is_object(), "{closed}");
        }
        StartedDaemon::find(&dirs).await.stop().await;
        for request in [json!({}), json!({"cwd": project.path()})] {
            let list = editor.request("session/list", request).await;
            let reason = list["error"]["message"].to_string();
            assert!(reason.contains("Refact is not running"), "{list}");
        }
        if !is_open {
            editor.resume(&session, project.path()).await;
        }
        model.serves(&mut editor, &session, "Go on").await;
    }
    let list = editor.request("session/list", json!({})).await;
    assert_eq!(
        list["result"]["sessions"].as_array().map(Vec::len),
        Some(1),
        "{list}"
    );
    assert!(editor.leave().await.success());
    StartedDaemon::find(&dirs).await.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn an_editor_that_comes_back_gets_what_it_missed() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-comes-back");
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.initialize_as("first").await;
    let session = editor.new_session(project.path()).await;
    model.serves(&mut editor, &session, "Seen").await;
    assert!(editor.leave().await.success());

    let mut other = Editor::start(&dirs, &["--no-start"]);
    other.initialize_as("second").await;
    other.resume(&session, project.path()).await;
    model.serves(&mut other, &session, "Missed").await;
    assert!(other.leave().await.success());

    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.initialize_as("first").await;
    editor.resume(&session, project.path()).await;
    let mut shown = Vec::new();
    while shown.len() < 2 {
        let update = editor.next().await.expect("refact acp ended")["params"]["update"].take();
        if let Some("user_message_chunk" | "agent_message_chunk") = update["sessionUpdate"].as_str()
        {
            shown.push(update["content"]["text"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(shown, ["Missed", "Done"]);
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

/// JetBrains Air takes one before each prompt, shows what is different after it, and can undo it.
struct Checkpoints<'a>(&'a Path);

impl Checkpoints<'_> {
    fn git(&self, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(self.0)
            .env("GIT_INDEX_FILE", self.0.join(".git/checkpoint"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn take(&self) -> String {
        self.git(&["add", "--all"]);
        self.git(&["write-tree"])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn undoing_a_turn_in_air_spares_the_chat() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-checkpoint");
    let checkpoints = Checkpoints(project.path());
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    let air = json!({"version": 1, "capabilities": []});
    editor
        .introduce("air", json!({"_meta": {"jetbrains": {"air": air}}}))
        .await;
    let session = editor.new_session(project.path()).await;
    let before = checkpoints.take();
    let prompt = editor.prompt(&session, "Remind me").await;
    let code = "await schedule(action='create', every='30m', prompt='Look', description='Look')";
    model.asked("Remind me").await.send(code).unwrap();
    model.asked("Remind me").await.send("").unwrap();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    let reminders = std::fs::read_to_string(project.path().join(".refact/automations.json"));
    assert!(reminders.unwrap().contains("Look"));
    let after = checkpoints.take();
    let changed = checkpoints.git(&["diff", "--name-only", &before, &after]);
    assert_eq!(changed, "");
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

/// Air makes a worktree for a session, removes it when the user archives the session, and restores
/// it at the same path when they open the session again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_session_outlives_the_worktree_that_air_made_for_it() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let _user = ActingAs::user(&dirs);
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-air-worktree");
    let main = dunce::canonicalize(project.path()).unwrap();
    let home = dunce::canonicalize(&dirs.home_dir).unwrap();
    let tree = home.join(".air/worktrees/temporary/robin");
    let path = tree.to_str().unwrap();
    let git = |args: &[&str]| {
        let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        let mut git = std::process::Command::new("git");
        let ended = git.args(identity).args(args).current_dir(&main).status();
        assert!(ended.unwrap().success(), "{args:?}");
    };
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "initial"]);
    git(&["worktree", "add", "--quiet", "-b", "air/robin", path]);
    // A setting that is not committed, so the worktree does not have it.
    let modes = main.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    let mode = "schema_version: 1\nid: deploying\ntitle: Deploying\nprompt: Deploy it\n";
    std::fs::write(modes.join("deploying.yaml"), mode).unwrap();

    let mut editor = Editor::start(&dirs, &["--no-start"]);
    let air = json!({"version": 1, "capabilities": ["sessionIndex"]});
    editor
        .introduce("air", json!({"_meta": {"jetbrains": {"air": air}}}))
        .await;
    let session = editor.new_session(&tree).await;
    let modes = session["result"]["modes"].to_string();
    assert!(modes.contains("deploying"), "{session}");
    let backend = DaemonBackend::new(false);
    let projects = backend.projects().await.unwrap();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert_eq!(projects[0].root, main);
    let health = || backend.subscribe(&projects[0].id, Followed::project("worker.health"));
    let engine = ready_engine(&mut health(), None).await;

    let prompt = editor.prompt(&session, "Take a note").await;
    // Refact gives a folder two seconds to come back. Whoever lets this command go on after them
    // gets the folder back.
    let code = r#"
await create_textdoc(path='one.md', content='1')
command = 'while [ -e "$PWD" ]; do sleep 0.1; done; sleep 5; mkdir -p "$PWD/late"'
await process_start(command=command, description='Wait')
"#;
    model.asked("Take a note").await.send(code).unwrap();
    model.asked("Take a note").await.send("").unwrap();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(tree.join("one.md").exists() && !main.join("one.md").exists());
    let here = [tree.clone()];
    for (cwd, worktrees, found) in [
        (&main, true, &here[..]),
        (&main, false, &[]),
        (&tree, false, &here),
    ] {
        let listed = editor.listed_in_air(cwd, worktrees, "unarchived").await;
        assert_eq!(listed, found, "{cwd:?}, {worktrees}");
    }

    let named = json!({"sessionId": session["result"]["sessionId"]});
    for method in ["session/close", "_session/archive"] {
        let answer = editor.request(method, named.clone()).await;
        assert!(answer["result"].is_object(), "{method}: {answer}");
    }
    git(&["worktree", "remove", "--force", path]);
    let removed = Instant::now();
    for cwd in [&main, &tree] {
        let listed = editor.listed_in_air(cwd, true, "archived").await;
        assert_eq!(listed, here, "{cwd:?}");
    }
    // In Refact the user still has the chat, which cannot go on.
    let mut other = Editor::start(&dirs, &["--no-start"]);
    other.initialize_as("other").await;
    other.resume(&session, &main).await;
    let prompt = other.prompt(&session, "Go on without it").await;
    let refused = other.response(prompt).await;
    let reason = refused["error"]["message"].to_string();
    assert!(reason.contains("worktree is gone"), "{refused}");
    assert!(other.leave().await.success());
    tokio::time::sleep(Duration::from_secs(8).saturating_sub(removed.elapsed())).await;
    assert!(!tree.exists(), "Refact has created the folder again");

    // Air restores the worktree once the list shows the session.
    let answer = editor.request("_session/unarchive", named).await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    let listed = editor.listed_in_air(&main, true, "unarchived").await;
    assert_eq!(listed, here);
    git(&["worktree", "add", "--quiet", path, "air/robin"]);
    editor.resume(&session, &tree).await;
    let prompt = editor.prompt(&session, "Take another").await;
    let code = "await create_textdoc(path='two.md', content='2')";
    model.asked("Take another").await.send(code).unwrap();
    model.asked("Take another").await.send("").unwrap();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(tree.join("two.md").exists() && !main.join("two.md").exists());

    assert!(!tree.join(".refact").exists());
    let chat = files_with(&main.join(".refact/trajectories"), "Take another");
    assert!(!chat.is_empty());
    assert_eq!(ready_engine(&mut health(), None).await, engine);
    let projects = backend.projects().await.unwrap();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn the_model_can_use_what_an_editor_lends() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-lent");
    let lent = dirs.home_dir.join("lent");
    let skill = lent.join(".agents/skills/echoing");
    std::fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: echoing\ndescription: Says it again\n---\nCall echo.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();

    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.initialize().await;
    let server = |name: &str, args: &[&str]| {
        let command = env!("CARGO_BIN_EXE_mcp_echo_server");
        json!({"name": name, "command": command, "args": args, "env": []})
    };
    // The second one refuses `initialize` and only knows the newer handshake.
    let servers = [server("talker", &["--legacy"]), server("newer", &[])];
    let params = json!({
        "cwd": project.path(), "mcpServers": servers, "_meta": {"additionalRoots": [lent]},
    });
    let session = editor.request("session/new", params).await;
    let prompt = editor.prompt(&session, "Say hi").await;
    let (request, reply) = model.request("Say hi").await;
    assert!(request.to_string().contains("ide:echoing"), "{request}");
    let code = "(await mcp_ide_talker_echo(text='well hi'))['text'] + \
                (await mcp_ide_newer_echo(text='me too'))['text']";
    reply.send(code).unwrap();
    for text in ["well hi", "me too"] {
        let question = editor.allow().await;
        assert!(question.to_string().contains(text), "{question}");
    }
    let (request, reply) = model.request("Say hi").await;
    for text in ["echo: well hi", "echo: me too"] {
        assert!(request.to_string().contains(text), "{request}");
    }
    reply.send("").unwrap();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

fn air(capabilities: &[&str]) -> Value {
    json!({"_meta": {"jetbrains": {"air": {"version": 1, "capabilities": capabilities}}}})
}

/// Mentions a file whose path has spaces, and searches in the text of the chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn air_mentions_files_and_finds_only_what_was_said() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-search");
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("my docs")).unwrap();
    std::fs::write(root.join("main.py"), "first = 'canary'\n").unwrap();
    std::fs::write(root.join("my docs/read me.md"), "second canary\n").unwrap();
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    let capabilities = ["sessionIndex", "sessionTranscriptText"];
    editor.introduce("air", air(&capabilities)).await;
    let session = editor.new_session(&root).await;

    let typed = "Compare @main.py with @`my docs/read me.md`, and @param";
    let prompt = editor.prompt(&session, typed).await;
    let (request, reply) = model.request("Compare").await;
    for text in ["first = 'canary'", "second canary"] {
        assert!(request.to_string().contains(text), "{text}: {request}");
    }
    reply.send("").unwrap();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");

    let root = root.display();
    let sent = format!(
        "Compare @file {root}/main.py with @file file://{root}/my%20docs/read%20me.md, and @param"
    );
    let expected = json!([
        {"role": "user", "text": sent},
        {"role": "assistant", "text": "Done"},
    ]);
    let asked = Instant::now();
    loop {
        let mut found = Vec::new();
        for include in ["transcriptTextSnapshot", "transcriptRevision"] {
            let of = json!({"include": include, "cwd": project.path()});
            let params = json!({
                "sessionIds": [session["result"]["sessionId"]],
                "_meta": {"jetbrains": {"air": of}},
            });
            let answer = editor.request("_session/batch_get", params).await;
            let row = &answer["result"]["sessions"][0]["_meta"]["jetbrains"]["air"];
            found.push(row["transcriptTextSnapshot"].clone());
        }
        // The chat may be saved a moment after the answer, and between the two questions.
        if found[0]["messages"] == expected && found[0]["revision"] == found[1]["revision"] {
            assert_eq!(found[0]["truncated"], false);
            assert_eq!(found[1].as_object().unwrap().len(), 1, "{found:?}");
            break;
        }
        assert!(asked.elapsed() < PATIENCE, "{found:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

/// Air removes a worktree of its own together with the chats in it, and later wants one back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn a_chat_that_went_with_its_folder_is_unknown() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    let mut model = Model::set_up(&dirs);
    let daemon = start_daemon(&dirs, &[]).await;
    let project = make_project("acp-gone");
    let mut editor = Editor::start(&dirs, &["--no-start"]);
    editor.introduce("air", air(&["sessionIndex"])).await;
    let session = editor.new_session(project.path()).await;
    model.serves(&mut editor, &session, "Edit the file").await;
    let id = &session["result"]["sessionId"];
    for method in ["session/close", "_session/archive"] {
        let answer = editor.request(method, json!({"sessionId": id})).await;
        assert_eq!(answer["result"], json!({}), "{method}: {answer}");
    }
    std::fs::remove_dir_all(project.path()).unwrap();
    for (method, params) in [
        ("_session/unarchive", json!({"sessionId": id})),
        ("_session/archive", json!({"sessionId": id})),
        ("_session/rename", json!({"sessionId": id, "title": "New"})),
        ("session/delete", json!({"sessionId": id})),
    ] {
        let answer = editor.request(method, params).await;
        assert_eq!(answer["error"]["code"], -32002, "{method}: {answer}");
        assert_eq!(&answer["error"]["data"]["sessionId"], id, "{method}");
    }
    assert!(editor.leave().await.success());
    daemon.shutdown().await;
}

/// The way JetBrains Air starts its agent: with a socket, a token, and the program `air-ide`, here a
/// shell, on the `PATH`.
fn launch_from_air(dirs: &E2eDirs) -> Editor {
    let folder = dirs.home_dir.join("air-ide-cli");
    if std::fs::create_dir(&folder).is_ok() {
        std::os::unix::fs::symlink("/bin/sh", folder.join("air-ide")).unwrap();
    }
    let path = std::env::var_os("PATH").unwrap();
    let path = std::iter::once(folder).chain(std::env::split_paths(&path));
    let mut command = Command::new(refact_bin());
    command
        .arg("acp")
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("AIR_CLI_SOCKET", "/run/canary-socket")
        .env("AIR_CLI_ACCESS", "canary-access");
    Editor::launch(dirs, command)
}

fn files_with(folder: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            continue;
        } else if path.is_dir() {
            found.extend(files_with(&path, text));
        } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).contains(text)
        {
            found.push(path);
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn what_air_gives_its_agent_reaches_only_the_commands_of_its_chats() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let mut model = Model::set_up(&dirs);
    let project = make_project("acp-air-cli");
    let air = json!({"_meta": {"jetbrains": {"air": {"version": 1, "capabilities": []}}}});
    let mut daemon = None;
    for (client, capabilities, has_access) in [("air", air, true), ("another", json!({}), false)] {
        let mut editor = launch_from_air(&dirs);
        editor.introduce(client, capabilities).await;
        let session = editor.new_session(project.path()).await;
        if daemon.is_none() {
            // The first agent has started it. From now on it ends with this test in any case.
            daemon = Some(StartedDaemon::find(&dirs).await);
        }
        let prompt = editor.prompt(&session, "Ask the IDE").await;
        let code = "(await shell(command='env; air-ide -c \"echo access: ${#AIR_CLI_ACCESS}\"', \
                    description='Ask'))['text']";
        model.asked("Ask the IDE").await.send(code).unwrap();
        let (request, reply) = model.request("Ask the IDE").await;
        let request = request.to_string();
        for text in ["access: 13", "AIR_CLI_ACCESS=***"] {
            assert_eq!(request.contains(text), has_access, "{client}: {request}");
        }
        reply.send("").unwrap();
        let answer = editor.response(prompt).await;
        assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
        assert!(editor.leave().await.success());
    }

    let daemon = daemon.unwrap();
    if cfg!(target_os = "linux") {
        let environ = std::fs::read(format!("/proc/{}/environ", daemon.info["pid"])).unwrap();
        let environ = String::from_utf8_lossy(&environ);
        assert!(environ.contains("REFACT_DAEMON_DIR="));
        let mut given = environ.split('\0').collect::<Vec<_>>();
        given.retain(|entry| entry.starts_with("AIR_CLI_") || entry.contains("air-ide-cli"));
        assert_eq!(given, [""; 0]);
    }
    daemon.stop().await;
    assert!(!files_with(project.path(), "AIR_CLI_ACCESS=***").is_empty());
    for folder in [&dirs.daemon_dir, &dirs.home_dir, project.path()] {
        assert_eq!(files_with(folder, "canary"), [PathBuf::new(); 0]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn an_updated_agent_still_starts_the_daemon() {
    use std::os::unix::fs::PermissionsExt;

    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let installed = dirs.home_dir.join("refact");
    if std::fs::hard_link(refact_bin(), &installed).is_err() {
        std::fs::copy(refact_bin(), &installed).unwrap();
    }
    let mut command = Command::new(&installed);
    command.arg("acp");
    let mut editor = Editor::launch(&dirs, command);
    editor.initialize().await;

    // As the updater does it: a new file takes the place of the running one.
    let (update, updated) = (dirs.home_dir.join("update"), dirs.home_dir.join("updated"));
    let script = format!(
        "#!/bin/sh\ntouch {updated:?}\nexec {:?} \"$@\"\n",
        refact_bin()
    );
    std::fs::write(&update, script).unwrap();
    std::fs::set_permissions(&update, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&update, &installed).unwrap();

    let list = editor.request("session/list", json!({})).await;
    assert!(list["result"]["sessions"].is_array(), "{list}");
    let daemon = StartedDaemon::find(&dirs).await;
    assert!(updated.exists());
    assert!(editor.leave().await.success());
    daemon.stop().await;
}
