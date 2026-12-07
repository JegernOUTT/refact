//! Governing instructions on the turn preparation path. A turn's instructions are built from
//! its pinned settings in the chat's trusted scope: concurrent edits, unrelated publications and
//! background freshness work never strip or replace them, a removed mode refuses the turn, and
//! committed definitions govern until a republish replaces them.
use super::*;
use crate::call_validation::{ChatContent, ChatToolCall, ChatToolFunction};
use crate::knowledge_index::KnowledgeCard;
use crate::yaml_configs::customization_registry::{
    invalidate_all_registry_caches, invalidate_customization_caches,
};
use futures::FutureExt;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::task::AbortOnDropHandle;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const GOVERNED_MODE: &str = "governed_fixture";
const GOVERNING_PROMPT: &str = "GOVERNING-PROMPT-6d1f follow the project rules";
const OTHER_MODE: &str = "other_fixture";
const OTHER_PROMPT: &str = "OTHER-PROMPT-91c4 a different mode's rules";
const FOREIGN_PROMPT: &str = "FOREIGN-PROMPT-27aa another project's rules";
const PROJECT_INSTRUCTION: &str = "PROJECT-INSTRUCTION-b37c run the checks before reporting";
const PROJECT_MEMORY: &str = "PROJECT-MEMORY-41c2 prefer small focused commits";
const VANISHING_MODE: &str = "vanishing_fixture";

use super::preamble_hooks::{Hook, Installed, Point};

#[path = "preamble_governance_tests.rs"]
mod governance;

#[path = "preamble_contract_wire_tests.rs"]
mod contract_wire;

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

/// A loopback provider that records every request and answers it with "done".
async fn provider(app: &AppState, name: &str) -> Provider {
    provider_with(app, name, false).await
}

/// `provider`, whose model is offered the chat's tools when `supports_tools`.
async fn provider_with(app: &AppState, name: &str, supports_tools: bool) -> Provider {
    provider_with_responses(app, name, supports_tools, None).await
}

async fn provider_with_responses(
    app: &AppState,
    name: &str,
    supports_tools: bool,
    responses: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> Provider {
    provider_fixture(app, name, supports_tools, responses, false).await
}

async fn provider_with_empty_first_reply(
    app: &AppState,
    name: &str,
    supports_tools: bool,
    empty_first_reply: bool,
) -> Provider {
    provider_fixture(app, name, supports_tools, None, empty_first_reply).await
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

/// One open workspace folder, `workspace`, which is also the published fresh-chat scope.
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

/// Removes a mode file and republishes without it.
async fn remove_mode(app: &AppState, path: &Path) {
    std::fs::remove_file(path).unwrap();
    invalidate_all_registry_caches(app.gcx.clone()).await;
    publish(app).await;
}

async fn seed_project_memory(app: &AppState, workspace: &Path) {
    let path = workspace.join(".refact/knowledge/fixture-lesson.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, PROJECT_MEMORY).unwrap();
    app.gcx.knowledge_index.lock().await.add_card_with_content(
        KnowledgeCard {
            id: "fixture-lesson".into(),
            title: "Fixture lesson".into(),
            summary: None,
            description: None,
            tags: vec!["lesson".into()],
            filenames: Vec::new(),
            entities: Vec::new(),
            related_files: Vec::new(),
            related_entities: Vec::new(),
            kind: None,
            created: Some("2026-01-01".into()),
            created_at: None,
            updated: None,
            file_path: path,
        },
        Some(PROJECT_MEMORY),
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

/// A chat in `root` whose prompt "hello" is appended without a pinned Send.
async fn chat(
    app: &AppState,
    id: &str,
    mode: &str,
    model: &str,
    include_project_info: bool,
    root: Option<&Path>,
) -> Arc<AMutex<ChatSession>> {
    let mut session = new_session(id, mode, model, include_project_info, root);
    session.add_message(ChatMessage::new("user".into(), "hello".into()));
    register(app, session).await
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

/// Runs `hook` at every installation point of this chat's turns, in whichever task prepares them.
async fn hook_installation(
    session: &Arc<AMutex<ChatSession>>,
    point: Point,
    hook: Hook,
) -> Installed {
    super::preamble_hooks::set(&session.lock().await.chat_id, point, hook)
}

/// A real ordinary-settings edit through the chat command API.
async fn edit(app: &AppState, session: &Arc<AMutex<ChatSession>>, request_id: &str, patch: Value) {
    let (chat_id, revision) = {
        let live = session.lock().await;
        (live.chat_id.clone(), live.settings_revision())
    };
    let body = json!({
        "type": "set_params_versioned", "client_request_id": request_id,
        "mutation": {"expected_revision": revision, "mutation_id": uuid::Uuid::new_v4(), "patch": patch},
    });
    assert_eq!(
        command(app, &chat_id, body).await,
        axum::http::StatusCode::OK,
        "the edit {request_id} was refused"
    );
}

/// A hook run, with its 1-based call number, at every installation point of a turn.
fn at_installation<F>(each: F) -> (Hook, Arc<AtomicUsize>)
where
    F: Fn(usize) -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static,
{
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let hook: Hook = Arc::new(move || each(counted.fetch_add(1, Ordering::SeqCst) + 1));
    (hook, calls)
}

/// Every installation point of the turn edits the chat's ordinary settings with `patch(call)`.
fn editing(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    patch: impl Fn(usize) -> Option<Value> + Send + Sync + 'static,
) -> (Hook, Arc<AtomicUsize>) {
    let (app, session, patch) = (app.clone(), session.clone(), Arc::new(patch));
    at_installation(move |call| {
        let (app, session, patch) = (app.clone(), session.clone(), patch.clone());
        async move {
            if let Some(patch) = (*patch)(call) {
                edit(&app, &session, &format!("installation-edit-{call}"), patch).await;
            }
        }
        .boxed()
    })
}

/// The queued Send path after the prompt is appended: preparation, then generation.
fn send(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
) -> futures::future::BoxFuture<'static, ()> {
    let (app, session) = (app.clone(), session.clone());
    Box::pin(async move {
        let enrichment = prepare_session_preamble_and_knowledge(app.clone(), session.clone()).await;
        start_generation_with_enrichment(app, session, enrichment).await;
    })
}

async fn spawn_turn(app: &AppState, session: &Arc<AMutex<ChatSession>>) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(send(app, session)))
}

async fn finish(turn: AbortOnDropHandle<()>) {
    tokio::time::timeout(TIMEOUT, turn)
        .await
        .expect("turn did not finish")
        .unwrap();
}

fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The provider request's messages as (role, text).
fn transcript(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .expect("provider request without messages")
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                text(&message["content"]),
            )
        })
        .collect()
}

fn governing_system_prompt(request: &Value) -> String {
    let first = &request["messages"][0];
    assert_eq!(
        first["role"], "system",
        "the provider request carries no governing system prompt: {request}"
    );
    text(&first["content"])
}

fn assert_base_system_prompt(request: &Value) {
    assert_eq!(governing_system_prompt(request), crate::chat::prompts::BASE_SYSTEM_PROMPT);
    assert_eq!(transcript(request).iter().filter(|(role, _)| role == "system").count(), 1, "{request}");
}

fn wire_context(request: &Value, context_role: &str) -> String {
    transcript(request)
        .into_iter()
        .filter_map(|(role, text)| (role == context_role).then_some(text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_runtime_instruction(request: &Value, governing: &str) {
    assert_base_system_prompt(request);
    assert!(wire_context(request, "user").contains(governing), "{request}");
}

fn available_names(request: &Value) -> HashSet<String> {
    assert_base_system_prompt(request);
    let context = wire_context(request, "user");
    context.lines().find_map(|line| line.strip_prefix("Available tools: "))
        .and_then(|line| line.strip_suffix('.'))
        .unwrap_or_else(|| panic!("missing named tool availability in {request}"))
        .split(", ").map(str::to_owned).collect()
}

fn without_availability(request: &Value) -> Vec<(String, String)> {
    transcript(request).into_iter().filter(|(role, text)| {
        !(role == "user" && text.starts_with("## Tool availability\n"))
    }).collect()
}

/// The stable head is followed by the pinned mode context and the original user message.
fn assert_governed_prompt_only(request: &Value, governing: &str) {
    assert_base_system_prompt(request);
    let messages = without_availability(request);
    let roles = messages.iter().map(|(role, _)| role.as_str()).collect::<Vec<_>>();
    assert_eq!(roles, ["system", "user", "user"], "{request}");
    assert!(messages[1].1.contains(governing), "{request}");
    assert_eq!(messages[2].1, "hello", "{request}");
}

fn assert_mode_unavailable(reason: &str, mode: &str) {
    assert!(
        reason.contains(&format!("Mode '{mode}' is unavailable"))
            && reason.contains("Choose another mode"),
        "missing the specific removed-mode reason: {reason:?}"
    );
}

/// The turn was refused before any provider request, with the removed-mode reason.
async fn assert_refused_without_request(
    provider: &Provider,
    session: &Arc<AMutex<ChatSession>>,
    _mode: &str,
) {
    assert_eq!(
        provider.connections.load(Ordering::SeqCst),
        0,
        "a turn reached the provider without its mode's governing prompt"
    );
    let session = session.lock().await;
    assert_eq!(session.runtime.state, SessionState::Idle);
    assert!(session.runtime.error.is_none());
    assert!(session.runtime.pause_reasons.is_empty());
    assert!(session
        .messages
        .iter()
        .all(|message| message.role != "system"));
    let user = session.messages.iter().find(|m| m.role == "user").expect("retained user message");
    let notice = session.messages.last().expect("recovery notice");
    assert_eq!(notice.role, "event");
    assert_eq!(notice.extra["event"]["subkind"], "system_notice");
    let payload = &notice.extra["event"]["payload"];
    assert_eq!(payload["code"], "mode_unavailable");
    assert_eq!(payload["delivery_state"], "known_unsent");
    assert_eq!(payload["affected_action"]["user_message_id"], user.message_id);
    assert!(payload["recovery_instructions"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(payload["safe_retry_conditions"].as_str().is_some_and(|s| !s.is_empty()));
}

fn tool_call(name: &str, arguments: Value) -> ChatToolCall {
    ChatToolCall {
        id: format!("call-{name}"),
        function: ChatToolFunction {
            name: name.into(),
            arguments: arguments.to_string(),
        },
        index: None,
        tool_type: "function".into(),
        extra_content: None,
        started_at_ms: None,
        completed_at_ms: None,
    }
}

/// Native confirmation of `cat` and `tree` calls in `session`'s chat and mode.
async fn confirm(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    model: &str,
) -> (Vec<PauseReason>, Vec<PauseReason>) {
    let thread = session.lock().await.thread.clone();
    let catalog = app
        .tool_registry
        .acquire_tool_catalog_with_intent(
            &thread.mode,
            Some(model),
            None,
            refact_runtime_api::ToolCatalogIntent::Policy,
        )
        .await;
    let calls = [
        tool_call("cat", json!({"paths": "notes.txt"})),
        tool_call("tree", json!({})),
    ];
    tokio::time::timeout(
        TIMEOUT,
        crate::chat::tools::check_tools_confirmation(
            app.clone(),
            &calls,
            &[],
            &thread,
            Some(&catalog),
            &thread.mode,
            Some(model),
            &[],
            "test",
        ),
    )
    .await
    .expect("tool confirmation waited")
}

fn tool_names(reasons: &[PauseReason]) -> Vec<&str> {
    reasons
        .iter()
        .map(|reason| reason.tool_name.as_str())
        .collect()
}

// ---- P1: a turn's governing prompt follows its pinned settings ----

#[tokio::test]
async fn unknown_delivery_continues_with_a_distinct_tool_free_reply() {
    check_reconciliation_wire(false).await;
}

#[tokio::test]
async fn companion_reconciliation_does_not_resend_source_context() {
    check_reconciliation_wire(true).await;
}

async fn check_reconciliation_wire(companion: bool) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let (responses, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "reconciliation", true, Some(rx)).await;
    let session = if companion {
        let source = chat(&app, "reconciliation-source", GOVERNED_MODE, &provider.model_id, false, Some(&workspace)).await;
        source.lock().await.add_message(ChatMessage::new("assistant".into(), "PRIVATE-SOURCE-EXCERPT".into()));
        let id = crate::buddy::companion::get_or_create(app.clone(), "reconciliation-source").await.unwrap().chat_id;
        let session = crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, &id).await.unwrap();
        let mut live = session.lock().await;
        live.thread.model = provider.model_id.clone();
        live.add_message(ChatMessage::new("user".into(), "hello".into()));
        drop(live);
        session
    } else {
        chat(&app, "reconciliation", GOVERNED_MODE, &provider.model_id, false, Some(&workspace)).await
    };
    {
        let caps = instant_settings::published_caps(&app.gcx).await.unwrap();
        let mut live = session.lock().await;
        let mut pin = instant_settings::SendPin::admit(&live, "reconciliation-send", [0; 32]);
        pin.refresh_before_preparation(&live, Ok(caps));
        assert_eq!(pin.settings.model_id, live.thread.model);
        live.attach_send_dispatch(pin);
    }
    let reply = |body: &str| format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let turn = spawn_turn(&app, &session).await;
    let original = provider.next_request("original reply").await;
    assert!(transcript(&original).iter().any(|(role, text)| role == "user" && text == "hello"));
    if companion {
        assert!(original.to_string().contains("PRIVATE-SOURCE-EXCERPT"), "{original}");
    }
    crate::python_tool::workspace::arm_save_fault(&workspace, "ready_timeout");
    responses.send(reply("data: {\"choices\":[]}\n\n")).unwrap();
    let follow_up = provider.next_request("independent reconciliation reply").await;
    let wire = follow_up.to_string();
    assert!(!wire.contains("hello"), "reconciliation replayed the original prompt");
    assert!(!wire.contains("PRIVATE-SOURCE-EXCERPT"), "{follow_up}");
    let turns = transcript(&follow_up);
    assert_eq!(turns.len(), 2, "the recovery reply must carry only governing instructions and the notice");
    assert_eq!(turns[0].0, "system");
    assert!(turns[1].1.contains("Do not replay the interrupted action"));
    assert!(follow_up.get("tools").is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)));
    assert!(follow_up.get("previous_response_id").is_none());
    responses.send(reply(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Check existing results first.\",",
        "\"tool_calls\":[{\"index\":0,\"id\":\"unexpected-call\",\"type\":\"function\",\"function\":{\"name\":\"cat\",\"arguments\":\"{}\"}}]},",
        "\"finish_reason\":\"tool_calls\"}]}\n\n", "data: [DONE]\n\n",
    ))).unwrap();
    finish(turn).await;
    let live = session.lock().await;
    assert_eq!(provider.connections.load(Ordering::SeqCst), 2);
    assert!(live.runtime.error.is_none());
    assert!(!live.runtime.paused);
    assert_eq!(live.messages.iter().filter(|message| message.extra.get("event")
        .is_some_and(|event| event["payload"]["code"] == "delivery_unknown")).count(), 1);
    let answer = live.messages.iter().find(|message| message.content.content_text_only() == "Check existing results first.").unwrap();
    assert!(answer.tool_calls.is_none());
    assert!(!answer.extra.contains_key(AVAILABILITY_SIGNATURE));
    assert!(crate::python_tool::workspace::interrupted(&workspace, "ready_timeout"));
    assert!(!live.messages.iter().any(|message| message.role == "tool"));
}

#[tokio::test]
async fn reconciliation_preflight_refusal_keeps_original_delivery_unknown() {
    let (_temp, app, workspace) = fixture().await;
    let mut live = new_session("reconcile-refusal", "ask", "test/model", false, Some(&workspace));
    live.add_message(ChatMessage::new("user".into(), "original action".into()));
    let notice = live.finish_recoverable_reply(RecoveryCode::DeliveryUnknown, DeliveryState::PossiblyDelivered, "Unknown delivery").unwrap();
    DELIVERY_RECONCILIATION_NOTICE.scope(Some(notice.clone()), async {
        finish_preamble_recovery(&mut live, PREAMBLE_SCOPE_CHANGED.into());
    }).await;
    let status = live.recovery_status(&app.gcx);
    assert_eq!(status.notice_id, Some(notice));
    assert_eq!(status.delivery_state, DeliveryState::PossiblyDelivered);
    assert!(!status.safe_retry);
}

