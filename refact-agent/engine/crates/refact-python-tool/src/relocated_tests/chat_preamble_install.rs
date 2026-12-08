//! A `chat::generation` preamble test that runs real Python, relocated from `refact-lsp`
//! with the parts of its fixture (`chat/preamble_install_tests.rs`) it uses.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AMutex;
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::caps::BaseModelRecord;
use crate::chat::types::{ChatSession, SessionState};

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const GOVERNED_MODE: &str = "governed_fixture";
const GOVERNING_PROMPT: &str = "GOVERNING-PROMPT-6d1f follow the project rules";

struct Provider {
    model_id: String,
    requests: tokio::sync::mpsc::UnboundedReceiver<Value>,
    connections: Arc<AtomicUsize>,
    _server: AbortOnDropHandle<()>,
}

impl Provider {
    async fn next_request(&mut self, waiting_for: &str) -> Value {
        tokio::time::timeout(TIMEOUT, self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("no provider request for the {waiting_for}"))
            .expect("fixture provider stopped")
    }
}

async fn request_body(socket: &mut tokio::net::TcpStream) -> Value {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0u8; 8192];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(
            count, 0,
            "provider connection closed before the request body"
        );
        bytes.extend_from_slice(&chunk[..count]);
        let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|value| value.trim().parse().unwrap())
            .expect("provider request without content-length");
        if bytes.len() >= end + 4 + length {
            return serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
        }
    }
}

async fn provider_with_responses(
    app: &AppState,
    name: &str,
    supports_tools: bool,
    responses: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> Provider {
    provider_fixture(app, name, supports_tools, responses, false).await
}

async fn provider_fixture(
    app: &AppState,
    name: &str,
    supports_tools: bool,
    mut responses: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    empty_first_reply: bool,
) -> Provider {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, requests) = tokio::sync::mpsc::unbounded_channel();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    let server = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let attempt = counted.fetch_add(1, Ordering::SeqCst);
            let _ = sender.send(request_body(&mut socket).await);
            if let Some(responses) = &mut responses {
                let Some(response) = responses.recv().await else { return };
                let _ = socket.write_all(response.as_bytes()).await;
                continue;
            }
            let body = if empty_first_reply && attempt == 0 {
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},",
                    "\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )
            } else {
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},",
                    "\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    }));
    let model_id = format!("preamble-fixture/{name}");
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        model_id.clone(),
        Arc::new(crate::caps::ChatModelRecord {
            base: BaseModelRecord {
                id: model_id.clone(),
                name: name.into(),
                endpoint: format!("http://{address}/v1/chat/completions"),
                wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                tokenizer: "fake".into(),
                n_ctx: 32768,
                enabled: true,
                ..Default::default()
            },
            supports_tools,
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = model_id.clone();
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
    )
    .await;
    Provider {
        model_id,
        requests,
        connections,
        _server: server,
    }
}

fn project(temp: &tempfile::TempDir, name: &str) -> PathBuf {
    let root = temp.path().canonicalize().unwrap().join(name);
    std::fs::create_dir_all(&root).unwrap();
    root
}

async fn fixture() -> (tempfile::TempDir, AppState, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let workspace = project(&temp, "workspace");
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
    *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    (temp, AppState::from_gcx(gcx).await, workspace)
}

/// A project mode whose whole prompt is `prompt`, offering `cat` and `tree` under `rules`.
fn write_mode(root: &Path, id: &str, prompt: &str, rules: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(".refact/modes");
    std::fs::create_dir_all(&dir).unwrap();
    let mut yaml = format!(
        "schema_version: 1\nid: {id}\ntitle: {id}\nprompt: {prompt:?}\ntools: [cat, tree]\n"
    );
    if !rules.is_empty() {
        yaml.push_str("tool_confirm:\n  rules:\n");
        for (tool, action) in rules {
            yaml.push_str(&format!("    - match: {tool}\n      action: {action}\n"));
        }
    }
    let path = dir.join(format!("{id}.yaml"));
    std::fs::write(&path, yaml).unwrap();
    path
}

/// Commits the modes of the current workspace as the fresh-chat publication.
async fn publish(app: &AppState) {
    let folders = app.gcx.documents_state.workspace_folders.lock().unwrap().clone();
    for folder in folders {
        commit_registry(app, &folder).await;
    }
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
}

