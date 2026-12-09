//! The background-agent runtime seam.
//!
//! Core keeps the background agents' state and the parts of their runtime its own code calls
//! (`crate::agents`), the LLM sub-call engine (`crate::subchat`) and the task-board tools its
//! chat, tasks and HTTP code call into. The runtime that launches, runs, monitors, pauses and
//! waits for background agents, and the agent and task-board tools built on it, live in
//! `refact-agents-rt`, a crate above this one; `refact_agents_rt::install()` installs that runtime
//! here. Every binary installs it before the engine starts and `run_engine` refuses to start
//! without it. Only core's own unit tests run without it: there a launch, `pause`/`resume` of a
//! child agent and `wait` for agents fail with [`AGENTS_RUNTIME_NOT_INSTALLED`], and the
//! background-agent monitor does nothing. Outside test mode a missing runtime is a wiring bug:
//! the monitor panics instead of doing nothing (`super::uninstalled_fallback`).

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::agents::spawn_request::{SpawnHandle, SpawnRequest};
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;

/// What is missing when an engine runs without the background-agent runtime.
pub const AGENTS_RUNTIME_NOT_INSTALLED: &str = "the background-agent runtime is not installed; \
    call refact_agents_rt::install() before starting the engine";

/// The result of a tool call.
pub type ToolCallResult = Result<(bool, Vec<ContextEnum>), String>;

/// What `refact-agents-rt` provides to core.
#[async_trait]
pub trait AgentsRuntime: Send + Sync + 'static {
    /// Launches a background agent (`agents::spawn::spawn_background_agent`).
    async fn spawn_background_agent(
        &self,
        app: AppState,
        req: SpawnRequest,
    ) -> Result<SpawnHandle, String>;

    /// Runs the background-agent monitor until `shutdown` is set
    /// (`agents::monitor::run_background_agent_monitor`).
    async fn run_background_agent_monitor(&self, app: AppState, shutdown: Arc<AtomicBool>);

    /// Pauses or resumes a child agent for the `pause`/`resume` tools
    /// (`tool_background_agents::child_pause_resume`).
    async fn child_pause_resume(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
        resume: bool,
    ) -> ToolCallResult;

    /// Waits for background agents for the `wait` tool
    /// (`tool_background_agents::execute_agents_wait`).
    async fn execute_agents_wait(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> ToolCallResult;

    /// Waits for task-board agents for the `wait` tool
    /// (`tool_task_wait_for_agents::execute_task_agents_wait`).
    async fn execute_task_agents_wait(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> ToolCallResult;
}

/// The installed runtime and the type that implements it.
static RUNTIME: OnceLock<(TypeId, &'static dyn AgentsRuntime)> = OnceLock::new();

/// Installs the background-agent runtime. Installing a runtime of the same type again does
/// nothing; a runtime of a different type is a wiring bug and panics.
pub fn install<R: AgentsRuntime>(runtime: &'static R) {
    let runtime: &'static dyn AgentsRuntime = runtime;
    let (installed, _) = *RUNTIME.get_or_init(|| (TypeId::of::<R>(), runtime));
    assert!(
        installed == TypeId::of::<R>(),
        "a different background-agent runtime is already installed; refusing {}",
        std::any::type_name::<R>()
    );
}

/// The installed background-agent runtime, if any.
pub fn runtime() -> Option<&'static dyn AgentsRuntime> {
    RUNTIME.get().map(|(_, runtime)| *runtime)
}

/// Fails unless the background-agent runtime is installed.
pub fn require_installed() -> Result<(), String> {
    match runtime() {
        Some(_) => Ok(()),
        None => Err(format!("refusing to start: {AGENTS_RUNTIME_NOT_INSTALLED}")),
    }
}

/// Launches a background agent; fails with [`AGENTS_RUNTIME_NOT_INSTALLED`] without the runtime.
pub async fn spawn_background_agent(
    app: AppState,
    req: SpawnRequest,
) -> Result<SpawnHandle, String> {
    match runtime() {
        Some(runtime) => runtime.spawn_background_agent(app, req).await,
        None => Err(AGENTS_RUNTIME_NOT_INSTALLED.to_string()),
    }
}

/// Runs the background-agent monitor until `shutdown` is set. Without the runtime there is no
/// agent to monitor and it returns at once, which only test mode allows
/// ([`super::uninstalled_fallback`]).
pub async fn run_background_agent_monitor(app: AppState, shutdown: Arc<AtomicBool>) {
    match runtime() {
        Some(runtime) => runtime.run_background_agent_monitor(app, shutdown).await,
        None => super::uninstalled_fallback("agents", AGENTS_RUNTIME_NOT_INSTALLED),
    }
}

/// `pause`/`resume` of a child agent.
pub async fn child_pause_resume(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_call_id: &String,
    args: &HashMap<String, Value>,
    resume: bool,
) -> ToolCallResult {
    match runtime() {
        Some(runtime) => {
            runtime
                .child_pause_resume(ccx, tool_call_id, args, resume)
                .await
        }
        None => Err(AGENTS_RUNTIME_NOT_INSTALLED.to_string()),
    }
}

/// `wait` for background agents.
pub async fn execute_agents_wait(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_call_id: &String,
    args: &HashMap<String, Value>,
) -> ToolCallResult {
    match runtime() {
        Some(runtime) => runtime.execute_agents_wait(ccx, tool_call_id, args).await,
        None => Err(AGENTS_RUNTIME_NOT_INSTALLED.to_string()),
    }
}

/// `wait` for task-board agents.
pub async fn execute_task_agents_wait(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_call_id: &String,
    args: &HashMap<String, Value>,
) -> ToolCallResult {
    match runtime() {
        Some(runtime) => {
            runtime
                .execute_task_agents_wait(ccx, tool_call_id, args)
                .await
        }
        None => Err(AGENTS_RUNTIME_NOT_INSTALLED.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Core's tests never install the runtime: it lives in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = crate::wiring::require_installed().unwrap_err();
        assert!(error.contains("refact_agents_rt::install()"), "{error}");
        assert_eq!(
            require_installed(),
            Err(format!("refusing to start: {AGENTS_RUNTIME_NOT_INSTALLED}"))
        );
    }

    #[tokio::test]
    async fn a_launch_without_the_runtime_fails_with_the_missing_install() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let (_guard, request) = crate::supervision::authority::test_fixtures::spawn_fixture();
        let error = spawn_background_agent(app, request).await.err();
        assert_eq!(error.as_deref(), Some(AGENTS_RUNTIME_NOT_INSTALLED));
    }

    #[tokio::test]
    async fn the_monitor_does_nothing_without_the_runtime_in_test_mode() {
        assert!(crate::test_mode::active());
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        // Returns at once instead of running until shutdown.
        run_background_agent_monitor(app, Arc::new(AtomicBool::new(false))).await;
    }
}
