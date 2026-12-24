//! One MCP server an editor lent to a chat: its process or HTTP endpoint, and the client of it.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::BoxStream;
use process_wrap::tokio::{TokioChildWrapper, TokioCommandWrap};
use refact_lsp::refact_exec::{build_child_env, types::ExecEnvPolicy};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::{
    ClientCapabilities, ClientConfig, ClientJsonRpcMessage, Implementation, ListRootsResult,
    PaginatedRequestParams, ProtocolVersion, Root, ServerJsonRpcMessage, Tool as McpTool,
};
use rmcp::service::{
    serve_client_with_lifecycle, ClientInitializeError, ClientLifecycleMode, RequestContext,
    RunningService, RxJsonRpcMessage, TxJsonRpcMessage,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::common::client_side_sse::ExponentialBackoff;
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransport,
    StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse,
    StreamableHttpResponseLimits,
};
use rmcp::transport::Transport;
use rmcp::{ClientHandler, Peer, RoleClient};
use serde::Deserialize;
use sse_stream::Sse;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};
use url::{Host, Url};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a process may take to end after each hint: the end of its input, SIGTERM, SIGKILL.
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_PAGES: usize = 16;
const MAX_TOOLS: usize = 512;
const MAX_TOOL_BYTES: usize = 64 * 1024;

pub(super) type LentService = RunningService<RoleClient, LentClient>;

#[derive(Clone, Deserialize)]
pub(crate) struct NamedValue {
    name: String,
    value: String,
}

/// A server as the editor describes it. Not `Debug`: arguments, environment, URL and headers can
/// hold credentials.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum ServerRequest {
    Stdio {
        name: String,
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<NamedValue>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: Vec<NamedValue>,
    },
}

impl ServerRequest {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Stdio {
                name, ..
            }
            | Self::Http {
                name, ..
            } => name,
        }
    }
}

/// Why a server is not available. The message never quotes the request or the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    pub(super) code: &'static str,
    pub(super) message: Cow<'static, str>,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new("invalid", message)
    }

    pub(super) fn timed_out() -> Self {
        Self::new("connect_timeout", "The server did not answer in time")
    }
}

enum Endpoint {
    Process {
        command: PathBuf,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
    Http {
        url: Url,
        headers: HeaderMap,
    },
}

impl Endpoint {
    fn of(server: ServerRequest) -> Result<Self, Failure> {
        match server {
            ServerRequest::Stdio {
                command,
                args,
                env,
                ..
            } => {
                if !command.is_absolute() {
                    return Err(Failure::invalid("The command must be an absolute path"));
                }
                let has_nul = |text: &str| text.contains('\0');
                if command.to_string_lossy().contains('\0') || args.iter().any(|arg| has_nul(arg)) {
                    return Err(Failure::invalid("The command contains a NUL character"));
                }
                Ok(Self::Process {
                    command,
                    args,
                    env: environment(env)?,
                })
            }
            ServerRequest::Http {
                url,
                headers,
                ..
            } => Ok(Self::Http {
                url: endpoint_url(&url)?,
                headers: header_map(headers)?,
            }),
        }
    }
}

fn environment(pairs: Vec<NamedValue>) -> Result<HashMap<String, String>, Failure> {
    let mut env = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for NamedValue {
        name,
        value,
    } in pairs
    {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(Failure::invalid(
                "The environment has an invalid name or value",
            ));
        }
        let key = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.clone()
        };
        if !seen.insert(key) {
            return Err(Failure::invalid(
                "The environment gives a variable more than once",
            ));
        }
        env.insert(name, value);
    }
    Ok(env)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

fn endpoint_url(url: &str) -> Result<Url, Failure> {
    let url = Url::parse(url.trim()).map_err(|_| Failure::invalid("The URL is not valid"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Failure::invalid("The URL must not contain credentials"));
    }
    match url.scheme() {
        "https" | "http" => Ok(url),
        _ => Err(Failure::invalid("The URL must use http or https")),
    }
}

