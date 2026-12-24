//! ACP v1: requests in, core calls out. Decisions live in `core`.

mod air;
mod client;
mod form;
mod parse;
mod render;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodAgent, AuthenticateRequest, AuthenticateResponse,
    CancelNotification, CloseSessionRequest, CloseSessionResponse, DeleteSessionRequest,
    DeleteSessionResponse, ForkSessionRequest, ForkSessionResponse, Implementation,
    InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
    LoadSessionRequest, LoadSessionResponse, McpCapabilities, McpServer, Meta, NewSessionRequest,
    NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse, ResumeSessionRequest,
    ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
    SessionDeleteCapabilities, SessionForkCapabilities, SessionId as WireId,
    SessionListCapabilities, SessionModeState, SessionNotification, SessionResumeCapabilities,
    SessionTitleCapabilities, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    SetSessionModeRequest, SetSessionModeResponse, SetSessionTitleRequest, SetSessionTitleResponse,
    StopReason, SystemPrompt,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    on_receive_notification, on_receive_request, Agent, ConnectTo, Error, ErrorCode,
    JsonRpcNotification, JsonRpcResponse,
};
use futures::FutureExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::core::{Cancelled, Core, CoreError, ListQuery, OpenRequest, Opened, PromptEvent, Reply};
use crate::features::{Features, OpenFiles};
use crate::ids::SessionId;
use crate::update::{ConfigValue, Failure, TurnEnd};
use client::V1Client;
use parse::{invalid, session_id, session_not_found};

const SETUP: &str = "refact-setup";

type Connection = ConnectionTo<agent_client_protocol::Client>;

/// Serves one v1 connection.
#[derive(Clone)]
pub(crate) struct Server(Arc<Inner>);

struct Inner {
    backend: Arc<dyn Backend>,
    open_files: OpenFiles,
    /// Set by `initialize`, which says what the client can do.
    core: OnceLock<Arc<Core>>,
    /// How many the client has sent.
    requests: AtomicUsize,
    subscriptions: air::Subscriptions,
}

/// A responder that whoever comes first takes.
struct Shared<T: JsonRpcResponse>(Arc<Mutex<Option<Responder<T>>>>);

impl<T: JsonRpcResponse> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: JsonRpcResponse> Shared<T> {
    fn new(responder: Responder<T>) -> Self {
        Self(Arc::new(Mutex::new(Some(responder))))
    }

    fn respond(&self, result: Result<T, Error>) {
        let responder = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(responder) = responder {
            respond(responder, result);
        }
    }
}

fn respond<T: JsonRpcResponse>(responder: Responder<T>, result: Result<T, Error>) {
    if let Err(error) = responder.respond_with_result(result) {
        tracing::debug!(%error, "the client is gone");
    }
}

fn wire_error(error: CoreError) -> Error {
    let message = error.to_string();
    let with_message = |mut error: Error| {
        error.message = message;
        error
    };
    match error {
        CoreError::SessionNotFound(id) => session_not_found(&id.to_string()),
        CoreError::ChildSession | CoreError::Invalid(_) => with_message(Error::invalid_params()),
        CoreError::NoModel => with_message(Error::auth_required()),
        CoreError::Cancelled => Error::request_cancelled(),
        CoreError::Changed => {
            with_message(Error::internal_error()).data(json!({"reason": "transcriptChanged"}))
        }
        CoreError::Failed(_) => with_message(Error::internal_error()),
    }
}

/// With a record of the failure the end is no error.
fn prompt_result(end: TurnEnd, failure: Option<Failure>) -> Result<PromptResponse, Error> {
    if let Some(failure) = failure {
        let meta = air::failed(failure);
        return Ok(PromptResponse::new(StopReason::EndTurn).meta(meta));
    }
    let reason = match end {
        TurnEnd::EndTurn => StopReason::EndTurn,
        TurnEnd::MaxTokens => StopReason::MaxTokens,
        TurnEnd::Refusal => StopReason::Refusal,
        TurnEnd::Cancelled => StopReason::Cancelled,
        TurnEnd::Failed {
            code,
            message,
        } => {
            let mut error = match code.as_deref() {
                Some("no_model" | "authentication_failed") => Error::auth_required(),
                _ => Error::internal_error(),
            };
            error.message = message;
            return Err(error);
        }
    };
    Ok(PromptResponse::new(reason))
}

