//! The loopback provider and project fixture of `chat::generation`'s preamble tests
//! (`preamble_install_tests.rs`), shared with the crates above whose tests need the same setup.
//! `fixture` builds core's test context: a test that runs Python installs its runtime first.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AMutex;
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::caps::BaseModelRecord;
use crate::chat::types::{ChatSession, SessionState};

pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
pub const GOVERNED_MODE: &str = "governed_fixture";
pub const GOVERNING_PROMPT: &str = "GOVERNING-PROMPT-6d1f follow the project rules";

pub struct Provider {
    pub model_id: String,
    pub requests: tokio::sync::mpsc::UnboundedReceiver<Value>,
    pub connections: Arc<AtomicUsize>,
    _server: AbortOnDropHandle<()>,
}

impl Provider {
    pub async fn next_request(&mut self, waiting_for: &str) -> Value {
        tokio::time::timeout(TIMEOUT, self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("no provider request for the {waiting_for}"))
            .expect("fixture provider stopped")
    }
}

pub async fn request_body(socket: &mut tokio::net::TcpStream) -> Value {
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

pub async fn provider_with_responses(
    app: &AppState,
    name: &str,
    supports_tools: bool,
    responses: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> Provider {
    provider_fixture(app, name, supports_tools, responses, false).await
}

pub async fn provider_fixture(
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
                let Some(response) = responses.recv().await else {
                    return;
                };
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

pub fn project(temp: &tempfile::TempDir, name: &str) -> PathBuf {
    let root = dunce::canonicalize(temp.path()).unwrap().join(name);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// One open workspace folder, `workspace`, which is also the published fresh-chat scope.
pub async fn fixture() -> (tempfile::TempDir, AppState, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let workspace = project(&temp, "workspace");
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
    *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    (temp, AppState::from_gcx(gcx).await, workspace)
}

/// A project mode whose whole prompt is `prompt`, offering `cat` and `tree` under `rules`.
pub fn write_mode(root: &Path, id: &str, prompt: &str, rules: &[(&str, &str)]) -> PathBuf {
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
pub async fn publish(app: &AppState) {
    let folders = app
        .gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    for folder in folders {
        commit_registry(app, &folder).await;
    }
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
}

/// Fixture setup for tests of already-committed policy, not part of Send.
pub async fn commit_registry(app: &AppState, root: &Path) {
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

pub fn new_session(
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

pub async fn register(app: &AppState, session: ChatSession) -> Arc<AMutex<ChatSession>> {
    let id = session.chat_id.clone();
    let session = Arc::new(AMutex::new(session));
    app.chat.sessions.write().await.insert(id, session.clone());
    session
}

pub async fn command(app: &AppState, chat_id: &str, body: Value) -> axum::http::StatusCode {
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
pub async fn queued_send(app: &AppState, session: &Arc<AMutex<ChatSession>>, request_id: &str) {
    let chat_id = session.lock().await.chat_id.clone();
    let body = json!({"type": "user_message", "client_request_id": request_id, "content": "hello"});
    assert_eq!(
        command(app, &chat_id, body).await,
        axum::http::StatusCode::ACCEPTED
    );
}

/// Waits until the chat's running turn ended, however it ended.
pub async fn wait_for_turn_end(session: &Arc<AMutex<ChatSession>>) {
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
