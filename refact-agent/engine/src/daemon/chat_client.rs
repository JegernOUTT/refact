//! Proxy-only chat protocol client used by daemon frontends.
//!
//! The engine chat API is driven through `/p/{project_id}/v1/*` on the daemon proxy.
//! The CLI opens one authenticated event-bus feed and subscribes to the chat by control POST.
//! Data payloads preserve the existing session envelope used by the run reducer.
//!
//! Streaming text arrives as `stream_delta` operations with
//! `ops: [{"op":"append_content","text":"..."}]`. Tool calls are surfaced by
//! `set_tool_calls`; confirmation pauses arrive as `pause_required` with `reasons` containing
//! `tool_call_id`, `tool_name`, `command`, and `rule`. Completion is indicated by
//! `stream_finished` plus an idle snapshot/runtime state.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::json;
use refact_runtime_api::event_bus::{
    ControlRecord, ControlRequest, Cursor, DataEnvelope, DataType, Hello, Interest, Scope,
    SnapshotBegin, SnapshotChunk, SnapshotEnd, SubscriptionAck, Topic, WireRecord,
    MAX_RECORD_BYTES,
};

use crate::daemon::state::DaemonInfo;

pub(crate) const CHAT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const CHAT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum ChatClientError {
    Http(String),
    Request {
        context: &'static str,
        source: reqwest::Error,
    },
    Status {
        status: u16,
        body: String,
    },
    Event(String),
    Json(String),
}

impl std::fmt::Display for ChatClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatClientError::Http(message) => write!(f, "{message}"),
            ChatClientError::Request {
                context,
                source,
            } => write!(f, "{context}: {source}"),
            ChatClientError::Status {
                status,
                body,
            } => {
                write!(f, "request failed with status {status}: {body}")
            }
            ChatClientError::Event(message) => write!(f, "{message}"),
            ChatClientError::Json(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ChatClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Request {
                source, ..
            } => Some(source),
            _ => None,
        }
    }
}

impl ChatClientError {
    pub(super) fn is_connect_refused(&self) -> bool {
        let Self::Request {
            source, ..
        } = self
        else {
            return false;
        };
        if !source.is_connect() || source.is_timeout() || source.is_dns() {
            return false;
        }
        let mut cause = std::error::Error::source(source);
        while let Some(error) = cause {
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
            {
                return true;
            }
            cause = error.source();
        }
        false
    }

    pub fn is_unreachable(&self) -> bool {
        match self {
            ChatClientError::Http(_)
            | ChatClientError::Request {
                ..
            } => true,
            ChatClientError::Status {
                status, ..
            } => matches!(*status, 502 | 503 | 504),
            ChatClientError::Event(_) | ChatClientError::Json(_) => false,
        }
    }
}

pub type ChatEventStream = BoxStream<'static, Result<serde_json::Value, ChatClientError>>;

#[derive(Clone)]
pub struct ProxyChatClient {
    base_url: String,
    project_id: String,
    auth_token: Option<String>,
    client: reqwest::Client,
}

impl ProxyChatClient {
    pub fn new(
        base_url: String,
        project_id: String,
        auth_token: Option<String>,
    ) -> Result<Self, ChatClientError> {
        let client = reqwest::Client::builder()
            .connect_timeout(CHAT_CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|error| {
                ChatClientError::Http(format!("failed to build HTTP client: {error}"))
            })?;
        Ok(Self {
            base_url: trim_base_url(base_url),
            project_id,
            auth_token,
            client,
        })
    }

    pub fn from_daemon_info(
        info: &DaemonInfo,
        project_id: String,
    ) -> Result<Self, ChatClientError> {
        Self::new(daemon_base_url(info), project_id, info.auth_token.clone())
    }

    pub(crate) async fn open_chat(
        &self,
        chat_id: &str,
    ) -> Result<(serde_json::Value, String), ChatClientError> {
        let response = self.send_command_json(
            chat_id,
            json!({"type": "open_chat", "client_request_id": uuid::Uuid::new_v4().to_string()}),
        ).await?;
        let revision = response.get("settings_revision").filter(|revision| !revision.is_null()).cloned()
            .ok_or_else(|| ChatClientError::Json("open_chat response has no settings_revision".into()))?;
        let window = response.get("admission_window").and_then(serde_json::Value::as_str)
            .ok_or_else(|| ChatClientError::Json("open_chat response has no admission_window".into()))?;
        Ok((revision, window.to_owned()))
    }

