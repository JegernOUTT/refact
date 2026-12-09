pub mod action_execution;
pub mod action_recovery;
pub mod actor;
pub mod artifacts;
pub(crate) mod attribution;
pub mod autonomous_workflows;
pub mod briefing;
pub mod chat_reactions;
pub mod companion;
pub mod conversation_ledger;
// moved to crate::chat::decision_receipts
#[doc(hidden)]
pub use crate::chat::decision_receipts;
pub mod desk_actions;
pub mod desk_actions_batch;
pub mod diagnostics;
pub mod drafts;
pub mod editorial;
pub mod editorial_evaluation;
pub mod event_sink;
pub mod events;
pub mod facts;
pub(crate) mod hooks;
pub mod humor;
pub mod improvement;
pub mod improvement_evaluation;
pub mod improvement_runner;
pub mod issues;
pub mod jobs;
pub mod legacy_work;
pub mod memory_lifecycle;
pub mod observers;
pub mod operator_observability;
pub mod operator_runtime;
pub mod operator_store;
pub mod opportunities;
pub(crate) mod opportunity_copy;
pub(crate) mod opportunity_labels;
pub mod outcome_runtime;
pub mod policy;
pub mod pulse;
pub mod pulse_inject;
pub mod receipts;
pub mod resource_execution;
pub mod resources;
pub(crate) mod routes;
pub mod runtime_queue;
pub mod scheduler;
pub mod settings;
pub mod slot;
pub mod snapshot;
pub mod speech_policy;
pub mod state;
pub mod storage;
pub(crate) mod supersede;
pub mod supervision;
pub mod supervision_authority;
pub mod supervision_proof;
pub mod types;
pub mod user_activity;
pub mod voice_service;
pub mod work_items;
pub(crate) mod workflow_deliverables;
pub(crate) mod workflow_display;
pub mod workflows;

/// Installs Buddy into core: the hooks of `crate::wiring::buddy` and Buddy's HTTP routes. Call it
/// before starting the engine; calling it again does nothing.
pub fn install() {
    crate::wiring::buddy::install(&hooks::Hooks);
    crate::wiring::http::register(routes::ROUTES, routes::extend);
}

#[doc(hidden)]
pub async fn start_event_bus_for_operator_worker(gcx: &std::sync::Arc<crate::global_context::GlobalContext>) {
    crate::event_bus::start(gcx).await;
}

#[cfg(test)]
mod multi_root_tests;
#[cfg(test)]
mod operator_integration_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;
#[cfg(test)]
mod preamble_tests;
#[cfg(test)]
mod process_approval_tests;
#[cfg(test)]
mod tests;