#[tokio::test]
async fn fresh_first_reply_waits_for_model_publication_and_preserves_history() {
    for edit_while_waiting in [false, true] {
        let (_temp, app, workspace) = fixture().await;
        write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
        publish(&app).await;
        let mut provider = provider(&app, "startup-publication").await;
        let mut candidate = new_session(
            "startup-publication", GOVERNED_MODE, &provider.model_id, false, Some(&workspace),
        );
        candidate.fresh_client_chat = true;
        let session = register(&app, candidate).await;
        let mut events = session.lock().await.subscribe();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (hook, _) = at_installation({
            let (entered, release) = (entered.clone(), release.clone());
            move |call| {
                let (entered, release) = (entered.clone(), release.clone());
                async move {
                    if call == 1 {
                        entered.notify_one();
                        release.notified().await;
                    }
                }.boxed()
            }
        });
        let _hook = hook_installation(&session, Point::BeforeInstall, hook).await;
        queued_send(&app, &session, "startup-send").await;
        tokio::time::timeout(TIMEOUT, entered.notified()).await.unwrap();
        let publication = app.gcx.hold_chat_caps_publication();
        release.notify_one();
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let event: Value = serde_json::from_str(&events.recv().await.unwrap()).unwrap();
                if event["type"] == "turn_progress_updated"
                    && event["turn_progress"]["stage"] == "waiting_for_startup_model"
                {
                    assert_eq!(event["turn_progress"]["turn_id"], 1);
                    break;
                }
            }
        }).await.expect("the first reply must surface its wait");
        assert_eq!(provider.connections.load(Ordering::SeqCst), 0);
        let user_id = {
            let mut live = session.lock().await;
            let mut messages = live.messages.clone();
            let user = messages.iter_mut().find(|message| message.role == "user").unwrap();
            let id = user.message_id.clone();
            if edit_while_waiting {
                user.content = ChatContent::SimpleText("changed while waiting".into());
                live.replace_messages(messages);
            }
            id
        };
        drop(publication);
        if edit_while_waiting {
            tokio::time::timeout(TIMEOUT, async {
                loop {
                    if session.lock().await.messages.iter().any(|message| {
                        message.extra.get("event").is_some_and(|event| {
                            event["source"] == "chat.recovery"
                                && event["payload"]["code"] == "authority_changed"
                                && event["payload"]["delivery_state"] == "known_unsent"
                        })
                    }) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }).await.expect("a real edit must refuse the original reply");
            assert_eq!(provider.connections.load(Ordering::SeqCst), 0);
        } else {
            let request = provider.next_request("original first reply after model setup").await;
            assert_governed_prompt_only(&request, GOVERNING_PROMPT);
        }
        let live = session.lock().await;
        let users: Vec<_> = live.messages.iter().filter(|message| message.role == "user").collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].message_id, user_id);
    }
}

#[tokio::test]
async fn ordinary_edits_during_preparation_keep_the_pinned_governing_prompt() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "edited-turn").await;
    let session = register(
        &app,
        new_session(
            "edited-turn",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        ),
    )
    .await;
    let (hook, calls) = editing(&app, &session, |call| {
        Some(json!({"temperature": 0.1 * call as f64}))
    });
    let _hook = hook_installation(&session, Point::BeforeInstall, hook).await;
    queued_send(&app, &session, "send-edited-turn").await;
    let request = provider
        .next_request("a turn edited at each installation point")
        .await;
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "no installation point ran"
    );
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(
        session.lock().await.thread.temperature.is_some(),
        "the edits never applied"
    );
}

#[tokio::test]
async fn admitted_mode_survives_removal_and_concurrent_edit_but_next_send_refuses() {
    let (_temp, app, workspace) = fixture().await;
    let mode_file = write_mode(&workspace, VANISHING_MODE, "VANISHING-PROMPT-3a9e", &[]);
    publish(&app).await;
    let mut provider = provider(&app, "removed-edited").await;
    let session = register(
        &app,
        new_session(
            "removed-edited",
            VANISHING_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        ),
    )
    .await;
    // Hold the processor so HTTP admits and pins the Send before policy removal.
    let running = session.lock().await.queue_processor_running.clone();
    running.store(true, Ordering::SeqCst);
    queued_send(&app, &session, "send-before-removal").await;
    assert!(session.lock().await.has_queued_settings_pin("send-before-removal"));
    remove_mode(&app, &mode_file).await;
    let (hook, calls) = editing(&app, &session, |call| {
        Some(json!({"temperature": 0.1 * call as f64}))
    });
    let _hook = hook_installation(&session, Point::BeforeInstall, hook).await;
    let queue = AbortOnDropHandle::new(tokio::spawn(crate::chat::process_command_queue(
        app.clone(), session.clone(), running,
    )));
    let request = provider.next_request("the Send admitted before mode removal").await;
    assert_governed_prompt_only(&request, "VANISHING-PROMPT-3a9e");
    assert!(calls.load(Ordering::SeqCst) >= 1, "no installation point ran");
    assert!(session.lock().await.thread.temperature.is_some(), "the edit never applied");
    let status = command(&app, "removed-edited", json!({
        "type": "user_message", "client_request_id": "send-after-removal", "content": "not admitted",
    })).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert!(!session.lock().await.has_queued_settings_pin("send-after-removal"));
    assert_eq!(provider.connections.load(Ordering::SeqCst), 1);
    drop(queue);
}

async fn wait_for_recovery(session: &Arc<AMutex<ChatSession>>, code: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(event) = session.lock().await.messages.iter().find_map(|m| {
                m.extra.get("event").filter(|e| e["source"] == "chat.recovery").cloned()
            }) {
                assert_eq!(event["payload"]["code"], code, "{event}");
                assert_eq!(event["payload"]["delivery_state"], "known_unsent", "{event}");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("no reply recovery notice");
}

#[tokio::test]
async fn mode_change_after_the_pin_never_installs_another_modes_prompt() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    write_mode(&workspace, OTHER_MODE, OTHER_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "mode-change").await;
    let session = register(
        &app,
        new_session(
            "mode-change",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&workspace),
        ),
    )
    .await;
    let (hook, calls) = editing(&app, &session, |call| {
        (call == 1).then(|| json!({"mode": OTHER_MODE}))
    });
    let hook = hook_installation(&session, Point::BeforeInstall, hook).await;
    queued_send(&app, &session, "send-mode-change").await;
    wait_for_recovery(&session, "authority_changed").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the mode switch did not run");
    assert_eq!(provider.connections.load(Ordering::SeqCst), 0);
    {
        let live = session.lock().await;
        assert_eq!(live.thread.mode, OTHER_MODE);
        assert!(live.messages.iter().all(|m| m.role != "system"));
        assert!(live.messages.iter().any(|m| m.role == "user" && m.content.content_text_only() == "hello"));
    }
    drop(hook);

    queued_send(&app, &session, "send-after-mode-change").await;
    let request = provider.next_request("a fresh Send after the mode switch").await;
    assert_runtime_instruction(&request, OTHER_PROMPT);
    assert!(!request.to_string().contains(GOVERNING_PROMPT), "{request}");
}

// ---- Unrelated publications and freshness work never strip instructions ----

#[tokio::test]
async fn unrelated_generation_advance_keeps_governing_prompt_in_first_request() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "unrelated-generation").await;
    let session = chat(
        &app,
        "unrelated-generation",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let gcx = app.gcx.clone();
    let (hook, calls) = at_installation(move |_| {
        gcx.tool_catalog_generations.advance_mcp();
        async {}.boxed()
    });
    let _hook = hook_installation(&session, Point::BeforeInstall, hook).await;
    let turn = spawn_turn(&app, &session).await;
    let request = provider.next_request("governed turn").await;
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "the advance hook never ran"
    );
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    finish(turn).await;
}