    pub async fn subscribe(&self, chat_id: &str) -> Result<ChatEventStream, ChatClientError> {
        let interest = Interest {
            topic: Topic::ChatThread,
            scope: Scope::Project {
                project_id: self.project_id.clone(),
                chat_id: Some(chat_id.into()),
                resource_id: None,
                variant: None,
            },
            cursor: None,
            credits: None,
        };
        let url = format!("{}/p/{}/v1/event-bus", self.base_url, self.project_id);
        let mut feed = subscribe_bus(
            &self.client,
            &url,
            self.auth_token.as_deref(),
            vec![interest],
        )
        .await?;
        Ok(async_stream::try_stream! {
            let mut snapshot = None;
            while let Some(record) = feed.next().await {
                let record = record?;
                if let Some(payload) = unpack(&mut snapshot, record)? { yield payload; }
            }
        }
        .boxed())
    }

    /// One revision-bound Send; a settings patch travels with it instead of a separate round trip.
    pub async fn send_user_message(
        &self,
        chat_id: &str,
        client_request_id: String,
        prompt: &str,
        settings_revision: serde_json::Value,
        patch: Option<serde_json::Value>,
    ) -> Result<(), ChatClientError> {
        let settings = match patch {
            Some(patch) => json!({"pending_patch": {
                "expected_revision": settings_revision,
                "mutation_id": uuid::Uuid::new_v4(),
                "patch": patch,
            }}),
            None => json!({"revision": settings_revision}),
        };
        self.send_command(
            chat_id,
            json!({
                "client_request_id": client_request_id,
                "type": "user_message_versioned",
                "content": prompt,
                "settings": settings,
            }),
        )
        .await
    }

    pub async fn send_tool_decisions(
        &self,
        chat_id: &str,
        client_request_id: String,
        decisions: Vec<ToolDecision>,
    ) -> Result<(), ChatClientError> {
        self.send_command(
            chat_id,
            json!({
                "client_request_id": client_request_id,
                "type": "tool_decisions",
                "decisions": decisions,
            }),
        )
        .await
    }

    pub async fn send_abort(
        &self,
        chat_id: &str,
        client_request_id: String,
    ) -> Result<(), ChatClientError> {
        self.send_command(
            chat_id,
            json!({
                "client_request_id": client_request_id,
                "type": "abort",
            }),
        )
        .await
    }

    async fn send_command(
        &self,
        chat_id: &str,
        body: serde_json::Value,
    ) -> Result<(), ChatClientError> {
        self.post_command(chat_id, body).await.map(drop)
    }

    async fn send_command_json(
        &self,
        chat_id: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ChatClientError> {
        let response = self.post_command(chat_id, body).await?;
        match tokio::time::timeout(CHAT_REQUEST_TIMEOUT, response.json()).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ChatClientError::Json(format!(
                "invalid chat command response: {error}"
            ))),
            Err(_) => Err(ChatClientError::Http(format!(
                "chat command response timed out after {} seconds",
                CHAT_REQUEST_TIMEOUT.as_secs()
            ))),
        }
    }

    async fn post_command(
        &self,
        chat_id: &str,
        body: serde_json::Value,
    ) -> Result<reqwest::Response, ChatClientError> {
        let url = format!(
            "{}/p/{}/v1/chats/{}/commands",
            self.base_url,
            self.project_id,
            encode_path_segment(chat_id)
        );
        let response = send_with_timeout(
            self.with_auth(self.client.post(url).json(&body)),
            "failed to send chat command",
        )
        .await?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(status_error(response).await)
        }
    }

    fn with_auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth_token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolDecision {
    pub tool_call_id: String,
    pub accepted: bool,
}

pub fn daemon_base_url(info: &DaemonInfo) -> String {
    format!("http://{}:{}", connect_host(&info.bind), info.port)
}

