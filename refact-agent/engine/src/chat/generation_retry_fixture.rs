//! The loopback provider and one-chat fixture of `chat::generation_retry_tests`, shared with the
//! chat tests that drive a generation and with the crates above whose tests need the same setup.
//! The fixtures build core's test context: a test that runs Python installs its runtime first.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use refact_core::recovery::{RecoveryMode, RecoveryPolicyOverrides};
use refact_privacy::PolicyLoad;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
use crate::chat::types::ChatSession;
use crate::llm::WireFormat;

pub async fn read_provider_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    read_provider_request_parts(socket).await.1
}

/// Drain the complete request before replying and closing. Closing with an
/// unread POST body can reset the connection before the client reads the reply.
pub(crate) async fn read_provider_request_parts(
    socket: &mut tokio::net::TcpStream,
) -> (Vec<u8>, Vec<u8>) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(
            count, 0,
            "connection closed before complete request arrived"
        );
        request.extend_from_slice(&chunk[..count]);
        if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&request[..header_end]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("fixture expects a fixed-length provider request");
            if request.len() >= header_end + 4 + length {
                let mut body = request.split_off(header_end + 4);
                body.truncate(length);
                return (request, body);
            }
        }
    }
}

pub async fn serve_statuses(
    listener: tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let statuses = owned_statuses(statuses);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let task = tokio::spawn(async move {
        respond_with_statuses(&listener, statuses, &server_hits).await;
    });
    (hits, task)
}

pub async fn serve_statuses_keeping_listener(
    listener: tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> (
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<tokio::net::TcpListener>,
) {
    let statuses = owned_statuses(statuses);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let task = tokio::spawn(async move {
        respond_with_statuses(&listener, statuses, &server_hits).await;
        listener
    });
    (hits, task)
}

fn owned_statuses(
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> Vec<(u16, Option<&'static str>, String)> {
    statuses
        .into_iter()
        .map(|(status, retry, body)| (status, retry, body.into()))
        .collect()
}

async fn respond_with_statuses(
    listener: &tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, String)>,
    hits: &AtomicUsize,
) {
    for (status, retry_after, body) in statuses {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_provider_request(&mut socket).await;
        hits.fetch_add(1, Ordering::SeqCst);
        let (label, content_type) = match status {
            200 => ("OK", "text/event-stream"),
            401 => ("Unauthorized", "application/json"),
            _ => ("Service Unavailable", "application/json"),
        };
        let retry = retry_after
            .map(|value| format!("Retry-After: {value}\r\n"))
            .unwrap_or_default();
        let response = format!(
            "HTTP/1.1 {status} {label}\r\nContent-Type: {content_type}\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }
}

pub async fn generation_fixture(
    address: std::net::SocketAddr,
) -> (AppState, Arc<AMutex<ChatSession>>) {
    generation_fixture_with_tools(address, false).await
}

pub async fn generation_fixture_with_tools(
    address: std::net::SocketAddr,
    supports_tools: bool,
) -> (AppState, Arc<AMutex<ChatSession>>) {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    *gcx.privacy_policy_load.write().unwrap() = PolicyLoad::default();
    let model_id = "test/generation-retry";
    let model = Arc::new(ChatModelRecord {
        base: BaseModelRecord {
            id: model_id.to_string(),
            name: "generation-retry".to_string(),
            endpoint: format!("http://{address}/v1/chat/completions"),
            wire_format: WireFormat::OpenaiChatCompletions,
            tokenizer: "fake".to_string(),
            n_ctx: if supports_tools { 128_000 } else { 8192 },
            ..Default::default()
        },
        supports_tools,
        supports_agent: supports_tools,
        supports_temperature: false,
        ..Default::default()
    });
    let mut caps = CodeAssistantCaps::default();
    caps.chat_models = IndexMap::new();
    caps.chat_models.insert(model_id.to_string(), model);
    caps.defaults.chat_default_model = model_id.to_string();
    {
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
        .await
        .unwrap();
    let chat_id = "retry-generation-test".to_string();
    let mut session = ChatSession::new(chat_id.clone());
    session.thread.model = model_id.to_string();
    session.thread.mode = "ask".to_string();
    session.thread.include_project_info = false;
    session.thread.recovery_policy = Some(RecoveryPolicyOverrides {
        mode: Some(RecoveryMode::Transient),
        max_retries: Some(2),
        delay_ms: Some(0),
        total_timeout_ms: Some(600_000),
    });
    session.add_message(super::prompts::base_system_message());
    session.add_message(ChatMessage {
        role: "user".to_string(),
        content: ChatContent::SimpleText("hello".to_string()),
        ..Default::default()
    });
    let session_arc = Arc::new(AMutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, session_arc.clone());

    (app, session_arc)
}