fn header_map(pairs: Vec<NamedValue>) -> Result<HeaderMap, Failure> {
    let mut headers = HeaderMap::new();
    for NamedValue {
        name,
        value,
    } in pairs
    {
        // From bytes: JetBrains IDEs send the project's path, which need not be ASCII.
        let (Ok(name), Ok(mut value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            return Err(Failure::invalid("A header has an invalid name or value"));
        };
        value.set_sensitive(true);
        if headers.insert(name, value).is_some() {
            return Err(Failure::invalid("A header is given more than once"));
        }
    }
    Ok(headers)
}

/// The server's own process group. Dropping it kills the whole group.
struct ServerProcess {
    child: Box<dyn TokioChildWrapper>,
    #[cfg(unix)]
    group: libc::pid_t,
    ended: bool,
}

impl ServerProcess {
    fn start(
        command: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: &Path,
    ) -> std::io::Result<(Self, ChildStdout, ChildStdin)> {
        let mut process = tokio::process::Command::new(command);
        process
            .args(args)
            .env_clear()
            .envs(build_child_env(
                &ExecEnvPolicy::Scrubbed {
                    passthrough: Vec::new(),
                },
                env,
            ))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // It may quote credentials, so nothing may keep it.
            .stderr(Stdio::null());
        let mut group = TokioCommandWrap::from(process);
        #[cfg(unix)]
        group.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        group.wrap(process_wrap::tokio::JobObject);
        let child = group.spawn()?;
        let mut process = Self {
            #[cfg(unix)]
            group: child
                .id()
                .and_then(|id| libc::pid_t::try_from(id).ok())
                .ok_or_else(|| std::io::Error::other("the process has no id"))?,
            child,
            ended: false,
        };
        let stdout = process.child.stdout().take();
        let stdin = process.child.stdin().take();
        match (stdout, stdin) {
            (Some(stdout), Some(stdin)) => Ok((process, stdout, stdin)),
            _ => Err(std::io::Error::other("the process has no stdio")),
        }
    }

    /// Reaps the first process of the group, not the others.
    async fn exit(&mut self, limit: Duration) -> Option<std::process::ExitStatus> {
        timeout(limit, self.child.inner_mut().wait())
            .await
            .ok()?
            .ok()
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) -> std::io::Result<()> {
        use refact_lsp::refact_exec::process_group::{eperm_left_no_live_member, list_members};
        // SAFETY: only sends a signal.
        if unsafe { libc::kill(-self.group, signal) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        let errno = error.raw_os_error();
        if errno == Some(libc::ESRCH)
            || eperm_left_no_live_member(errno, || list_members(self.group))
        {
            return Ok(());
        }
        Err(error)
    }

    fn kill(&mut self) -> bool {
        #[cfg(unix)]
        let killed = self.signal(libc::SIGKILL);
        #[cfg(not(unix))]
        let killed = self.child.start_kill();
        if let Err(error) = &killed {
            tracing::warn!(%error, "could not end the processes of a lent MCP server");
        }
        killed.is_ok()
    }

    /// Call it once the input of the server is closed. Whether all of the group is gone.
    async fn stop(mut self) -> bool {
        #[cfg(unix)]
        if self.exit(EXIT_TIMEOUT).await.is_none() && self.signal(libc::SIGTERM).is_ok() {
            self.exit(EXIT_TIMEOUT).await;
        }
        #[cfg(not(unix))]
        self.exit(EXIT_TIMEOUT).await;
        // At once after the exit: the group's id may be used again when it has no process left.
        let killed = self.kill();
        self.ended = killed;
        killed && self.exit(EXIT_TIMEOUT).await.is_some()
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if !self.ended {
            self.kill();
        }
    }
}

/// Hides the server's notifications from rmcp, which would write their text to the log. None is
/// needed: the tools of a lease never change. Reports when the connection is closed.
struct LentTransport<T> {
    inner: T,
    _closed: DropGuard,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for LentTransport<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleClient>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(message)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            match self.inner.receive().await? {
                ServerJsonRpcMessage::Notification(_) => {}
                message => return Some(message),
            }
        }
    }

    fn close(&mut self) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Keeps the URL and the server's text out of errors, which rmcp logs, and notices when the server
/// wants a login or no longer knows the session.
#[derive(Clone)]
struct LentHttp {
    client: reqwest::Client,
    login_required: Arc<AtomicBool>,
    session_ended: Arc<AtomicBool>,
}

type HttpError = StreamableHttpError<reqwest::Error>;

impl LentHttp {
    fn error(&self, error: HttpError) -> HttpError {
        match error {
            StreamableHttpError::Client(error) => StreamableHttpError::Client(error.without_url()),
            StreamableHttpError::AuthRequired(error) => {
                self.login_required.store(true, Ordering::Relaxed);
                StreamableHttpError::AuthRequired(error)
            }
            StreamableHttpError::UnexpectedServerResponse(text) => {
                // Behind the first colon, rmcp quotes the server.
                let kind = text.split(':').next().unwrap_or_default().to_owned();
                if kind.starts_with("HTTP 401") {
                    self.login_required.store(true, Ordering::Relaxed);
                }
                StreamableHttpError::UnexpectedServerResponse(kind.into())
            }
            error => error,
        }
    }
}

impl StreamableHttpClient for LentHttp {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let is_request = matches!(message, ClientJsonRpcMessage::Request(_));
        let response = self
            .client
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                limits,
            )
            .await;
        let error = match response {
            // rmcp drops an error without an id, and the request would wait for its answer.
            Ok(StreamableHttpPostResponse::Json(ServerJsonRpcMessage::Error(error), _))
                if is_request && error.id.is_none() =>
            {
                StreamableHttpError::SessionExpired
            }
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        // MCP requires 404, but servers built with older official SDKs answer 400 or 401.
        let knows_session = match &error {
            StreamableHttpError::SessionExpired => false,
            StreamableHttpError::UnexpectedServerResponse(text) => {
                !text.starts_with("HTTP 400") && !text.starts_with("HTTP 401")
            }
            _ => true,
        };
        if is_request && !knows_session {
            self.session_ended.store(true, Ordering::Relaxed);
        }
        Err(self.error(error))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        self.client
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
            .map_err(|error| self.error(error))
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, HttpError> {
        self.client
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
            .map_err(|error| self.error(error))
    }
}

/// Offers the chat's directory as the only root, by which JetBrains IDEs find the project.
/// Sampling and elicitation stay refused.
pub(super) struct LentClient {
    root: Root,
}

impl ClientHandler for LentClient {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        info.client_info = Implementation::new("refact", env!("CARGO_PKG_VERSION"));
        info.capabilities = ClientCapabilities::builder().enable_roots().build();
        info
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, rmcp::ErrorData> {
        Ok(ListRootsResult::new(vec![self.root.clone()]))
    }
}

pub(super) struct LentServer {
    pub(super) service: Arc<LentService>,
    pub(super) tools: Arc<[McpTool]>,
    closed: CancellationToken,
    process: Option<ServerProcess>,
    session_ended: Arc<AtomicBool>,
}

/// A connection that did not come about.
struct Unconnected {
    failure: Failure,
    /// The server has refused this handshake, so it may know the other one.
    refused: bool,
}

impl From<Failure> for Unconnected {
    fn from(failure: Failure) -> Self {
        Self {
            failure,
            refused: false,
        }
    }
}

impl LentServer {
    /// Dropping the future ends what it started.
    ///
    /// Asks with `initialize` first, which the servers of today's editors know. The other way
    /// round, one that ignores what it does not know would keep us waiting. A server that only
    /// speaks a newer version has to refuse `initialize`, and gets the newer handshake then.
    pub(super) async fn start(server: ServerRequest, cwd: &Path) -> Result<Self, Failure> {
        let endpoint = Endpoint::of(server)?;
        let mut result = Self::open(&endpoint, cwd, ClientLifecycleMode::Initialize).await;
        if result.as_ref().is_err_and(|error| error.refused) {
            let newer = ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            };
            result = Self::open(&endpoint, cwd, newer).await;
        }
        result.map_err(|error| error.failure)
    }

    async fn open(
        endpoint: &Endpoint,
        cwd: &Path,
        handshake: ClientLifecycleMode,
    ) -> Result<Self, Unconnected> {
        match endpoint {
            Endpoint::Process {
                command,
                args,
                env,
            } => {
                let (mut process, stdout, stdin) = ServerProcess::start(command, args, env, cwd)
                    .map_err(|error| {
                        Failure::new(
                            "start_failed",
                            format!("The command could not be started: {}", error.kind()),
                        )
                    })?;
                let transport = AsyncRwTransport::new(stdout, stdin);
                let (service, closed) = match connect(transport, cwd, handshake).await {
                    Ok(connected) => connected,
                    Err(refused) => {
                        let ended = if refused {
                            // The next one must not find it still running.
                            process.stop().await;
                            None
                        } else {
                            process.exit(EXIT_TIMEOUT).await
                        };
                        let message = match ended {
                            Some(status) => {
                                format!("The process ended before it answered ({status})").into()
                            }
                            None => Cow::from("The process does not speak MCP"),
                        };
                        return Err(Unconnected {
                            failure: Failure::new("connect_failed", message),
                            refused,
                        });
                    }
                };
                let tools = list_tools(&service).await?;
                Ok(Self {
                    service,
                    tools: tools.into(),
                    closed,
                    process: Some(process),
                    session_ended: Default::default(),
                })
            }
            Endpoint::Http {
                url,
                headers,
            } => {
                let mut client = reqwest::Client::builder()
                    .default_headers(headers.clone())
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(CONNECT_TIMEOUT);
                if is_loopback(url) {
                    client = client.no_proxy();
                }
                let client = LentHttp {
                    client: client.build().map_err(|_| {
                        Failure::new("connect_failed", "The HTTP client could not be created")
                    })?,
                    login_required: Default::default(),
                    session_ended: Default::default(),
                };
                let login_required = client.login_required.clone();
                let session_ended = client.session_ended.clone();
                let mut retry = ExponentialBackoff::default();
                retry.max_times = Some(3);
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .reinit_on_expired_session(false);
                config.retry_config = Arc::new(retry);
                let transport = StreamableHttpClientTransport::with_client(client, config);
                let (service, closed) = match connect(transport, cwd, handshake).await {
                    Ok(connected) => connected,
                    Err(refused) => {
                        let login_required = login_required.load(Ordering::Relaxed);
                        let failure = if login_required {
                            Failure::new(
                                "auth_required",
                                "The server requires a login that its definition does not contain",
                            )
                        } else {
                            Failure::new(
                                "connect_failed",
                                "The server could not be reached or does not speak MCP over streamable HTTP",
                            )
                        };
                        return Err(Unconnected {
                            failure,
                            // There was no session yet: it has answered 400, or without an id.
                            refused: !login_required
                                && (refused || session_ended.load(Ordering::Relaxed)),
                        });
                    }
                };
                let tools = list_tools(&service).await?;
                Ok(Self {
                    service,
                    tools: tools.into(),
                    closed,
                    process: None,
                    session_ended,
                })
            }
        }
    }

    /// Whether it cannot answer any more, because it has ended or has forgotten the session.
    pub(super) fn is_lost(&self) -> bool {
        self.service.is_transport_closed() || self.session_ended.load(Ordering::Relaxed)
    }

    /// Whether nothing of the server is left.
    pub(super) async fn stop(self) -> bool {
        self.service.cancellation_token().cancel();
        let closed = timeout(CLOSE_TIMEOUT, self.closed.cancelled())
            .await
            .is_ok();
        match self.process {
            Some(process) => process.stop().await,
            None => closed,
        }
    }
}