#[tokio::test]
async fn worktree_publication_in_progress_keeps_governing_prompt_in_first_request() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "registry-publication").await;
    let session = chat(
        &app,
        "registry-publication",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;

    // Pin a registry reader, then queue a real registry publication behind it: until the
    // reader is released the publication owns the lock and no new reader can enter.
    let source = tempfile::tempdir().unwrap();
    let service = refact_worktrees::service::WorktreeService::new(
        app.gcx.cache_dir.clone(),
        source.path().to_path_buf(),
    )
    .unwrap();
    let registry = service.load_registry().await.unwrap();
    let revision = refact_worktrees::service::registry_revision(&app.gcx.cache_dir);
    let reader = revision
        .read_current()
        .await
        .expect("registry revision is current");
    let publication = AbortOnDropHandle::new(tokio::spawn(async move {
        service
            .compare_and_save_registry(&registry, &registry)
            .await
    }));
    let busy = || {
        refact_worktrees::service::registry_revision(&app.gcx.cache_dir)
            .try_read_current()
            .is_none()
    };
    tokio::time::timeout(TIMEOUT, async {
        while !busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the registry publication never took its lock");

    let turn = spawn_turn(&app, &session).await;
    let request = provider
        .next_request("governed turn during a registry publication")
        .await;
    assert!(
        busy(),
        "the registry publication finished before the request"
    );
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    drop(reader);
    tokio::time::timeout(TIMEOUT, publication)
        .await
        .expect("registry publication did not finish")
        .unwrap()
        .unwrap();
    finish(turn).await;
}

#[tokio::test]
async fn held_discovery_refresh_and_index_writer_serve_committed_instructions() {
    let (_temp, app, workspace) = fixture().await;
    std::fs::write(workspace.join("AGENTS.md"), PROJECT_INSTRUCTION).unwrap();
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    seed_project_memory(&app, &workspace).await;
    let mut provider = provider(&app, "held-refresh").await;

    let warm = chat(
        &app,
        "committed-instructions",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    let payload = provider
        .next_request("turn that commits the bundle")
        .await
        .to_string();
    assert!(payload.contains(PROJECT_INSTRUCTION), "{payload}");
    assert!(payload.contains(PROJECT_MEMORY), "{payload}");
    finish(turn).await;

    let gate = app.gcx.preamble_cache.hold_collections();
    app.gcx.preamble_cache.invalidate_files();
    let writer = app.gcx.knowledge_index.lock().await;
    let held = chat(
        &app,
        "held-instructions",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &held).await;
    let request = provider
        .next_request("first send while replacement discovery and an index writer are held")
        .await;
    let payload = request.to_string();
    assert_runtime_instruction(&request, GOVERNING_PROMPT);
    assert!(
        payload.contains(PROJECT_INSTRUCTION),
        "committed instruction missing: {payload}"
    );
    assert!(
        payload.contains(PROJECT_MEMORY),
        "committed memory missing: {payload}"
    );
    tokio::time::timeout(TIMEOUT, gate.entered())
        .await
        .expect("the replacement discovery was never started");
    drop(writer);
    gate.release();
    app.gcx.preamble_cache.settle().await;
    finish(turn).await;
}

#[tokio::test]
async fn first_activation_of_each_scope_builds_its_own_instructions() {
    let (temp, app, workspace) = fixture().await;
    std::fs::write(workspace.join("AGENTS.md"), "SCOPE-A-INSTRUCTION-90be").unwrap();
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "cold-scope").await;

    let first = chat(
        &app,
        "scope-a",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &first).await;
    let payload = provider
        .next_request("first activation of scope A")
        .await
        .to_string();
    assert!(payload.contains("SCOPE-A-INSTRUCTION-90be"), "{payload}");
    finish(turn).await;

    let other = project(&temp, "other");
    std::fs::write(other.join("AGENTS.md"), "SCOPE-B-INSTRUCTION-90be").unwrap();
    write_mode(&other, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    commit_registry(&app, &other).await;
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![other.clone()];
    let second = chat(
        &app,
        "scope-b",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&other),
    )
    .await;
    let turn = spawn_turn(&app, &second).await;
    let payload = provider
        .next_request("first activation of scope B")
        .await
        .to_string();
    assert!(payload.contains("SCOPE-B-INSTRUCTION-90be"), "{payload}");
    assert!(
        !payload.contains("SCOPE-A-INSTRUCTION-90be"),
        "a cold scope was served another scope's instructions: {payload}"
    );
    finish(turn).await;
}

// ---- A removed mode refuses instead of running ungoverned ----

#[tokio::test]
async fn removed_mode_refuses_turn_before_any_provider_request() {
    let (_temp, app, workspace) = fixture().await;
    let mode_file = write_mode(
        &workspace,
        VANISHING_MODE,
        "VANISHING-PROMPT-3a9e",
        &[("cat", "ask")],
    );
    publish(&app).await;
    let provider = provider(&app, "removed-mode").await;
    let session = chat(
        &app,
        "removed-mode",
        VANISHING_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    remove_mode(&app, &mode_file).await;
    finish(spawn_turn(&app, &session).await).await;
    assert_refused_without_request(&provider, &session, VANISHING_MODE).await;
}

#[tokio::test]
async fn removed_mode_refuses_tool_step_instead_of_applying_empty_rules() {
    let (_temp, app, workspace) = fixture().await;
    let mode_file = write_mode(
        &workspace,
        VANISHING_MODE,
        "VANISHING-PROMPT-3a9e",
        &[("cat", "ask")],
    );
    publish(&app).await;
    std::fs::write(workspace.join("notes.txt"), "TOOL-OUTPUT-SENTINEL-77aa").unwrap();
    let call = tool_call("cat", json!({"paths": workspace.join("notes.txt")}));
    let mut session = new_session(
        "removed-mode-tool",
        VANISHING_MODE,
        "",
        false,
        Some(&workspace),
    );
    session.add_message(ChatMessage::new(
        "system".into(),
        "VANISHING-PROMPT-3a9e".into(),
    ));
    session.add_message(ChatMessage::new("user".into(), "read the notes".into()));
    let mut assistant = ChatMessage::new("assistant".into(), String::new());
    assistant.tool_calls = Some(vec![call.clone()]);
    session.add_message(assistant);
    let session = register(&app, session).await;
    let thread = session.lock().await.thread.clone();
    let check = || {
        crate::chat::tools::check_tools_confirmation(
            app.clone(),
            std::slice::from_ref(&call),
            &[],
            &thread,
            None,
            VANISHING_MODE,
            None,
            &[],
            "test",
        )
    };
    let (asks, denials) = check().await;
    assert_eq!(
        tool_names(&asks),
        ["cat"],
        "the mode's own rule should ask: {asks:?} {denials:?}"
    );

    remove_mode(&app, &mode_file).await;
    let (asks, denials) = check().await;
    assert!(asks.is_empty(), "confirmed under empty rules: {asks:?}");
    assert_eq!(denials.len(), 1, "{denials:?}");
    assert_eq!(denials[0].reason_type, "denial");
    assert_mode_unavailable(&denials[0].rule, VANISHING_MODE);

    let _outcome = tokio::time::timeout(
        TIMEOUT,
        crate::chat::tools::process_tool_calls_once(
            app.clone(),
            session.clone(),
            VANISHING_MODE,
            None,
        ),
    )
    .await
    .expect("the refused tool step did not finish");
    let session = session.lock().await;
    let result = session
        .messages
        .iter()
        .find(|message| message.role == "tool" && message.tool_call_id == "call-cat")
        .expect("the tool step recorded no result");
    let text = result.content.content_text_only();
    // The host policy check above still refuses the removed mode; provider-origin `cat`
    // is now rejected even earlier because it is not in the native declaration set.
    assert_eq!(result.extra["error_kind"], "tool_does_not_exist");
    assert!(text.contains("Tool `cat` does not exist as a direct tool"), "{text}");
    assert!(
        !text.contains("TOOL-OUTPUT-SENTINEL-77aa"),
        "the tool ran: {text}"
    );
    assert_eq!(result.tool_failed, Some(true));
}

// ---- P2: committed, scope-correct mode resolution ----

const COMMITTED_MODE: &str = "committed_fixture";
const COMMITTED_PROMPT: &str = "COMMITTED-MODE-PROMPT-5e21 answer within the committed rules";

async fn create_chat(app: &AppState, request_id: &str, model: &str) -> Arc<AMutex<ChatSession>> {
    use tower::ServiceExt;
    let body = json!({
        "client_request_id": request_id,
        "seed": {"model": model, "mode": COMMITTED_MODE,
                 "include_project_info": false, "auto_enrichment_enabled": false},
    });
    let request = axum::http::Request::post("/v1/chats")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = crate::http::routers::make_refact_http_server(app.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    app.chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap()
}

async fn send_command(app: &AppState, session: &Arc<AMutex<ChatSession>>, request_id: &str) {
    let chat_id = session.lock().await.chat_id.clone();
    let body = json!({"type": "user_message", "client_request_id": request_id, "content": "hello"});
    assert_eq!(
        command(app, &chat_id, body).await,
        axum::http::StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn committed_mode_governs_first_send_until_republished_without_it() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        COMMITTED_MODE,
        COMMITTED_PROMPT,
        &[("cat", "ask")],
    );
    let mut provider = provider(&app, "committed-mode").await;
    publish(&app).await;
    let before = create_chat(&app, "create-before-republish", &provider.model_id).await;
    let after = create_chat(&app, "create-for-send-after-republish", &provider.model_id).await;

    // The workspace modes move away and the registry invalidation is processed, while the
    // modes snapshot that admitted both chats is not republished yet.
    std::fs::rename(workspace.join(".refact"), workspace.join(".refact-moved")).unwrap();
    invalidate_all_registry_caches(app.gcx.clone()).await;

    send_command(&app, &before, "send-before-republish").await;
    let request = provider
        .next_request("send while the republish is pending")
        .await;
    assert_governed_prompt_only(&request, COMMITTED_PROMPT);
    let (asks, denials) = confirm(&app, &before, &provider.model_id).await;
    assert_eq!(
        tool_names(&asks),
        ["cat"],
        "the committed rule must ask: {asks:?} {denials:?}"
    );
    assert!(
        denials.is_empty(),
        "the committed mode must govern tool steps: {denials:?}"
    );

    publish(&app).await;
    // The never-sent chat still has its creation pin. The republish applies to subsequent
    // Sends, not the first Send already authorized by that pin.
    send_command(&app, &after, "first-send-after-republish").await;
    let request = provider.next_request("first Send with its creation policy").await;
    assert_governed_prompt_only(&request, COMMITTED_PROMPT);
    let connections = provider.connections.load(Ordering::SeqCst);
    let chat_id = after.lock().await.chat_id.clone();
    let response = crate::chat::handle_v1_chat_command(
        axum::extract::State(app.clone()),
        axum::extract::Path(chat_id),
        json!({"type":"user_message", "client_request_id":"later-send-after-republish", "content":"not admitted"}).to_string().into(),
    ).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap();
    assert_eq!(body["code"], "mode_unavailable", "{body}");
    assert_eq!(provider.connections.load(Ordering::SeqCst), connections);
    let (asks, denials) = confirm(&app, &after, &provider.model_id).await;
    assert!(asks.is_empty(), "{asks:?}");
    assert_eq!(tool_names(&denials), ["cat", "tree"], "{denials:?}");
    assert!(
        denials
            .iter()
            .all(|denial| denial.rule.contains("Choose another mode")),
        "{denials:?}"
    );
}

#[tokio::test]
async fn pending_edit_keeps_the_committed_definition_until_republished() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        COMMITTED_MODE,
        COMMITTED_PROMPT,
        &[("cat", "ask")],
    );
    publish(&app).await;
    let mut provider = provider(&app, "pending-edit").await;

    // The mode is edited on disk and the registry invalidated; its republish is still pending.
    write_mode(
        &workspace,
        COMMITTED_MODE,
        "EDITED-PROMPT-c0de",
        &[("cat", "deny")],
    );
    invalidate_all_registry_caches(app.gcx.clone()).await;
    let before = chat(
        &app,
        "pending-edit",
        COMMITTED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &before).await;
    let request = provider
        .next_request("a send while the edit is unpublished")
        .await;
    assert_governed_prompt_only(&request, COMMITTED_PROMPT);
    assert!(
        !request.to_string().contains("EDITED-PROMPT-c0de"),
        "{request}"
    );
    finish(turn).await;
    let (asks, denials) = confirm(&app, &before, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert!(denials.is_empty(), "{denials:?}");

    publish(&app).await;
    let after = chat(
        &app,
        "published-edit",
        COMMITTED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &after).await;
    let request = provider
        .next_request("a send after the edit is published")
        .await;
    assert_governed_prompt_only(&request, "EDITED-PROMPT-c0de");
    finish(turn).await;
    let (asks, denials) = confirm(&app, &after, &provider.model_id).await;
    assert!(asks.is_empty(), "{asks:?}");
    assert_eq!(tool_names(&denials), ["cat"], "{denials:?}");
}

/// Two open projects: `a` (first, the published fresh-chat scope) and `b`, defining the same
/// mode with opposite prompts and rules. The catalog lists `cat` and `tree` from `a`.
async fn two_projects_cold_b() -> (tempfile::TempDir, AppState, PathBuf, PathBuf) {
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "project-b");
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
    write_mode(
        &a,
        GOVERNED_MODE,
        FOREIGN_PROMPT,
        &[("cat", "deny"), ("tree", "auto")],
    );
    write_mode(
        &b,
        GOVERNED_MODE,
        GOVERNING_PROMPT,
        &[("cat", "ask"), ("tree", "deny")],
    );
    // Publish A without touching B's customization cache: the cold-scope test
    // holds B's first registry load and expects an immediate refusal.
    commit_registry(&app, &a).await;
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    (temp, app, a, b)
}

async fn two_projects() -> (tempfile::TempDir, AppState, PathBuf, PathBuf) {
    let (temp, app, a, b) = two_projects_cold_b().await;
    commit_registry(&app, &b).await;
    (temp, app, a, b)
}

#[tokio::test]
async fn a_chat_in_another_project_resolves_its_own_mode_not_the_published_one() {
    let (_temp, app, _a, b) = two_projects().await;
    let mut provider = provider(&app, "other-root").await;
    let session = chat(
        &app,
        "other-root",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    let request = provider.next_request("a send in project B").await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(!request.to_string().contains(FOREIGN_PROMPT), "{request}");
    finish(turn).await;
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(
        tool_names(&denials),
        ["tree"],
        "project A's rules applied in project B: {denials:?}"
    );
}

/// Registers `name` as a worktree of `source` in the engine's committed worktree registry.
async fn register_worktree(
    app: &AppState,
    source: &Path,
    name: &str,
) -> refact_chat_api::WorktreeMeta {
    use refact_worktrees::types::WorktreeRegistryRecord;
    let service = refact_worktrees::service::WorktreeService::new(
        app.gcx.cache_dir.clone(),
        source.to_path_buf(),
    )
    .unwrap();
    let current = service.load_registry().await.unwrap();
    let hash = refact_worktrees::service::project_hash_for_path(source);
    let root = app.gcx.cache_dir.join("worktrees").join(&hash).join(name);
    std::fs::create_dir_all(&root).unwrap();
    let meta = refact_chat_api::WorktreeMeta {
        id: name.into(),
        kind: "chat".into(),
        root: root.canonicalize().unwrap(),
        source_workspace_root: source.to_path_buf(),
        repo_root: source.to_path_buf(),
        branch: Some(format!("refact/chat/{name}")),
        base_branch: Some("main".into()),
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    let mut next = current.clone();
    next.records.push(WorktreeRegistryRecord {
        creator_chat_id: None,
        meta: meta.clone(),
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        last_seen_at: None,
        references: Vec::new(),
        last_known_status: None,
    });
    service
        .compare_and_save_registry(&current, &next)
        .await
        .unwrap();
    meta
}

#[tokio::test]
async fn a_worktree_chat_resolves_in_its_registered_project() {
    let (_temp, app, a, b) = two_projects().await;
    let worktree = register_worktree(&app, &b, "wt-b").await;
    let mut provider = provider(&app, "worktree-chat").await;
    // The chat's own root is project A; its worktree belongs to project B.
    let mut session = new_session(
        "worktree-chat",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&a),
    );
    session.thread.worktree = Some(worktree);
    session.add_message(ChatMessage::new("user".into(), "hello".into()));
    let session = register(&app, session).await;
    let turn = spawn_turn(&app, &session).await;
    let request = provider
        .next_request("a send in project B's worktree")
        .await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(!request.to_string().contains(FOREIGN_PROMPT), "{request}");
    finish(turn).await;
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(tool_names(&denials), ["tree"], "{denials:?}");
}

#[tokio::test]
async fn held_registry_reload_serves_the_committed_mode_prompt_and_rules() {
    let (_temp, app, _a, b) = two_projects().await;
    let mut provider = provider(&app, "held-reload").await;
    let warm = chat(
        &app,
        "held-reload-warm",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    let request = provider
        .next_request("the turn that commits project B's modes")
        .await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    finish(turn).await;

    // An unrelated customization save clears the registry; project B's reload is held.
    let held =
        crate::yaml_configs::customization_registry::tests::hold_registry_loads(&app.gcx, &b);
    invalidate_customization_caches(&app.gcx, false);
    let session = chat(
        &app,
        "held-reload",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    let request = provider
        .next_request("a send while project B's reload is held")
        .await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    finish(turn).await;
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(
        tool_names(&denials),
        ["tree"],
        "a committed denial must still deny: {denials:?}"
    );
    let thread = session.lock().await.thread.clone();
    let offered = tokio::time::timeout(
        TIMEOUT,
        crate::tools::tool_python::prompt_tool_names(
            &app,
            &HashSet::from(["cat".to_owned(), "tree".to_owned()]),
            &thread,
        ),
    )
    .await
    .expect("the Python tool policy waited for the held reload");
    assert_eq!(offered, HashSet::from(["cat".to_owned()]));
    held.close();
}

// ---- P3: existing histories without governing instructions ----

/// An earlier exchange the provider already answered, optionally under a system message.
fn answered_history(session: &mut ChatSession, system: Option<&str>) {
    if let Some(system) = system {
        session.add_message(ChatMessage::new("system".into(), system.into()));
    }
    session.add_message(ChatMessage::new("user".into(), "earlier question".into()));
    session.add_message(ChatMessage::new(
        "assistant".into(),
        "earlier answer".into(),
    ));
    assert!(provider_history_started(session));
}

/// The stable head and pinned mode context precede the untouched earlier exchange and "hello".
fn assert_governed_history(request: &Value, governing: &str) {
    assert_base_system_prompt(request);
    let messages = without_availability(request);
    assert_eq!(messages.len(), 5, "{request}");
    assert_eq!(messages[1].0, "user", "{request}");
    assert!(messages[1].1.contains(governing), "{request}");
    let rest = [
        ("user", "earlier question"),
        ("assistant", "earlier answer"),
        ("user", "hello"),
    ]
    .map(|(role, text)| (role.to_owned(), text.to_owned()));
    assert_eq!(messages[2..], rest, "{request}");
}

#[tokio::test]
async fn restored_history_without_a_system_message_gets_its_governing_prompt() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "restored-history").await;
    let mut session = new_session(
        "restored-history",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    );
    answered_history(&mut session, None);
    let session = register(&app, session).await;
    queued_send(&app, &session, "send-restored").await;
    let request = provider
        .next_request("the next turn of a restored history")
        .await;
    assert_governed_history(&request, GOVERNING_PROMPT);
}

#[tokio::test]
async fn empty_system_message_is_repaired_in_place_before_the_next_request() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "empty-system").await;
    let mut session = new_session(
        "empty-system",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    );
    answered_history(&mut session, Some(""));
    let system_id = session.messages[0].message_id.clone();
    let session = register(&app, session).await;
    queued_send(&app, &session, "send-empty-system").await;
    let request = provider
        .next_request("the next turn after an empty system message")
        .await;
    assert_governed_history(&request, GOVERNING_PROMPT);
    let session = session.lock().await;
    let systems = session
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .collect::<Vec<_>>();
    assert_eq!(systems.len(), 1, "the system message was duplicated");
    assert_eq!(systems[0].message_id, system_id);
    assert_eq!(systems[0].content.content_text_only(), crate::chat::prompts::BASE_SYSTEM_PROMPT);
}

#[tokio::test]
async fn tool_result_continuation_installs_the_missing_governing_prompt() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "tool-continuation").await;
    let mut session = new_session(
        "tool-continuation",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    );
    session.add_message(ChatMessage::new("user".into(), "read the notes".into()));
    let mut assistant = ChatMessage::new("assistant".into(), String::new());
    assistant.tool_calls = Some(vec![tool_call("cat", json!({"paths": "notes.txt"}))]);
    session.add_message(assistant);
    session.add_message(ChatMessage {
        role: "tool".into(),
        content: ChatContent::SimpleText("notes content".into()),
        tool_call_id: "call-cat".into(),
        tool_failed: Some(false),
        ..Default::default()
    });
    let session = register(&app, session).await;
    let turn = AbortOnDropHandle::new(tokio::spawn(start_generation(app.clone(), session.clone())));
    let request = provider
        .next_request("the continuation after a tool result")
        .await;
    assert_base_system_prompt(&request);
    let messages = without_availability(&request);
    let roles = messages.iter().map(|(role, _)| role.as_str()).collect::<Vec<_>>();
    assert_eq!(roles, ["system", "user", "user", "assistant", "tool"], "{request}");
    assert!(messages[1].1.contains(GOVERNING_PROMPT), "{request}");
    assert_eq!(messages[2].1, "read the notes", "{request}");
    assert_eq!(messages[4].1, "notes content", "{request}");
    assert_eq!(
        request["messages"][3]["tool_calls"][0]["id"], "call-cat",
        "{request}"
    );
    finish(turn).await;
}

#[tokio::test]
async fn an_explicitly_empty_mode_prompt_is_policy_not_a_refusal() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, "empty_fixture", "", &[]);
    publish(&app).await;
    let mut provider = provider(&app, "empty-prompt").await;
    let fresh = chat(
        &app,
        "empty-prompt-fresh",
        "empty_fixture",
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &fresh).await;
    let request = provider
        .next_request("a fresh chat in a mode with an empty prompt")
        .await;
    assert_base_system_prompt(&request);
    assert!(request.get("tools").is_none(), "text-only provider was given tools: {request}");
    let messages = without_availability(&request);
    assert_eq!(messages.len(), 2, "{request}");
    assert_eq!(messages[1], ("user".to_owned(), "hello".to_owned()), "{request}");
    finish(turn).await;

    let mut restored = new_session(
        "empty-prompt-restored",
        "empty_fixture",
        &provider.model_id,
        false,
        Some(&workspace),
    );
    answered_history(&mut restored, None);
    let restored = register(&app, restored).await;
    queued_send(&app, &restored, "send-empty-prompt-restored").await;
    let request = provider
        .next_request("a restored history in that mode")
        .await;
    assert_base_system_prompt(&request);
    let roles = without_availability(&request)
        .into_iter()
        .map(|(role, _)| role)
        .collect::<Vec<_>>();
    assert_eq!(roles, ["system", "user", "assistant", "user"], "{request}");
    for session in [fresh, restored] {
        let session = session.lock().await;
        assert_ne!(
            session.runtime.state,
            SessionState::Error,
            "{:?}",
            session.runtime.error
        );
    }
}

// ---- P4: project instructions follow the chat's scope ----

#[tokio::test]
async fn project_instructions_follow_the_chats_scope_not_workspace_membership() {
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "project-b");
    std::fs::write(a.join("AGENTS.md"), "SCOPE-A-INSTRUCTION-4c1d").unwrap();
    std::fs::write(b.join("AGENTS.md"), "SCOPE-B-INSTRUCTION-4c1d").unwrap();
    write_mode(&a, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "membership").await;
    // The IDE now has only project B open; the chat belongs to project A.
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![b.clone()];
    let session = chat(
        &app,
        "membership",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&a),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    let payload = provider
        .next_request("a send in project A")
        .await
        .to_string();
    assert!(payload.contains("SCOPE-A-INSTRUCTION-4c1d"), "{payload}");
    assert!(
        !payload.contains("SCOPE-B-INSTRUCTION-4c1d"),
        "another workspace's instructions were installed: {payload}"
    );
    finish(turn).await;
}

// ---- P5: a committed bundle keeps its instructions during a refresh ----

#[tokio::test]
async fn committed_instruction_contents_survive_a_rename_during_a_held_refresh() {
    let (_temp, app, workspace) = fixture().await;
    std::fs::write(workspace.join("AGENTS.md"), PROJECT_INSTRUCTION).unwrap();
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    let mut provider = provider(&app, "renamed-instructions").await;
    let warm = chat(
        &app,
        "renamed-warm",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    let payload = provider
        .next_request("the turn that commits the bundle")
        .await
        .to_string();
    assert!(payload.contains(PROJECT_INSTRUCTION), "{payload}");
    finish(turn).await;

    let gate = app.gcx.preamble_cache.hold_collections();
    std::fs::rename(
        workspace.join("AGENTS.md"),
        workspace.join("AGENTS.md.moved"),
    )
    .unwrap();
    app.gcx.preamble_cache.invalidate_files();
    let held = chat(
        &app,
        "renamed-held",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &held).await;
    let payload = provider
        .next_request("a send while the refresh is held")
        .await
        .to_string();
    assert!(
        payload.contains(PROJECT_INSTRUCTION),
        "the committed bundle dropped an instruction renamed during its refresh: {payload}"
    );
    finish(turn).await;
    tokio::time::timeout(TIMEOUT, gate.entered())
        .await
        .expect("the replacement discovery was never started");
    gate.release();
    app.gcx.preamble_cache.settle().await;

    let after = chat(
        &app,
        "renamed-after",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &after).await;
    let payload = provider
        .next_request("a send after the refresh")
        .await
        .to_string();
    assert!(!payload.contains(PROJECT_INSTRUCTION), "{payload}");
    finish(turn).await;
}

// ---- P6: memories skipped while the index is busy arrive later ----

#[tokio::test]
async fn memories_skipped_while_the_index_is_busy_arrive_on_the_next_send() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    seed_project_memory(&app, &workspace).await;
    let mut provider = provider(&app, "deferred-memories").await;
    let session = register(
        &app,
        new_session(
            "deferred-memories",
            GOVERNED_MODE,
            &provider.model_id,
            true,
            Some(&workspace),
        ),
    )
    .await;
    let writer = app.gcx.knowledge_index.lock().await;
    queued_send(&app, &session, "send-busy-index").await;
    let first = provider
        .next_request("a first send while the index is busy")
        .await;
    assert_runtime_instruction(&first, GOVERNING_PROMPT);
    assert!(!first.to_string().contains(PROJECT_MEMORY), "{first}");
    wait_for_turn_end(&session).await;
    drop(writer);

    queued_send(&app, &session, "send-free-index").await;
    let second = provider.next_request("the next send").await;
    let messages = transcript(&second);
    let memory = messages
        .iter()
        .position(|(_, text)| text.contains(PROJECT_MEMORY))
        .unwrap_or_else(|| panic!("the deferred memories never arrived: {second}"));
    assert_eq!(
        memory,
        messages.len() - 2,
        "memories must precede only the new prompt: {second}"
    );
    assert_eq!(messages.last().unwrap().1, "hello", "{second}");
}

