//! The Python tool runtime, split out of `refact-lsp`: running `python` calls, nested tool
//! dispatch, the engine functions behind `engine()`, the LLM helpers and skill-tool execution.
//! Core keeps the state they work on (workspaces, kernel sessions, approvals, the catalog entry)
//! and reaches this crate through `refact_lsp::wiring::python`; [`install`] connects the two and must run
//! before the engine starts.

#![recursion_limit = "256"]

// The moved code keeps its `crate::…` paths: core's modules are visible here under their names.
pub(crate) use refact_lsp::{
    app_state, at_commands, call_validation, caps, chat, codegraph, coordination, custom_error,
    exec, ext, file_activity, files_blocklist, files_correction, files_in_workspace, host,
    knowledge, knowledge_graph, llm, memories, privacy, runtime_settings, stats, subchat, tasks,
    tool_jobs, version, voice, worktrees, yaml_configs,
};
// Core's providers with the LiteLLM MCP gateway, and the integrations themselves.
pub(crate) use refact_integrations_rt::{integrations, providers};
pub(crate) use refact_features::{apps, scheduler};
pub(crate) use refact_buddy::buddy;
// Core's agent modules with the background-agent runtime.
pub(crate) use refact_agents_rt::agents;
#[cfg(test)]
pub(crate) use refact_lsp::{attention, test_paths};
// Core's HTTP layer with the integration and server handlers whose helpers the engine functions
// call.
pub(crate) use refact_server::http;

pub mod python_tool;
#[cfg(test)]
mod relocated_tests;

pub mod tools {
    //! Core's tools and the agent tools, with the Python tool's execution.
    pub use refact_agents_rt::tools::*;
    pub use refact_integrations_rt::tools::tool_manage_mcp;
    pub mod tool_python;
}

pub(crate) mod global_context {
    pub(crate) use refact_lsp::global_context::*;

    /// Core's test contexts, with the Python tool runtime, the builtin tools, the integrations
    /// runtime and review, apps and the scheduler installed and test mode on first.
    #[cfg(test)]
    pub(crate) mod tests {
        pub(crate) use refact_lsp::global_context::tests::*;

        pub(crate) async fn make_test_gcx() -> std::sync::Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::test_mode::activate();
            refact_lsp::global_context::tests::make_test_gcx().await
        }

        pub(crate) async fn make_test_gcx_with_dirs(
            cache_dir: std::path::PathBuf,
            config_dir: std::path::PathBuf,
        ) -> std::sync::Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::test_mode::activate();
            refact_lsp::global_context::tests::make_test_gcx_with_dirs(cache_dir, config_dir).await
        }
    }
}

struct Runtime;

#[async_trait::async_trait]
impl refact_lsp::wiring::python::PythonToolHooks for Runtime {
    async fn execute(
        &self,
        tool: &mut tools::tool_python::ToolPython,
        ccx: std::sync::Arc<tokio::sync::Mutex<at_commands::at_commands::AtCommandsContext>>,
        id: &String,
        args: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Result<(bool, Vec<call_validation::ContextEnum>), String> {
        use tools::tool_python::ExecutePython;
        tool.execute_python(ccx, id, args).await
    }

    fn engine_docs(&self) -> Vec<refact_python_catalog::EngineFunctionDoc> {
        python_tool::engine_fns::docs()
    }

    fn apply_queued_patch(
        &self,
        session: &mut chat::types::ChatSession,
        patch: &refact_chat_api::QueuedPatch,
    ) -> Result<(), String> {
        python_tool::engine_fns::apply_queued_patch(session, patch)
    }
}

/// Installs the Python tool runtime into core. Call it before starting the engine (every
/// `refact-app` binary does); calling it again does nothing.
pub fn install() {
    refact_lsp::wiring::python::install(&Runtime);
}

/// What the engines in this crate's tests need from a binary: this crate's runtime, the builtin
/// tools, without which core cannot build a tool catalog, the integrations runtime, the
/// background-agent runtime, review, apps and the scheduler, Buddy and the HTTP server.
#[cfg(test)]
pub(crate) fn install_for_tests() {
    install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
}

#[cfg(test)]
mod install_tests {
    #[test]
    fn install_satisfies_the_startup_check_and_is_idempotent() {
        super::install();
        super::install();
        assert_eq!(refact_lsp::wiring::python::require_installed(), Ok(()));
        assert!(refact_lsp::wiring::python::hooks().is_some());
        // The engine's startup check also needs the builtin tools, the integrations runtime, the
        // background-agent runtime, review, apps and the scheduler, Buddy and the HTTP server, which
        // every binary installs.
        refact_tools::install();
        refact_integrations_rt::install();
        refact_agents_rt::install();
        refact_features::install();
        refact_buddy::install();
        refact_server::install();
        assert_eq!(refact_lsp::wiring::require_installed(), Ok(()));
    }

    #[test]
    fn the_installed_runtime_documents_the_engine_functions() {
        super::install();
        let docs = refact_lsp::wiring::python::hooks().unwrap().engine_docs();
        assert_eq!(
            docs.len(),
            crate::python_tool::engine_fns::functions().len()
        );
        assert!(
            docs.iter().any(|doc| doc.name == "chats.list"),
            "{:?}",
            docs.iter().map(|d| &d.name).collect::<Vec<_>>()
        );
    }
}