/// What the responses to opening a session have in common.
struct Setup {
    id: String,
    modes: Option<SessionModeState>,
    options: Vec<SessionConfigOption>,
    meta: Option<Meta>,
}

impl Setup {
    fn new(opened: Opened, features: &Features) -> Self {
        let meta = json!({
            "chatId": opened.id.chat_id(),
            "projectId": opened.project_id,
            "url": opened.url,
        });
        Self {
            id: opened.id.to_string(),
            modes: render::modes(&opened.options, features),
            options: render::config_options(opened.options, features),
            meta: Some(Meta::from_iter([("refact".to_owned(), meta)])),
        }
    }
}

/// Answers with what the core reports, as soon as it does.
fn opened<T: JsonRpcResponse>(
    core: &Core,
    responder: Responder<T>,
    response: impl FnOnce(Setup) -> T + Send + 'static,
) -> (Cancelled, Reply<Result<Opened, CoreError>>) {
    let cancellation = responder.cancellation();
    let cancelled = async move { cancellation.cancelled().await }.boxed();
    let features = core.features().clone();
    let reply = Box::new(move |result: Result<Opened, CoreError>| {
        let result = result.map(|opened| response(Setup::new(opened, &features)));
        respond(responder, result.map_err(wire_error));
    });
    (cancelled, reply)
}

fn open_request(
    cwd: std::path::PathBuf,
    servers: Vec<McpServer>,
    additional_directories: &[std::path::PathBuf],
    system_prompt: Option<&SystemPrompt>,
    meta: Option<&Meta>,
) -> Result<OpenRequest, Error> {
    parse::refuse_unsupported(additional_directories, system_prompt)?;
    Ok(OpenRequest {
        cwd,
        servers: parse::servers(servers)?,
        servers_wait: parse::servers_wait(meta),
        skill_roots: parse::skill_roots(meta),
    })
}

impl Server {
    pub(crate) fn new(backend: Arc<dyn Backend>, open_files: OpenFiles) -> Self {
        Self(Arc::new(Inner {
            backend,
            open_files,
            core: OnceLock::new(),
            requests: AtomicUsize::new(0),
            subscriptions: air::Subscriptions::default(),
        }))
    }

    /// Ends what the client left behind, in bounded time.
    pub(crate) async fn close(&self) {
        if let Some(core) = self.0.core.get() {
            core.disconnect().await;
        }
    }

    fn core(&self) -> Result<Arc<Core>, Error> {
        self.0.core.get().cloned().ok_or_else(|| {
            let mut error = Error::invalid_request();
            error.message = "The connection is not initialized".into();
            error
        })
    }

    fn subscriptions(&self) -> &air::Subscriptions {
        &self.0.subscriptions
    }

    pub(crate) fn agent(&self) -> impl ConnectTo<agent_client_protocol::Client> {
        macro_rules! request {
            ($method:ident) => {{
                let server = self.clone();
                async move |request, responder, connection| {
                    server.0.requests.fetch_add(1, Ordering::Relaxed);
                    server.$method(request, responder, &connection);
                    Ok(())
                }
            }};
        }
        let server = self.clone();
        Agent
            .v1()
            .name("refact")
            .on_receive_request(request!(initialize), on_receive_request!())
            .on_receive_request(request!(authenticate), on_receive_request!())
            .on_receive_request(request!(new_session), on_receive_request!())
            .on_receive_request(request!(load_session), on_receive_request!())
            .on_receive_request(request!(resume_session), on_receive_request!())
            .on_receive_request(request!(fork_session), on_receive_request!())
            .on_receive_request(request!(list_sessions), on_receive_request!())
            .on_receive_request(request!(close_session), on_receive_request!())
            .on_receive_request(request!(delete_session), on_receive_request!())
            .on_receive_request(request!(set_title), on_receive_request!())
            .on_receive_request(request!(set_mode), on_receive_request!())
            .on_receive_request(request!(set_config_option), on_receive_request!())
            .on_receive_request(request!(prompt), on_receive_request!())
            .on_receive_request(request!(air_request), on_receive_request!())
            .on_receive_notification(
                async move |cancel: CancelNotification, _connection| {
                    if let (Ok(core), Ok(id)) = (server.core(), session_id(&cancel.session_id)) {
                        core.cancel(&id);
                    }
                    Ok(())
                },
                on_receive_notification!(),
            )
    }

