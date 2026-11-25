use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecListPayload {
    pub processes: Vec<ExecProcessRow>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecProcessRow {
    pub process_id: String,
    pub status: ExecProcessStatus,
    pub command_preview: String,
    pub created_at_ms: u64,
    pub tty: bool,
    pub service_name: Option<String>,
    pub exit_code: Option<i32>,
    pub ended_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecProcessStatus {
    Starting,
    Running,
    Exited,
    SandboxLauncherFailed,
    Failed,
    Killed,
    TimedOut,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecProcessDetails {
    #[serde(flatten)]
    pub row: ExecProcessRow,
    pub command: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecProcessPayload {
    pub process: ExecProcessDetails,
    pub output: ExecOutputPayload,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecOutputMode {
    Raw,
    Transcript,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecOutputPayload {
    pub mode: ExecOutputMode,
    pub start: u64,
    pub next: u64,
    pub chunks: Vec<ExecOutputChunk>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecOutputChunk {
    pub seq: u64,
    pub stream: ExecStream,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStream {
    Stdout,
    Stderr,
    Combined,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecProcessDelta {
    Output {
        chunks: Vec<ExecOutputChunk>,
        next: u64,
    },
    Status {
        process: ExecProcessRow,
    },
}
