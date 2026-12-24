//! The connected client, as the version-neutral core sees it. `v1` implements it.

use std::path::Path;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::features::Features;
use crate::ids::SessionId;
use crate::update::{Task, ToolUpdate, Update};

#[async_trait]
pub trait Client: Send + Sync + 'static {
    fn features(&self) -> &Features;

    /// Queues an update. Updates, and the responses sent after them, arrive in this order.
    fn update(&self, session: &SessionId, update: Update);

    /// Whether the client still has what it was told in the session of this child agent.
    fn has_child(&self, child: &SessionId) -> bool;

    /// The tasks of this session that the client shows as running.
    fn open_tasks(&self, session: &SessionId) -> Vec<Task>;

    /// Asks the user about a tool call. `withdrawn` means the question was settled elsewhere:
    /// implementations cancel the request and return [`PermissionReply::Dismissed`].
    async fn ask_permission(
        &self,
        request: PermissionRequest,
        withdrawn: CancellationToken,
    ) -> PermissionReply;

    /// Shows a form. `withdrawn` works as in [`Client::ask_permission`].
    async fn ask(&self, form: Form, withdrawn: CancellationToken) -> FormReply;

    async fn read_text_file(&self, session: &SessionId, path: &Path) -> Result<String, FileError>;

    async fn write_text_file(
        &self,
        session: &SessionId,
        path: &Path,
        text: &str,
    ) -> Result<(), FileError>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionRequest {
    pub session: SessionId,
    /// The call to approve, complete enough to be shown on its own.
    pub tool: ToolUpdate,
    pub title: String,
    pub description: Option<String>,
    /// A stray key press must not approve it.
    pub default_to_no: bool,
    pub options: Vec<PermissionOption>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: PermissionKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

impl PermissionKind {
    pub fn rejects(self) -> bool {
        matches!(self, Self::RejectOnce | Self::RejectAlways)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionReply {
    /// The id of an offered option.
    Selected(String),
    /// Closed without a choice, or withdrawn. Decides nothing.
    Dismissed,
    /// The client could not ask. Decides nothing.
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub session: SessionId,
    pub tool_id: String,
    pub message: String,
    pub questions: Vec<Question>,
    /// It decides about a command, so nothing but a choice may answer it.
    pub decides: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub text: String,
    pub kind: QuestionKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionKind {
    YesNo,
    Single(Vec<String>),
    Multi(Vec<String>),
    Text,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FormReply {
    Submitted(Vec<FormAnswer>),
    /// The user chose not to answer.
    Declined,
    /// Closed without a choice, or withdrawn. The questions stay open.
    Dismissed,
    /// The client could not ask. The questions stay open.
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormAnswer {
    pub question_id: String,
    /// In the engine's answer type for the question; absent when skipped.
    pub answer: Option<Value>,
    /// Free text given instead of, or next to, the offered choices.
    pub custom: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FileError {
    /// The client answered with an error, so nothing was written.
    #[error("{message}")]
    Rejected { code: i64, message: String },
    /// The connection ended before an answer. A write may have happened.
    #[error("the editor did not answer")]
    NoAnswer,
}