    fn initialize(
        &self,
        request: InitializeRequest,
        responder: Responder<InitializeResponse>,
        connection: &Connection,
    ) {
        let features = parse::features(&request, self.0.open_files);
        let greeting = self.greeting(&features);
        let client = V1Client::new(features, connection.clone());
        let core = Core::new(self.0.backend.clone(), Arc::new(client));
        let result = if self.0.core.set(core).is_ok() {
            Ok(greeting)
        } else {
            let mut error = Error::invalid_request();
            error.message = "The connection is already initialized".into();
            Err(error)
        };
        respond(responder, result);
    }

    fn greeting(&self, features: &Features) -> InitializeResponse {
        let sessions = SessionCapabilities::new()
            .list(SessionListCapabilities::new())
            .delete(SessionDeleteCapabilities::new())
            .fork(SessionForkCapabilities::new())
            .title(SessionTitleCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new());
        let capabilities = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
            .mcp_capabilities(McpCapabilities::new().http(true))
            .session_capabilities(sessions);
        let setup = AuthMethodAgent::new(SETUP, "Set up a model provider in Refact").description(
            "Opens Refact, where you sign in to a provider or add an API key".to_owned(),
        );
        InitializeResponse::new(agent_client_protocol::schema::ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .auth_methods(vec![AuthMethod::Agent(setup)])
            .agent_info(Implementation::new("refact", self.0.backend.version()).title("Refact"))
            .meta(air::greeting(features))
    }

    /// Does the work next to the connection, which goes on reading.
    fn answer<T, F>(
        &self,
        responder: Responder<T>,
        connection: &Connection,
        work: impl FnOnce(Arc<Core>) -> F,
    ) where
        T: JsonRpcResponse,
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        match self.core() {
            Ok(core) => {
                let work = work(core);
                run(connection, async move { respond(responder, work.await) });
            }
            Err(error) => respond(responder, Err(error)),
        }
    }

    fn authenticate(
        &self,
        request: AuthenticateRequest,
        responder: Responder<AuthenticateResponse>,
        connection: &Connection,
    ) {
        let cancellation = responder.cancellation();
        // Some clients send it after every `initialize`, whether or not anybody wants to sign in.
        let is_routine = self.0.requests.load(Ordering::Relaxed) == 2;
        self.answer(responder, connection, move |core| async move {
            if &*request.method_id.0 != SETUP {
                return Err(invalid("Refact has no such authentication method"));
            }
            tokio::select! {
                biased;
                done = core.set_up_provider(!is_routine) => done.map_err(wire_error)?,
                () = cancellation.cancelled() => return Err(Error::request_cancelled()),
            }
            Ok(AuthenticateResponse::new())
        });
    }

    fn new_session(
        &self,
        request: NewSessionRequest,
        responder: Responder<NewSessionResponse>,
        connection: &Connection,
    ) {
        let parsed = self.core().and_then(|core| {
            let open = open_request(
                request.cwd,
                request.mcp_servers,
                &request.additional_directories,
                request.system_prompt.as_ref(),
                request.meta.as_ref(),
            )?;
            Ok((core, open))
        });
        match parsed {
            Ok((core, open)) => {
                let (cancelled, reply) = opened(&core, responder, |setup| {
                    NewSessionResponse::new(setup.id)
                        .modes(setup.modes)
                        .config_options(setup.options)
                        .meta(setup.meta)
                });
                run(connection, core.new_session(open, cancelled, reply));
            }
            Err(error) => respond(responder, Err(error)),
        }
    }