fn connect_host(bind: &str) -> String {
    match bind {
        "0.0.0.0" | "::" => "127.0.0.1".to_string(),
        other => other.to_string(),
    }
}

fn trim_base_url(base_url: String) -> String {
    base_url.trim_end_matches('/').to_string()
}

pub(super) enum SubscriptionEvent {
    Acknowledged,
    Data(DataEnvelope),
}

pub(super) struct SubscriptionFence {
    expected: SubscriptionAck,
    active_revision: u64,
}

impl SubscriptionFence {
    pub(super) fn new(expected: SubscriptionAck, request_id: u64) -> Result<Self, ChatClientError> {
        if expected.request_id != request_id || expected.subscription_revision == 0 {
            return Err(ChatClientError::Event(
                "unexpected event bus control response".into(),
            ));
        }
        Ok(Self {
            expected,
            active_revision: 0,
        })
    }

    pub(super) fn accept(
        &mut self,
        record: WireRecord,
    ) -> Result<Option<SubscriptionEvent>, ChatClientError> {
        Ok(match record {
            WireRecord::Control(control) => match control.record {
                ControlRecord::SubscriptionAck(got) if got == self.expected => {
                    self.active_revision = got.subscription_revision;
                    Some(SubscriptionEvent::Acknowledged)
                }
                ControlRecord::TopicError(error) => {
                    return Err(ChatClientError::Event(format!(
                        "{} unavailable: {:?}",
                        error.topic.name(),
                        error.code
                    )));
                }
                ControlRecord::Closing(reason) => {
                    return Err(ChatClientError::Event(format!(
                        "event bus closed: {:?}",
                        reason.code
                    )));
                }
                _ => None,
            },
            WireRecord::Data(data)
                if data.subscription_revision == self.active_revision
                    && self.active_revision != 0 =>
            {
                Some(SubscriptionEvent::Data(data))
            }
            WireRecord::Data(_) => None,
        })
    }
}

pub(crate) async fn subscribe_bus(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    interests: Vec<Interest>,
) -> Result<BoxStream<'static, Result<DataEnvelope, ChatClientError>>, ChatClientError> {
    let auth = |req: reqwest::RequestBuilder| match token {
        Some(token) => req.bearer_auth(token),
        None => req,
    };
    let (hello, mut events) = open_bus(client, url, token).await?;
    let Hello {
        connection_id,
        heartbeat_deadline_ms,
        ..
    } = hello;
    if heartbeat_deadline_ms != refact_runtime_api::event_bus::HEARTBEAT_DEADLINE_MS {
        return Err(ChatClientError::Event(
            "unsupported event bus heartbeat deadline".into(),
        ));
    }
    let request = ControlRequest {
        connection_id,
        request_id: 1,
        replace: Some(interests),
        reset: None,
    };
    let response = send_with_timeout(
        auth(client.post(format!("{url}/control")).json(&request)),
        "failed to subscribe on event bus",
    )
    .await?;
    if !response.status().is_success() {
        return Err(status_error(response).await);
    }
    let ack: SubscriptionAck = response
        .json()
        .await
        .map_err(|e| ChatClientError::Json(format!("invalid event bus control response: {e}")))?;
    let mut fence = SubscriptionFence::new(ack, request.request_id)?;
    let stream = async_stream::try_stream! {
        loop {
            let event = tokio::time::timeout(Duration::from_millis(heartbeat_deadline_ms), events.next()).await.map_err(|_| ChatClientError::Event("event bus heartbeat timed out".into()))?;
            let Some(event) = event else { break; };
            let event = event.map_err(|e| ChatClientError::Event(format!("event bus: {e}")))?;
            if event.data.is_empty() { continue; }
            if let Some(SubscriptionEvent::Data(data)) = fence.accept(parse_record(&event.data)?)? {
                yield data;
            }
        }
    };
    Ok(stream.boxed())
}

