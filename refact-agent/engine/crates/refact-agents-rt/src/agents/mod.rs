//! The background-agent runtime: launching and resuming agents (`spawn`), the monitor and its
//! progress checks (`monitor`, `progress_monitor`) and closing agents (`lifecycle`), moved out of
//! `refact-lsp`. Core's agent modules (the records, seal checks, the execution registry, tool
//! authority, approvals, launch specs, spawn requests, ...) are re-exported here, so the moved code
//! and the crates above reach both under one `agents` path.

pub use refact_lsp::agents::*;

/// Core's agent test fixtures. In this crate's tests the parent-session fixture, which builds an
/// engine, installs this crate's runtime and test catalog first.
#[cfg(test)]
pub mod test_fixtures {
    use std::sync::Arc;

    use crate::app_state::AppState;
    use crate::chat::types::ChatSession;
    use crate::global_context::GlobalContext;

    pub(crate) async fn app_with_parent_session(
        parent_chat_id: &str,
    ) -> (
        Arc<GlobalContext>,
        AppState,
        Arc<tokio::sync::Mutex<ChatSession>>,
        tempfile::TempDir,
    ) {
        crate::install_for_tests();
        refact_lsp::agents::test_fixtures::app_with_parent_session(parent_chat_id).await
    }
}

pub mod lifecycle;
pub mod monitor;
pub mod progress_monitor;
pub mod spawn;

#[cfg(test)]
mod pause_tests;

#[cfg(test)]
mod spawn_lifecycle_tests;

#[cfg(test)]
mod resume_window_tests;

#[cfg(test)]
mod continue_after_merge_tests;

#[cfg(test)]
mod followup_queue_tests;

#[cfg(test)]
mod seal_tests;

#[cfg(test)]
mod seal_refusal_tests;

#[cfg(test)]
mod seal_wake_tests;

#[cfg(test)]
mod launch_intent_spawn_tests;

#[cfg(test)]
mod launch_intent_resume_tests;

#[cfg(test)]
mod subagent_hook_tests;

#[cfg(test)]
mod tests;