#[tokio::test]
async fn project_a_memories_are_excluded_from_project_b_initial_and_deferred_context() {
    let (_temp, app, project_a) = fixture().await;
    let project_b = tempfile::tempdir().unwrap();
    seed_project_memory(&app, &project_a).await;
    app.gcx.knowledge_index.lock().await.add_card_with_content(
        KnowledgeCard {
            id: "project-b-memory".into(), title: "B memory".into(), summary: None,
            description: None, tags: vec!["lesson".into()], filenames: Vec::new(),
            entities: Vec::new(), related_files: Vec::new(), related_entities: Vec::new(),
            kind: None, created: Some("2025-01-01".into()), created_at: None, updated: None,
            file_path: project_b.path().join(".refact/knowledge/b.md"),
        }, Some("PROJECT-B-MEMORY-209d B-only memory"),
    );
    let a = vec![project_a];
    let b = vec![project_b.path().to_path_buf()];
    let (_, initial) = crate::chat::system_context::gather_preamble_context(app.gcx.clone(), &a, None).await;
    assert!(initial.unwrap().iter().any(|memo| memo.content.contains(PROJECT_MEMORY)));
    let held = app.gcx.knowledge_index.lock().await;
    assert!(crate::chat::system_context::committed_preamble_memories(app.gcx.clone(), &b).await.is_none(),
        "B borrowed the committed A read while the index was busy");
    drop(held);
    let (_, initial) = crate::chat::system_context::gather_preamble_context(app.gcx.clone(), &b, None).await;
    let initial = initial.expect("index is available");
    assert!(!initial.iter().any(|memo| memo.content.contains(PROJECT_MEMORY)));
    assert!(initial.iter().any(|memo| memo.content.contains("PROJECT-B-MEMORY-209d")));
    let held = app.gcx.knowledge_index.lock().await;
    let deferred = crate::chat::system_context::committed_preamble_memories(app.gcx.clone(), &b)
        .await.expect("B now has its own committed read");
    drop(held);
    assert!(!deferred.iter().any(|memo| memo.content.contains(PROJECT_MEMORY)));
    assert!(deferred.iter().any(|memo| memo.content.contains("PROJECT-B-MEMORY-209d")));
}

// ---- P7: the Buddy pulse never waits for Buddy or index writers ----

async fn install_buddy(app: &AppState, root: PathBuf) {
    let (tx, _) = tokio::sync::broadcast::channel(16);
    *app.buddy.buddy.lock().await = Some(crate::buddy::actor::BuddyService::new(
        root,
        crate::buddy::state::default_buddy_state(),
        crate::buddy::settings::BuddySettings::default(),
        vec![],
        crate::buddy::runtime_queue::RuntimeQueue::new(),
        tx,
        None,
    ));
}

#[tokio::test]
async fn buddy_pulse_never_waits_for_an_index_writer() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    publish(&app).await;
    seed_project_memory(&app, &workspace).await;
    install_buddy(&app, workspace.clone()).await;
    let mut provider = provider(&app, "buddy-pulse").await;
    let warm = chat(
        &app,
        "buddy-pulse-warm",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    let payload = provider
        .next_request("a send that builds the pulse")
        .await
        .to_string();
    assert!(payload.contains("PROJECT LESSONS"), "{payload}");
    finish(turn).await;

    let writer = app.gcx.knowledge_index.lock().await;
    let held = chat(
        &app,
        "buddy-pulse-held",
        GOVERNED_MODE,
        &provider.model_id,
        true,
        Some(&workspace),
    )
    .await;
    let turn = spawn_turn(&app, &held).await;
    let request = provider
        .next_request("a send while an index writer is held")
        .await;
    let payload = request.to_string();
    assert_runtime_instruction(&request, GOVERNING_PROMPT);
    assert!(
        payload.contains("PROJECT LESSONS"),
        "the last pulse was not reused: {payload}"
    );
    drop(writer);
    finish(turn).await;
}

// ---- Round 3 ----

const LATE_PROMPT: &str = "PUBLISHED-LATE-PROMPT-7b2e";

/// A publication between the final preparation check and dispatch that gives an empty-prompt mode
/// a prompt never refuses the admitted Send, and never rewrites the head of the history it sent:
/// the following Send dispatches without stopping and keeps that head.
async fn prompt_published_before_dispatch(system: Option<&str>, name: &str) {
    let (_temp, app, workspace) = fixture().await;
    write_mode(&workspace, "empty_fixture", "", &[]);
    publish(&app).await;
    let mut provider = provider(&app, name).await;
    let mut session = new_session(
        name,
        "empty_fixture",
        &provider.model_id,
        false,
        Some(&workspace),
    );
    answered_history(&mut session, system);
    let session = register(&app, session).await;
    let published = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (app, workspace, published) = (app.clone(), workspace.clone(), published.clone());
        Arc::new(move || {
            let (app, workspace, published) = (app.clone(), workspace.clone(), published.clone());
            async move {
                if published.fetch_add(1, Ordering::SeqCst) == 0 {
                    write_mode(&workspace, "empty_fixture", LATE_PROMPT, &[]);
                    invalidate_all_registry_caches(app.gcx.clone()).await;
                    publish(&app).await;
                }
            }
            .boxed()
        })
    };
    let _hook = hook_installation(&session, Point::BeforeDispatch, hook).await;
    queued_send(&app, &session, &format!("{name}-admitted")).await;
    let first = provider.next_request("the admitted Send").await;
    assert!(
        published.load(Ordering::SeqCst) >= 1,
        "the publication never ran"
    );
    assert!(!first.to_string().contains(LATE_PROMPT), "{first}");
    wait_for_turn_end(&session).await;
    queued_send(&app, &session, &format!("{name}-following")).await;
    let next = next_request_without_pausing(&session, &mut provider).await;
    assert!(!next.to_string().contains(LATE_PROMPT), "{next}");
    assert_eq!(
        next["messages"][0], first["messages"][0],
        "the head of the sent history changed"
    );
}

/// The next provider request of the chat's running turn, which must neither pause nor fail.
async fn next_request_without_pausing(
    session: &Arc<AMutex<ChatSession>>,
    provider: &mut Provider,
) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Ok(request) = provider.requests.try_recv() {
                return request;
            }
            {
                let live = session.lock().await;
                assert!(
                    live.runtime.pause_reasons.is_empty(),
                    "a valid Send stopped for a confirmation: {:?}",
                    live.runtime.pause_reasons
                );
                assert_ne!(
                    live.runtime.state,
                    SessionState::Error,
                    "{:?}",
                    live.runtime.error
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no provider request for the following turn")
}

#[tokio::test]
async fn empty_system_message_survives_a_prompt_published_before_dispatch() {
    prompt_published_before_dispatch(Some(""), "late-prompt-empty-system").await;
}

#[tokio::test]
async fn restored_history_survives_a_prompt_published_before_dispatch() {
    prompt_published_before_dispatch(None, "late-prompt-no-system").await;
}

#[tokio::test]
async fn a_rootless_chat_resolves_in_the_scope_its_admission_uses() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        GOVERNED_MODE,
        GOVERNING_PROMPT,
        &[("cat", "ask"), ("tree", "deny")],
    );
    publish(&app).await;
    let mut provider = provider(&app, "rootless").await;
    // A restored chat whose trajectory bound it to no project, in a project-local mode.
    let mut session = new_session("rootless", GOVERNED_MODE, &provider.model_id, false, None);
    answered_history(&mut session, None);
    let session = register(&app, session).await;
    queued_send(&app, &session, "send-rootless").await;
    let request = provider.next_request("a rootless chat's pinned Send").await;
    assert_governed_history(&request, GOVERNING_PROMPT);
    assert_eq!(
        session.lock().await.admission_scope,
        Some(crate::yaml_configs::mode_scope::ModeScope::Project(workspace)),
    );
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(tool_names(&denials), ["tree"], "{denials:?}");
}

#[tokio::test]
async fn rejected_first_send_does_not_bind_a_rootless_chat() {
    use crate::yaml_configs::mode_scope::{mode_scope_of_chats, ModeScope};
    let (_temp, app, a, b) = two_projects().await;
    let mut provider = provider(&app, "rejected-first-send").await;
    let session = register(&app, new_session(
        "rejected-first-send", GOVERNED_MODE, &provider.model_id, false, None,
    )).await;
    let status = command(&app, "rejected-first-send", json!({
        "type": "user_message", "client_request_id": "invalid-first", "content": "invalid",
        "app_context_ids": [uuid::Uuid::new_v4().to_string()],
    })).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    {
        let live = session.lock().await;
        assert_eq!(live.admission_scope, None, "the rejected Send pinned {a:?}");
        assert!(live.messages.is_empty());
        assert!(!live.has_queued_settings_pin("invalid-first"));
    }
    assert_eq!(provider.connections.load(Ordering::SeqCst), 0);

    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![b.clone()];
    publish(&app).await;
    queued_send(&app, &session, "valid-first").await;
    let request = provider.next_request("first accepted Send in B").await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(!request.to_string().contains(FOREIGN_PROMPT), "{request}");
    let expected = ModeScope::Project(b);
    assert_eq!(session.lock().await.admission_scope.as_ref(), Some(&expected));
    assert_eq!(mode_scope_of_chats(&app.gcx, ["rejected-first-send"], None), Some(expected));
}

#[tokio::test]
async fn bound_send_honors_its_committed_override_of_a_shipped_mode() {
    let (_temp, app, a, b) = two_projects().await;
    write_mode(&a, "explore", FOREIGN_PROMPT, &[("cat", "deny")]);
    write_mode(&b, "explore", GOVERNING_PROMPT, &[("cat", "ask")]);
    invalidate_customization_caches(&app.gcx, false);
    publish(&app).await;
    let mut provider = provider(&app, "scoped-shipped-override").await;
    let session = register(&app, new_session(
        "scoped-shipped-override", "explore", &provider.model_id, false, Some(&b),
    )).await;
    queued_send(&app, &session, "send-scoped-shipped-override").await;
    let request = provider.next_request("a bound override of explore").await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    assert!(!request.to_string().contains(FOREIGN_PROMPT), "{request}");
    let (asks, denials) = confirm(&app, &session, &provider.model_id).await;
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert!(denials.is_empty(), "{denials:?}");
}

/// Publishes the chat while its lock is held, so the store cannot record its root.
async fn register_locked(
    app: &AppState,
    session: ChatSession,
) -> (
    Arc<AMutex<ChatSession>>,
    tokio::sync::OwnedMutexGuard<ChatSession>,
) {
    let id = session.chat_id.clone();
    let session = Arc::new(AMutex::new(session));
    let held = session.clone().lock_owned().await;
    app.chat.sessions.write().await.insert(id, session.clone());
    (session, held)
}

/// Python tool names and a tool step's confirmation for `thread`, within a bound shorter than
/// any lock wait.
async fn resolve_without_waiting(
    app: &AppState,
    thread: &ThreadParams,
) -> (HashSet<String>, Vec<PauseReason>, Vec<PauseReason>) {
    let bound = std::time::Duration::from_secs(1);
    let names = tokio::time::timeout(
        bound,
        crate::tools::tool_python::prompt_tool_names(
            app,
            &HashSet::from(["cat".to_owned(), "tree".to_owned()]),
            thread,
        ),
    )
    .await
    .expect("Python tool names waited for the chat's lock");
    let calls = [
        tool_call("cat", json!({"paths": "notes.txt"})),
        tool_call("tree", json!({})),
    ];
    // A child's tool step resolves in its root chat's scope.
    let step = ThreadParams {
        id: format!("subchat-{}", thread.id),
        root_chat_id: Some(thread.id.clone()),
        ..thread.clone()
    };
    let (asks, denials) = tokio::time::timeout(
        bound,
        crate::chat::tools::check_tools_confirmation(
            app.clone(),
            &calls,
            &[],
            &step,
            None,
            &thread.mode,
            None,
            &[],
            "test",
        ),
    )
    .await
    .expect("a tool step waited for the chat's lock");
    (names, asks, denials)
}

#[tokio::test]
async fn a_locked_worktree_chat_resolves_its_registered_project_without_waiting() {
    let (_temp, app, a, b) = two_projects().await;
    let worktree = register_worktree(&app, &b, "wt-locked").await;
    let mut session = new_session("locked-worktree", GOVERNED_MODE, "", false, Some(&a));
    session.thread.worktree = Some(worktree);
    let thread = session.thread.clone();
    let (_session, _held) = register_locked(&app, session).await;
    let (names, asks, denials) = resolve_without_waiting(&app, &thread).await;
    assert_eq!(
        names,
        HashSet::from(["cat".to_owned()]),
        "project B denies tree"
    );
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(tool_names(&denials), ["tree"], "{denials:?}");
}

#[tokio::test]
async fn a_locked_chat_with_a_recorded_root_resolves_its_own_project_without_waiting() {
    let (_temp, app, _a, b) = two_projects().await;
    let session = register(
        &app,
        new_session("locked-recorded", GOVERNED_MODE, "", false, Some(&b)),
    )
    .await;
    let thread = session.lock().await.thread.clone();
    let _held = session.lock().await;
    let (names, asks, denials) = resolve_without_waiting(&app, &thread).await;
    assert_eq!(
        names,
        HashSet::from(["cat".to_owned()]),
        "project B denies tree"
    );
    assert_eq!(tool_names(&asks), ["cat"], "{asks:?} {denials:?}");
    assert_eq!(tool_names(&denials), ["tree"], "{denials:?}");
}

#[tokio::test]
async fn a_locked_chat_without_a_recorded_root_never_waits_or_borrows_another_scope() {
    let (_temp, app, _a, b) = two_projects().await;
    let session = new_session("locked-unrecorded", GOVERNED_MODE, "", false, Some(&b));
    let thread = session.thread.clone();
    let (_session, _held) = register_locked(&app, session).await;
    let (names, asks, denials) = resolve_without_waiting(&app, &thread).await;
    // Project A's rules (cat deny, tree auto) must never apply; an unknown scope fails closed.
    assert!(names.is_empty(), "{names:?}");
    assert!(asks.is_empty(), "{asks:?}");
    assert_eq!(tool_names(&denials), ["cat", "tree"], "{denials:?}");
    assert!(
        denials
            .iter()
            .all(|denial| denial.rule.contains("unavailable")),
        "{denials:?}"
    );
}

/// A settings edit through the chat command API; returns its status.
async fn try_edit(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    request_id: &str,
    patch: Value,
) -> axum::http::StatusCode {
    let (chat_id, revision) = {
        let live = session.lock().await;
        (live.chat_id.clone(), live.settings_revision())
    };
    let body = json!({
        "type": "set_params_versioned", "client_request_id": request_id,
        "mutation": {"expected_revision": revision, "mutation_id": uuid::Uuid::new_v4(), "patch": patch},
    });
    command(app, &chat_id, body).await
}

#[tokio::test]
async fn staging_offers_a_chat_its_own_projects_modes_only() {
    let (_temp, app, a, b) = two_projects().await;
    write_mode(&a, "a_only_fixture", "A-ONLY-PROMPT-51ad", &[]);
    write_mode(&b, "b_only_fixture", "B-ONLY-PROMPT-51ad", &[]);
    invalidate_customization_caches(&app.gcx, false);
    commit_registry(&app, &b).await;
    publish(&app).await;
    let mut provider = provider(&app, "staging-scope").await;
    let session = register(
        &app,
        new_session(
            "staging-scope",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&b),
        ),
    )
    .await;
    let status = try_edit(
        &app,
        &session,
        "stage-a-only",
        json!({"mode": "a_only_fixture"}),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::CONFLICT,
        "project A's mode was not rejected as unavailable to a chat in B"
    );
    assert_eq!(session.lock().await.thread.mode, GOVERNED_MODE);
    edit(
        &app,
        &session,
        "stage-b-only",
        json!({"mode": "b_only_fixture"}),
    )
    .await;
    queued_send(&app, &session, "send-b-only").await;
    let request = provider
        .next_request("a send in project B's own mode")
        .await;
    assert_runtime_instruction(&request, "B-ONLY-PROMPT-51ad");
    assert_eq!(without_availability(&request).last(), Some(&("user".into(), "hello".into())), "{request}");
    assert!(
        !request.to_string().contains("A-ONLY-PROMPT-51ad"),
        "{request}"
    );
}

#[tokio::test]
async fn prompt_thread_never_waits_for_the_chat_lock() {
    let (_temp, app, workspace) = fixture().await;
    let session = register(
        &app,
        new_session("prompt-thread", "agent", "", false, Some(&workspace)),
    )
    .await;
    let _held = session.lock().await;
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::tools::tool_python::prompt_thread(&app, "prompt-thread", "agent"),
    )
    .await
    .expect("prompt preparation waited for the chat's lock");
}

#[tokio::test]
async fn deferred_memories_stay_pending_when_they_cannot_be_inserted() {
    let (_temp, app, workspace) = fixture().await;
    seed_project_memory(&app, &workspace).await;
    let mut session = new_session("deferred-insert", "agent", "", true, Some(&workspace));
    answered_history(&mut session, None);
    session.memories_deferred = true;
    let session = register(&app, session).await;
    super::deliver_deferred_memories(&app, &session).await;
    let session = session.lock().await;
    assert!(
        session.memories_deferred,
        "memories that were not inserted are no longer pending"
    );
    assert!(!session
        .messages
        .iter()
        .any(|message| message.content.content_text_only().contains(PROJECT_MEMORY)));
}

const PERSONA_TEXT: &str = "Personality voice:";

/// A chat's governing prompt in `mode`. With `hold`, the Buddy service is busy from before the
/// turn starts: for that long, or (`ZERO`) until the request was sent, so a persona in that
/// request came from the cache and not from the service.
async fn persona_prompt(
    app: &AppState,
    provider: &mut Provider,
    id: &str,
    mode: &str,
    root: &Path,
    hold: Option<std::time::Duration>,
) -> String {
    let session = chat(app, id, mode, &provider.model_id, false, Some(root)).await;
    let held = match hold {
        Some(_) => Some(app.buddy.buddy.lock().await),
        None => None,
    };
    let turn = spawn_turn(app, &session).await;
    let request = match (hold, held) {
        (Some(release_after), Some(held)) if !release_after.is_zero() => {
            tokio::time::sleep(release_after).await;
            drop(held);
            provider.next_request(id).await
        }
        (_, held) => {
            let request = provider.next_request(id).await;
            drop(held);
            request
        }
    };
    finish(turn).await;
    mode_context(&request)
}

