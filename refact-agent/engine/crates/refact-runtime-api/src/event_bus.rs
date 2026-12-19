use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::fmt;

pub mod metadata_payloads;
pub mod payload;

pub mod browser_payloads;
pub mod exec_payloads;
pub mod topic_access;
pub mod voice_payloads;

pub const VERSION: u8 = 1;
pub const MAX_TOPICS: usize = 128;
pub const MAX_CONTROL_BYTES: usize = 32 * 1024;
pub const MAX_RECORD_BYTES: usize = 256 * 1024;
pub const MAX_REPLAY_RECORDS: usize = 256;
pub const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;
pub const HEARTBEAT_DEADLINE_MS: u64 = 45_000;
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
pub const MAX_CREDITS: u32 = 4;
pub const MAX_ACK_BYTES: usize = 4 * 1024;
pub const ACK_TIMEOUT_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeKind {
    Daemon,
    Project,
    Chat,
    Resource,
    ChatResource,
}

macro_rules! catalog {
    ($($variant:ident => $name:literal : $scope:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        pub enum Topic {
            $(#[serde(rename = $name)] $variant),+
        }

        impl Topic {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }

            pub const fn scope_kind(self) -> ScopeKind {
                match self { $(Self::$variant => ScopeKind::$scope),+ }
            }

            pub const fn supports_credits(self) -> bool {
                matches!(self, Self::BrowserFrame)
            }
        }
    };
}

catalog! {
    EngineIdentity => "engine.identity": Project,
    WorkerHealth => "worker.health": Project,
    WorkspaceRoots => "workspace.roots": Project,
    WorkspaceIndexing => "workspace.indexing": Project,
    CatalogCaps => "catalog.caps": Project,
    CatalogModes => "catalog.modes": Project,
    CatalogModels => "catalog.models": Project,
    CatalogTools => "catalog.tools": Project,
    CatalogCommands => "catalog.commands": Project,
    CatalogHooks => "catalog.hooks": Project,
    CatalogCustomization => "catalog.customization": Project,
    SettingsDefaults => "settings.defaults": Project,
    SettingsProjectDefaults => "settings.project-defaults": Project,
    SettingsProjectConfigs => "settings.project-configs": Project,
    SettingsProjectInformation => "settings.project-information": Project,
    SettingsIndexing => "settings.indexing": Project,
    SettingsSkills => "settings.skills": Project,
    SettingsCoordination => "settings.coordination": Project,
    SettingsBrowser => "settings.browser": Project,
    SettingsWebSearch => "settings.web-search": Project,
    SettingsPrivacyPolicy => "settings.privacy-policy": Project,
    SettingsPrivacyStatus => "settings.privacy-status": Project,
    SettingsTrajectory => "settings.trajectory": Project,
    SetupStatus => "setup.status": Project,
    ProviderCatalog => "provider.catalog": Project,
    ProviderReadiness => "provider.readiness": Project,
    ProviderQuota => "provider.quota": Project,
    ProviderAccount => "provider.account": Project,
    ProviderOauth => "provider.oauth": Project,
    ChatThread => "chat.thread": Chat,
    ChatSettings => "chat.settings": Chat,
    ChatSubmission => "chat.submission": Chat,
    ChatPersistence => "chat.persistence": Chat,
    ChatSkills => "chat.skills": Chat,
    ChatCollaboration => "chat.collaboration": Chat,
    HistoryList => "history.list": Project,
    ChatActivity => "chat.activity": Project,
    Notifications => "notifications": Project,
    AgentsStatus => "agents.status": Project,
    TasksList => "tasks.list": Project,
    TaskDetail => "task.detail": Resource,
    TaskBoard => "task.board": Resource,
    DaemonIdentity => "daemon.identity": Daemon,
    DaemonProjects => "daemon.projects": Daemon,
    DaemonWorkers => "daemon.workers": Daemon,
    DaemonEvents => "daemon.events": Daemon,
    DaemonLogs => "daemon.logs": Daemon,
    DaemonUpdate => "daemon.update": Daemon,
    DaemonRuntime => "daemon.runtime": Daemon,
    DaemonScheduler => "daemon.scheduler": Daemon,
    DaemonSettings => "daemon.settings": Daemon,
    DaemonLiveChats => "daemon.live_chats": Daemon,
    McpStatus => "mcp.status": Project,
    McpOauth => "mcp.oauth": Resource,
    McpInteractions => "mcp.interactions": Project,
    IntegrationsCatalog => "integrations.catalog": Project,
    TaskDocuments => "task.documents": Resource,
    TaskMemories => "task.memories": Resource,
    TaskGoal => "task.goal": Resource,
    JobsStatus => "jobs.status": ChatResource,
    ExecList => "exec.list": Project,
    ExecProcess => "exec.process": Resource,
    PythonWorkspace => "python.workspace": Project,
    AppsCatalog => "apps.catalog": Project,
    AppsViews => "apps.views": Project,
    WorkOverview => "work.overview": Project,
    WorkCausal => "work.causal": Project,
    Attention => "attention": Project,
    WorkspaceFiles => "workspace.files": Project,
    WorkspaceGit => "workspace.git": Project,
    WorkspaceWorktrees => "workspace.worktrees": Project,
    WorkspaceOrganization => "workspace.organization": Project,
    CodeintelStatus => "codeintel.status": Project,
    SchedulerAutomation => "scheduler.automation": Project,
    SchedulerCron => "scheduler.cron": Project,
    MetricsOverview => "metrics.overview": Project,
    ReviewStatus => "review.status": Resource,
    ReviewDeliveries => "review.deliveries": Resource,
    BuddyState => "buddy.state": Project,
    BuddyWork => "buddy.work": Project,
    BuddyAttention => "buddy.attention": Project,
    BuddyDecisions => "buddy.decisions": Project,
    BuddyApprovals => "buddy.approvals": Project,
    BuddySupervision => "buddy.supervision": Project,
    BuddyEditorial => "buddy.editorial": Project,
    BuddyOperator => "buddy.operator": Project,
    VoiceStatus => "voice.status": Project,
    VoiceTranscript => "voice.transcript": Resource,
    BrowserStatus => "browser.status": Project,
    BrowserFrame => "browser.frame": Resource,
    BrowserSelection => "browser.selection": Resource,
    ProviderOauthAttempt => "provider.oauth-attempt": Resource,
    ProjectLogs => "project.logs": Project,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    Daemon,
    Project {
        project_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chat_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
    },
}

impl Scope {
    pub fn project(project_id: impl Into<String>) -> Self {
        Self::Project {
            project_id: project_id.into(),
            chat_id: None,
            resource_id: None,
            variant: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TopicKey {
    pub topic: Topic,
    pub scope: Scope,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Seq(pub u64);

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for Seq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Seq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        if s.is_empty()
            || s.len() > 20
            || (s.len() > 1 && s.starts_with('0'))
            || !s.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(serde::de::Error::custom(
                "expected canonical decimal u64 sequence",
            ));
        }
        s.parse().map(Self).map_err(serde::de::Error::custom)
    }
}

fn deserialize_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    match u8::deserialize(deserializer)? {
        VERSION => Ok(VERSION),
        _ => Err(serde::de::Error::custom("unsupported event bus version")),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub epoch: String,
    pub seq: Seq,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataType {
    Snapshot,
    SnapshotBegin,
    SnapshotChunk,
    SnapshotEnd,
    Delta,
    Unavailable,
    Gap,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DataEnvelope<P = Value> {
    #[serde(deserialize_with = "deserialize_version")]
    pub v: u8,
    pub topic: Topic,
    pub scope: Scope,
    pub epoch: String,
    pub seq: Seq,
    pub subscription_revision: u64,
    #[serde(rename = "type")]
    pub data_type: DataType,
    pub payload: P,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ControlTopic {
    #[serde(rename = "_bus")]
    Bus,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ControlEnvelope {
    #[serde(deserialize_with = "deserialize_version")]
    pub v: u8,
    pub topic: ControlTopic,
    #[serde(flatten)]
    pub record: ControlRecord,
}

impl ControlEnvelope {
    pub fn new(record: ControlRecord) -> Self {
        Self {
            v: VERSION,
            topic: ControlTopic::Bus,
            record,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ControlRecord {
    Hello(Hello),
    Heartbeat(Heartbeat),
    SubscriptionAck(SubscriptionAck),
    TopicError(TopicError),
    Closing(Closing),
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Heartbeat {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Hello {
    pub connection_id: String,
    pub identity: Identity,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_deadline_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Identity {
    Daemon {
        instance_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_nonce: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
    },
    Worker {
        instance_id: String,
        project_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRequest {
    pub connection_id: String,
    pub request_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Vec<Interest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<Vec<TopicKey>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Interest {
    pub topic: Topic,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<u32>,
}

impl Interest {
    pub fn key(&self) -> TopicKey {
        TopicKey {
            topic: self.topic,
            scope: self.scope.clone(),
        }
    }

    pub fn credits_valid(&self) -> bool {
        self.credits
            .is_none_or(|n| self.topic.supports_credits() && (1..=MAX_CREDITS).contains(&n))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AckRequest {
    pub connection_id: String,
    pub topic: Topic,
    pub scope: Scope,
    pub seq: Seq,
}

impl AckRequest {
    pub fn key(&self) -> TopicKey {
        TopicKey {
            topic: self.topic,
            scope: self.scope.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SubscriptionAck {
    pub request_id: u64,
    pub subscription_revision: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TopicError {
    pub topic: Topic,
    pub scope: Scope,
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Closing {
    pub code: ErrorCode,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    UnsupportedTopic,
    InvalidScope,
    InvalidControl,
    StaleRequest,
    NotFound,
    Unavailable,
    SlowConsumer,
    Revoked,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotEncoding {
    Base64Json,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SnapshotBegin {
    pub encoding: SnapshotEncoding,
    pub byte_length: usize,
    pub chunk_count: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SnapshotChunk {
    pub index: usize,
    pub data: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SnapshotEnd {
    pub chunk_count: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GapPayload {
    pub reason: GapReason,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    ReplayExpired,
    EpochChanged,
    SourceLag,
    RetentionBoundary,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UnavailablePayload {
    pub code: ErrorCode,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WireRecord {
    Control(ControlEnvelope),
    Data(DataEnvelope),
}
