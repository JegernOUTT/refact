//! The ACP agent over stdio with a scripted engine instead of Refact, for editors and their test
//! kits:
//!
//! ```sh
//! cargo build -p refact-acp --example scripted_agent --features test-support
//! uv run acp-tck -- target/debug/examples/scripted_agent
//! ```
//!
//! A prompt that mentions `permission` asks for one, `subagent` starts a child agent, and
//! `detailed` writes until it is cancelled. `demo <scene>` plays a scene of `demo.rs`. Every other
//! prompt runs a command and answers.
//!
//! `scripted_agent <folder> [<project>]` keeps its chats in the folder, so that one can kill it and
//! see what a new one tells the editor. It logs all messages to `log.jsonl` there, and `slow-servers`
//! with a number of seconds delays the editor's MCP servers. Scenes change files in the project.

mod demo;

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::Lines;
use futures::channel::mpsc;
use refact_acp::backend::Method;
use refact_acp::features::OpenFiles;
use refact_acp::testing::engine::{FakeChat, FakeEngine, Prompt};
use refact_acp::testing::FakeBackend;
use serde_json::{json, Value};

const PAUSE: Duration = Duration::from_millis(20);

#[tokio::main]
async fn main() -> Result<(), agent_client_protocol::Error> {
    let mut folders = std::env::args_os().skip(1).map(PathBuf::from);
    let (folder, project) = (folders.next(), folders.next());

    let engine = FakeEngine::new(std::env::temp_dir().join("scripted-agent"));
    engine.backend.open_any_directory();
    engine.on_prompt(move |chat, prompt| {
        tokio::spawn(turn(chat, prompt, project.clone()));
    });
    let mut log = None;
    if let Some(folder) = &folder {
        fs::create_dir_all(folder).expect("a folder to keep things in");
        engine.backend.keep_state_in(folder);
        for (chat, prompt) in engine.keep_chats_in(folder.join("chats.json")) {
            tokio::spawn(async move {
                let text = text_of(&prompt);
                demo::back(&chat, &prompt.request_id, demo::scene(&text)).await;
            });
        }
        for (chat, process) in engine.processes() {
            tokio::spawn(demo::serve(chat, process));
        }
        delay_servers(&engine.backend, folder);
        let log_file = folder.join("log.jsonl");
        log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(log_file)
            .ok();
    }

    let log = Arc::new(Mutex::new(log));
    let (lines, incoming) = mpsc::unbounded();
    let received = log.clone();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if let Ok(line) = &line {
                note(&received, "in", line);
            }
            if lines.unbounded_send(line).is_err() {
                break;
            }
        }
    });
    let outgoing = futures::sink::unfold(io::stdout(), move |mut stdout, line: String| {
        note(&log, "out", &line);
        async move {
            writeln!(stdout, "{line}")?;
            stdout.flush()?;
            Ok::<_, io::Error>(stdout)
        }
    });
    let transport = Lines::new(Box::pin(outgoing), incoming);
    refact_acp::serve(engine.backend.clone(), OpenFiles::default(), transport).await
}

fn note(log: &Mutex<Option<File>>, direction: &str, line: &str) {
    let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
    let Some(file) = log.as_mut() else {
        return;
    };
    let mut message: Value = serde_json::from_str(line).unwrap_or_else(|_| json!(line));
    // They can hold credentials.
    let servers = message.pointer_mut("/params/mcpServers");
    for server in servers.and_then(Value::as_array_mut).into_iter().flatten() {
        *server = json!({"name": server["name"]});
    }
    let now = chrono::Utc::now().timestamp_millis();
    let _ = writeln!(
        file,
        "{}",
        json!({"at": now, "dir": direction, "msg": message})
    );
}

fn delay_servers(backend: &Arc<FakeBackend>, folder: &Path) {
    let seconds = fs::read_to_string(folder.join("slow-servers")).unwrap_or_default();
    let Ok(seconds) = seconds.trim().parse() else {
        return;
    };
    let leases = "/chats/*/mcp-leases";
    let ready = backend.hold_if(Method::Post, leases, |call| {
        let body = call.body.as_ref();
        body.is_some_and(|body| body["servers"][0].is_object())
    });
    let backend = backend.clone();
    tokio::spawn(async move {
        while backend.calls_to(Method::Post, leases).is_empty() {
            tokio::time::sleep(PAUSE).await;
        }
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        ready.cancel();
    });
}

fn text_of(prompt: &Prompt) -> String {
    match &prompt.content {
        Value::String(text) => text.to_lowercase(),
        content => content.to_string().to_lowercase(),
    }
}

async fn turn(chat: FakeChat, prompt: Prompt, project: Option<PathBuf>) {
    let id = prompt.request_id.as_str();
    let is_busy = chat.is_busy();
    chat.save(id);
    let text = text_of(&prompt);
    if is_busy {
        // A message for the turn that runs.
        while chat.is_busy() && chat.is_open(id) {
            tokio::time::sleep(PAUSE).await;
        }
        return chat.complete(id);
    }
    if let Some(scene) = demo::scene(&text) {
        return demo::play(&chat, id, scene, project.as_deref()).await;
    }
    if text.contains("detailed") {
        while chat.is_open(id) {
            chat.write(&format!("answer-{id}"), "And another thing. ");
            tokio::time::sleep(PAUSE).await;
        }
        return;
    }
    if text.contains("subagent") {
        delegate(&chat, id, text.contains("long")).await;
    } else {
        run(&chat, id, text.contains("permission")).await;
    }
    if chat.is_open(id) {
        chat.answer(&format!("answer-{id}"), "Done.");
        chat.complete(id);
    }
}

async fn run(chat: &FakeChat, id: &str, ask: bool) {
    let call = format!("call-{id}");
    let command = json!({"command": "ls", "description": "List files"});
    chat.call_tools(&format!("calls-{id}"), &[(&call, "shell", command)]);
    if ask {
        chat.pause(&format!("pause-{id}"), &[(&call, "shell", "ls", "ls")]);
        while chat.is_paused() && chat.is_open(id) {
            tokio::time::sleep(PAUSE).await;
        }
    } else {
        chat.run("executing_tools");
    }
    if chat.is_open(id) {
        chat.tool_result(&call, "Cargo.toml\nsrc\n");
        chat.run("generating");
    }
}

async fn delegate(chat: &FakeChat, id: &str, long: bool) {
    let child = chat.start_child(&format!("child-{id}"), "Look around");
    child.write("a1", "Looking.");
    let agent = |status: &str| -> Value {
        json!({"agentId": child.id, "parentChatId": chat.id, "childChatId": child.id,
            "kind": "subagent", "status": status, "title": "Look around", "stepCount": 1,
            "targetFiles": [], "editedFiles": [], "changeSeq": 1})
    };
    chat.set_agents(vec![agent("running")]);
    while long && chat.is_open(id) && !child.was_cancelled() {
        tokio::time::sleep(PAUSE).await;
    }
    child.answer("a1", "Looking. Nothing here.");
    let cancelled = child.was_cancelled() || !chat.is_open(id);
    chat.set_agents(vec![agent(if cancelled {
        "cancelled"
    } else {
        "completed"
    })]);
}
