use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_runtime_api::event_bus::payload::{
    ChatSkillsPayload, EngineIdentityPayload, WorkerHealthPayload, WorkerState,
};
use refact_runtime_api::event_bus::{ErrorCode, Identity, Scope, ScopeKind, Topic, TopicKey};
use sha2::{Digest, Sha256};

use crate::global_context::{CommandLine, GlobalContext};

pub mod adapters;
pub(crate) mod agent_rosters;
pub(crate) mod apps_topics;
pub(crate) mod browser_topics;
pub(crate) mod buddy;
pub(crate) mod device;
pub(crate) mod exec_topics;
pub mod hub;
pub(crate) mod insight_topics;
pub(crate) mod keyed;
pub(crate) mod metadata;
pub(crate) mod projections;
pub(crate) mod provider_state;
pub(crate) mod providers;
pub(crate) mod review_topics;
pub(crate) mod state_topics;
pub(crate) mod task_state;
pub(crate) mod voice_topics;
pub(crate) mod work_topics;
pub(crate) mod workspace_topics;

pub const BROKER_SECRET_ENV: &str = "REFACT_DAEMON_BROKER_SECRET";
#[cfg(any(test, feature = "test-support"))]
pub const TEST_BROKER_SECRET: &str =
    "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
static BROKER_SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Test hook for in-process brokers in other crates: pins the broker secret to
/// `TEST_BROKER_SECRET`. Panics if the secret was already captured from the environment.
#[cfg(feature = "test-support")]
pub fn install_test_broker_secret() {
    let installed = BROKER_SECRET.get_or_init(|| Some(TEST_BROKER_SECRET.to_owned()));
    assert_eq!(
        installed.as_deref(),
        Some(TEST_BROKER_SECRET),
        "broker secret was captured before the test hook ran"
    );
}

#[cfg(not(test))]
fn read_broker_secret() -> Option<String> {
    let secret = std::env::var(BROKER_SECRET_ENV).ok();
    std::env::remove_var(BROKER_SECRET_ENV);
    secret
}

#[cfg(test)]
fn read_broker_secret() -> Option<String> {
    Some(TEST_BROKER_SECRET.to_owned())
}

/// Takes the supervised-worker broker secret out of the environment once, before any child
/// process can inherit it.
pub(crate) fn capture_broker_secret() {
    BROKER_SECRET.get_or_init(|| {
        read_broker_secret()
            .filter(|secret| secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()))
    });
}

pub(crate) fn broker_authorized(bearer: &str) -> bool {
    capture_broker_secret();
    BROKER_SECRET
        .get()
        .and_then(Option::as_deref)
        .is_some_and(|secret| crate::host::auth_tokens::token_matches(bearer, secret))
}

pub(crate) fn instance_id(cmdline: &CommandLine) -> String {
    capture_broker_secret();
    if cmdline.project_id.is_empty() || cmdline.ping_message.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        format!("{:x}", Sha256::digest(cmdline.ping_message.as_bytes()))
    }
}

pub(crate) fn project_id(gcx: &GlobalContext) -> &str {
    if gcx.cmdline.project_id.is_empty() {
        "local"
    } else {
        &gcx.cmdline.project_id
    }
}

pub(crate) fn identity(gcx: &GlobalContext) -> Identity {
    Identity::Worker {
        instance_id: gcx.event_bus_instance_id.clone(),
        project_id: project_id(gcx).into(),
    }
}

pub(crate) fn project_key(gcx: &GlobalContext, topic: Topic) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::project(project_id(gcx)),
    }
}

pub(crate) fn chat_key(gcx: &GlobalContext, topic: Topic, chat_id: &str) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Project {
            project_id: project_id(gcx).into(),
            chat_id: Some(chat_id.into()),
            resource_id: None,
            variant: None,
        },
    }
}