pub(crate) async fn bus_hello(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<Hello, ChatClientError> {
    open_bus(client, url, token).await.map(|(hello, _)| hello)
}

async fn open_bus(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<
    (
        Hello,
        BoxStream<
            'static,
            Result<eventsource_stream::Event, eventsource_stream::EventStreamError<reqwest::Error>>,
        >,
    ),
    ChatClientError,
> {
    let auth = |req: reqwest::RequestBuilder| match token {
        Some(token) => req.bearer_auth(token),
        None => req,
    };
    let response = send_with_timeout(
        auth(
            client
                .get(url)
                .header(reqwest::header::ACCEPT, "text/event-stream"),
        ),
        "failed to open event bus",
    )
    .await?;
    if !response.status().is_success() {
        return Err(status_error(response).await);
    }
    let mut events = response.bytes_stream().eventsource().boxed();
    let hello = loop {
        let event = tokio::time::timeout(CHAT_CONNECT_TIMEOUT, events.next())
            .await
            .map_err(|_| ChatClientError::Event("event bus hello timed out".into()))?;
        let Some(event) = event else {
            return Err(ChatClientError::Event(
                "event bus ended before hello".into(),
            ));
        };
        let event = event.map_err(|e| ChatClientError::Event(format!("event bus: {e}")))?;
        if event.data.is_empty() {
            continue;
        }
        match parse_record(&event.data)? {
            WireRecord::Control(control) if matches!(control.record, ControlRecord::Hello(_)) => {
                let ControlRecord::Hello(hello) = control.record else {
                    unreachable!()
                };
                break hello;
            }
            _ => return Err(ChatClientError::Event("expected event bus hello".into())),
        }
    };
    Ok((hello, events))
}

fn parse_record(data: &str) -> Result<WireRecord, ChatClientError> {
    if data.len() > MAX_RECORD_BYTES {
        return Err(ChatClientError::Event(
            "event bus record exceeds its bound".into(),
        ));
    }
    serde_json::from_str(data)
        .map_err(|error| ChatClientError::Json(format!("invalid event bus JSON: {error}")))
}

pub(crate) struct Chunked {
    cursor: Cursor,
    begin: SnapshotBegin,
    next: usize,
    bytes: Vec<u8>,
}

pub(crate) fn unpack(
    chunked: &mut Option<Chunked>,
    frame: DataEnvelope,
) -> Result<Option<serde_json::Value>, ChatClientError> {
    let cursor = Cursor {
        epoch: frame.epoch,
        seq: frame.seq,
    };
    let invalid = || ChatClientError::Event("invalid snapshot transaction".into());
    match frame.data_type {
        DataType::Snapshot | DataType::Delta => {
            *chunked = None;
            Ok(Some(frame.payload))
        }
        DataType::Gap | DataType::Unavailable => {
            *chunked = None;
            Ok(None)
        }
        DataType::SnapshotBegin => {
            let begin: SnapshotBegin =
                serde_json::from_value(frame.payload).map_err(|_| invalid())?;
            if begin.byte_length == 0
                || begin.byte_length > 64 * 1024 * 1024
                || begin.chunk_count == 0
            {
                return Err(invalid());
            }
            *chunked = Some(Chunked {
                cursor,
                begin,
                next: 0,
                bytes: Vec::new(),
            });
            Ok(None)
        }
        DataType::SnapshotChunk => {
            let chunk: SnapshotChunk =
                serde_json::from_value(frame.payload).map_err(|_| invalid())?;
            let tx = chunked.as_mut().ok_or_else(invalid)?;
            let bytes = STANDARD.decode(chunk.data).map_err(|_| invalid())?;
            if tx.cursor != cursor
                || chunk.index != tx.next
                || tx.next >= tx.begin.chunk_count
                || tx.bytes.len() + bytes.len() > tx.begin.byte_length
            {
                return Err(invalid());
            }
            tx.next += 1;
            tx.bytes.extend_from_slice(&bytes);
            Ok(None)
        }
        DataType::SnapshotEnd => {
            let end: SnapshotEnd = serde_json::from_value(frame.payload).map_err(|_| invalid())?;
            let tx = chunked.take().ok_or_else(invalid)?;
            if tx.cursor != cursor
                || end.chunk_count != tx.next
                || end.chunk_count != tx.begin.chunk_count
                || tx.bytes.len() != tx.begin.byte_length
            {
                return Err(invalid());
            }
            serde_json::from_slice(&tx.bytes)
                .map(Some)
                .map_err(|_| invalid())
        }
    }
}

fn encode_path_segment(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

async fn status_error(response: reqwest::Response) -> ChatClientError {
    let status = response.status().as_u16();
    let body = match tokio::time::timeout(CHAT_REQUEST_TIMEOUT, response.text()).await {
        Ok(Ok(body)) => body,
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!(
            "response body timed out after {} seconds",
            CHAT_REQUEST_TIMEOUT.as_secs()
        ),
    };
    ChatClientError::Status {
        status,
        body,
    }
}

async fn send_with_timeout(
    request: reqwest::RequestBuilder,
    context: &'static str,
) -> Result<reqwest::Response, ChatClientError> {
    match tokio::time::timeout(CHAT_REQUEST_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(source)) => Err(ChatClientError::Request {
            context,
            source,
        }),
        Err(_) => Err(ChatClientError::Http(format!(
            "{context}: request timed out after {} seconds",
            CHAT_REQUEST_TIMEOUT.as_secs()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn send_command_times_out_on_unresponsive_endpoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
            drop(socket);
        });
        let client =
            ProxyChatClient::new(format!("http://127.0.0.1:{port}"), "p".to_string(), None)
                .unwrap();
        let request = tokio::spawn(async move {
            client
                .send_user_message("chat", "request".to_string(), "hello", json!(null), None)
                .await
        });
        accepted_rx.await.unwrap();
        tokio::time::advance(CHAT_REQUEST_TIMEOUT + Duration::from_millis(1)).await;
        let error = request.await.unwrap().unwrap_err();
        let error = error.to_string();
        assert!(error.contains("failed to send chat command"));
        assert!(error.contains("timed out") || error.contains("connection closed"));
        server.abort();
    }

    async fn capture_command(
        listener: &tokio::net::TcpListener,
        response: &str,
    ) -> serde_json::Value {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        let body_start = loop {
            let read = socket.read(&mut buf).await.unwrap();
            assert!(read > 0, "client closed before sending its command");
            request.extend_from_slice(&buf[..read]);
            if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..body_start]).to_ascii_lowercase();
        assert!(
            headers.starts_with("post /p/p/v1/chats/chat/commands "),
            "{headers}"
        );
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while request.len() < body_start + length {
            let read = socket.read(&mut buf).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buf[..read]);
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
        serde_json::from_slice(&request[body_start..body_start + length]).unwrap()
    }

    #[tokio::test]
    async fn run_send_is_one_versioned_message_carrying_its_patch_on_the_opened_revision() {
        use refact_chat_api::versioned_settings::{SettingsIncarnation, SettingsRevision};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let revision =
            serde_json::to_value(SettingsRevision::initial(SettingsIncarnation::fresh())).unwrap();
        let window = "12345678123442348223123456789abc.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let opened = json!({"status": "existing", "settings_revision": revision, "admission_window": window}).to_string();
        let server = tokio::spawn(async move {
            let open = capture_command(&listener, &opened).await;
            let send = capture_command(&listener, r#"{"status":"queued"}"#).await;
            (open, send)
        });
        let client =
            ProxyChatClient::new(format!("http://127.0.0.1:{port}"), "p".to_string(), None)
                .unwrap();
        let (current, admission_window) = client.open_chat("chat").await.unwrap();
        assert_eq!(admission_window, window);
        assert_eq!(current, revision);
        let patch = json!({"mode": "agent", "tool_use": "agent"});
        client
            .send_user_message(
                "chat",
                format!("{admission_window}.run-send"),
                "hello",
                current,
                Some(patch.clone()),
            )
            .await
            .unwrap();
        let (open, send) = server.await.unwrap();
        assert_eq!(open["type"], "open_chat");
        let command: refact_chat_api::VersionedCommand = serde_json::from_value(send).unwrap();
        let refact_chat_api::VersionedCommand::UserMessageVersioned(send) = command else {
            panic!("the CLI must send user_message_versioned");
        };
        assert_eq!(send.client_request_id, format!("{window}.run-send"));
        assert_eq!(send.content, json!("hello"));
        let refact_chat_api::SendSettings::Pending(pending) = send.settings else {
            panic!("the CLI settings patch must travel with the Send");
        };
        assert_eq!(
            serde_json::to_value(pending.pending_patch.expected_revision).unwrap(),
            revision
        );
        assert_eq!(pending.pending_patch.patch, patch);
    }

    #[tokio::test]
    async fn subscribe_does_not_timeout_sse_body_stream() {
        use axum::http::{header, HeaderMap};
        use axum::response::sse::{Event, Sse};
        use axum::routing::{get, post};
        use refact_runtime_api::event_bus::{
            ControlEnvelope, Identity, Seq, HEARTBEAT_DEADLINE_MS, HEARTBEAT_INTERVAL_MS, VERSION,
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (body_tx, body_rx) = tokio::sync::oneshot::channel();
        let body_rx = std::sync::Arc::new(parking_lot::Mutex::new(Some(body_rx)));
        let ack = SubscriptionAck {
            request_id: 1,
            subscription_revision: 1,
        };
        let app = axum::Router::new()
            .route("/p/p/v1/event-bus", get(move |headers: HeaderMap| {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-token");
                let body_rx = body_rx.lock().take().unwrap();
                async move {
                    let sse = |record: WireRecord| {
                        Ok::<_, std::convert::Infallible>(Event::default().data(serde_json::to_string(&record).unwrap()))
                    };
                    Sse::new(async_stream::stream! {
                        yield sse(WireRecord::Control(ControlEnvelope::new(ControlRecord::Hello(Hello {
                            connection_id: "chat-fixture".into(),
                            identity: Identity::Daemon { instance_id: "daemon".into(), launch_nonce: None, project_id: Some("p".into()) },
                            heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
                            heartbeat_deadline_ms: HEARTBEAT_DEADLINE_MS,
                        }))));
                        body_rx.await.unwrap();
                        yield sse(WireRecord::Control(ControlEnvelope::new(ControlRecord::SubscriptionAck(ack))));
                        yield sse(WireRecord::Data(DataEnvelope {
                            v: VERSION,
                            topic: Topic::ChatThread,
                            scope: Scope::Project { project_id: "p".into(), chat_id: Some("chat".into()), resource_id: None, variant: None },
                            epoch: "epoch".into(),
                            seq: Seq(1),
                            subscription_revision: 1,
                            data_type: DataType::Snapshot,
                            payload: json!({"type":"snapshot","messages":[]}),
                        }));
                    })
                }
            }))
            .route("/p/p/v1/event-bus/control", post(move |headers: HeaderMap, axum::Json(request): axum::Json<ControlRequest>| async move {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-token");
                assert_eq!(request.connection_id, "chat-fixture");
                assert_eq!(request.request_id, ack.request_id);
                assert!(request.reset.is_none());
                let interests = request.replace.unwrap();
                assert_eq!(interests.len(), 1);
                assert_eq!(interests[0].topic, Topic::ChatThread);
                assert_eq!(interests[0].scope, Scope::Project {
                    project_id: "p".into(), chat_id: Some("chat".into()), resource_id: None, variant: None,
                });
                assert!(interests[0].cursor.is_none());
                axum::Json(ack)
            }));
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service()),
        );
        let client = ProxyChatClient::new(
            format!("http://127.0.0.1:{port}"),
            "p".into(),
            Some("fixture-token".into()),
        )
        .unwrap();
        let mut stream = tokio::time::timeout(Duration::from_secs(5), client.subscribe("chat"))
            .await
            .expect("subscribe returns before the on-stream acknowledgement")
            .unwrap();
        let next = stream.next();
        tokio::pin!(next);
        tokio::time::pause();
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(CHAT_REQUEST_TIMEOUT + Duration::from_secs(5)).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        body_tx.send(()).unwrap();
        tokio::time::resume();
        let event = tokio::time::timeout(Duration::from_secs(5), next).await;
        server.abort();
        let _ = server.await;
        let event = event.unwrap().unwrap().unwrap();
        assert_eq!(
            event.get("type").and_then(serde_json::Value::as_str),
            Some("snapshot")
        );
    }
}
