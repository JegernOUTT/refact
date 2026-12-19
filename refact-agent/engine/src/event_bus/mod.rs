//! Core's half of the event bus surface: the project-key validation every producer and the broker
//! share, the start of the topic producers other subsystems install through core's seams (review,
//! apps and the scheduler through `crate::wiring::features`, Buddy) and [`start`]. The
//! hub, keys and change signals live in `crate::event_bus_core` and stay reachable here under their
//! old paths. The engine's own topic producers, the task-state topics and the broker endpoints live
//! in refact-server (`refact_server::event_bus`), which plugs into [`start`] and into topic
//! validation through `crate::wiring::server`; the browser and MCP topics live in
//! refact-integrations-rt (`crate::wiring::integrations`).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_runtime_api::event_bus::payload::{EngineIdentityPayload, WorkerHealthPayload, WorkerState};
use refact_runtime_api::event_bus::{ErrorCode, Scope, ScopeKind, Topic, TopicKey};

use crate::global_context::GlobalContext;

pub mod device;
pub mod state_topics;

// moved to crate::event_bus_core
#[doc(hidden)]
pub use crate::event_bus_core::hub;
#[doc(hidden)]
pub use crate::event_bus_core::keyed;
#[doc(hidden)]
pub use crate::event_bus_core::BROKER_SECRET_ENV;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use crate::event_bus_core::TEST_BROKER_SECRET;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use crate::event_bus_core::install_test_broker_secret;
#[doc(hidden)]
pub use crate::event_bus_core::{
    broker_authorized, capture_broker_secret, chat_key, identity, instance_id, project_id,
    project_key,
};

/// Buddy topics a broker connection may not read (moved from `event_bus::buddy`).
pub fn buddy_broker_denied(topic: Topic) -> bool {
    matches!(topic, Topic::BuddySupervision | Topic::BuddyEditorial)
}

pub fn account_scoped(topic: Topic) -> bool {
    topic.access_class() == refact_runtime_api::event_bus::topic_access::AccessClass::OwnList
        || matches!(
            topic,
            Topic::WorkspaceFiles
                | Topic::WorkspaceGit
                | Topic::CodeintelStatus
                | Topic::AppsCatalog
        )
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
            if (resource_id.is_none()
                || (account_scoped(key.topic) && valid(resource_id.as_deref())))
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
        | ChatCollaboration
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

/// Starts the event bus's topic producers, once per context, and is the only way to: it claims the
/// context's start after the install check, so a refused start leaves it unclaimed. The engine's
/// producers live in refact-server: once `refact_server::install()` ran this is their full start.
/// Without it only tests may start the bus (`crate::wiring::uninstalled_fallback`), and then only
/// the installed subsystems' topics run; anywhere else it panics.
pub async fn start(gcx: &Arc<GlobalContext>) {
    let server = crate::wiring::server::hooks();
    if server.is_none() {
        crate::wiring::uninstalled_fallback("server", crate::wiring::server::SERVER_NOT_INSTALLED);
    }
    if gcx.event_bus_started.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(server) = server {
        return server.start_event_bus(gcx).await;
    }
    publish_identity(gcx);
    crate::wiring::integrations::start_mcp_events(gcx);
    crate::wiring::features::start_topics(gcx);
    crate::wiring::buddy::start_event_bus(gcx);
    crate::wiring::integrations::start_browser_topics(
        &crate::app_state::AppState::from_gcx(gcx.clone()).await,
    );
}

/// Publishes this worker's identity and readiness, the first thing a start does.
pub fn publish_identity(gcx: &Arc<GlobalContext>) {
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
}