pub fn validate_project_key(key: &TopicKey, expected: &str) -> Result<(), ErrorCode> {
    use Topic::*;
    let Scope::Project {
        project_id,
        chat_id,
        resource_id,
        variant,
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    if project_id != expected {
        return Err(ErrorCode::Unauthorized);
    }
    if let Some(result) = device::validate(key) {
        return result;
    }
    let valid = |v: Option<&str>| {
        v.is_some_and(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        })
    };
    match key.topic.scope_kind() {
        ScopeKind::Project if key.topic == PythonWorkspace => {
            if !valid(chat_id.as_deref()) || resource_id.is_some() {
                return Err(ErrorCode::InvalidScope);
            }
        }
        ScopeKind::Project
            if resource_id.is_none()
                && (chat_id.is_none()
                    || (key.topic == AgentsStatus && valid(chat_id.as_deref()))
                    || (state_topics::accepts_chat(key.topic) && valid(chat_id.as_deref()))) => {}
        ScopeKind::Chat if valid(chat_id.as_deref()) && resource_id.is_none() => {}
        ScopeKind::Resource if chat_id.is_none() && valid(resource_id.as_deref()) => {}
        ScopeKind::ChatResource if valid(chat_id.as_deref()) && valid(resource_id.as_deref()) => {}
        _ => return Err(ErrorCode::InvalidScope),
    }
    if let Some(selector) = variant {
        if (key.topic != HistoryList && !state_topics::accepts_variant(key.topic))
            || selector.is_empty()
            || selector.len() > 512
            || !selector
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(ErrorCode::InvalidScope);
        }
    }
    match key.topic {
        EngineIdentity
        | WorkerHealth
        | WorkspaceRoots
        | WorkspaceIndexing
        | CatalogCaps
        | CatalogModes
        | CatalogModels
        | CatalogTools
        | CatalogCommands
        | CatalogHooks
        | CatalogCustomization
        | SettingsDefaults
        | SettingsProjectDefaults
        | SettingsProjectConfigs
        | SettingsProjectInformation
        | SettingsIndexing
        | SettingsSkills
        | SettingsCoordination
        | SettingsBrowser
        | SettingsWebSearch
        | SettingsPrivacyPolicy
        | SettingsPrivacyStatus
        | SettingsTrajectory
        | SetupStatus
        | ProviderCatalog
        | ProviderReadiness
        | ProviderQuota
        | ProviderAccount
        | ProviderOauth
        | ProviderOauthAttempt
        | ChatThread
        | ChatSettings
        | ChatSubmission
        | ChatPersistence
        | ChatSkills
        | HistoryList
        | ChatActivity
        | Notifications
        | AgentsStatus
        | TasksList
        | TaskDetail
        | TaskBoard
        | TaskDocuments
        | TaskMemories
        | TaskGoal
        | JobsStatus
        | PythonWorkspace
        | IntegrationsCatalog
        | McpStatus
        | McpOauth
        | McpInteractions
        | BuddyState
        | BuddyWork
        | BuddyAttention
        | BuddyDecisions
        | BuddyApprovals
        | BuddySupervision
        | BuddyEditorial
        | BuddyOperator => Ok(()),
        AppsCatalog
        | AppsViews
        | WorkOverview
        | WorkCausal
        | Attention
        | WorkspaceFiles
        | WorkspaceGit
        | WorkspaceWorktrees
        | WorkspaceOrganization
        | CodeintelStatus
        | SchedulerAutomation
        | SchedulerCron
        | MetricsOverview
        | ReviewStatus
        | ReviewDeliveries => state_topics::validate(key),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) async fn start(gcx: &Arc<GlobalContext>) {
    if gcx.event_bus_started.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = gcx.event_bus.replace(
        hub::Partition::Project,
        project_key(gcx, Topic::EngineIdentity),
        &EngineIdentityPayload {
            identity: identity(gcx),
            version: crate::version::VERSION.into(),
        },
    );
    let _ = gcx.event_bus.replace(
        hub::Partition::Project,
        project_key(gcx, Topic::WorkerHealth),
        &WorkerHealthPayload {
            state: WorkerState::Ready,
            instance_id: Some(gcx.event_bus_instance_id.clone()),
        },
    );
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    adapters::start(app.clone());
    agent_rosters::start(app.clone());
    task_state::start(app.clone());
    metadata::start(gcx);
    gcx.event_bus.keep_producer(provider_state::start(gcx));
    for handle in providers::start(gcx) {
        gcx.event_bus.keep_producer(handle);
    }
    crate::integrations::mcp::event_state::start(gcx);
    state_topics::start(gcx);
    buddy::start(gcx);
    device::start(app).await;
}

pub(crate) fn publish_skills(gcx: &GlobalContext, chat_id: &str, snapshot: ChatSkillsPayload) {
    if validate_project_key(&chat_key(gcx, Topic::ChatSkills, chat_id), project_id(gcx)).is_ok() {
        let _ = gcx.event_bus.replace(
            hub::Partition::Project,
            chat_key(gcx, Topic::ChatSkills, chat_id),
            &snapshot,
        );
    }
}
