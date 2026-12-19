//! The engine's event-bus topic producers (chat adapters, agent rosters, task state, metadata,
//! providers, exec/voice devices and the work, workspace and insight state topics) and their
//! start. Core keeps the hub and the project-key validation (`refact_lsp::event_bus`); it reaches
//! this module through `refact_lsp::wiring::server`. The review, apps and scheduler topics live in
//! refact-features, which core validates and starts through `refact_lsp::wiring::features`.
//!
//! The bus starts only through core's guarded entry point, `refact_lsp::event_bus::start`, which
//! refuses to run without `refact_server::install()`. This module's own start is crate-private,
//! so an embedder cannot bypass that check:
//!
//! ```compile_fail,E0603
//! async fn bypass(gcx: &std::sync::Arc<refact_lsp::global_context::GlobalContext>) {
//!     refact_server::event_bus::start(gcx).await;
//! }
//! ```
//!
//! Nor can it reach the installed server through core's seam: `refact_lsp::wiring::server::hooks`
//! is crate-private too, so only the guarded start calls the installed `ServerHooks`:
//!
//! ```compile_fail,E0603
//! async fn bypass(gcx: &std::sync::Arc<refact_lsp::global_context::GlobalContext>) {
//!     refact_lsp::wiring::server::hooks().unwrap().start_event_bus(gcx).await;
//! }
//! ```

use std::sync::Arc;

use refact_runtime_api::event_bus::payload::ChatSkillsPayload;
use refact_runtime_api::event_bus::Topic;

use crate::global_context::GlobalContext;

pub(crate) mod account_lists;
pub mod adapters;
pub(crate) mod agent_rosters;
pub(crate) mod collaboration_topics;
pub(crate) mod device;
pub(crate) mod exec_topics;
pub(crate) mod insight_topics;
pub(crate) mod metadata;
pub(crate) mod projections;
pub(crate) mod provider_state;
pub(crate) mod providers;
pub(crate) mod state_topics;
pub(crate) mod stream_access;
pub(crate) mod task_state;
pub(crate) mod voice_topics;
pub(crate) mod work_topics;
pub(crate) mod workspace_topics;

// Core's half, under the paths the producers use.
pub use refact_lsp::event_bus::{hub, keyed, validate_project_key, BROKER_SECRET_ENV};
#[cfg(test)]
pub(crate) use refact_lsp::event_bus::TEST_BROKER_SECRET;
pub(crate) use refact_lsp::event_bus::{
    broker_authorized, buddy_broker_denied, chat_key, identity, project_id, project_key,
};

/// Starts every topic producer of the engine, once: the server's own, review's, the apps' and the
/// scheduler's (through `refact_lsp::wiring::features`), Buddy's (through
/// `refact_lsp::wiring::buddy`) and the integrations' (MCP, browser, through
/// `refact_lsp::wiring::integrations`). Reached
/// only through core's guarded `refact_lsp::event_bus::start` (the installed `ServerHooks`), which
/// claims the context's start, so it runs once per context.
pub(crate) async fn start(gcx: &Arc<GlobalContext>) {
    refact_lsp::event_bus::publish_identity(gcx);
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    adapters::start(app.clone());
    agent_rosters::start(app.clone());
    collaboration_topics::start(app.clone());
    task_state::start(app.clone());
    metadata::start(gcx);
    gcx.event_bus.keep_producer(provider_state::start(gcx));
    for handle in providers::start(gcx) {
        gcx.event_bus.keep_producer(handle);
    }
    crate::wiring::integrations::start_mcp_events(gcx);
    state_topics::start(gcx);
    refact_lsp::wiring::buddy::start_event_bus(gcx);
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