    fn load_session(
        &self,
        request: LoadSessionRequest,
        responder: Responder<LoadSessionResponse>,
        connection: &Connection,
    ) {
        let parsed = self.existing(&request.session_id).and_then(|(core, id)| {
            let open = open_request(
                request.cwd,
                request.mcp_servers,
                &request.additional_directories,
                request.system_prompt.as_ref(),
                request.meta.as_ref(),
            )?;
            Ok((core, id, open))
        });
        match parsed {
            Ok((core, id, open)) => {
                let (cancelled, reply) = opened(&core, responder, |setup| {
                    LoadSessionResponse::new()
                        .modes(setup.modes)
                        .config_options(setup.options)
                        .meta(setup.meta)
                });
                let work = core.open_session(id, open, true, cancelled, reply);
                run(connection, work);
            }
            Err(error) => respond(responder, Err(error)),
        }
    }

    fn resume_session(
        &self,
        request: ResumeSessionRequest,
        responder: Responder<ResumeSessionResponse>,
        connection: &Connection,
    ) {
        let parsed = self.existing(&request.session_id).and_then(|(core, id)| {
            let open = open_request(
                request.cwd,
                request.mcp_servers,
                &request.additional_directories,
                request.system_prompt.as_ref(),
                request.meta.as_ref(),
            )?;
            Ok((core, id, open))
        });
        match parsed {
            Ok((core, id, open)) => {
                let (cancelled, reply) = opened(&core, responder, |setup| {
                    ResumeSessionResponse::new()
                        .modes(setup.modes)
                        .config_options(setup.options)
                        .meta(setup.meta)
                });
                let work = core.open_session(id, open, false, cancelled, reply);
                run(connection, work);
            }
            Err(error) => respond(responder, Err(error)),
        }
    }

    fn fork_session(
        &self,
        request: ForkSessionRequest,
        responder: Responder<ForkSessionResponse>,
        connection: &Connection,
    ) {
        let parsed = self.existing(&request.session_id).and_then(|(core, id)| {
            if request.cursor_id.is_some() {
                return Err(invalid(
                    "Refact copies whole sessions: cursorId is not supported",
                ));
            }
            let last = air::fork_point(request.meta.as_ref()).filter(|_| core.features().is_air());
            let open = open_request(
                request.cwd,
                request.mcp_servers,
                &request.additional_directories,
                request.system_prompt.as_ref(),
                request.meta.as_ref(),
            )?;
            Ok((core, id, last, open))
        });
        match parsed {
            Ok((core, id, last, open)) => {
                let (cancelled, reply) = opened(&core, responder, |setup| {
                    ForkSessionResponse::new(setup.id)
                        .modes(setup.modes)
                        .config_options(setup.options)
                        .meta(setup.meta)
                });
                run(connection, core.fork(id, last, open, cancelled, reply));
            }
            Err(error) => respond(responder, Err(error)),
        }
    }

    fn existing(&self, id: &WireId) -> Result<(Arc<Core>, SessionId), Error> {
        Ok((self.core()?, session_id(id)?))
    }

