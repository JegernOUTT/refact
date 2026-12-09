//! A second background-agent runtime of a different type must not replace or silently join the
//! installed one. The runtime lives in a process-wide `OnceLock`, so this check has a process of
//! its own.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use refact_lsp::agents::spawn_request::{SpawnHandle, SpawnRequest};
use refact_lsp::app_state::AppState;
use refact_lsp::at_commands::at_commands::AtCommandsContext;
use refact_lsp::wiring::agents::{install, runtime, AgentsRuntime, ToolCallResult};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

struct Other;

#[async_trait::async_trait]
impl AgentsRuntime for Other {
    async fn spawn_background_agent(
        &self,
        _app: AppState,
        _req: SpawnRequest,
    ) -> Result<SpawnHandle, String> {
        unreachable!("never called")
    }

    async fn run_background_agent_monitor(&self, _app: AppState, _shutdown: Arc<AtomicBool>) {
        unreachable!("never called")
    }

    async fn child_pause_resume(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _tool_call_id: &String,
        _args: &HashMap<String, Value>,
        _resume: bool,
    ) -> ToolCallResult {
        unreachable!("never called")
    }

    async fn execute_agents_wait(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _tool_call_id: &String,
        _args: &HashMap<String, Value>,
    ) -> ToolCallResult {
        unreachable!("never called")
    }

    async fn execute_task_agents_wait(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _tool_call_id: &String,
        _args: &HashMap<String, Value>,
    ) -> ToolCallResult {
        unreachable!("never called")
    }
}

static OTHER: Other = Other;

#[test]
fn a_runtime_of_another_type_is_refused_once_one_is_installed() {
    refact_agents_rt::install();
    refact_agents_rt::install();
    assert!(runtime().is_some());
    let refused = std::panic::catch_unwind(|| install(&OTHER)).unwrap_err();
    let message = refused
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("a different background-agent runtime is already installed"),
        "{message}"
    );
    assert_eq!(refact_lsp::wiring::agents::require_installed(), Ok(()));
}
