use std::sync::Arc;

use refact_runtime_api::event_bus::{ErrorCode, Topic, TopicKey};

use crate::global_context::GlobalContext;

use super::{apps_topics, insight_topics, review_topics, work_topics, workspace_topics};

// moved to crate::event_bus_core::signals::state
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::signals::state::{paths_changed, privacy_changed, PRIVACY_CHANGED};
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

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    match key.topic {
        Topic::AppsCatalog | Topic::AppsViews => apps_topics::validate(key),
        Topic::WorkOverview
        | Topic::WorkCausal
        | Topic::Attention
        | Topic::WorkspaceOrganization => work_topics::validate(key),
        Topic::MetricsOverview if super::keyed::variant(key).is_none() => {
            work_topics::validate(key)
        }
        Topic::WorkspaceFiles | Topic::WorkspaceGit | Topic::WorkspaceWorktrees => {
            workspace_topics::validate(key)
        }
        Topic::CodeintelStatus
        | Topic::SchedulerAutomation
        | Topic::SchedulerCron
        | Topic::MetricsOverview => insight_topics::validate(key),
        Topic::ReviewStatus | Topic::ReviewDeliveries => review_topics::validate(key),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    apps_topics::start(gcx);
    work_topics::start(gcx);
    workspace_topics::start(gcx);
    insight_topics::start(gcx);
    review_topics::start(gcx);
}