fn mode_context(request: &Value) -> String {
    assert_base_system_prompt(request);
    let messages = without_availability(request);
    assert_eq!(
        messages.iter().map(|(role, _)| role.as_str()).collect::<Vec<_>>(),
        ["system", "user", "user"],
        "{request}"
    );
    assert_eq!(messages[2].1, "hello", "{request}");
    messages[1].1.clone()
}

#[tokio::test]
async fn buddy_persona_never_waits_for_the_buddy_service() {
    let (_temp, app, workspace) = fixture().await;
    write_mode(
        &workspace,
        "persona_fixture",
        "PERSONA-PROMPT-c4e1 %BUDDY_PERSONALITY%",
        &[],
    );
    publish(&app).await;
    install_buddy(&app, workspace.clone()).await;
    let mut provider = provider(&app, "buddy-persona").await;
    let warm = persona_prompt(
        &app,
        &mut provider,
        "buddy-persona-warm",
        "persona_fixture",
        &workspace,
        None,
    )
    .await;
    assert!(warm.contains(PERSONA_TEXT), "{warm}");
    // Busy afterwards: the persona rendered for this project and mode is served at once.
    let busy = persona_prompt(
        &app,
        &mut provider,
        "buddy-persona",
        "persona_fixture",
        &workspace,
        Some(std::time::Duration::ZERO),
    )
    .await;
    assert!(busy.contains("PERSONA-PROMPT-c4e1"), "{busy}");
    assert!(
        busy.contains(PERSONA_TEXT),
        "a busy service dropped the persona: {busy}"
    );
}

#[tokio::test]
async fn cold_buddy_persona_never_waits_and_a_later_send_can_render_it() {
    let (temp, app, workspace) = fixture().await;
    let foreign_root = project(&temp, "cold-persona-foreign");
    let mode = "cold_persona_fixture";
    write_mode(&workspace, mode, "COLD-PERSONA %BUDDY_PERSONALITY%", &[]);
    write_mode(&foreign_root, mode, "FOREIGN-COLD-PERSONA %BUDDY_PERSONALITY%", &[]);
    commit_registry(&app, &foreign_root).await;
    publish(&app).await;
    let mut provider = provider(&app, "cold-persona").await;

    let mut foreign = crate::buddy::state::default_buddy_state();
    foreign.personality.prompt = "FOREIGN-COLD-PERSONA-VOICE".into();
    let (tx, _) = tokio::sync::broadcast::channel(16);
    *app.buddy.buddy.lock().await = Some(crate::buddy::actor::BuddyService::new(
        foreign_root.clone(), foreign, crate::buddy::settings::BuddySettings::default(), vec![],
        crate::buddy::runtime_queue::RuntimeQueue::new(), tx, None,
    ));
    let foreign = persona_prompt(&app, &mut provider, "cold-persona-foreign", mode, &foreign_root, None).await;
    assert!(foreign.contains("FOREIGN-COLD-PERSONA-VOICE"), "{foreign}");

    // The first home Send must not take the old cold-path lock, even though the service already
    // contains its persona and a foreign project's same-mode persona has been committed.
    install_buddy(&app, workspace.clone()).await;
    let first = chat(&app, "cold-persona-first", mode, &provider.model_id, false, Some(&workspace)).await;
    let held = app.buddy.buddy.lock().await;
    let turn = spawn_turn(&app, &first).await;
    let request = tokio::time::timeout(std::time::Duration::from_secs(2),
        provider.next_request("a first Send while the cold Buddy service is still locked"))
        .await.expect("cold first Send waited on live Buddy");
    let prompt = mode_context(&request);
    assert_eq!(prompt.trim(), "COLD-PERSONA", "cold Send borrowed a persona: {prompt}");
    drop(held);
    finish(turn).await;

    let available = persona_prompt(&app, &mut provider, "cold-persona-later", mode, &workspace, None).await;
    assert!(available.contains(PERSONA_TEXT), "cold miss became permanent: {available}");
    assert!(!available.contains("FOREIGN-COLD-PERSONA-VOICE"), "{available}");
}

#[tokio::test]
async fn a_buddy_of_another_project_never_lends_its_persona() {
    let (_temp, app, a, b) = two_projects().await;
    write_mode(
        &b,
        "foreign_persona_fixture",
        "B-PERSONA %BUDDY_PERSONALITY%",
        &[],
    );
    invalidate_customization_caches(&app.gcx, false);
    commit_registry(&app, &b).await;
    publish(&app).await;
    install_buddy(&app, a.clone()).await;
    crate::chat::prompts::clear_buddy_persona_cache_for_tests();
    let mut provider = provider(&app, "foreign-persona").await;
    let prompt = persona_prompt(
        &app,
        &mut provider,
        "foreign-persona",
        "foreign_persona_fixture",
        &b,
        None,
    )
    .await;
    assert!(prompt.contains("B-PERSONA"), "{prompt}");
    assert!(
        !prompt.contains(PERSONA_TEXT),
        "project A's Buddy persona governed a B chat: {prompt}"
    );
}

#[tokio::test]
async fn stateless_child_provider_uses_its_parent_scope_not_the_active_project() {
    const MODE: &str = "scoped_wire_child_mode";
    const SUBAGENT: &str = "scoped_wire_child_tool";
    const B_MEMORY: &str = "WIRE-B-MEMORY-1028";
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "wire-project-b");
    // Both projects can send through mandatory Python, but A remains the fresh-chat scope.
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
    let mut provider = provider_with(&app, "stateless-child-scope", true).await;
    for (root, marker, tokens) in [(&a, "WIRE-A", 613), (&b, "WIRE-B", 731)] {
        let mode = write_mode(root, MODE, &format!("{marker}-SYSTEM %BUDDY_PERSONALITY%"), &[]);
        if root == &b {
            let yaml = std::fs::read_to_string(&mode).unwrap()
                .replace("[cat, tree]", &format!("[cat, tree, {SUBAGENT}]"));
            std::fs::write(mode, yaml).unwrap();
        }
        let subagents = root.join(".refact/subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(
            subagents.join(format!("{SUBAGENT}.yaml")),
            format!("schema_version: 1\nid: {SUBAGENT}\ndescription: {marker}-TOOL\nexpose_as_tool: true\nsubchat:\n  model: {}\n  n_ctx: 32768\n  max_new_tokens: {tokens}\n", provider.model_id),
        ).unwrap();
    }
    publish(&app).await;
    commit_registry(&app, &b).await;

    seed_project_memory(&app, &a).await;
    let b_card = b.join(".refact/knowledge/wire-b.md");
    std::fs::create_dir_all(b_card.parent().unwrap()).unwrap();
    std::fs::write(&b_card, B_MEMORY).unwrap();
    app.gcx.knowledge_index.lock().await.add_card_with_content(
        KnowledgeCard {
            id: "wire-b-memory".into(), title: "B memory".into(), summary: None,
            description: None, tags: vec!["lesson".into()], filenames: Vec::new(),
            entities: Vec::new(), related_files: Vec::new(), related_entities: Vec::new(),
            kind: None, created: Some("2026-01-01".into()), created_at: None, updated: None,
            file_path: b_card,
        }, Some(B_MEMORY),
    );

    // There is one live Buddy service; publish B's persona, then switch the service to A.
    // Both projects intentionally share the mode, archetype and Buddy identity name.
    for (root, marker) in [(&b, "WIRE-B"), (&a, "WIRE-A")] {
        let mut buddy = crate::buddy::state::default_buddy_state();
        buddy.identity.name = "Scoped Wire Buddy".into();
        buddy.personality.archetype_id = "helper_sprite".into();
        buddy.personality.prompt = format!("{marker}-PERSONA");
        let (tx, _) = tokio::sync::broadcast::channel(16);
        *app.buddy.buddy.lock().await = Some(crate::buddy::actor::BuddyService::new(
            root.clone(), buddy, crate::buddy::settings::BuddySettings::default(), vec![],
            crate::buddy::runtime_queue::RuntimeQueue::new(), tx, None,
        ));
        let parent_id = format!("{marker}-parent");
        let session = chat(&app, &parent_id, MODE, &provider.model_id, false, Some(root)).await;
        let mut turn = spawn_turn(&app, &session).await;
        let request = tokio::select! {
            biased;
            request = provider.next_request(&parent_id) => request,
            result = &mut turn => panic!("parent {parent_id} finished before a provider request: {result:?}"),
        };
        assert_runtime_instruction(&request, &format!("{marker}-SYSTEM"));
        assert_runtime_instruction(&request, &format!("{marker}-PERSONA"));
        finish(turn).await;
    }

    let parent = Some("WIRE-B-parent".to_owned());
    let id = "stateless-scope-wire-child";
    let config = crate::subchat::resolve_subchat_config_with_parent(
        app.gcx.clone(), SUBAGENT, false, Some(id.into()), None, parent.clone(), None, parent,
        Some(vec![SUBAGENT.into()]), 1, true, None, MODE.into(), None, None, None, None, None, 1,
    ).await.unwrap();
    let mut child = {
        let gcx = app.gcx.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            crate::subchat::run_subchat(gcx, vec![ChatMessage::new("user".into(), "child question".into())], config).await
        }))
    };
    let request = tokio::select! {
        biased;
        request = provider.next_request("the bound stateless child") => request,
        result = &mut child => panic!("stateless child finished before a provider request: {:?}", result.map(|result| result.map(|_| ()))),
    };
    assert_base_system_prompt(&request);
    let context = wire_context(&request, "user");
    assert_eq!(context.matches("WIRE-B-SYSTEM").count(), 1, "{request}");
    assert_eq!(context.matches("WIRE-B-PERSONA").count(), 1, "{request}");
    assert_eq!(request["max_tokens"], 731, "{request}");
    assert_eq!(request["tools"], json!(crate::tools::tools_list::provider_tool_specs(true)));
    assert!(available_names(&request).contains(SUBAGENT), "{request}");
    let wire = request.to_string();
    assert!(wire.contains(B_MEMORY), "{request}");
    assert!(!wire.contains("WIRE-A-") && !wire.contains(PROJECT_MEMORY), "{request}");
    assert!(child.await.unwrap().unwrap().messages.iter().any(|message|
        message.role == "assistant" && message.content.content_text_only().contains("done")
    ));
    assert!(app.chat.sessions.committed_session(id).is_none());
}


#[tokio::test]
async fn detached_provider_status_catalog_and_prompt_use_admission_not_the_active_project() {
    const MODE: &str = "detached_provider_scope_mode";
    let (temp, app, a) = fixture().await;
    let b = project(&temp, "detached-project-b");
    for (root, tool, enabled, action) in [(&a, "cat", true, "deny"), (&b, "tree", false, "ask")] {
        let mode = write_mode(root, MODE, "detached scope fixture", &[("python", action)]);
        let yaml = std::fs::read_to_string(&mode).unwrap().replace("[cat, tree]", &format!("[{tool}]"));
        std::fs::write(mode, yaml).unwrap();
        std::fs::write(crate::runtime_settings::project_coordination_path(root),
            format!("python_tool_enabled: {enabled}\n")).unwrap();
    }
    publish(&app).await;
    // B is deliberately not open; prime its policy without changing the active project.
    commit_registry(&app, &b).await;
    let mut thread = ThreadParams {
        id: "detached-provider-scope".into(), mode: MODE.into(), code_mode_enabled: Some(true),
        admission_scope: Some(refact_chat_api::AdmissionScope::Project { root: b }),
        ..Default::default()
    };
    let status = crate::tools::tools_list::code_mode_status(&app, &thread, true, true, true).await.unwrap();
    assert!(status.active, "legacy project opt-out must not disable Python: {status:?}");
    let catalog = crate::tools::tools_list::chat_execution_catalog(&app, &thread, None).await;
    let names = catalog.index.tools.iter().map(|tool| tool.name.as_str()).collect::<HashSet<_>>();
    assert!(names.contains("tree") && !names.contains("cat"), "{names:?}");

    use crate::tools::tools_description::Tool;
    let tools = [crate::tools::tool_python::ToolPython::default().tool_description()];
    let mut messages = vec![ChatMessage::new("system".into(), "Detached %CODE_MODE%".into())];
    crate::chat::prompts::refresh_code_mode_prompt(&app, &mut messages, &thread, &tools, &tools, true, false, false).await;
    let prompt = messages[0].content.content_text_only();
    assert!(prompt.contains(crate::chat::prompt_snippets::CODE_MODE_CALLS), "B's rule allows python: {prompt}");

    thread.admission_scope = None;
    let status = crate::tools::tools_list::code_mode_status(&app, &thread, true, true, true).await.unwrap();
    assert!(!status.active, "missing binding borrowed active project A");
    let catalog = crate::tools::tools_list::chat_execution_catalog(&app, &thread, None).await;
    assert!(catalog.index.tools.is_empty(), "missing binding borrowed active project A's catalog");

    // A committed live chat still resolves through its own ordinary project binding.
    let a_session = chat(&app, "bound-live-provider", MODE, "", false, Some(&a)).await;
    let live = a_session.lock().await.thread.clone();
    let catalog = crate::tools::tools_list::chat_execution_catalog(&app, &live, None).await;
    let names = catalog.index.tools.iter().map(|tool| tool.name.as_str()).collect::<HashSet<_>>();
    assert!(names.contains("cat") && !names.contains("tree"), "{names:?}");
    let mut messages = vec![ChatMessage::new("system".into(), "Live %CODE_MODE%".into())];
    crate::chat::prompts::refresh_code_mode_prompt(&app, &mut messages, &live, &tools, &tools, true, false, false).await;
    assert_eq!(messages[0].content.content_text_only(), "Live ", "A's rule denies python");
}

#[tokio::test]
async fn provider_catalog_never_borrows_active_scope_after_committed_owner_removal() {
    let (_temp, app, a, b) = two_projects().await;
    use crate::tools::tools_list::chat_execution_catalog;
    use crate::yaml_configs::mode_scope::{chat_mode_scope, ModeScope};
    let id = "provider-committed-owner-removal";
    let owner = chat(&app, id, GOVERNED_MODE, "", false, Some(&b)).await;
    let pending = owner.lock().await.thread.clone();
    assert_eq!(
        chat_execution_catalog(&app, &pending, None).await.mode_scope,
        Some(ModeScope::Project(b).to_catalog()),
    );
    // Gate the pending provider preparation after it copied the existing thread but before
    // it resolves the catalog. The session Arc stays alive; only the committed owner is gone.
    let removed = app.chat.sessions.write().await.remove_if_owner(id, &owner).unwrap();
    assert!(Arc::ptr_eq(&removed, &owner));
    assert!(chat_execution_catalog(&app, &pending, None).await.index.tools.is_empty());
    assert_eq!(chat_mode_scope(&app.gcx, &pending), Some(ModeScope::Project(a)));
}

#[tokio::test]
async fn provider_catalog_never_borrows_active_scope_for_a_committed_unbound_owner() {
    let (_temp, app, a, _b) = two_projects().await;
    let owner = chat(&app, "provider-unbound-owner", GOVERNED_MODE, "", false, None).await;
    let thread = owner.lock().await.thread.clone();
    assert!(app.chat.sessions.committed_session(&thread.id).is_some());
    assert_eq!(crate::yaml_configs::mode_scope::chat_mode_scope(&app.gcx, &thread),
        Some(crate::yaml_configs::mode_scope::ModeScope::Project(a)));
    let catalog = crate::tools::tools_list::chat_execution_catalog(&app, &thread, None).await;
    assert!(catalog.index.tools.is_empty());
}

#[tokio::test]
async fn provider_worktree_scope_requires_committed_authority_or_explicit_admission() {
    use crate::tools::tools_description::Tool;
    use crate::tools::tools_list::{chat_execution_catalog, code_mode_status};
    use crate::yaml_configs::mode_scope::{chat_mode_scope, ModeScope};
    let (_temp, app, a, b) = two_projects().await;
    let worktree = register_worktree(&app, &b, "provider-worktree-authority").await;
    std::fs::create_dir_all(worktree.root.join(".refact")).unwrap();
    for root in [&b, &worktree.root] {
        std::fs::write(crate::runtime_settings::project_coordination_path(root), "python_tool_enabled: false\n").unwrap();
    }
    let id = "provider-worktree-owner";
    let mut session = new_session(id, GOVERNED_MODE, "", false, Some(&b));
    session.thread.worktree = Some(worktree);
    session.thread.code_mode_enabled = Some(true);
    let owner = register(&app, session).await;
    let pending = owner.lock().await.thread.clone();
    let expected_scope = ModeScope::Project(b.clone());
    assert_eq!(chat_execution_catalog(&app, &pending, None).await.mode_scope, Some(expected_scope.to_catalog()));
    let removed = app.chat.sessions.write().await.remove_if_owner(id, &owner).unwrap();
    assert!(Arc::ptr_eq(&removed, &owner));
    let copied = ThreadParams { id: "never-owned-worktree-copy".into(), ..pending.clone() };
    let tools = [crate::tools::tool_python::ToolPython::default().tool_description()];
    for thread in [&pending, &copied] {
        // Ordinary non-provider mode resolution still interprets the copied worktree as before.
        assert_eq!(chat_mode_scope(&app.gcx, thread), Some(expected_scope.clone()));
        let catalog = chat_execution_catalog(&app, thread, None).await;
        assert!(catalog.index.tools.is_empty(), "{} retained unowned tools", thread.id);
        let status = code_mode_status(&app, thread, true, true, true).await.unwrap();
        assert_eq!(status.reason.as_deref(), Some("Python requires an active project."));
        let mut messages = vec![ChatMessage::new("system".into(), "No authority %CODE_MODE%".into())];
        crate::chat::prompts::refresh_code_mode_prompt(&app, &mut messages, thread, &tools, &tools, true, false, false).await;
        assert_eq!(messages[0].content.content_text_only(), "No authority ");
    }
    let explicit = ThreadParams {
        admission_scope: Some(ModeScope::Project(a.clone()).to_admission()),
        ..copied
    };
    assert_eq!(chat_execution_catalog(&app, &explicit, None).await.mode_scope, Some(ModeScope::Project(a).to_catalog()));
    assert!(code_mode_status(&app, &explicit, true, true, true).await.unwrap().active);
    let mut messages = vec![ChatMessage::new("system".into(), "Admitted %CODE_MODE%".into())];
    crate::chat::prompts::refresh_code_mode_prompt(&app, &mut messages, &explicit, &tools, &tools, true, false, false).await;
    assert!(messages[0].content.content_text_only().contains(crate::chat::prompt_snippets::CODE_MODE_CALLS));
}