/// Fixture setup for tests of already-committed policy, not part of Send.
async fn commit_registry(app: &AppState, root: &Path) {
    crate::yaml_configs::customization_registry::get_project_registry_for_root(
        app.gcx.clone(),
        Some(root.to_path_buf()),
        false,
    )
    .await
    .unwrap();
    let scope = crate::yaml_configs::mode_scope::ModeScope::Project(root.to_path_buf());
    assert!(
        crate::yaml_configs::mode_scope::committed_registry(&app.gcx, &scope)
            .await
            .is_some()
    );
}

fn new_session(
    id: &str,
    mode: &str,
    model: &str,
    include_project_info: bool,
    root: Option<&Path>,
) -> ChatSession {
    let mut session = ChatSession::new(id.into());
    session.thread.mode = mode.into();
    session.thread.model = model.into();
    session.thread.include_project_info = include_project_info;
    session.thread.auto_enrichment_enabled = Some(false);
    session.work_project_root = root.map(Path::to_path_buf);
    session
}

async fn register(app: &AppState, session: ChatSession) -> Arc<AMutex<ChatSession>> {
    let id = session.chat_id.clone();
    let session = Arc::new(AMutex::new(session));
    app.chat.sessions.write().await.insert(id, session.clone());
    session
}

async fn command(app: &AppState, chat_id: &str, body: Value) -> axum::http::StatusCode {
    let response = crate::chat::handle_v1_chat_command(
        axum::extract::State(app.clone()),
        axum::extract::Path(chat_id.to_owned()),
        body.to_string().into(),
    )
    .await
    .unwrap();
    let status = response.status();
    if !status.is_success() {
        let reason = hyper::body::to_bytes(response.into_body()).await.unwrap();
        eprintln!("{chat_id}: {status}: {}", String::from_utf8_lossy(&reason));
    }
    status
}

/// Sends the prompt "hello" through the chat's queue: the Send is admitted with pinned
/// settings and runs in the queue processor.
async fn queued_send(app: &AppState, session: &Arc<AMutex<ChatSession>>, request_id: &str) {
    let chat_id = session.lock().await.chat_id.clone();
    let body = json!({"type": "user_message", "client_request_id": request_id, "content": "hello"});
    assert_eq!(
        command(app, &chat_id, body).await,
        axum::http::StatusCode::ACCEPTED
    );
}

/// Waits until the chat's running turn ended, however it ended.
async fn wait_for_turn_end(session: &Arc<AMutex<ChatSession>>) {
    tokio::time::timeout(TIMEOUT, async {
        while matches!(
            session.lock().await.runtime.state,
            SessionState::Generating | SessionState::ExecutingTools
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn never ended");
}

#[tokio::test]
async fn r11_send_retains_committed_mode_for_nested_python_status() {
    let (_temp, mut app, root) = fixture().await;
    // The unit-test executable cannot run the engine's --python-worker entry point.
    app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    let mode = write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    let yaml = std::fs::read_to_string(&mode).unwrap();
    std::fs::write(&mode, yaml.replace("tools: [cat, tree]", "tools: [python]")).unwrap();
    // A valid legacy project opt-out cannot suppress a live canonical Python call.
    std::fs::write(root.join(".refact/coordination.yaml"), "python_tool_enabled: false\n").unwrap();
    publish(&app).await;
    commit_registry(&app, &root).await;
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "r11-real-python-send", true, Some(responses)).await;
    let session = register(&app, new_session("r11-real-python-send", GOVERNED_MODE, &provider.model_id, false, Some(&root))).await;
    let sse = |delta: Value, finish: &str| {
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        let body = format!("data: {choice}\n\ndata: [DONE]\n\n");
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    };
    queued_send(&app, &session, "r11-python-send").await;
    let first = provider.next_request("the admitted Python turn").await;
    assert_eq!(first["tools"], json!(crate::tools::tools_list::provider_tool_specs(true)));
    let arguments = json!({"code":"s = await engine('session.status')\nassert s['data']['status'] == 'running'\nprint('r11-mode-policy-ok')"}).to_string();
    respond.send(sse(json!({"tool_calls":[{"index":0,"id":"call-r11-python","type":"function","function":{"name":"python","arguments":arguments}}]}), "tool_calls")).unwrap();
    let second = provider.next_request("the Python result under the admitted scope").await;
    let result = second["messages"].as_array().unwrap().iter().find(|message| message["role"] == "tool" && message["tool_call_id"] == "call-r11-python").expect("same assistant tool call result");
    assert!(result["content"].to_string().contains("r11-mode-policy-ok"), "{result}");
    respond.send(sse(json!({"content":"done"}), "stop")).unwrap();
    wait_for_turn_end(&session).await;
}