    fn list_sessions(
        &self,
        request: ListSessionsRequest,
        responder: Responder<ListSessionsResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let mut query = ListQuery {
                cwd: request.cwd,
                cursor: request.cursor,
                ..ListQuery::default()
            };
            air::refine(&mut query, request.meta.as_ref(), core.features())?;
            let page = core.list(query).await.map_err(wire_error)?;
            let rows = page.rows.into_iter();
            let rows = rows.map(|row| render::row(row, core.features()));
            Ok(ListSessionsResponse::new(rows.collect()).next_cursor(page.next_cursor))
        });
    }

    fn close_session(
        &self,
        request: CloseSessionRequest,
        responder: Responder<CloseSessionResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| {
            // An id that is not Refact's names nothing that could be open.
            let closing = session_id(&request.session_id).map(|id| core.close(&id));
            async move {
                if let Ok(closing) = closing {
                    closing.await.map_err(wire_error)?;
                }
                Ok(CloseSessionResponse::new())
            }
        });
    }

    fn delete_session(
        &self,
        request: DeleteSessionRequest,
        responder: Responder<DeleteSessionResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let features = core.features();
            let delete = async {
                let id = session_id(&request.session_id)?;
                let deleted = match air::archives_deleted(features) {
                    true => core.set_archived(&id, true).await,
                    false => core.delete(&id).await,
                };
                deleted.map_err(wire_error)
            };
            match delete.await {
                // ACP has this succeed, but the contract of Air's index does not.
                Err(error)
                    if error.code == ErrorCode::RESOURCE_NOT_FOUND && !air::has_index(features) => {
                }
                deleted => deleted?,
            }
            Ok(DeleteSessionResponse::new())
        });
    }

    fn set_title(
        &self,
        request: SetSessionTitleRequest,
        responder: Responder<SetSessionTitleResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let id = session_id(&request.session_id)?;
            let title = core.rename(&id, &request.title).await.map_err(wire_error)?;
            Ok(SetSessionTitleResponse::new(title))
        });
    }

    fn set_mode(
        &self,
        request: SetSessionModeRequest,
        responder: Responder<SetSessionModeResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| {
            let set = session_id(&request.session_id).map(|id| {
                let mode = ConfigValue::Choice(request.mode_id.0.to_string());
                core.set_option(&id, "mode", mode)
            });
            async move {
                set?.await.map_err(wire_error)?;
                Ok(SetSessionModeResponse::new())
            }
        });
    }

    fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
        responder: Responder<SetSessionConfigOptionResponse>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| {
            let set = session_id(&request.session_id).and_then(|id| {
                let value = parse::option_value(request.value)?;
                Ok(core.set_option(&id, &request.config_id.0, value))
            });
            async move {
                let options = set?.await.map_err(wire_error)?;
                let options = render::config_options(options, core.features());
                Ok(SetSessionConfigOptionResponse::new(options))
            }
        });
    }

    /// Reaches the session before the next message of the client is read, so that a cancel finds it.
    fn prompt(
        &self,
        request: PromptRequest,
        responder: Responder<PromptResponse>,
        connection: &Connection,
    ) {
        let cancellation = responder.cancellation();
        let responder = Shared::new(responder);
        let ended = CancellationToken::new();
        let sent = self.existing(&request.session_id).and_then(|(core, id)| {
            let wanted = air::wanted(request.meta.as_ref(), core.features());
            let events = {
                let (responder, ended) = (responder.clone(), ended.clone().drop_guard());
                let (session, to) = (request.session_id, connection.clone());
                Box::new(move |event| {
                    let _ = &ended;
                    if let PromptEvent::Ended {
                        end,
                        failure,
                        files,
                    } = event
                    {
                        if let Some(wanted) = &wanted {
                            let report = air::report(wanted, &end, files);
                            notify(&to, SessionNotification::new(session.clone(), report));
                        }
                        responder.respond(prompt_result(end, failure));
                    }
                })
            };
            let blocks = parse::blocks(request.prompt)?;
            let skill_roots = parse::skill_roots(request.meta.as_ref());
            let ticket = core
                .prompt(&id, blocks, skill_roots, events)
                .map_err(wire_error)?;
            Ok((core, id, ticket))
        });
        match sent {
            Ok((core, id, ticket)) => run(connection, async move {
                tokio::select! {
                    () = ended.cancelled() => {}
                    () = cancellation.cancelled() => core.cancel_prompt(&id, ticket),
                }
            }),
            Err(error) => responder.respond(Err(error)),
        }
    }
}

fn notify(connection: &Connection, notification: impl JsonRpcNotification) {
    if let Err(error) = connection.send_notification(notification) {
        tracing::debug!(%error, "the client is gone");
    }
}

/// Ends with the connection.
fn run(connection: &Connection, work: impl Future<Output = ()> + Send + 'static) {
    let task = async move {
        work.await;
        Ok::<_, Error>(())
    };
    if let Err(error) = connection.spawn(task) {
        tracing::debug!(%error, "the client is gone");
    }
}
