//! A second runtime of a different type must not replace or silently join the installed one.
//! The runtime lives in a process-wide `OnceLock`, so this check has a process of its own.

use std::collections::HashMap;
use std::sync::Arc;

use refact_lsp::at_commands::at_commands::AtCommandsContext;
use refact_lsp::call_validation::ContextEnum;
use refact_lsp::chat::types::ChatSession;
use refact_lsp::tools::tool_python::ToolPython;
use refact_lsp::wiring::python::{hooks, install, PythonToolHooks};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

/// A zero-sized runtime, like the real one: an address comparison could not tell them apart.
struct Other;

#[async_trait::async_trait]
impl PythonToolHooks for Other {
    async fn execute(
        &self,
        _tool: &mut ToolPython,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _id: &String,
        _args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        Err("other runtime".into())
    }

    fn engine_docs(&self) -> Vec<refact_python_catalog::EngineFunctionDoc> {
        Vec::new()
    }

    fn apply_queued_patch(
        &self,
        _session: &mut ChatSession,
        _patch: &refact_chat_api::QueuedPatch,
    ) -> Result<(), String> {
        Err("other runtime".into())
    }
}

static OTHER: Other = Other;

#[test]
fn installing_a_runtime_of_another_type_panics_and_keeps_the_first() {
    refact_python_tool::install();
    refact_python_tool::install();
    let refused = std::panic::catch_unwind(|| install(&OTHER));
    let message = refused.expect_err("a second runtime type must be refused");
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("different Python tool runtime"),
        "{message}"
    );
    assert!(message.contains("Other"), "{message}");
    // The first runtime stays: it documents the real engine functions, `Other` documents none.
    assert!(!hooks().unwrap().engine_docs().is_empty());
}
