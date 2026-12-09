use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_runtime_api::event_bus::payload::{
    ChatSkillsPayload, EngineIdentityPayload, WorkerHealthPayload, WorkerState,
};
use refact_runtime_api::event_bus::{ErrorCode, Scope, ScopeKind, Topic, TopicKey};

use crate::global_context::GlobalContext;

pub mod adapters;
pub(crate) mod agent_rosters;
pub(crate) mod apps_topics;
pub mod device;
pub(crate) mod exec_topics;
pub(crate) mod insight_topics;
pub(crate) mod metadata;
pub(crate) mod projections;
pub(crate) mod provider_state;
pub(crate) mod providers;
pub(crate) mod review_topics;
pub(crate) mod state_topics;
pub(crate) mod task_state;
pub(crate) mod voice_topics;
pub(crate) mod work_topics;
#[cfg(any(test, feature = "test-support"))]
pub use work_topics::buddy_fixture as work_topics_buddy_fixture;
pub(crate) mod workspace_topics;

// moved to crate::event_bus_core
#[doc(hidden)]
pub use crate::event_bus_core::hub;
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::keyed;
#[doc(hidden)]
pub use crate::event_bus_core::BROKER_SECRET_ENV;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use crate::event_bus_core::TEST_BROKER_SECRET;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use crate::event_bus_core::install_test_broker_secret;
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::{
    broker_authorized, capture_broker_secret, chat_key, identity, instance_id, project_id,
    project_key,
};

/// Buddy topics a broker connection may not read (moved from `event_bus::buddy`).
pub fn buddy_broker_denied(topic: Topic) -> bool {
    matches!(topic, Topic::BuddySupervision | Topic::BuddyEditorial)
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

pub async fn start(gcx: &Arc<GlobalContext>) {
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
    crate::wiring::integrations::start_mcp_events(gcx);
    state_topics::start(gcx);
    crate::wiring::buddy::start_event_bus(gcx);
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
