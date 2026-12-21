use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use parking_lot::Mutex;
use refact_runtime_api::event_bus::{Scope, Topic, TopicKey};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex as AMutex, Notify},
    task::JoinHandle,
};

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::event_bus_core::{hub::Partition, project_id, project_key};
use crate::global_context::GlobalContext;
use crate::integrations::runtime::EngineStateExt;

use super::mcp_auth::{oauth_token_matches, MCPOAuthTokens};
use super::mcp_interactions::PendingInteractions;
use super::session_mcp::{MCPAuthStatus, MCPConnectionStatus, SessionMCP, PROGRESS_STALE_MS};

const MAX_SERVERS: usize = 128;
const MAX_PATH_BYTES: usize = 4096;
const MAX_PROGRESS: usize = 8;
const MAX_OAUTH_FLOWS: usize = 128;

#[derive(Default)]
pub(crate) struct McpEventState {
    projections: Mutex<Projections>,
    pub(super) interactions: PendingInteractions,
    deadline_changed: Arc<Notify>,
    deadline_task: Mutex<Option<JoinHandle<()>>>,
    flows: Mutex<BTreeMap<String, OAuthFlow>>,
}

impl Drop for McpEventState {
    fn drop(&mut self) {
        if let Some(task) = self.deadline_task.get_mut().take() {
            task.abort();
        }
    }
}

#[derive(Default)]
struct Projections {
    servers: BTreeMap<String, Server>,
    oauth: BTreeMap<String, OAuthConfig>,
    workspace: Option<WorkspaceFence>,
    admitted: BTreeSet<String>,
    config_revision: u64,
    details_revision: u64,
    logs_revision: u64,
}

#[derive(PartialEq, Eq)]
struct WorkspaceFence {
    generation: u64,
    folders: Vec<PathBuf>,
    vcs_roots: Vec<PathBuf>,
}

impl WorkspaceFence {
    fn current(gcx: &GlobalContext) -> Self {
        Self {
            generation: gcx.client_state.workspace_generation(),
            folders: gcx
                .documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .clone(),
            vcs_roots: gcx
                .documents_state
                .workspace_vcs_roots
                .lock()
                .unwrap()
                .clone(),
        }
    }

    fn matches(&self, gcx: &GlobalContext) -> bool {
        if self.generation != gcx.client_state.workspace_generation() {
            return false;
        }
        let folders_match = self.folders == *gcx.documents_state.workspace_folders.lock().unwrap();
        let vcs_roots_match =
            self.vcs_roots == *gcx.documents_state.workspace_vcs_roots.lock().unwrap();
        folders_match && vcs_roots_match
    }
}

pub struct ConfiguredOauthRevision {
    config: u64,
    workspace: WorkspaceFence,
}

#[derive(Serialize, Clone)]
struct Server {
    config_path: String,
    oauth_resource_id: String,
    status: Connection,
    auth_status: &'static str,
    tool_count: usize,
    resource_count: usize,
    prompt_count: usize,
    details_revision: u64,
    logs_revision: u64,
    active_progress: Vec<Progress>,
    #[serde(skip)]
    session_id: uuid::Uuid,
    #[serde(skip)]
    oauth_probe: bool,
    #[serde(skip)]
    logs_dirty: bool,
}

#[derive(Serialize, Clone)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Connection {
    Connected,
    Connecting,
    Reconnecting { attempt: u32 },
    Failed,
    Disconnected,
    NeedsAuth,
}