#[tokio::test]
async fn subchat_reactive_compaction_uses_admitted_scope_after_trace_owner_removal() {
    use crate::subchat::{run_subchat, test_support::minimal_config, TraceParent};
    use crate::yaml_configs::mode_scope::ModeScope;
    let (_temp, app, a, b) = two_projects().await;
    for (root, marker) in [(&a, "COMPACTION-A"), (&b, "COMPACTION-B")] {
        let dir = root.join(".refact/subagents");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mode_transition.yaml"), format!(
            "schema_version: 1\nid: mode_transition\nsubchat:\n  n_ctx: 32768\n  max_new_tokens: 512\nmessages:\n  user_template: '{marker} {{target_mode}}'\n"
        )).unwrap();
    }
    // two_projects already committed both registries, before these overrides existed.
    invalidate_customization_caches(&app.gcx, false);
    publish(&app).await;
    commit_registry(&app, &b).await;
    for (root, marker) in [(&a, "COMPACTION-A"), (&b, "COMPACTION-B")] {
        let committed = crate::yaml_configs::mode_scope::committed_subagent_config(
            &app.gcx, &ModeScope::Project(root.clone()), "mode_transition", None,
        ).await.unwrap();
        assert_eq!(committed.messages.user_template.as_deref(), Some(format!("{marker} {{target_mode}}").as_str()));
    }
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider = provider_with_responses(&app, "compaction-scope", true, Some(responses)).await;
    let root_id = "compaction-a-trace-owner";
    let root = chat(&app, root_id, GOVERNED_MODE, &provider.model_id, false, Some(&a)).await;
    let mut config = minimal_config("compaction-b-child", "compaction-b-parent");
    config.n_ctx = 32768;
    config.stateful = false;
    config.model = provider.model_id.clone();
    config.mode = GOVERNED_MODE.into();
    config.trace_parent = TraceParent::rooted("compaction-b-parent", root_id);
    config.bound_scope = Some(ModeScope::Project(b));
    let gcx = app.gcx.clone();
    let mut run = AbortOnDropHandle::new(tokio::spawn(async move {
        run_subchat(gcx, vec![
            ChatMessage::new("system".into(), "EXACT-B-CHILD-SYSTEM".into()),
            ChatMessage::new("user".into(), "Finish the task".into()),
        ], config).await
    }));
    let first = provider.next_request("the first child turn").await;
    assert_runtime_instruction(&first, "EXACT-B-CHILD-SYSTEM");
    assert!(app.chat.sessions.write().await.remove_if_owner(root_id, &root).is_some());
    let rejection = r#"{"error":{"message":"This model's maximum context length was exceeded","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
    respond.send(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rejection}", rejection.len())).unwrap();

    let analysis = tokio::select! {
        biased;
        request = provider.next_request("reactive reconstruction") => request,
        result = &mut run => panic!("child finished before reactive reconstruction: {:?}", result.map(|result| result.map(|_| ()))),
    };
    assert_base_system_prompt(&analysis);
    let analysis_context = wire_context(&analysis, "user");
    assert_eq!(analysis_context.matches(&format!(
        "COMPACTION-B {GOVERNED_MODE}\nCaller preservation hints (source-grounded only): "
    )).count(), 1, "{analysis}");
    assert!(!analysis.to_string().contains("COMPACTION-A"), "{analysis}");
    let success = |content: &str| {
        let delta = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
        let body = format!("data: {delta}\n\ndata: [DONE]\n\n");
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    };
    respond.send(success("<summary>Continue the task.</summary><handoff_message>Finish the task.</handoff_message>")).unwrap();
    let retry = provider.next_request("the single compacted child retry").await;
    assert_runtime_instruction(&retry, "EXACT-B-CHILD-SYSTEM");
    assert_runtime_instruction(&retry, "Continue the task.");
    assert_eq!(retry["tools"], first["tools"], "compaction changed static declarations");
    assert!(!retry.to_string().contains("COMPACTION-A"), "{retry}");
    respond.send(success("done")).unwrap();
    let result = tokio::time::timeout(TIMEOUT, run).await.unwrap().unwrap().unwrap();
    assert_eq!(result.messages.last().unwrap().content.content_text_only(), "done");
    assert_eq!(provider.connections.load(Ordering::SeqCst), 3);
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

#[tokio::test]
async fn warm_send_never_waits_for_the_registry_loads_its_catalog_performs() {
    let (_temp, app, a, b) = two_projects().await;
    let mut provider = provider(&app, "catalog-load").await;
    let warm = chat(
        &app,
        "catalog-load-warm",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &warm).await;
    assert_governed_prompt_only(
        &provider.next_request("the warm turn").await,
        GOVERNING_PROMPT,
    );
    finish(turn).await;

    // An unrelated customization save; every registry reload, the catalog's included, is held.
    let held_a =
        crate::yaml_configs::customization_registry::tests::hold_registry_loads(&app.gcx, &a);
    let held_b =
        crate::yaml_configs::customization_registry::tests::hold_registry_loads(&app.gcx, &b);
    invalidate_customization_caches(&app.gcx, false);
    let session = chat(
        &app,
        "catalog-load",
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&b),
    )
    .await;
    let turn = spawn_turn(&app, &session).await;
    let request = provider
        .next_request("a warm Send while every registry reload is held")
        .await;
    assert_governed_prompt_only(&request, GOVERNING_PROMPT);
    finish(turn).await;
    held_a.close();
    held_b.close();
}

#[tokio::test]
async fn a_worktree_catalog_offers_its_projects_tools() {
    let (_temp, app, _a, b) = two_projects().await;
    write_mode(&b, "b_only_fixture", "B-ONLY-PROMPT-51ad", &[]);
    invalidate_customization_caches(&app.gcx, false);
    commit_registry(&app, &b).await;
    publish(&app).await;
    let worktree = register_worktree(&app, &b, "wt-catalog").await;
    let root = worktree.root.to_string_lossy().into_owned();
    let catalog = app
        .tool_registry
        .acquire_tool_catalog_with_intent(
            "b_only_fixture",
            None,
            Some(&root),
            refact_runtime_api::ToolCatalogIntent::Policy,
        )
        .await;
    let names = catalog
        .index
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    assert!(names.contains("cat") && names.contains("tree"), "{names:?}");
}

#[test]
fn preamble_hooks_are_removed_with_their_guard() {
    use super::preamble_hooks::{at, set};
    let hook: Hook = Arc::new(|| async {}.boxed());
    let installed = set("hook-guard-chat", Point::BeforeDispatch, hook);
    assert!(at("hook-guard-chat", Point::BeforeDispatch).is_some());
    assert!(at("hook-guard-chat", Point::BeforeInstall).is_none());
    drop(installed);
    assert!(at("hook-guard-chat", Point::BeforeDispatch).is_none());
}

// Confirmed-draft receipt tests from the reviewed G integration.
pub(super) mod confirmed {
    use super::*;
    use std::cell::RefCell;
    use tokio::sync::oneshot;

    const PROMPT: &str = "Test preamble under a committed workspace mode.";

    tokio::task_local! {
        static INSTALL_GATE: RefCell<Option<(oneshot::Sender<String>, oneshot::Receiver<()>)>>;
    }

    pub(in crate::chat::generation) async fn before_install(messages: &[ChatMessage]) {
        let Some((entered, release)) = INSTALL_GATE
            .try_with(|gate| gate.borrow_mut().take())
            .ok()
            .flatten()
        else {
            return;
        };
        let head = messages.first().expect("prepared preamble");
        assert_eq!(head.role, "system");
        assert_eq!(head.content.content_text_only(), crate::chat::prompts::BASE_SYSTEM_PROMPT);
        let prompt = messages.iter().find(|message| {
            message.role == "cd_instruction" && message.content.content_text_only().contains(PROMPT)
        }).expect("prepared committed mode context");
        entered.send(prompt.content.content_text_only()).unwrap();
        release.await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum Movement {
        None,
        Task,
        Files,
        Integration,
        SamePrivacy,
        Mode,
        Head,
        Privacy,
        Caps,
        Owner,
        Shutdown,
        Cancel,
    }

    impl Movement {
        fn retains_prompt(self) -> bool {
            matches!(
                self,
                Self::None | Self::Task | Self::Files | Self::Integration | Self::SamePrivacy
            )
        }

        async fn advance(self, app: &AppState, session: &Arc<AMutex<ChatSession>>) {
            let gcx = &app.gcx;
            match self {
                Self::None => (),
                Self::Task => {
                    gcx.task_events_seq
                        .as_ref()
                        .unwrap()
                        .fetch_add(1, Ordering::AcqRel);
                }
                Self::Files => gcx.preamble_cache.invalidate_files(),
                Self::Integration => gcx.tool_catalog_generations.advance_integrations(),
                Self::SamePrivacy => {
                    let mut current = gcx.privacy_settings.write().unwrap();
                    let equivalent = crate::privacy::PrivacySettings {
                        privacy_rules: crate::privacy::FilePrivacySettings {
                            blocked: current.privacy_rules.blocked.clone(),
                            only_send_to_servers_I_control: current
                                .privacy_rules
                                .only_send_to_servers_I_control
                                .clone(),
                        },
                        loaded_ts: current.loaded_ts + 1,
                    };
                    *current = Arc::new(equivalent);
                }
                Self::Mode => {
                    let mut live = session.lock().await;
                    live.thread.mode = "agent".into();
                    // Change the actual turn mode, not just the stored next-turn setting.
                    if live.has_pending_settings_dispatch() {
                        let ordinary =
                            Arc::new(instant_settings::PinnedOrdinary::capture(&live.thread));
                        live.settings.get_mut().unwrap().turn_settings = Some(ordinary);
                    }
                }
                Self::Head => {
                    let mut live = session.lock().await;
                    let old = live.messages.last().unwrap().message_id.clone();
                    live.remove_message(&old).unwrap();
                    live.add_message(ChatMessage::new("user".into(), "Replacement head".into()));
                }
                Self::Privacy => {
                    let mut privacy = crate::privacy::PrivacySettings::default();
                    privacy.privacy_rules.blocked.push("**/AGENTS.md".into());
                    *gcx.privacy_settings.write().unwrap() = Arc::new(privacy);
                    gcx.tool_catalog_generations.advance_privacy();
                }
                Self::Caps => {
                    gcx.published_chat_caps.store(None);
                    gcx.tool_catalog_generations.advance_capabilities();
                }
                Self::Owner => {
                    let id = session.lock().await.chat_id.clone();
                    let replacement = Arc::new(AMutex::new(ChatSession::new(id.clone())));
                    let old = app
                        .chat
                        .sessions
                        .write()
                        .await
                        .insert(id, replacement)
                        .unwrap();
                    assert!(Arc::ptr_eq(&old, session));
                }
                Self::Shutdown => gcx.shutdown.cancel(),
                Self::Cancel => session.lock().await.cancel_execution(),
            }
        }
    }

    async fn exercise(movement: Movement) {
        use crate::yaml_configs::customization_registry::get_project_registry;
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut registry = get_project_registry(gcx.clone()).await.unwrap();
        let mut mode = registry.modes["agent"].clone();
        mode.id = "test-preamble".into();
        mode.prompt = PROMPT.into();
        registry.modes.insert(mode.id.clone(), mode);
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(dir.path().to_path_buf(), registry);

        let id = Uuid::new_v4().to_string();
        let mut live = ChatSession::new(id.clone());
        live.thread.model = instant_settings::install_test_send_caps(&app).await;
        live.thread.mode = "test-preamble".into();
        live.thread.include_project_info = false;
        live.work_project_root = Some(dir.path().to_path_buf());
        live.add_message(ChatMessage::new(
            "user".into(),
            "Question for preamble admission".into(),
        ));
        let session = Arc::new(AMutex::new(live));
        app.chat.sessions.write().await.insert(id, session.clone());

        let (entered, computed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let install = INSTALL_GATE.scope(
            RefCell::new(Some((entered, release))),
            ensure_session_preamble(app.clone(), session.clone()),
        );
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(install, async {
                assert!(computed
                    .await
                    .expect("preamble never computed")
                    .contains(PROMPT));
                movement.advance(&app, &session).await;
                resume.send(()).unwrap();
            })
        })
        .await
        .expect("compute/apply must complete without waiting for a refresh");

        let live = session.lock().await;
        let prompt = live
            .messages
            .first()
            .filter(|message| message.role == "system");
        if movement.retains_prompt() {
            assert!(outcome.is_ok());
            assert!(prompt.is_some_and(|message| message.content.content_text_only() == crate::chat::prompts::BASE_SYSTEM_PROMPT));
            assert!(live.messages.iter().any(|message| {
                message.role == "cd_instruction" && message.content.content_text_only().contains(PROMPT)
            }), "{movement:?} discarded the computed mode context");
        } else {
            assert!(outcome.is_err());
            assert!(prompt.is_none(), "{movement:?} installed a stale system prompt");
            assert!(live.messages.iter().all(|message| {
                message.role != "cd_instruction" || !message.content.content_text_only().contains(PROMPT)
            }), "{movement:?} installed stale mode context");
        }
    }

    macro_rules! install_test {
        ($name:ident, $movement:ident) => {
            #[tokio::test]
            async fn $name() {
                exercise(Movement::$movement).await;
            }
        };
    }

    install_test!(unchanged_sends_the_pinned_prompt, None);
    install_test!(unrelated_task_keeps_the_pinned_prompt, Task);
    install_test!(unrelated_files_keep_the_pinned_prompt, Files);
    install_test!(unrelated_integration_keeps_the_pinned_prompt, Integration);
    install_test!(mode_change_stops_before_provider, Mode);
    install_test!(head_change_stops_before_provider, Head);
    install_test!(privacy_change_stops_before_provider, Privacy);
    install_test!(caps_change_stops_before_provider, Caps);
    install_test!(owner_change_stops_before_provider, Owner);
    install_test!(shutdown_stops_before_install, Shutdown);
    install_test!(cancellation_stops_before_install, Cancel);

