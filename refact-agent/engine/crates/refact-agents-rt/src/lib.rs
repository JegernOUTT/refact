//! The background-agent runtime, split out of `refact-lsp` so it compiles in its own rustc
//! session: launching, running, monitoring, pausing and waiting for background agents
//! (`agents::{spawn, monitor, progress_monitor, lifecycle}`) and the agent and task-board tools
//! built on them (`tools`).
//!
//! Core keeps the agents' state, the parts of the runtime its own code calls and the LLM sub-call
//! engine (`subchat`); [`install`] connects this crate to it through `refact_lsp::wiring::agents`.
//! Every binary calls [`install`] before starting the engine; `run_engine` refuses to start
//! without it. `agents` and `tools` here also re-export core's modules of the same name, so the
//! crates above reach both through one path.

#![recursion_limit = "256"]

// The moved code keeps its `crate::...` paths into core through these re-exports.
pub(crate) use refact_lsp::{
    agentic, app_state, at_commands, call_validation, caps, coordination, ext, file_activity,
    files_correction, files_in_workspace, llm, postprocessing, review, runtime_settings, subchat,
    supervision, tool_jobs, worktrees, yaml_configs,
};
// Used by test-support code and tests only.
#[cfg(any(test, feature = "test-support"))]
pub(crate) use refact_lsp::test_mode;
#[cfg(test)]
pub(crate) use refact_lsp::{client_state, exec, privacy, python_tool};

#[cfg(not(test))]
pub(crate) use refact_lsp::{chat, global_context, tasks};

/// Core's global context. In this crate's tests its gcx fixtures also install this crate's
/// runtime and a tool catalog with its tools, which core cannot build without.
#[cfg(test)]
pub(crate) mod global_context {
    pub(crate) use refact_lsp::global_context::*;

    pub(crate) mod tests {
        use std::path::PathBuf;
        use std::sync::Arc;

        pub(crate) use refact_lsp::global_context::tests::*;

        pub(crate) async fn make_test_gcx() -> Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::global_context::tests::make_test_gcx().await
        }

        pub(crate) async fn make_test_gcx_with_dirs(
            cache_dir: PathBuf,
            config_dir: PathBuf,
        ) -> Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::global_context::tests::make_test_gcx_with_dirs(cache_dir, config_dir).await
        }
    }
}

/// Core's chat module. In this crate's tests the task-agent monitor fixture, which builds an
/// engine, installs this crate's runtime and test catalog first, like the gcx fixtures above.
#[cfg(test)]
pub(crate) mod chat {
    pub(crate) use refact_lsp::chat::*;

    pub(crate) mod task_agent_monitor_fixture {
        use std::sync::Arc;
        use std::time::Duration;

        use tokio::sync::Mutex as AMutex;

        use crate::app_state::AppState;
        use crate::chat::types::{ChatSession, SessionState};
        use crate::tasks::types::StatusUpdate;

        pub(crate) use refact_lsp::chat::task_agent_monitor_fixture::*;

        pub(crate) async fn setup_monitor_case(
            column: &str,
            state: SessionState,
            idle_for: Duration,
            status_updates: Vec<StatusUpdate>,
        ) -> (
            tempfile::TempDir,
            AppState,
            String,
            String,
            Arc<AMutex<ChatSession>>,
            Arc<AMutex<ChatSession>>,
        ) {
            crate::install_for_tests();
            refact_lsp::chat::task_agent_monitor_fixture::setup_monitor_case(
                column,
                state,
                idle_for,
                status_updates,
            )
            .await
        }
    }
}

/// Core's task boards. In this crate's tests the repository task fixture, which builds an engine,
/// installs this crate's runtime and test catalog first.
#[cfg(test)]
pub(crate) mod tasks {
    pub(crate) use refact_lsp::tasks::*;

    pub(crate) mod test_fixtures {
        use std::path::PathBuf;
        use std::sync::Arc;

        use crate::global_context::GlobalContext;

        pub(crate) use refact_lsp::tasks::test_fixtures::*;

        pub(crate) async fn setup_repo_task() -> (Arc<GlobalContext>, tempfile::TempDir, PathBuf) {
            crate::install_for_tests();
            refact_lsp::tasks::test_fixtures::setup_repo_task().await
        }
    }
}

pub mod agents;
#[cfg(test)]
mod relocated_tests;
pub mod tools;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use refact_lsp::agents::spawn_request::{SpawnHandle, SpawnRequest};
use refact_lsp::wiring::agents::ToolCallResult;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;

/// The runtime [`install`] registers with `refact_lsp::wiring::agents`.
struct Runtime;

#[async_trait::async_trait]
impl refact_lsp::wiring::agents::AgentsRuntime for Runtime {
    async fn spawn_background_agent(
        &self,
        app: AppState,
        req: SpawnRequest,
    ) -> Result<SpawnHandle, String> {
        agents::spawn::spawn_background_agent(app, req).await
    }

    async fn run_background_agent_monitor(&self, app: AppState, shutdown: Arc<AtomicBool>) {
        agents::monitor::run_background_agent_monitor(app, shutdown).await
    }

    async fn child_pause_resume(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
        resume: bool,
    ) -> ToolCallResult {
        tools::tool_background_agents::child_pause_resume(ccx, tool_call_id, args, resume).await
    }

    async fn execute_agents_wait(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> ToolCallResult {
        tools::tool_background_agents::execute_agents_wait(ccx, tool_call_id, args).await
    }

    async fn execute_task_agents_wait(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> ToolCallResult {
        tools::tool_task_wait_for_agents::execute_task_agents_wait(ccx, tool_call_id, args).await
    }
}

/// Installs the background-agent runtime into core. Call it before starting the engine (every
/// `refact-app` binary does); calling it again does nothing.
pub fn install() {
    refact_lsp::wiring::agents::install(&Runtime);
}

/// The tool catalog of this crate's tests: core's test mirror with this crate's tools built for
/// real; the tools that live in `refact-tools` stay descriptor-only, as in core's own tests.
#[cfg(test)]
static TEST_TOOLS: refact_lsp::wiring::tools::core_test_tools::CoreTestToolsWith =
    refact_lsp::wiring::tools::core_test_tools::CoreTestToolsWith {
        real: tools::agent_tool_named,
    };

/// What the engines in this crate's tests need: this crate's runtime, a tool catalog with this
/// crate's tools (the other builtin tools live in `refact-tools`, above this crate), the test
/// broker secret and test mode, as core's own tests run.
#[cfg(test)]
pub(crate) fn install_for_tests() {
    install();
    refact_lsp::wiring::tools::install(&TEST_TOOLS);
    refact_lsp::event_bus_core::install_test_broker_secret();
    refact_lsp::test_mode::activate();
}

#[cfg(test)]
mod install_tests {
    #[test]
    fn install_satisfies_the_startup_check_and_is_idempotent() {
        super::install();
        super::install();
        assert_eq!(refact_lsp::wiring::agents::require_installed(), Ok(()));
        assert!(refact_lsp::wiring::agents::runtime().is_some());
    }
}
