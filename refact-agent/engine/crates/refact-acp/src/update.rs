//! What a client is told, independent of the protocol version.
//!
//! `chat` turns engine events into these values and `v1` renders them. Text is only ever
//! appended and every other value patches something by id, so a renderer needs no memory.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

use crate::ids::SessionId;

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    UserMessage(UserMessage),
    /// Appends to the agent's message.
    Text(TextDelta),
    /// Appends to the agent's reasoning.
    Thought(TextDelta),
    /// Appends an image or another non-text block to the agent's message.
    Media {
        message_id: String,
        block: Block,
    },
    /// The message changed in a way that appending cannot express. v1 has no way to say it.
    Rewritten {
        message_id: String,
        role: Role,
        blocks: Vec<Block>,
    },
    /// The messages left the chat: an aborted draft, an edit or a rewind. v1 has no way to say it.
    Removed {
        message_ids: Vec<String>,
    },
    Tool(ToolUpdate),
    Terminal(TerminalUpdate),
    /// The chat's task list, whole.
    Plan(Vec<PlanItem>),
    /// The plan of the chat's goal, whole and as Markdown. `None` takes it away.
    GoalPlan {
        id: String,
        text: Option<String>,
    },
    Usage(Usage),
    Compaction(Compaction),
    Failure(Failure),
    Notice(Notice),
    Task(Task),
    Child(ChildAgent),
    /// An announced child agent works in another directory than its parent.
    ChildDirectory {
        session: SessionId,
        cwd: PathBuf,
    },
    Info(SessionInfo),
    Config(Vec<ConfigOption>),
    Commands(Vec<Command>),
    /// Everything recorded before the session was opened has been sent.
    ReplayComplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
    Thought,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextDelta {
    pub message_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserMessage {
    pub message_id: String,
    pub blocks: Vec<Block>,
    /// The prompt of this connection that became this message. A v1 client already shows it.
    pub own_prompt: Option<String>,
}

/// Message content, in prompts and in updates.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Block {
    Text(String),
    /// `data` is base64.
    Image {
        mime_type: String,
        data: String,
    },
    Link(Link),
    Resource {
        uri: String,
        mime_type: Option<String>,
        body: ResourceBody,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Link {
    pub uri: String,
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResourceBody {
    Text(String),
    /// Base64.
    Blob(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    /// v1 shows it as failed.
    Cancelled,
}

/// The first report of a call carries everything known; later ones only what changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolUpdate {
    pub id: String,
    pub first: bool,
    /// The tool's own name, such as `apply_patch`.
    pub name: Option<String>,
    pub title: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<ToolStatus>,
    /// Replaces the earlier content.
    pub content: Option<Vec<ToolContent>>,
    pub locations: Option<Vec<Location>>,
    /// Only complete, parsed arguments.
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub facts: Option<ToolFacts>,
}

/// Facts that only some clients have a place for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolFacts {
    /// The call this one ran inside of, such as the `python` call of a script.
    pub parent: Option<String>,
    /// What a shell command is for, in the agent's words.
    pub command_description: Option<String>,
    pub mcp: Option<McpTool>,
    pub skill: Option<Skill>,
    /// The call started a child agent.
    pub child_agent: bool,
    /// The work goes on after the call returned.
    pub backgrounded: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpTool {
    pub server: String,
    pub tool: String,
    /// Not its name but its `command` says what it does: a JetBrains IDE has a single tool.
    pub by_command: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ToolContent {
    Block(Block),
    Diff(FileDiff),
    /// The display terminal that [`Update::Terminal`] writes to.
    Terminal(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileDiff {
    /// Absolute.
    pub path: PathBuf,
    /// `None` for a new file.
    pub old_text: Option<String>,
    pub new_text: String,
    /// The same change as Git hunks, when they are exact.
    pub hunks: Option<String>,
}

impl FileDiff {
    /// Nothing to show: a file that would be deleted, with a text that is not known.
    pub fn is_empty(&self) -> bool {
        self.old_text.as_deref() == Some("") && self.new_text.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// Absolute.
    pub path: PathBuf,
    /// One-based.
    pub line: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalUpdate {
    pub tool_id: String,
    pub terminal_id: String,
    pub event: TerminalEvent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    Started {
        command: String,
        cwd: Option<PathBuf>,
    },
    /// Appends.
    Output(String),
    Exited {
        code: Option<i32>,
        signal: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub id: String,
    pub text: String,
    pub status: PlanStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
    /// Protocols have no failed status: rendered as pending, with "Failed: " before the text.
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    /// Tokens in context after the last model call.
    pub used: u64,
    pub size: Option<u64>,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    pub id: String,
    pub status: CompactionStatus,
    pub manual: bool,
    pub tokens_before: Option<u64>,
    pub tokens_after: Option<u64>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionStatus {
    Running,
    Completed,
    Failed,
}

/// Something went wrong in the turn. The same `id` with a higher `revision` updates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub id: String,
    pub revision: u32,
    pub category: FailureCategory,
    pub state: FailureState,
    pub title: String,
    pub details: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureState {
    /// Refact tries again by itself, so the turn goes on.
    Retrying,
    /// A retry worked.
    Recovered,
    Final,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureCategory {
    /// Rate, spend or context limits.
    Limit,
    /// Credentials or access.
    Access,
    /// The request itself was refused.
    Request,
    Service,
    Connection,
    Unknown,
}

/// Live only: never part of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: String,
    pub severity: Severity,
    pub text: String,
    /// Where the chat opens in Refact, when the user should look there.
    pub link: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Work that goes on after its call returned, or without a prompt of this client. Told when it
/// starts and when it ends. For a client that does not show it, its end is no news.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub kind: TaskKind,
    pub name: String,
    pub details: Option<String>,
    /// The call that shows it.
    pub tool_id: Option<String>,
    pub state: TaskState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    Command,
    /// Runs until it is done: Refact has no way to stop it.
    Script,
    Turn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Running,
    Completed,
    Failed,
    /// Stopped, or gone without a word.
    Stopped,
}

/// Files that tools changed for certain. Commands change files too, and nobody reports those.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangedFiles {
    /// Absolute. Removed files and former names count.
    pub paths: BTreeSet<PathBuf>,
    /// Some were left out.
    pub cut: bool,
}

impl ChangedFiles {
    pub fn extend(&mut self, more: Self) {
        self.paths.extend(more.paths);
        self.cut |= more.cut;
    }
}

/// How a turn ended. Only what the engine confirmed: a lost connection is `Failed`, never `EndTurn`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    EndTurn,
    MaxTokens,
    Refusal,
    Cancelled,
    Failed {
        code: Option<String>,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildAgent {
    pub agent_id: String,
    pub parent: SessionId,
    /// Absent until the child's chat exists.
    pub session: Option<SessionId>,
    /// The call that started it.
    pub tool_id: Option<String>,
    pub title: String,
    pub status: ChildStatus,
    pub progress: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildStatus {
    Queued,
    Running,
    WaitingForApproval,
    Completed,
    Failed,
    Cancelled,
}

impl ChildStatus {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Absent fields did not change.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    pub title: Option<String>,
    /// RFC 3339.
    pub updated_at: Option<String>,
    pub archived: Option<bool>,
    /// `Some(None)`: the chat has no goal any more.
    pub goal: Option<Option<Goal>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub objective: String,
    pub status: GoalStatus,
    pub iterations: u32,
    pub last_reason: Option<String>,
    pub created_at_ms: Option<u64>,
    pub tokens_used: Option<u64>,
    pub token_budget: Option<u64>,
    /// From its start to its pause or end, when that moment was seen.
    pub seconds_used: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    Limited,
    Complete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub category: ConfigCategory,
    pub kind: ConfigKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigCategory {
    Mode,
    Model,
    ThoughtLevel,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigKind {
    Select {
        current: String,
        choices: Vec<Choice>,
        recommended: Option<String>,
    },
    Toggle(bool),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
    /// Shown as a heading, such as the provider of a model.
    pub group: Option<String>,
    /// For a model: the reasoning efforts it offers.
    pub efforts: Vec<String>,
    /// For a mode.
    pub mode: Option<ModeKind>,
}

/// What clients that mark modes should know about one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeKind {
    Standard,
    Plan,
    /// It runs everything without asking.
    FullAccess,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigValue {
    Choice(String),
    Toggle(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Without the slash.
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
    pub skill: Option<Skill>,
}