    async fn exercise_wire(movement: Movement) {
        use crate::chat::generation_retry_tests::generation_fixture;
        use crate::http::routers::v1::client_state::refresh::FreshChatModes;
        use crate::yaml_configs::customization_registry::get_project_registry;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, session) = generation_fixture(listener.local_addr().unwrap()).await;
        let root = tempfile::tempdir().unwrap();
        let root_path = dunce::canonicalize(root.path()).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_path.clone()];
        let mut registry = get_project_registry(app.gcx.clone()).await.unwrap();
        let mut mode = registry.modes["agent"].clone();
        mode.id = "test-preamble".into();
        mode.prompt = PROMPT.into();
        registry.modes.insert(mode.id.clone(), mode);
        let modes = Arc::new(FreshChatModes {
            registry: Arc::new(registry),
            policy_id: 1,
            storage_root: root_path.clone(),
            has_workspace: true,
            effective_project_root: Some(root_path.clone()),
        });
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        {
            let mut live = session.lock().await;
            let system = live.messages[0].message_id.clone();
            live.remove_message(&system).unwrap();
            live.thread.mode = "test-preamble".into();
            live.thread.auto_enrichment_enabled = Some(false);
            live.thread.code_mode_enabled = Some(false);
            live.work_project_root = Some(root_path);
            let mut pin = instant_settings::SendPin::admit(&live, "preamble-wire", [0; 32]);
            pin.refresh_before_preparation(&live, Ok(caps));
            pin.settings.committed_modes = Some(modes);
            live.attach_send_dispatch(pin);
        }
        let (entered, computed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let turn = INSTALL_GATE.scope(RefCell::new(Some((entered, release))), async {
            let prepared = prepare_session_preamble_and_knowledge(app.clone(), session.clone()).await;
            start_generation_with_enrichment(app.clone(), session.clone(), prepared).await;
        });
        let drive = async {
            tokio::join!(turn, async {
                assert!(computed
                    .await
                    .expect("wire preamble never computed")
                    .contains(PROMPT));
                movement.advance(&app, &session).await;
                resume.send(()).unwrap();
            });
        };
        let observed = observe_wire(
            &listener,
            drive,
            movement.retains_prompt(),
            &format!("{movement:?}"),
        )
        .await;
        if movement.retains_prompt() {
            let wire = observed.expect("admitted turn must send its prompt");
            assert_runtime_instruction(&wire, PROMPT);
        } else {
            assert!(observed.is_none());
            assert!(!session
                .lock()
                .await
                .messages
                .iter()
                .any(|message| message.role == "system" || (message.role == "cd_instruction"
                    && message.content.content_text_only().contains(PROMPT))));
        }
    }

    #[tokio::test]
    async fn unrelated_refresh_preserves_pinned_system_prompt_on_wire() {
        for movement in [
            Movement::Task,
            Movement::Files,
            Movement::Integration,
            Movement::SamePrivacy,
        ] {
            exercise_wire(movement).await;
        }
    }

    #[tokio::test]
    async fn material_change_refuses_before_any_provider_connection() {
        for movement in [
            Movement::Mode,
            Movement::Head,
            Movement::Privacy,
            Movement::Caps,
            Movement::Owner,
            Movement::Shutdown,
            Movement::Cancel,
        ] {
            exercise_wire(movement).await;
        }
    }

    async fn observe_wire(
        listener: &tokio::net::TcpListener,
        drive: impl std::future::Future<Output = ()>,
        expect_connection: bool,
        label: &str,
    ) -> Option<serde_json::Value> {
        use crate::chat::generation_retry_tests::read_provider_request;
        use futures::FutureExt;
        use tokio::io::AsyncWriteExt;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::pin!(drive);
            tokio::select! {
                biased;
                connection = listener.accept() => {
                    let (mut socket, _) = connection.unwrap();
                    assert!(expect_connection, "{label} reached a provider connection");
                    let request = async {
                        let body = read_provider_request(&mut socket).await;
                        let response = concat!(
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"reply\"}}]}\n\n",
                            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n",
                        );
                        socket.write_all(format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                            response.len(),
                        ).as_bytes()).await.unwrap();
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
                    };
                    let (wire, ()) = tokio::join!(request, drive);
                    Some(wire)
                }
                () = &mut drive => {
                    assert!(listener.accept().now_or_never().is_none(), "{label} left a pending connection");
                    None
                }
            }
        }).await.expect("preamble admission and first request must terminate")
    }

    #[derive(Clone, Copy, Debug)]
    enum DraftRace {
        BeforeCompute,
        AfterCompute,
        EquivalentPublication,
        RootChanged,
        RootChangedAfterCompute,
        RootAdded,
        RootAddedAfterCompute,
        RootRemoved,
        EquivalentRootAlias,
        WarmAliasRetargeted,
        MemoryScope,
        MultiRootMemoryScope,
        FrozenMemoryScope,
        NestedMemoryScope,
        NestedMultiRootMemoryScope,
        MultiRootUnchanged,
        RootUnchanged,
        RootLocalRefresh,
    }

    async fn confirmed_draft_wire(race: DraftRace) {
        use crate::chat::draft_settings;
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use crate::global_context::tests::install_stamped_caps;
        use crate::providers::xai_oauth::XAIOAuthProvider;
        use crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test;
        use tokio::net::TcpListener;

        const MODEL: &str = "xai_oauth/model";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let root_a = dunce::canonicalize(root.path()).unwrap();
        let nested = matches!(
            race,
            DraftRace::NestedMemoryScope | DraftRace::NestedMultiRootMemoryScope
        );
        let root_b = if nested {
            let child = root_a.join(".child-workspace");
            std::fs::create_dir(&child).unwrap();
            dunce::canonicalize(child).unwrap()
        } else {
            dunce::canonicalize(foreign.path()).unwrap()
        };
        let admitted_b_memory = matches!(
            race,
            DraftRace::MultiRootMemoryScope | DraftRace::NestedMultiRootMemoryScope
        );
        const A_INSTRUCTION: &str = "Instructions scoped to the receipt workspace";
        const B_INSTRUCTION: &str = "Harmless instruction unique to workspace B";
        const B_MEMORY: &str = "Harmless indexed memory unique to workspace B";
        const A_MEMORY: &str = "Indexed preference belonging to workspace A";
        const GLOBAL_MEMORY: &str = "Indexed preference intentionally stored in global config";
        write_mode(&root_a, "receipt-mode", PROMPT, &[]);
        std::fs::write(root.path().join("AGENTS.md"), A_INSTRUCTION).unwrap();
        let alias_dir = tempfile::tempdir().unwrap();
        let alias = alias_dir.path().join("workspace-alias");
        let initial_folders = if matches!(race, DraftRace::WarmAliasRetargeted) {
            use crate::chat::{preamble_cache::Revision, system_context::gather_preamble_context};
            std::fs::write(root_b.join("AGENTS.md"), B_INSTRUCTION).unwrap();
            link_directory(&root_b, &alias);
            *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![alias.clone()];
            let warm = Revision::read(&app.gcx);
            let discovery = app
                .gcx
                .preamble_cache
                .discovery_at(&app.gcx, &crate::yaml_configs::mode_scope::ModeScope::Global, warm.discovery_roots().to_vec(), Some(&warm))
                .await
                .unwrap();
            let (files, _) = gather_preamble_context(app.gcx.clone(), &[], Some(&discovery)).await;
            assert!(files
                .iter()
                .any(|file| std::path::Path::new(&file.file_path) == root_b.join("AGENTS.md")));
            assert!(std::sync::Arc::ptr_eq(
                &discovery,
                &app.gcx
                    .preamble_cache
                    .discovery_at(&app.gcx, &crate::yaml_configs::mode_scope::ModeScope::Global, warm.discovery_roots().to_vec(), Some(&warm))
                    .await
                    .unwrap()
            ));
            unlink_directory(&alias);
            link_directory(&root_a, &alias);
            let current = Revision::read(&app.gcx);
            assert!(warm.same_workspace(&app.gcx) && warm.same_registry(&current));
            assert_eq!(dunce::canonicalize(&alias).unwrap(), root_a);
            vec![alias]
        } else if matches!(
            race,
            DraftRace::MultiRootUnchanged
                | DraftRace::MultiRootMemoryScope
                | DraftRace::NestedMultiRootMemoryScope
        ) {
            vec![root_a.clone(), root_b.clone()]
        } else {
            vec![root_a.clone()]
        };
        let memory_scope = matches!(
            race,
            DraftRace::MemoryScope
                | DraftRace::MultiRootMemoryScope
                | DraftRace::FrozenMemoryScope
                | DraftRace::NestedMemoryScope
                | DraftRace::NestedMultiRootMemoryScope
        );
        if memory_scope {
            let global = crate::memories::get_global_knowledge_dir(app.gcx.clone()).await;
            let local = |root: &std::path::Path| root.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
            let mut config =
                crate::yaml_configs::project_information::ProjectInformationConfig::default();
            config.sections.memories.max_items = Some(if admitted_b_memory { 3 } else { 2 });
            std::fs::write(
                root_a.join(".refact/project_information.yaml"),
                serde_yaml::to_string(&config).unwrap(),
            )
            .unwrap();
            if !nested {
                std::fs::write(root_b.join("AGENTS.md"), B_INSTRUCTION).unwrap();
            }
            if nested {
                assert!(root_b.starts_with(&root_a));
                assert!(!local(&root_b).starts_with(local(&root_a)));
            }
            // Index B while it is live; do not evict stale entries when confirming A.
            *app.gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![root_a.clone(), root_b.clone()];
            for (directory, tag, date, marker) in [
                (local(&root_a), "preference", "2020-01-01", A_MEMORY),
                (global, "preference", "2021-01-01", GLOBAL_MEMORY),
                (local(&root_b), "lesson", "2022-01-01", B_MEMORY),
            ] {
                std::fs::create_dir_all(&directory).unwrap();
                let path = directory.join("selection-note.md");
                std::fs::write(&path, format!("---\ntitle: {tag} {date}\ntags: [{tag}]\ncreated_at: '{date}'\n---\n{marker}\n")).unwrap();
                assert!(
                    crate::knowledge_index::refresh_knowledge_index_path(app.gcx.clone(), &path, false)
                        .await
                );
                assert_eq!(
                    app.gcx
                        .knowledge_index
                        .lock()
                        .await
                        .card_for_path(&path)
                        .unwrap()
                        .file_path,
                    path
                );
            }
            let unscoped = crate::memories::load_memories_by_tags_from_index(
                app.gcx.clone(),
                &["preference", "lesson"],
                2,
            )
            .await;
            assert_eq!(
                unscoped
                    .iter()
                    .map(|memo| memo.content.as_str())
                    .collect::<Vec<_>>(),
                [B_MEMORY, GLOBAL_MEMORY]
            );
        }
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = initial_folders;
        commit_registry(&app, &root_a).await;
        publish_current_modes_for_test(&app.gcx).await;
        let (epoch, authority) = {
            let mut provider = XAIOAuthProvider::default();
            provider.enabled = true;
            provider.enabled_models.push("model".into());
            provider.oauth_tokens.access_token = "account-a".into();
            provider.oauth_tokens.expires_at = i64::MAX;
            let mut registry = app.gcx.providers.write().await;
            registry.add(Box::new(provider));
            (
                registry.auth_epoch("xai_oauth").unwrap(),
                registry.model_authority("xai_oauth", "model").unwrap(),
            )
        };
        let mut caps = CodeAssistantCaps::default();
        caps.defaults.chat_default_model = MODEL.into();
        caps.chat_models.insert(
            MODEL.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: MODEL.into(),
                    name: "model".into(),
                    enabled: true,
                    n_ctx: 32_768,
                    endpoint: format!(
                        "http://{}/v1/chat/completions",
                        listener.local_addr().unwrap()
                    ),
                    wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    api_key: "account-a".into(),
                    extra_headers: [
                        (
                            crate::providers::oauth_refresh::OAUTH_AUTH_EPOCH_HEADER.into(),
                            epoch.to_string(),
                        ),
                        (
                            crate::caps::caps::MODEL_BASE_PROVIDER_HEADER.into(),
                            "xai_oauth".into(),
                        ),
                    ]
                    .into(),
                    ..Default::default()
                },
                max_output_tokens: Some(8192),
                ..Default::default()
            }),
        );
        let published_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        install_stamped_caps(&app.gcx, Arc::new(caps.clone()), published_at).await;
        let chat_id = Uuid::new_v4().to_string();
        let resolved = draft_settings::resolve(&app, &chat_id, refact_chat_api::ResolveDraftSettingsRequest {
            client_request_id: "confirm-draft".into(),
            mode: Some("receipt-mode".into()), model: Some(MODEL.into()), draft_settings_token: None,
            patch: Some(json!({"include_project_info": true, "auto_enrichment_enabled": false, "code_mode_enabled": false})),
        }).await.unwrap_or_else(|error| panic!("{}", error.wire().2));
        let receipt = app
            .gcx
            .draft_settings
            .get(&chat_id, resolved["draft_settings_token"].as_str().unwrap())
            .unwrap_or_else(|error| panic!("{}", error.wire().2));
        assert_eq!(receipt.provider_pin(MODEL).account(), Some(epoch));
        assert_eq!(receipt.published.model_authority(MODEL), Some(authority));
        let mut live = ChatSession::new(chat_id.clone());
        live.thread = receipt.thread.clone();
        live.work_project_root = receipt.effective_project_root.clone();
        let mut send = instant_settings::SendPin::admit(&live, "confirmed-send", [0; 32]);
        send.settings.draft_receipt = Some(receipt.clone());
        send.settings.committed_modes = live.select_send_modes(&app.gcx);
        send.refresh_before_preparation(&live, Ok(receipt.caps.clone()));
        assert!(send.caps_error.is_none());
        live.append_admitted_input(ChatMessage::new(
            "user".into(),
            "Receipt race question".into(),
        ));
        live.attach_send_dispatch(send);
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id, session.clone());

        match race {
            DraftRace::RootRemoved => {
                app.gcx
                    .documents_state
                    .workspace_folders
                    .lock()
                    .unwrap()
                    .clear();
            }
            DraftRace::EquivalentRootAlias => {
                *app.gcx.documents_state.workspace_folders.lock().unwrap() =
                    vec![root_a.join("."), root_a.clone()];
            }
            DraftRace::RootChanged | DraftRace::RootAdded | DraftRace::MultiRootUnchanged => {
                let instructions = root_b.join("AGENTS.md");
                std::fs::write(&instructions, B_INSTRUCTION).unwrap();
                let folders = if matches!(race, DraftRace::RootChanged) {
                    vec![root_b.clone()]
                } else {
                    vec![root_a.clone(), root_b.clone()]
                };
                if !matches!(race, DraftRace::MultiRootUnchanged) {
                    *app.gcx.documents_state.workspace_folders.lock().unwrap() = folders.clone();
                }
                assert_eq!(
                    crate::http::routers::v1::client_state::refresh::effective_fresh_chat_root(
                        &app.gcx, &folders,
                    ),
                    folders.first().cloned(),
                );
                let knowledge_dir = root_b.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
                std::fs::create_dir_all(&knowledge_dir).unwrap();
                let memory = knowledge_dir.join("foreign-memory.md");
                std::fs::write(&memory, format!("---\ntitle: Foreign fixture memory\ntags: [preference]\nkind: domain\n---\n{B_MEMORY}\n")).unwrap();
                assert!(
                    crate::knowledge_index::refresh_knowledge_index_path(
                        app.gcx.clone(),
                        &memory,
                        false
                    )
                    .await
                );
                let revision = crate::chat::preamble_cache::Revision::read(&app.gcx);
                let discovery = app
                    .gcx
                    .preamble_cache
                    .discovery_at(&app.gcx, &crate::yaml_configs::mode_scope::ModeScope::Global, revision.discovery_roots().to_vec(), Some(&revision))
                    .await
                    .unwrap();
                let (files, memories) = crate::chat::system_context::gather_preamble_context(
                    app.gcx.clone(),
                    &[],
                    Some(&discovery),
                )
                .await;
                assert!(files
                    .iter()
                    .any(|file| std::path::Path::new(&file.file_path) == instructions));
                assert_eq!(
                    files
                        .iter()
                        .any(|file| std::path::Path::new(&file.file_path) == root_a.join("AGENTS.md")),
                    !matches!(race, DraftRace::RootChanged),
                );
                assert!(memories.expect("the fixture index is not held")
                    .iter()
                    .any(|memo| memo.file_path.as_deref() == Some(memory.as_path())
                        && memo.content.contains(B_MEMORY)));
                assert_eq!(
                    receipt.effective_project_root.as_deref(),
                    Some(root_a.as_path())
                );
                assert_eq!(
                    session.lock().await.work_project_root.as_deref(),
                    Some(root_a.as_path())
                );
            }
            DraftRace::BeforeCompute => {
                {
                    let mut providers = app.gcx.providers.write().await;
                    providers
                        .get_mut_for_model_selection("xai_oauth")
                        .unwrap()
                        .as_any_mut()
                        .downcast_mut::<XAIOAuthProvider>()
                        .unwrap()
                        .custom_models
                        .insert(
                            "model".into(),
                            refact_core::provider_types::CustomModelConfig {
                                n_ctx: Some(65_536),
                                ..Default::default()
                            },
                        );
                    assert_ne!(
                        providers.model_authority("xai_oauth", "model"),
                        Some(authority)
                    );
                }
                Arc::make_mut(caps.chat_models.get_mut(MODEL).unwrap())
                    .base
                    .n_ctx = 65_536;
                install_stamped_caps(&app.gcx, Arc::new(caps), published_at).await;
            }
            DraftRace::EquivalentPublication => {
                let mut unrelated = (*caps.chat_models[MODEL]).clone();
                unrelated.base.id = "other/model".into();
                caps.chat_models
                    .insert(unrelated.base.id.clone(), Arc::new(unrelated));
                install_stamped_caps(&app.gcx, Arc::new(caps), published_at).await;
            }
            DraftRace::AfterCompute
            | DraftRace::RootChangedAfterCompute
            | DraftRace::RootAddedAfterCompute
            | DraftRace::WarmAliasRetargeted
            | DraftRace::MemoryScope
            | DraftRace::MultiRootMemoryScope
            | DraftRace::FrozenMemoryScope
            | DraftRace::NestedMemoryScope
            | DraftRace::NestedMultiRootMemoryScope
            | DraftRace::RootUnchanged
            | DraftRace::RootLocalRefresh => {}
        }
        let current = app.gcx.published_chat_caps.load_full().unwrap();
        assert_eq!(current.raw_project_root, receipt.published.raw_project_root);
        assert_eq!(
            Arc::ptr_eq(&current, &receipt.published),
            !matches!(
                race,
                DraftRace::BeforeCompute | DraftRace::EquivalentPublication
            )
        );
        assert_eq!(
            current.model_authority(MODEL) == Some(authority),
            !matches!(race, DraftRace::BeforeCompute)
        );

        let run_turn = async {
            let prepared = prepare_session_preamble_and_knowledge(app.clone(), session.clone()).await;
            start_generation_with_enrichment(app.clone(), session.clone(), prepared).await;
        };
        let drive = async {
            if matches!(race, DraftRace::FrozenMemoryScope) {
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                tokio::join!(
                    STREAM_CLAIM_GATE.scope((entered.clone(), release.clone()), run_turn),
                    async {
                        entered.notified().await;
                        let persisted = serde_json::to_string(&session.lock().await.messages).unwrap();
                        assert!(
                            persisted.contains(PROMPT) && persisted.contains(A_INSTRUCTION),
                            "preamble must be installed before this gate: {persisted}"
                        );
                        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
                            vec![root_b.clone()];
                        app.gcx.preamble_cache.invalidate_files();
                        release.notify_one();
                    }
                );
            } else if matches!(
                race,
                DraftRace::AfterCompute
                    | DraftRace::RootChangedAfterCompute
                    | DraftRace::RootAddedAfterCompute
                    | DraftRace::RootLocalRefresh
            ) {
                let (entered, computed) = oneshot::channel();
                let (resume, release) = oneshot::channel();
                tokio::join!(
                    INSTALL_GATE.scope(RefCell::new(Some((entered, release))), run_turn),
                    async {
                        assert!(computed.await.unwrap().contains(PROMPT));
                        if matches!(race, DraftRace::RootLocalRefresh) {
                            app.gcx.preamble_cache.invalidate_files();
                            app.gcx.tool_catalog_generations.advance_integrations();
                            resume.send(()).unwrap();
                            return;
                        }
                        if matches!(
                            race,
                            DraftRace::RootChangedAfterCompute | DraftRace::RootAddedAfterCompute
                        ) {
                            let folders = if matches!(race, DraftRace::RootAddedAfterCompute) {
                                vec![root_a.clone(), root_b.clone()]
                            } else {
                                vec![root_b.clone()]
                            };
                            *app.gcx.documents_state.workspace_folders.lock().unwrap() = folders;
                            resume.send(()).unwrap();
                            return;
                        }
                        let mut providers = app.gcx.providers.write().await;
                        providers
                            .get_mut_for_oauth_rotation("xai_oauth", false)
                            .unwrap()
                            .as_any_mut()
                            .downcast_mut::<XAIOAuthProvider>()
                            .unwrap()
                            .oauth_tokens
                            .access_token = "account-b".into();
                        assert_ne!(providers.auth_epoch("xai_oauth"), Some(epoch));
                        assert_eq!(
                            providers.model_authority("xai_oauth", "model"),
                            Some(authority)
                        );
                        drop(providers);
                        resume.send(()).unwrap();
                    }
                );
            } else {
                run_turn.await;
            }
        };
        let positive = matches!(
            race,
            DraftRace::EquivalentPublication
                | DraftRace::MultiRootUnchanged
                | DraftRace::EquivalentRootAlias
                | DraftRace::WarmAliasRetargeted
                | DraftRace::MemoryScope
                | DraftRace::MultiRootMemoryScope
                | DraftRace::FrozenMemoryScope
                | DraftRace::NestedMemoryScope
                | DraftRace::NestedMultiRootMemoryScope
                | DraftRace::RootUnchanged
                | DraftRace::RootLocalRefresh
        );
        let wire = observe_wire(&listener, drive, positive, &format!("{race:?}")).await;
        if positive {
            let wire = wire.expect("an unchanged receipt authority must send the confirmed draft");
            assert_runtime_instruction(&wire, PROMPT);
            if memory_scope {
                let persisted = serde_json::to_string(&session.lock().await.messages).unwrap();
                let sent = wire["messages"].to_string();
                let admitted_b = admitted_b_memory;
                for (source, text) in [("persisted", &persisted), ("wire", &sent)] {
                    assert!(
                        text.contains(A_MEMORY)
                            && text.contains(GLOBAL_MEMORY)
                            && text.contains(B_MEMORY) == admitted_b,
                        "{race:?} {source} memory scope: {text}"
                    );
                    assert!(
                        text.contains(A_INSTRUCTION)
                            && text.contains(B_INSTRUCTION) == (admitted_b && !nested),
                        "{race:?} {source} instruction scope: {text}"
                    );
                }
            }
            if matches!(race, DraftRace::WarmAliasRetargeted) {
                assert_eq!(
                    receipt.effective_project_root.as_deref(),
                    Some(root_a.as_path())
                );
                let persisted = serde_json::to_string(&session.lock().await.messages).unwrap();
                let sent = wire["messages"].to_string();
                assert!(
                    persisted.contains(A_INSTRUCTION) && !persisted.contains(B_INSTRUCTION),
                    "persisted context must be A only: {persisted}; provider wire: {sent}"
                );
                assert!(
                    sent.contains(A_INSTRUCTION) && !sent.contains(B_INSTRUCTION),
                    "provider wire context must be A only: {sent}"
                );
            }
            if matches!(race, DraftRace::MultiRootUnchanged) {
                let text = wire["messages"].to_string();
                assert!(
                    text.contains(A_INSTRUCTION)
                        && text.contains(B_INSTRUCTION)
                        && text.contains(B_MEMORY),
                    "{wire}"
                );
            }
        } else {
            assert!(wire.is_none());
            let live = session.lock().await;
            assert!(
                !live
                    .messages
                    .iter()
                    .any(|message| matches!(message.role.as_str(), "system" | "context_file")
                        || (message.role == "cd_instruction" && message.content.content_text_only().contains(PROMPT))),
                "{race:?} persisted preamble for an invalid receipt: {:?}",
                live.messages
                    .iter()
                    .map(|message| &message.role)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn confirmed_draft_local_overflow_refuses_endpoint_change_before_reconstruction() {
        confirmed_draft_local_overflow(true).await;
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn confirmed_draft_local_overflow_sends_reconstruction_to_unchanged_endpoint() {
        confirmed_draft_local_overflow(false).await;
    }

    async fn confirmed_draft_local_overflow(replace_endpoint: bool) {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use crate::chat::{draft_settings, stream_core::PROVIDER_CHANGED};
        use crate::global_context::tests::install_stamped_caps;
        use crate::yaml_configs::mode_scope::{committed_subagent_config, ModeScope};
        use crate::providers::litellm::LiteLLMProvider;
        use tokio::net::TcpListener;

        const MODEL: &str = "litellm/overflow-test";
        let previous = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let provider = |address| LiteLLMProvider {
            endpoint: format!("http://{address}"),
            api_key: "loopback-fixture-key".into(),
            enabled: true,
            enabled_models: vec!["overflow-test".into()],
            ..Default::default()
        };
        app.gcx.providers.write().await.add(Box::new(provider(previous.local_addr().unwrap())));
        let mut caps = CodeAssistantCaps::default();
        caps.defaults.chat_default_model = MODEL.into();
        caps.chat_models.insert(MODEL.into(), Arc::new(ChatModelRecord {
            base: BaseModelRecord {
                id: MODEL.into(),
                name: "overflow-test".into(),
                enabled: true,
                n_ctx: 128_000,
                endpoint: format!("http://{}/v1/chat/completions", previous.local_addr().unwrap()),
                wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                tokenizer: "fake".into(),
                ..Default::default()
            },
            max_output_tokens: Some(8192),
            ..Default::default()
        }));
        install_stamped_caps(&app.gcx, Arc::new(caps), std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()).await;
        let chat_id = Uuid::new_v4().to_string();
        let resolved = draft_settings::resolve(&app, &chat_id, refact_chat_api::ResolveDraftSettingsRequest {
            client_request_id: "confirm-overflow".into(),
            mode: Some("ask".into()), model: Some(MODEL.into()), draft_settings_token: None,
            patch: Some(json!({"include_project_info": false, "auto_enrichment_enabled": false,
                "code_mode_enabled": false, "auto_compact_enabled": true, "context_tokens_cap": 8192,
                "max_tokens": 512, "auto_compression_cap": 6000})),
        }).await.unwrap_or_else(|error| panic!("{}", error.wire().2));
        let receipt = app.gcx.draft_settings.get(&chat_id, resolved["draft_settings_token"].as_str().unwrap()).unwrap_or_else(|error| panic!("{}", error.wire().2));
        // Commit the analyzer's registry in the receipt's own scope so a cold registry
        // cannot masquerade as an endpoint refusal.
        let root = receipt.effective_project_root.clone();
        crate::yaml_configs::customization_registry::get_project_registry_for_root(
            app.gcx.clone(), root.clone(), false,
        ).await.unwrap();
        let scope = root.map_or(ModeScope::Global, ModeScope::Project);
        assert!(committed_subagent_config(&app.gcx, &scope, "mode_transition", None).await.is_some());
        let original = receipt.provider_pin(MODEL);
        assert!(original.verify_published(&app.gcx.provider_dispatch_authority).is_ok());
        let mut live = ChatSession::new(chat_id.clone());
        live.thread = receipt.thread.clone();
        live.work_project_root = receipt.effective_project_root.clone();
        // This synthetic history has no sent-wire checkpoint; its governing head must be
        // the shipped base for the send to reach the local context limit.
        live.add_message(ChatMessage::new(
            "system".into(),
            crate::chat::prompts::BASE_SYSTEM_PROMPT.into(),
        ));
        for _ in 0..24 {
            for role in ["user", "assistant"] {
                live.add_message(ChatMessage::new(role.into(), "Earlier discussion. ".repeat(100)));
            }
        }
        let last = live.messages.last_mut().unwrap();
        last.usage = Some(crate::call_validation::ChatUsage { prompt_tokens: 512, completion_tokens: 64, total_tokens: 576, ..Default::default() });
        let reply_id = last.message_id.clone();
        live.confirm_provider_usage(&reply_id);
        let mut send = instant_settings::SendPin::admit(&live, "confirmed-overflow", [0; 32]);
        send.settings.draft_receipt = Some(receipt.clone());
        send.settings.committed_modes = live.select_send_modes(&app.gcx);
        send.refresh_before_preparation(&live, Ok(receipt.caps.clone()));
        assert!(send.caps_error.is_none());
        live.append_admitted_input(ChatMessage::new("user".into(), "Overflow private context".into()));
        live.attach_send_dispatch(send);
        let session = Arc::new(AMutex::new(live));
        app.chat.sessions.write().await.insert(chat_id.clone(), session.clone());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let _hook = preamble_hooks::set(&chat_id, preamble_hooks::Point::BeforeOverflowRecovery, Arc::new({
            let (entered, release) = (entered.clone(), release.clone());
            move || {
                let (entered, release) = (entered.clone(), release.clone());
                Box::pin(async move { entered.notify_one(); release.notified().await; })
            }
        }));
        tokio::time::timeout(TIMEOUT, async {
            let turn = start_generation(app.clone(), session.clone());
            tokio::pin!(turn);
            tokio::select! {
                biased;
                result = previous.accept() => panic!("overflowing send reached the provider: {result:?}"),
                result = replacement.accept() => panic!("replacement received a connection before the swap: {result:?}"),
                () = entered.notified() => {}
                () = &mut turn => panic!("send stopped before overflow recovery: {:?}", session.lock().await.runtime.error),
            }
            assert!(original.verify_published(&app.gcx.provider_dispatch_authority).is_ok());
            if replace_endpoint {
                app.gcx.providers.write().await.add(Box::new(provider(replacement.local_addr().unwrap())));
                assert_eq!(
                    original.verify_published(&app.gcx.provider_dispatch_authority).unwrap_err(),
                    PROVIDER_CHANGED,
                );
            }
            // Even a connection already queued in the poll that reached the hook is a leak.
            assert!(previous.accept().now_or_never().is_none());
            assert!(replacement.accept().now_or_never().is_none());
            release.notify_one();
            if replace_endpoint {
                tokio::select! {
                    biased;
                    result = previous.accept() => panic!("stale endpoint received a connection: {result:?}"),
                    result = replacement.accept() => panic!("replacement endpoint received a connection: {result:?}"),
                    () = &mut turn => {}
                }
                assert!(previous.accept().now_or_never().is_none());
                assert!(replacement.accept().now_or_never().is_none());
                let live = session.lock().await;
                assert_eq!(
                    live.runtime.error.as_deref(),
                    Some(format!("Context rebuild failed: {PROVIDER_CHANGED}").as_str()),
                );
                assert!(live.thread.sent_provider_history.is_none());
                assert!(!live.messages.iter().any(refact_core::active_context::is_reconstruction_report));
            } else {
                let analysis = async {
                    let (mut socket, _) = previous.accept().await.unwrap();
                    request_body(&mut socket).await
                };
                let request = tokio::select! {
                    biased;
                    result = replacement.accept() => panic!("unselected endpoint received a connection: {result:?}"),
                    request = analysis => request,
                    () = &mut turn => panic!("send stopped before reconstruction dispatch: {:?}", session.lock().await.runtime.error),
                };
                assert_base_system_prompt(&request);
                assert!(wire_context(&request, "user").contains("Caller preservation hints (source-grounded only):"), "{request}");
                assert!(session.lock().await.thread.sent_provider_history.is_none());
                assert!(replacement.accept().now_or_never().is_none());
            }
        }).await.expect("confirmed overflow did not reach the recovery gate or complete its endpoint check");
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_replaced_selected_publication_before_compute() {
        confirmed_draft_wire(DraftRace::BeforeCompute).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_account_switch_after_compute() {
        confirmed_draft_wire(DraftRace::AfterCompute).await;
    }

    #[tokio::test]
    async fn confirmed_draft_accepts_equivalent_publication_churn() {
        confirmed_draft_wire(DraftRace::EquivalentPublication).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_foreign_workspace_before_compute() {
        confirmed_draft_wire(DraftRace::RootChanged).await;
    }

    #[tokio::test]
    async fn confirmed_draft_sends_under_original_workspace() {
        confirmed_draft_wire(DraftRace::RootUnchanged).await;
    }

    #[tokio::test]
    async fn confirmed_draft_sends_despite_unrelated_refresh_in_original_workspace() {
        confirmed_draft_wire(DraftRace::RootLocalRefresh).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_foreign_workspace_after_compute() {
        confirmed_draft_wire(DraftRace::RootChangedAfterCompute).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_added_discovery_root() {
        confirmed_draft_wire(DraftRace::RootAdded).await;
    }

    #[tokio::test]
    async fn confirmed_draft_sends_all_initial_discovery_roots() {
        confirmed_draft_wire(DraftRace::MultiRootUnchanged).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_added_discovery_root_after_compute() {
        confirmed_draft_wire(DraftRace::RootAddedAfterCompute).await;
    }

    #[tokio::test]
    async fn confirmed_draft_refuses_removed_discovery_root() {
        confirmed_draft_wire(DraftRace::RootRemoved).await;
    }

    #[tokio::test]
    async fn confirmed_draft_accepts_normalized_equivalent_workspace_aliases() {
        confirmed_draft_wire(DraftRace::EquivalentRootAlias).await;
    }

    fn link_directory(target: &std::path::Path, link: &std::path::Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target, link).unwrap();
    }

    fn unlink_directory(link: &std::path::Path) {
        #[cfg(unix)]
        std::fs::remove_file(link).unwrap();
        #[cfg(windows)]
        std::fs::remove_dir(link).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn confirmed_draft_does_not_reuse_discovery_from_retargeted_alias() {
        confirmed_draft_wire(DraftRace::WarmAliasRetargeted).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_cache_miss_uses_roots_captured_before_alias_aba() {
        use crate::chat::{preamble_cache::Revision, system_context::gather_preamble_context};
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let alias = links.path().join("workspace-alias");
        let a_instruction = root_a.path().join("AGENTS.md");
        let b_instruction = root_b.path().join("AGENTS.md");
        std::fs::write(&a_instruction, "Harmless scope A instructions").unwrap();
        std::fs::write(&b_instruction, "Harmless scope B instructions").unwrap();
        link_directory(root_a.path(), &alias);
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![alias.clone()];
        let revision = Revision::read(&gcx);
        assert_eq!(
            revision.discovery_roots(),
            &[dunce::canonicalize(root_a.path()).unwrap()]
        );

        // Deterministically keep X→B for the entire async cache miss, then restore
        // X→A before consuming the result. No timing or watcher event is involved.
        unlink_directory(&alias);
        link_directory(root_b.path(), &alias);
        let discovery = gcx.preamble_cache.discovery_at(&gcx, &crate::yaml_configs::mode_scope::ModeScope::Global, revision.discovery_roots().to_vec(), Some(&revision)).await.unwrap();
        unlink_directory(&alias);
        link_directory(root_a.path(), &alias);
        let (files, _) = gather_preamble_context(gcx, &[], Some(&discovery)).await;
        let paths: Vec<_> = files
            .into_iter()
            .map(|file| std::path::PathBuf::from(file.file_path))
            .collect();
        assert!(
            paths.contains(&a_instruction) && !paths.contains(&b_instruction),
            "cache miss re-resolved captured A scope: {paths:?}"
        );
    }

    #[tokio::test]
    async fn confirmed_draft_filters_foreign_project_memories_before_limit() {
        confirmed_draft_wire(DraftRace::MemoryScope).await;
    }

    #[tokio::test]
    async fn confirmed_draft_includes_memories_from_all_admitted_roots_and_global() {
        confirmed_draft_wire(DraftRace::MultiRootMemoryScope).await;
    }

    #[tokio::test]
    async fn confirmed_draft_keeps_frozen_preamble_after_workspace_refresh() {
        confirmed_draft_wire(DraftRace::FrozenMemoryScope).await;
    }

    #[tokio::test]
    async fn confirmed_draft_filters_nested_unadmitted_memory_store() {
        confirmed_draft_wire(DraftRace::NestedMemoryScope).await;
    }

    #[tokio::test]
    async fn confirmed_draft_includes_admitted_nested_memory_store() {
        confirmed_draft_wire(DraftRace::NestedMultiRootMemoryScope).await;
    }
}
