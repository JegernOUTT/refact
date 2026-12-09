//! The state topics' scope rules: which accept a chat id or a variant, and key validation. The
//! apps topics stay in core; the work, workspace, insight and review topics live in refact-server,
//! which validates them through `crate::wiring::server`.

use refact_runtime_api::event_bus::{ErrorCode, Topic, TopicKey};

use super::apps_topics;

// moved to crate::event_bus_core::signals::state
#[doc(hidden)]
#[allow(unused_imports)]
pub use crate::event_bus_core::signals::state::{paths_changed, privacy_changed, PRIVACY_CHANGED};
#[cfg(test)]
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::signals::state::ON_PRIVACY_CHANGED;

pub(crate) fn accepts_chat(topic: Topic) -> bool {
    matches!(
        topic,
        Topic::AppsViews | Topic::WorkOverview | Topic::WorkCausal | Topic::MetricsOverview
    )
}

pub(crate) fn accepts_variant(topic: Topic) -> bool {
    matches!(
        topic,
        Topic::AppsViews
            | Topic::WorkOverview
            | Topic::WorkCausal
            | Topic::WorkspaceFiles
            | Topic::WorkspaceGit
            | Topic::WorkspaceWorktrees
            | Topic::WorkspaceOrganization
            | Topic::CodeintelStatus
            | Topic::SchedulerAutomation
            | Topic::SchedulerCron
            | Topic::MetricsOverview
            | Topic::ReviewStatus
            | Topic::ReviewDeliveries
    )
}

pub fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    match key.topic {
        Topic::AppsCatalog | Topic::AppsViews => apps_topics::validate(key),
        Topic::WorkOverview
        | Topic::WorkCausal
        | Topic::Attention
        | Topic::WorkspaceOrganization
        | Topic::MetricsOverview
        | Topic::WorkspaceFiles
        | Topic::WorkspaceGit
        | Topic::WorkspaceWorktrees
        | Topic::CodeintelStatus
        | Topic::SchedulerAutomation
        | Topic::SchedulerCron
        | Topic::ReviewStatus
        | Topic::ReviewDeliveries => crate::wiring::server::validate_topic(key),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}
