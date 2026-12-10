//! Start of the state topics and validation of the ones the server owns. Core keeps their scope
//! rules and the change signals (`refact_lsp::event_bus::state_topics`); the review, apps and
//! scheduler topics are refact-features' (`refact_lsp::wiring::features`).

use std::sync::Arc;

use refact_runtime_api::event_bus::{ErrorCode, Topic, TopicKey};

use crate::global_context::GlobalContext;

use super::{insight_topics, work_topics, workspace_topics};

pub(crate) use refact_lsp::event_bus::state_topics::PRIVACY_CHANGED;
#[cfg(test)]
pub(crate) use refact_lsp::event_bus::state_topics::paths_changed;

/// Validates a key of a topic the server owns: the exec and voice device topics and the work,
/// workspace and insight state topics. Core's `device::validate` and `state_topics::validate`
/// dispatch these here through `refact_lsp::wiring::server`.
pub(crate) fn validate_server_topic(key: &TopicKey) -> Result<(), ErrorCode> {
    match key.topic {
        Topic::ExecList | Topic::ExecProcess => super::exec_topics::validate(key),
        Topic::VoiceStatus | Topic::VoiceTranscript => super::voice_topics::validate(key),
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
        Topic::CodeintelStatus | Topic::MetricsOverview => insight_topics::validate(key),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    work_topics::start(gcx);
    workspace_topics::start(gcx);
    insight_topics::start(gcx);
    // Review's, the apps' and the scheduler's, through core's seam.
    refact_lsp::wiring::features::start_topics(gcx);
}