/// The error is only whether the server has refused the handshake: its words could quote a secret.
async fn connect<T>(
    transport: T,
    cwd: &Path,
    handshake: ClientLifecycleMode,
) -> Result<(Arc<LentService>, CancellationToken), bool>
where
    T: Transport<RoleClient> + 'static,
{
    let closed = CancellationToken::new();
    let transport = LentTransport {
        inner: transport,
        _closed: closed.clone().drop_guard(),
    };
    let root = Url::from_directory_path(cwd).map_err(|()| false)?;
    let mut root = Root::new(root.to_string());
    if let Some(name) = cwd.file_name() {
        root = root.with_name(name.to_string_lossy());
    }
    let client = LentClient {
        root,
    };
    let service = serve_client_with_lifecycle(client, transport, handshake)
        .await
        .map_err(|error| matches!(error, ClientInitializeError::JsonRpcError(_)))?;
    Ok((Arc::new(service), closed))
}

async fn list_tools(server: &Peer<RoleClient>) -> Result<Vec<McpTool>, Failure> {
    let failed = |message: &'static str| Failure::new("tool_list_failed", message);
    let mut tools = Vec::new();
    let mut cursor = None;
    for _ in 0..MAX_PAGES {
        let page = server
            .list_tools(Some(
                PaginatedRequestParams::default().with_cursor(cursor.take()),
            ))
            .await
            .map_err(|_| failed("The server did not list its tools"))?;
        for tool in page.tools {
            let size = serde_json::to_vec(&tool).map_or(usize::MAX, |json| json.len());
            if size > MAX_TOOL_BYTES || tools.len() == MAX_TOOLS {
                return Err(failed("The server has too many or too large tools"));
            }
            tools.push(tool);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(tools);
        }
    }
    Err(failed("The server's list of tools does not end"))
}
