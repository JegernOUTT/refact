//! The connected v1 client.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use agent_client_protocol::v1::schema::{
    PermissionOption as WireOption, PermissionOptionKind, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, SessionId as WireId, SessionMessage,
    SessionNotification, SessionUpdate, WriteTextFileRequest,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Error, JsonRpcNotification, JsonRpcRequest, UntypedMessage};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{air, form, render};
use crate::client::{
    Client, FileError, Form, FormReply, PermissionKind, PermissionReply, PermissionRequest,
};
use crate::features::{ChildSessions, Features};
use crate::ids::SessionId;
use crate::update::{Task, TaskState, Update, UserMessage};

pub(super) struct V1Client {
    features: Features,
    connection: ConnectionTo<agent_client_protocol::Client>,
    /// Announced child sessions with their parents.
    parents: Mutex<HashMap<SessionId, SessionId>>,
    /// The same for JetBrains Air.
    children: Mutex<air::Children>,
    /// Tells the tasks of this connection from those of an earlier one.
    tag: String,
    /// The tasks that JetBrains Air shows as running. Closing their session does not end them.
    tasks: Mutex<HashMap<(SessionId, String), Task>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl V1Client {
    pub(super) fn new(
        features: Features,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> Self {
        Self {
            features,
            connection,
            parents: Mutex::default(),
            children: Mutex::default(),
            tag: air::new_tag(),
            tasks: Mutex::default(),
        }
    }

    fn notify(&self, notification: impl JsonRpcNotification) {
        super::notify(&self.connection, notification);
    }

    /// What the client calls this session.
    fn name(&self, session: &SessionId) -> String {
        lock(&self.children).name(session)
    }

    fn send(&self, session: &SessionId, update: SessionUpdate) {
        self.notify(SessionNotification::new(self.name(session), update));
    }

    /// An update that the protocol does not know.
    fn send_own(&self, session: &SessionId, update: Value) {
        let params = json!({"sessionId": self.name(session), "update": update});
        match UntypedMessage::new("session/update", params) {
            Ok(notification) => self.notify(notification),
            Err(error) => tracing::warn!(%error, "an update could not be written"),
        }
    }

    /// `None` when the question was withdrawn, which the client is told.
    async fn request<R: JsonRpcRequest>(
        &self,
        request: R,
        withdrawn: &CancellationToken,
    ) -> Option<Result<R::Response, Error>> {
        if withdrawn.is_cancelled() {
            return None;
        }
        let sent = self.connection.send_request(request);
        let cancellation = sent.cancellation_handle();
        tokio::select! {
            biased;
            () = withdrawn.cancelled() => {
                if let Err(error) = cancellation.cancel() {
                    tracing::debug!(%error, "the client is gone");
                }
                None
            }
            answer = sent.block_task() => Some(answer),
        }
    }

    fn file_error(&self, error: Error) -> FileError {
        if self.connection.is_incoming_closed() {
            FileError::NoAnswer
        } else {
            FileError::Rejected {
                code: i32::from(error.code).into(),
                message: reason(&error),
            }
        }
    }
}

/// What the client says about an error, no longer than the engine keeps it. The SDKs call whatever
/// they did not expect "Internal error" and put the reason into `data`, as a text or as `details`.
pub(super) fn reason(error: &Error) -> String {
    const MAX_CHARS: usize = 500;
    let mut reason = error.message.clone();
    if let Some(data) = error.data.as_ref().filter(|data| !data.is_null()) {
        let details = data.get("details").unwrap_or(data);
        let details = details
            .as_str()
            .map_or_else(|| details.to_string(), str::to_owned);
        reason = format!("{reason}: {details}");
    }
    reason.chars().take(MAX_CHARS).collect()
}

/// What a child agent is told comes from its parent, not from the user.
fn from_parent(message: UserMessage, child: &SessionId, parent: &SessionId) -> SessionUpdate {
    let content: Vec<_> = message.blocks.into_iter().map(render::content).collect();
    SessionUpdate::SessionMessage(
        SessionMessage::new(message.message_id)
            .sender_session_id(WireId::new(parent.to_string()))
            .recipient_session_id(WireId::new(child.to_string()))
            .content(content),
    )
}

#[async_trait]
impl Client for V1Client {
    fn features(&self) -> &Features {
        &self.features
    }

    fn update(&self, session: &SessionId, update: Update) {
        if self.features.child_sessions == ChildSessions::AirDraft {
            let told = lock(&self.children).tell(session, &update);
            for (session, update) in told.own {
                self.send_own(&session, update);
            }
            if told.enough {
                return;
            }
        }
        let update = match update {
            Update::Task(task) => {
                if let Some(update) = air::task(&task, &self.tag, &self.features) {
                    let id = (session.clone(), task.id.clone());
                    let is_news = if task.state == TaskState::Running {
                        lock(&self.tasks).insert(id, task);
                        true
                    } else {
                        lock(&self.tasks).remove(&id).is_some()
                    };
                    if is_news {
                        self.send_own(session, update);
                    }
                }
                return;
            }
            Update::UserMessage(message) => {
                let parent = lock(&self.parents).get(session).cloned();
                match parent {
                    Some(parent) => {
                        self.send(session, from_parent(message, session, &parent));
                        return;
                    }
                    None => Update::UserMessage(message),
                }
            }
            Update::Child(child) if self.features.child_sessions == ChildSessions::Standard => {
                if let Some(id) = &child.session {
                    lock(&self.parents).insert(id.clone(), session.clone());
                }
                Update::Child(child)
            }
            update => update,
        };
        for update in render::update(update, &self.features) {
            self.send(session, update);
        }
    }

    /// Air starts over with every connection. Others know a child by its id for good.
    fn has_child(&self, child: &SessionId) -> bool {
        self.features.child_sessions != ChildSessions::AirDraft || lock(&self.children).has(child)
    }

    fn open_tasks(&self, session: &SessionId) -> Vec<Task> {
        let tasks = lock(&self.tasks);
        let own = tasks.iter().filter(|((owner, _), _)| owner == session);
        own.map(|(_, task)| task.clone()).collect()
    }

    async fn ask_permission(
        &self,
        mut request: PermissionRequest,
        withdrawn: CancellationToken,
    ) -> PermissionReply {
        let meta = air::permission(&request, &self.features);
        if request.default_to_no && self.features.is_air() {
            request.options.sort_by_key(|option| !option.kind.rejects());
        }
        let options = request
            .options
            .into_iter()
            .map(|option| {
                let kind = match option.kind {
                    PermissionKind::AllowOnce => PermissionOptionKind::AllowOnce,
                    PermissionKind::AllowAlways => PermissionOptionKind::AllowAlways,
                    PermissionKind::RejectOnce => PermissionOptionKind::RejectOnce,
                    PermissionKind::RejectAlways => PermissionOptionKind::RejectAlways,
                };
                WireOption::new(option.id, option.name, kind)
            })
            .collect();
        let tool = render::tool_call_update(request.tool, &self.features);
        let request =
            RequestPermissionRequest::new(request.session.to_string(), tool, options).meta(meta);
        match self.request(request, &withdrawn).await {
            None => PermissionReply::Dismissed,
            Some(Ok(answer)) => match answer.outcome {
                RequestPermissionOutcome::Selected(selected) => {
                    PermissionReply::Selected(selected.option_id.0.to_string())
                }
                _ => PermissionReply::Dismissed,
            },
            Some(Err(error)) => PermissionReply::Failed(error.message),
        }
    }

    async fn ask(&self, form: Form, withdrawn: CancellationToken) -> FormReply {
        let request = form::request(&form, &self.features);
        match self.request(request, &withdrawn).await {
            None => FormReply::Dismissed,
            Some(Ok(answer)) => form::reply(&form, answer),
            Some(Err(error)) => FormReply::Failed(error.message),
        }
    }

    async fn read_text_file(&self, session: &SessionId, path: &Path) -> Result<String, FileError> {
        let request = ReadTextFileRequest::new(session.to_string(), path);
        match self.connection.send_request(request).block_task().await {
            Ok(answer) => Ok(answer.content),
            Err(error) => Err(self.file_error(error)),
        }
    }

    async fn write_text_file(
        &self,
        session: &SessionId,
        path: &Path,
        text: &str,
    ) -> Result<(), FileError> {
        let request = WriteTextFileRequest::new(session.to_string(), path, text);
        match self.connection.send_request(request).block_task().await {
            Ok(_) => Ok(()),
            Err(error) => Err(self.file_error(error)),
        }
    }
}
