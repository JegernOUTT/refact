//! The Python tool runtime seam.
//!
//! Core owns the Python tool's state (workspaces, kernel sessions, approvals) and its catalog
//! entry, but not its runtime: running a `python` call, the engine functions behind `engine()`
//! and applying a queued `chat.patch` live in `refact-python-tool`, which installs them here
//! through `refact_python_tool::install()`. Every binary installs it before the engine starts
//! and `run_engine` refuses to start without it. Without an installed runtime a `python` call
//! fails with [`PYTHON_TOOL_NOT_INSTALLED`] and the catalog lists no engine functions; only
//! core's own unit tests run that way.

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;
use crate::tools::tool_python::ToolPython;

/// The result of a `python` call that reaches an engine without the Python tool runtime.
pub const PYTHON_TOOL_NOT_INSTALLED: &str = "The Python tool runtime is not installed in this \
    engine (refact_python_tool::install() was not called), so the python tool cannot run.";

/// What the Python tool runtime provides to core.
#[async_trait]
pub trait PythonToolHooks: Send + Sync + 'static {
    /// Runs one `python` tool call against `tool`, the catalog entry the call was made with.
    async fn execute(
        &self,
        tool: &mut ToolPython,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String>;

    /// Documentation of the engine functions behind `engine()`, for the Python catalog.
    fn engine_docs(&self) -> Vec<refact_python_catalog::EngineFunctionDoc>;

    /// Applies a `chat.patch` a script queued for after the turn that queued it.
    fn apply_queued_patch(
        &self,
        session: &mut crate::chat::types::ChatSession,
        patch: &refact_chat_api::QueuedPatch,
    ) -> Result<(), String>;
}

/// The installed runtime and the type that implements it.
static HOOKS: OnceLock<(TypeId, &'static dyn PythonToolHooks)> = OnceLock::new();

/// Installs the Python tool runtime. Installing a runtime of the same type again does nothing;
/// a runtime of a different type is a wiring bug and panics.
pub fn install<H: PythonToolHooks>(hooks: &'static H) {
    let hooks: &'static dyn PythonToolHooks = hooks;
    let (installed, _) = *HOOKS.get_or_init(|| (TypeId::of::<H>(), hooks));
    assert!(
        installed == TypeId::of::<H>(),
        "a different Python tool runtime is already installed; refusing {}",
        std::any::type_name::<H>()
    );
}

/// The installed Python tool runtime, if any.
pub fn hooks() -> Option<&'static dyn PythonToolHooks> {
    HOOKS.get().map(|(_, hooks)| *hooks)
}

/// Fails unless the Python tool runtime is installed.
pub fn require_installed() -> Result<(), String> {
    match hooks() {
        Some(_) => Ok(()),
        None => Err(
            "refusing to start: the Python tool runtime is not installed; call \
            refact_python_tool::install() before starting the engine"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tools_description::Tool;

    // Core's tests never install the runtime: it lives in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = crate::wiring::require_installed().unwrap_err();
        assert!(error.contains("refact_python_tool::install()"), "{error}");
    }

    #[tokio::test]
    async fn run_engine_refuses_to_start_without_the_python_tool() {
        let cmdline = crate::global_context::CommandLine::from_iter_safe(["refact-lsp"]).unwrap();
        let error = crate::run_engine(cmdline, false).await.unwrap_err();
        // Core's tests install no subsystem, so the diagnostic names the builtin tools and the
        // integrations runtime too.
        assert_eq!(error, crate::wiring::tests::nothing_installed());
        assert!(error.starts_with(&require_installed().unwrap_err()), "{error}");
    }

    #[tokio::test]
    async fn python_call_without_runtime_is_a_clear_tool_error() {
        let (_dir, _app, ccx) = crate::tools::tool_python::tests::fixture().await;
        let args = HashMap::from([("code".to_string(), Value::from("1 + 1"))]);
        let error = ToolPython::default()
            .tool_execute(ccx, &"call-1".to_string(), &args)
            .await
            .err();
        assert_eq!(error.as_deref(), Some(PYTHON_TOOL_NOT_INSTALLED));
    }

    #[tokio::test]
    async fn python_call_through_chat_without_runtime_fails_visibly() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let call = crate::tools::tool_python::tests::call("call-1", "1 + 1", false);
        let messages = crate::tools::tool_python::tests::execute(app, &[call]).await;
        let [message] = messages.as_slice() else {
            panic!("expected one tool result, got {messages:?}");
        };
        assert_eq!(message.tool_failed, Some(true), "{message:?}");
        assert!(
            message
                .content
                .content_text_only()
                .contains(PYTHON_TOOL_NOT_INSTALLED),
            "{message:?}"
        );
    }

    #[test]
    fn catalog_lists_no_engine_functions_without_runtime() {
        let catalog = crate::python_tool::catalog_binding::catalog_with_options(
            &[],
            false,
            crate::python_tool::catalog_binding::BindOptions {
                max_chars: 50_000,
                llm: false,
                engine: true,
            },
        );
        assert!(
            !catalog.description.contains("chats.list"),
            "{}",
            catalog.description
        );
    }
}