#[derive(Serialize, Clone)]
struct Progress {
    token: String,
    progress: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<f64>,
    updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OAuthConfig {
    auth_type: &'static str,
    has_bound_token: bool,
    expires_at: i64,
    expiry_published: bool,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct OAuthSummary {
    auth_type: &'static str,
    authenticated: bool,
    expires_at: i64,
    needs_login: bool,
    oauth_available: bool,
}

pub(crate) const OAUTH_FLOW_TTL: Duration = Duration::from_secs(600);

struct OAuthFlow {
    config_path: String,
    expires_at_ms: i64,
    _callback: Option<tokio_util::sync::DropGuard>,
}

pub(crate) fn authorize_operator(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    if headers.contains_key("x-refact-observation")
        || crate::daemon_auth::authorize(app, headers).is_err()
    {
        return Err(ScratchError::new(
            StatusCode::FORBIDDEN,
            "MCP operator authorization required".into(),
        ));
    }
    Ok(())
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn resource_id_for_path(path: &str) -> String {
    format!("{:x}", Sha256::digest(path.as_bytes()))
}

pub(crate) fn path_is_admitted(gcx: &GlobalContext, path: &str) -> bool {
    let state = gcx.mcp_events().projections.lock();
    state.path_is_admitted(gcx, path)
}

pub(super) fn with_admitted_path<T>(
    gcx: &GlobalContext,
    path: &str,
    use_path: impl FnOnce() -> T,
) -> Option<T> {
    let state = gcx.mcp_events().projections.lock();
    state.path_is_admitted(gcx, path).then(use_path)
}

fn workspace_changed(gcx: &GlobalContext, state: &mut Projections) {
    state.workspace = None;
    state.config_revision = state.config_revision.wrapping_add(1);
    state.admitted.clear();
    state.servers.clear();
    let _ = gcx.event_bus.reset(
        Partition::Project,
        project_key(gcx, Topic::McpStatus),
        &serde_json::json!({"servers":[]}),
    );
    for (path, _) in std::mem::take(&mut state.oauth) {
        gcx.event_bus
            .forget(Partition::Project, &oauth_key(gcx, &path));
    }
    super::mcp_interactions::retain_admitted(gcx, &state.admitted, true);
    gcx.mcp_events().flows.lock().clear();
    gcx.mcp_events().deadline_changed.notify_one();
}

pub(crate) async fn refresh_admitted_sessions(gcx: &Arc<GlobalContext>) {
    let paths = gcx.mcp_events().projections.lock().admitted.clone();
    let active: Vec<_> = {
        let sessions = gcx.integration_sessions.lock().await;
        paths
            .iter()
            .filter_map(|path| sessions.get(path).cloned())
            .collect()
    };
    for session in active {
        let mut session = session.lock().await;
        if let Some(mcp) = session.as_any_mut().downcast_mut::<SessionMCP>() {
            mcp.attach_event_owner(gcx);
            mcp.publish_event_state(false);
        }
    }
}

impl Projections {
    fn path_is_admitted(&self, gcx: &GlobalContext, path: &str) -> bool {
        self.workspace
            .as_ref()
            .is_some_and(|workspace| workspace.matches(gcx))
            && self.admitted.contains(path)
    }

    fn allows_delivery(&self, gcx: &GlobalContext, key: &TopicKey) -> bool {
        if !self
            .workspace
            .as_ref()
            .is_some_and(|workspace| workspace.matches(gcx))
        {
            return false;
        }
        let Scope::Project {
            project_id: scope_project,
            resource_id,
            ..
        } = &key.scope
        else {
            return false;
        };
        scope_project == project_id(gcx)
            && (key.topic != Topic::McpOauth
                || resource_id.as_ref().is_some_and(|id| {
                    self.oauth
                        .keys()
                        .any(|path| &resource_id_for_path(path) == id)
                }))
    }
}

fn oauth_key(gcx: &GlobalContext, path: &str) -> TopicKey {
    TopicKey {
        topic: Topic::McpOauth,
        scope: Scope::Project {
            project_id: project_id(gcx).into(),
            chat_id: None,
            resource_id: Some(resource_id_for_path(path)),
            variant: None,
        },
    }
}

impl OAuthConfig {
    fn from_config(value: &Value) -> Self {
        let auth_type = match value.get("auth_type").and_then(Value::as_str) {
            Some("oauth2_pkce") => "oauth2_pkce",
            Some("oauth2" | "oauth2_client_credentials") => "oauth2_client_credentials",
            Some("bearer") => "bearer",
            _ => "none",
        };
        Self {
            auth_type,
            ..Self::default()
        }
    }

    fn with_tokens(mut self, path: &str, value: &Value, tokens: Option<&MCPOAuthTokens>) -> Self {
        let url = value.get("url").and_then(Value::as_str).map(str::trim);
        if self.auth_type == "oauth2_pkce" {
            if let Some(tokens) = tokens.filter(|tokens| oauth_token_matches(path, url, tokens)) {
                self.has_bound_token = true;
                self.expires_at = tokens.expires_at;
            }
        }
        self
    }

    fn summary(&self, session: Option<&Server>, now: i64) -> OAuthSummary {
        let configured = self.auth_type == "oauth2_pkce";
        let needs_auth =
            session.is_some_and(|s| matches!(s.auth_status, "needs_login" | "needs_reauth"));
        let authenticated =
            self.has_bound_token && !needs_auth && (self.expires_at == 0 || self.expires_at > now);
        OAuthSummary {
            auth_type: self.auth_type,
            authenticated,
            expires_at: self.expires_at,
            needs_login: needs_auth || (configured && !authenticated),
            oauth_available: configured || session.is_some_and(|s| s.oauth_probe),
        }
    }
}

impl Projections {
    fn publish_servers(&self, gcx: &GlobalContext) {
        #[derive(Serialize)]
        struct Servers<'a> {
            servers: Vec<&'a Server>,
        }
        let payload = Servers {
            servers: self.servers.values().collect(),
        };
        let _ = gcx.event_bus.replace(
            Partition::Project,
            project_key(gcx, Topic::McpStatus),
            &payload,
        );
    }

    fn publish_oauth(&self, gcx: &GlobalContext, path: &str, now: i64) {
        let fallback = OAuthConfig {
            auth_type: "none",
            ..Default::default()
        };
        let config = self.oauth.get(path).unwrap_or(&fallback);
        let _ = gcx.event_bus.replace(
            Partition::Project,
            oauth_key(gcx, path),
            &config.summary(self.servers.get(path), now),
        );
    }
}

pub(crate) fn configured_oauth_revision(gcx: &GlobalContext) -> ConfiguredOauthRevision {
    let mut state = gcx.mcp_events().projections.lock();
    let workspace = WorkspaceFence::current(gcx);
    if state
        .workspace
        .as_ref()
        .is_some_and(|previous| previous != &workspace)
    {
        workspace_changed(gcx, &mut state);
    }
    ConfiguredOauthRevision {
        config: state.config_revision,
        workspace,
    }
}

pub async fn refresh_configured_oauth(
    gcx: &GlobalContext,
    expected_revision: ConfiguredOauthRevision,
    rows: Vec<(&str, &Value)>,
) -> bool {
    let mut configured = BTreeMap::new();
    for (path, value) in rows
        .into_iter()
        .filter(|(path, value)| {
            path.len() <= MAX_PATH_BYTES
                && value.is_object()
                && value.get("operator_tools").is_none()
        })
        .take(MAX_SERVERS)
    {
        let config = OAuthConfig::from_config(value);
        let tokens = if config.auth_type == "oauth2_pkce" {
            match super::mcp_auth::load_private_tokens(&gcx.config_dir, path).await {
                Ok(tokens) => tokens,
                Err(error) => {
                    tracing::warn!(%error, "Could not load MCP OAuth status");
                    None
                }
            }
        } else {
            None
        };
        configured.insert(
            path.to_owned(),
            config.with_tokens(path, value, tokens.as_ref()),
        );
    }
    apply_configured_oauth(gcx, expected_revision, configured)
}

fn apply_configured_oauth(
    gcx: &GlobalContext,
    expected_revision: ConfiguredOauthRevision,
    rows: BTreeMap<String, OAuthConfig>,
) -> bool {
    let mut state = gcx.mcp_events().projections.lock();
    if state.config_revision != expected_revision.config
        || !expected_revision.workspace.matches(gcx)
    {
        return false;
    }
    let old = std::mem::replace(&mut state.oauth, rows);
    let workspace_changed = state.workspace.as_ref() != Some(&expected_revision.workspace);
    state.workspace = Some(expected_revision.workspace);
    let admitted: BTreeSet<_> = state.oauth.keys().cloned().collect();
    let access_revoked = state.admitted.iter().any(|path| !admitted.contains(path));
    state.admitted.clone_from(&admitted);
    let before = state.servers.len();
    state.servers.retain(|path, _| admitted.contains(path));
    if workspace_changed || access_revoked || state.servers.len() != before {
        let _ = gcx.event_bus.reset(
            Partition::Project,
            project_key(gcx, Topic::McpStatus),
            &serde_json::json!({"servers": state.servers.values().collect::<Vec<_>>()}),
        );
    }
    super::mcp_interactions::retain_admitted(gcx, &admitted, workspace_changed || access_revoked);
    gcx.mcp_events()
        .flows
        .lock()
        .retain(|_, flow| admitted.contains(&flow.config_path));
    let now = now_ms();
    for path in state.oauth.keys() {
        state.publish_oauth(gcx, path, now);
    }
    for path in old.keys().filter(|path| !state.oauth.contains_key(*path)) {
        gcx.event_bus
            .forget(Partition::Project, &oauth_key(gcx, path));
    }
    gcx.mcp_events().deadline_changed.notify_one();
    true
}

pub(super) async fn configure_native(gcx: &GlobalContext, path: &str, value: &Value) {
    if !value.is_object() || path.len() > MAX_PATH_BYTES {
        return;
    }
    let config = OAuthConfig::from_config(value);
    let config = if config.auth_type == "oauth2_pkce" {
        match super::mcp_auth::load_private_tokens(&gcx.config_dir, path).await {
            Ok(tokens) => config.with_tokens(path, value, tokens.as_ref()),
            Err(error) => {
                tracing::warn!(%error, "Could not load MCP OAuth status");
                config
            }
        }
    } else {
        config
    };
    let mut state = gcx.mcp_events().projections.lock();
    if !state.path_is_admitted(gcx, path) {
        return;
    }
    if state.oauth.get(path).is_some_and(|old| {
        old.auth_type == config.auth_type
            && old.expires_at == config.expires_at
            && old.has_bound_token == config.has_bound_token
    }) || (state.oauth.len() == MAX_SERVERS && !state.oauth.contains_key(path))
    {
        return;
    }
    state.config_revision = state.config_revision.wrapping_add(1);
    state.oauth.insert(path.into(), config);
    state.publish_oauth(gcx, path, now_ms());
    gcx.mcp_events().deadline_changed.notify_one();
}

pub(crate) fn oauth_login_started(gcx: &GlobalContext, path: &str) {
    mutate_oauth(gcx, path, |config| config.auth_type = "oauth2_pkce");
}

pub(crate) fn oauth_token_changed(
    gcx: &GlobalContext,
    path: &str,
    tokens: Option<&MCPOAuthTokens>,
) {
    mutate_oauth(gcx, path, |config| {
        config.auth_type = "oauth2_pkce";
        config.has_bound_token = tokens.is_some_and(|tokens| !tokens.access_token.is_empty());
        config.expires_at = tokens.map_or(0, |tokens| tokens.expires_at);
        config.expiry_published = false;
    });
}

pub(super) fn oauth_refreshed(gcx: &GlobalContext, path: &str, tokens: &MCPOAuthTokens) {
    let mut state = gcx.mcp_events().projections.lock();
    if !state.path_is_admitted(gcx, path) {
        return;
    }
    let Some(config) = state.oauth.get_mut(path) else {
        return;
    };
    if config.auth_type != "oauth2_pkce" || !config.has_bound_token {
        return;
    }
    config.expires_at = tokens.expires_at;
    config.expiry_published = false;
    state.config_revision = state.config_revision.wrapping_add(1);
    state.publish_oauth(gcx, path, now_ms());
    gcx.mcp_events().deadline_changed.notify_one();
}

fn mutate_oauth(gcx: &GlobalContext, path: &str, change: impl FnOnce(&mut OAuthConfig)) {
    let mut state = gcx.mcp_events().projections.lock();
    if path.len() > MAX_PATH_BYTES
        || !state.path_is_admitted(gcx, path)
        || (state.oauth.len() == MAX_SERVERS && !state.oauth.contains_key(path))
    {
        return;
    }
    state.config_revision = state.config_revision.wrapping_add(1);
    change(state.oauth.entry(path.into()).or_default());
    state.publish_oauth(gcx, path, now_ms());
    gcx.mcp_events().deadline_changed.notify_one();
}

pub(super) fn publish_session(
    gcx: &GlobalContext,
    id: uuid::Uuid,
    session: &SessionMCP,
    details_changed: bool,
) {
    let path = &session.config_path;
    if path.len() > MAX_PATH_BYTES || gcx.shutdown_flag.load(Ordering::Acquire) {
        return;
    }
    let mut state = gcx.mcp_events().projections.lock();
    if !state.path_is_admitted(gcx, path) {
        return;
    }
    let previous = state.servers.get(path);
    if state.servers.len() == MAX_SERVERS && previous.is_none() {
        return;
    }
    let logs_revision = previous
        .filter(|row| row.session_id == id)
        .map_or(0, |row| row.logs_revision);
    let logs_dirty = previous.is_some_and(|row| row.session_id == id && row.logs_dirty);
    let details_revision = if details_changed || previous.is_none_or(|row| row.session_id != id) {
        state.details_revision = state.details_revision.wrapping_add(1);
        state.details_revision
    } else {
        previous.map_or(0, |row| row.details_revision)
    };
    let status = match &session.connection_status {
        MCPConnectionStatus::Connected => Connection::Connected,
        MCPConnectionStatus::Connecting => Connection::Connecting,
        MCPConnectionStatus::Reconnecting {
            attempt,
        } => Connection::Reconnecting {
            attempt: *attempt,
        },
        MCPConnectionStatus::Failed {
            ..
        } => Connection::Failed,
        MCPConnectionStatus::Disconnected => Connection::Disconnected,
        MCPConnectionStatus::NeedsAuth => Connection::NeedsAuth,
    };
    let auth_status = match session.auth_status {
        MCPAuthStatus::NotApplicable => "not_applicable",
        MCPAuthStatus::Authenticated => "authenticated",
        MCPAuthStatus::NeedsLogin => "needs_login",
        MCPAuthStatus::NeedsReauth => "needs_reauth",
        MCPAuthStatus::Refreshing => "refreshing",
        MCPAuthStatus::Error(_) => "error",
    };
    let now = now_ms();
    let active_progress = session
        .active_progress
        .iter()
        .rev()
        .filter(|p| {
            p.updated_at_ms.saturating_add(PROGRESS_STALE_MS) > now && p.progress.is_finite()
        })
        .take(MAX_PROGRESS)
        .map(|p| Progress {
            token: resource_id_for_path(&p.token),
            progress: p.progress,
            total: p.total.filter(|value| value.is_finite()),
            updated_at_ms: p.updated_at_ms,
        })
        .collect();
    state.servers.insert(
        path.clone(),
        Server {
            config_path: path.clone(),
            oauth_resource_id: resource_id_for_path(path),
            status,
            auth_status,
            tool_count: session.mcp_tools.len(),
            resource_count: session.mcp_resources.len(),
            prompt_count: session.mcp_prompts.len(),
            details_revision,
            logs_revision,
            active_progress,
            session_id: id,
            logs_dirty,
            oauth_probe: session
                .oauth_probe
                .as_ref()
                .is_some_and(|probe| probe.oauth_available),
        },
    );
    state.publish_servers(gcx);
    state.publish_oauth(gcx, path, now);
    gcx.mcp_events().deadline_changed.notify_one();
}

type Logs = Arc<AMutex<Vec<String>>>;

#[derive(Clone)]
struct LogOwner {
    gcx: Weak<GlobalContext>,
    path: String,
    session_id: uuid::Uuid,
}

static LOG_OWNERS: LazyLock<Mutex<HashMap<usize, LogOwner>>> = LazyLock::new(Mutex::default);

pub(super) struct LogRegistration(usize);

impl Drop for LogRegistration {
    fn drop(&mut self) {
        LOG_OWNERS.lock().remove(&self.0);
    }
}

pub(super) fn attach_logs(
    gcx: &Arc<GlobalContext>,
    path: &str,
    session_id: uuid::Uuid,
    logs: &Logs,
) -> Option<LogRegistration> {
    if path.len() > MAX_PATH_BYTES {
        return None;
    }
    let key = Arc::as_ptr(logs) as usize;
    LOG_OWNERS.lock().insert(
        key,
        LogOwner {
            gcx: Arc::downgrade(gcx),
            path: path.into(),
            session_id,
        },
    );
    Some(LogRegistration(key))
}

pub(super) fn notify_log_write(logs: &Logs) {
    let owner = LOG_OWNERS
        .lock()
        .get(&(Arc::as_ptr(logs) as usize))
        .cloned();
    let Some((owner, gcx)) = owner.and_then(|owner| owner.gcx.upgrade().map(|gcx| (owner, gcx)))
    else {
        return;
    };
    let mut state = gcx.mcp_events().projections.lock();
    if !state.path_is_admitted(&gcx, &owner.path) {
        return;
    }
    if let Some(row) = state
        .servers
        .get_mut(&owner.path)
        .filter(|row| row.session_id == owner.session_id && !row.logs_dirty)
    {
        row.logs_dirty = true;
        gcx.mcp_events().deadline_changed.notify_one();
    }
}

pub(super) fn retire_session(gcx: &GlobalContext, path: &str, id: uuid::Uuid) {
    let mut state = gcx.mcp_events().projections.lock();
    if state
        .servers
        .get(path)
        .is_some_and(|row| row.session_id == id)
    {
        state.servers.remove(path);
        let _ = gcx.event_bus.reset(
            Partition::Project,
            project_key(gcx, Topic::McpStatus),
            &serde_json::json!({"servers": state.servers.values().collect::<Vec<_>>()}),
        );
        if state.oauth.contains_key(path) {
            state.publish_oauth(gcx, path, now_ms());
        } else {
            gcx.event_bus
                .forget(Partition::Project, &oauth_key(gcx, path));
        }
        gcx.mcp_events().deadline_changed.notify_one();
    }
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    let mut task = gcx.mcp_events().deadline_task.lock();
    if task.is_some() {
        return;
    }
    {
        let mut state = gcx.mcp_events().projections.lock();
        if state.workspace.is_none() {
            state.workspace = Some(WorkspaceFence::current(gcx));
        }
        state.publish_servers(gcx);
    }
    super::mcp_interactions::publish_current(gcx);
    let authority = Arc::downgrade(gcx);
    gcx.event_bus.set_key_delivery_guard(move |key| {
        !matches!(
            key.topic,
            Topic::McpStatus | Topic::McpOauth | Topic::McpInteractions
        ) || authority.upgrade().is_some_and(|gcx| {
            gcx.mcp_events()
                .projections
                .lock()
                .allows_delivery(&gcx, key)
        })
    });
    let weak = Arc::downgrade(gcx);
    let changed = gcx.mcp_events().deadline_changed.clone();
    let mut closed = gcx.event_bus.shutdown_receiver();
    *task = Some(tokio::spawn(async move {
        loop {
            let Some(next) = poll_deadlines(&weak) else {
                return;
            };
            tokio::select! {
                _ = closed.changed() => return,
                _ = changed.notified() => {},
                _ = async {
                    match next {
                        Some(delay) => tokio::time::sleep(delay).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {},
            }
        }
    }));
}

fn poll_deadlines(weak: &Weak<GlobalContext>) -> Option<Option<Duration>> {
    let gcx = weak.upgrade()?;
    if gcx.shutdown_flag.load(Ordering::Acquire) {
        return None;
    }
    let now = now_ms();
    let mut state = gcx.mcp_events().projections.lock();
    if !state
        .workspace
        .as_ref()
        .is_some_and(|workspace| workspace.matches(&gcx))
    {
        return Some(None);
    }
    let mut material_change = false;
    let mut next = None;
    let mut observe = |at| {
        next = Some(next.map_or(at, |old: i64| old.min(at)));
    };
    let mut logs_revision = state.logs_revision;
    for server in state.servers.values_mut() {
        if std::mem::take(&mut server.logs_dirty) {
            logs_revision = logs_revision.wrapping_add(1);
            server.logs_revision = logs_revision;
            material_change = true;
        }
        server.active_progress.retain(|p| {
            let deadline = p.updated_at_ms.saturating_add(PROGRESS_STALE_MS);
            if deadline <= now {
                material_change = true;
                return false;
            }
            observe(deadline);
            true
        });
    }
    state.logs_revision = logs_revision;
    if material_change {
        state.publish_servers(&gcx);
    }
    let mut expired = Vec::new();
    for (path, config) in &mut state.oauth {
        if config.expires_at > now {
            observe(config.expires_at);
        } else if config.expires_at > 0 && !std::mem::replace(&mut config.expiry_published, true) {
            expired.push(path.clone());
        }
    }
    for path in expired {
        state.publish_oauth(&gcx, &path, now);
    }
    Some(next.map(|next| Duration::from_millis(next.saturating_sub(now) as u64)))
}

pub(crate) fn remember_oauth_flow(
    gcx: &GlobalContext,
    id: &str,
    path: &str,
    callback: Option<tokio_util::sync::DropGuard>,
) -> bool {
    let state = gcx.mcp_events().projections.lock();
    if !state.path_is_admitted(gcx, path) {
        return false;
    }
    let mut flows = gcx.mcp_events().flows.lock();
    let now = now_ms();
    flows.retain(|_, flow| flow.expires_at_ms > now);
    if flows.len() >= MAX_OAUTH_FLOWS {
        return false;
    }
    flows.insert(
        id.into(),
        OAuthFlow {
            config_path: path.into(),
            expires_at_ms: now + OAUTH_FLOW_TTL.as_millis() as i64,
            _callback: callback,
        },
    );
    true
}

pub(crate) fn oauth_flow_path(gcx: &GlobalContext, id: &str) -> Option<String> {
    let state = gcx.mcp_events().projections.lock();
    gcx.mcp_events()
        .flows
        .lock()
        .get(id)
        .filter(|flow| {
            flow.expires_at_ms > now_ms() && state.path_is_admitted(gcx, &flow.config_path)
        })
        .map(|flow| flow.config_path.clone())
}

pub(crate) fn forget_oauth_flow(gcx: &GlobalContext, id: &str) {
    gcx.mcp_events().flows.lock().remove(id);
}

pub(crate) fn forget_oauth_flows_for_config(gcx: &GlobalContext, path: &str) {
    gcx.mcp_events()
        .flows
        .lock()
        .retain(|_, flow| flow.config_path != path);
}

#[cfg(any(test, feature = "test-support"))]
pub fn admit_test_mcp_paths(gcx: &GlobalContext, paths: &[&str]) {
    assert!(apply_configured_oauth(
        gcx,
        configured_oauth_revision(gcx),
        paths
            .iter()
            .map(|path| (
                (*path).to_string(),
                OAuthConfig::from_config(&serde_json::json!({}))
            ))
            .collect(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_bus_core::hub::Principal;
    use crate::integrations::mcp::mcp_interactions::{create_mcp_interaction, MCPInteractionKind};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, DataType, WireRecord,
    };
    use serde_json::json;

    async fn snapshot(gcx: &Arc<GlobalContext>, key: TopicKey) -> Value {
        let principal = Principal::new("test operator".into());
        let hub = &gcx.event_bus;
        let mut connection = hub
            .open(principal.clone(), crate::event_bus_core::identity(gcx))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = connection.next().await.unwrap()
        else {
            panic!("expected welcome frame");
        };
        let request: ControlRequest = serde_json::from_value(json!({
            "connection_id": hello.connection_id, "request_id": 1, "replace": [key]
        }))
        .unwrap();
        hub.commit_with_fresh_snapshots(&principal, request, |_| Ok(Partition::Project), |_| false)
            .unwrap();
        assert!(matches!(
            connection.next().await,
            Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(_),
                ..
            }))
        ));
        let WireRecord::Data(data) =
            tokio::time::timeout(Duration::from_secs(1), connection.next())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected a cached MCP snapshot");
        };
        assert_eq!(data.data_type, DataType::Snapshot);
        data.payload
    }

    #[tokio::test]
    async fn cached_mcp_topics_are_allowlisted_and_do_not_read_configs() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_http_test.yaml");
        std::fs::write(&path, "url: opaque-url\nauth_type: oauth2_pkce\n").unwrap();
        let path = path.to_str().unwrap();
        let token_expiry = now_ms() + 100_000;
        let config = json!({
            "url": "opaque-url", "headers": {"Authorization":"secret-header"},
            "auth_type": "oauth2_pkce"
        });
        super::super::mcp_auth::save_private_tokens(
            &gcx.config_dir,
            path,
            &MCPOAuthTokens {
                access_token: "secret-token".into(),
                expires_at: token_expiry,
                scopes: vec!["opaque-scope".into()],
                bound_url: Some("opaque-url".into()),
                bound_issuer: Some("https://issuer.example".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            refresh_configured_oauth(&gcx, configured_oauth_revision(&gcx), vec![(path, &config)])
                .await
        );
        let mut session = SessionMCP::native(path, config);
        session.attach_event_owner(&gcx);
        assert!(session.set_status(
            session.lifecycle_epoch,
            Some(MCPConnectionStatus::Failed {
                message: "remote-error-secret".into()
            }),
            Some(MCPAuthStatus::Error("auth-secret".into()))
        ));
        let (id, _receiver) = create_mcp_interaction(
            &gcx,
            path,
            MCPInteractionKind::SamplingApproval {
                message_count: 1,
                max_tokens: 3,
                preview: "private-conversation".into(),
            },
        )
        .await
        .unwrap();
        let status = snapshot(&gcx, project_key(&gcx, Topic::McpStatus)).await;
        assert_eq!(status["servers"][0]["status"], json!({"status":"failed"}));
        assert_eq!(status["servers"][0]["auth_status"], "error");
        assert!(!status.to_string().contains("secret"));
        let oauth = snapshot(&gcx, oauth_key(&gcx, path)).await;
        assert_eq!(
            oauth,
            json!({"auth_type":"oauth2_pkce", "authenticated":true, "expires_at":token_expiry, "needs_login":false, "oauth_available":true})
        );
        let pending = snapshot(&gcx, project_key(&gcx, Topic::McpInteractions)).await;
        assert_eq!(pending["interactions"][0]["id"], id);
        assert_eq!(pending["interactions"][0]["kind"], "sampling_approval");
        assert!(
            !pending.to_string().contains("private-conversation")
                && !pending.to_string().contains(path)
        );
        session.retire_native_status();
        assert_eq!(
            snapshot(&gcx, project_key(&gcx, Topic::McpStatus)).await,
            json!({"servers":[]})
        );
        assert_eq!(
            snapshot(&gcx, project_key(&gcx, Topic::McpInteractions)).await,
            json!({"interactions":[]})
        );
    }

    #[tokio::test]
    async fn stale_config_scan_cannot_restore_logged_out_oauth_and_invalid_binding_is_rejected() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let scan = configured_oauth_revision(&gcx);
        let stale = configured_oauth_revision(&gcx);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_http_test.yaml");
        std::fs::write(&path, "url: right\nauth_type: oauth2_pkce\n").unwrap();
        let path = path.to_str().unwrap();
        let config = json!({"url":"right", "auth_type":"oauth2_pkce"});
        let mut tokens = MCPOAuthTokens {
            access_token: "secret".into(),
            bound_url: Some("wrong".into()),
            ..Default::default()
        };
        super::super::mcp_auth::save_private_tokens(&gcx.config_dir, path, &tokens)
            .await
            .unwrap();
        assert!(refresh_configured_oauth(&gcx, scan, vec![(path, &config)]).await);
        assert_eq!(
            snapshot(&gcx, oauth_key(&gcx, path)).await["authenticated"],
            false
        );
        oauth_token_changed(&gcx, path, None);
        tokens.bound_url = Some("right".into());
        tokens.bound_issuer = Some("https://issuer.example".into());
        super::super::mcp_auth::save_private_tokens(&gcx.config_dir, path, &tokens)
            .await
            .unwrap();
        assert!(!refresh_configured_oauth(&gcx, stale, vec![(path, &config)]).await);
        assert_eq!(
            snapshot(&gcx, oauth_key(&gcx, path)).await["authenticated"],
            false
        );
    }
    #[tokio::test]
    async fn removing_config_rotates_replay_after_live_rows_have_gone() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let path = "/nonexistent/mcp_http_removed.yaml";
        let config = json!({"auth_type":"oauth2_pkce"});
        assert!(
            refresh_configured_oauth(&gcx, configured_oauth_revision(&gcx), vec![(path, &config)])
                .await
        );
        let mut session = SessionMCP::native(path, config);
        session.attach_event_owner(&gcx);
        let (_, receiver) = create_mcp_interaction(
            &gcx,
            path,
            MCPInteractionKind::SamplingApproval {
                message_count: 1,
                max_tokens: 2,
                preview: "private".into(),
            },
        )
        .await
        .unwrap();
        drop(receiver);
        session.retire_native_status();
        let keys = [
            project_key(&gcx, Topic::McpStatus),
            project_key(&gcx, Topic::McpInteractions),
            oauth_key(&gcx, path),
        ];
        let before = keys
            .iter()
            .map(|key| gcx.event_bus.cursor(&Partition::Project, key).unwrap())
            .collect::<Vec<_>>();
        assert!(refresh_configured_oauth(&gcx, configured_oauth_revision(&gcx), vec![]).await);
        for (key, previous) in keys[..2].iter().zip(before) {
            assert_ne!(
                gcx.event_bus
                    .cursor(&Partition::Project, key)
                    .unwrap()
                    .epoch,
                previous.epoch
            );
        }
        assert!(gcx
            .event_bus
            .cursor(&Partition::Project, &keys[2])
            .is_none());
        assert!(!path_is_admitted(&gcx, path));
    }
    #[tokio::test]
    async fn live_workspace_root_change_fences_cached_mcp_before_the_watcher() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let path = "/first/mcp_http_workspace.yaml";
        admit_test_mcp_paths(&gcx, &[path]);
        let stale = configured_oauth_revision(&gcx);
        let key = oauth_key(&gcx, path);
        assert!(gcx
            .mcp_events()
            .projections
            .lock()
            .allows_delivery(&gcx, &key));
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(PathBuf::from("/new"));
        assert!(!path_is_admitted(&gcx, path));
        assert!(!gcx
            .mcp_events()
            .projections
            .lock()
            .allows_delivery(&gcx, &key));
        assert!(!refresh_configured_oauth(&gcx, stale, vec![]).await);
        let current = configured_oauth_revision(&gcx);
        assert!(gcx.event_bus.cursor(&Partition::Project, &key).is_none());
        assert!(refresh_configured_oauth(&gcx, current, vec![]).await);
    }
}
