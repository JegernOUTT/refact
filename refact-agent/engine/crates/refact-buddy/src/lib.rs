//! Buddy, split out of `refact-lsp` so it compiles in its own rustc session: the companion
//! service with its jobs, observers, supervision and operator store, the organization service,
//! trajectory memos, Buddy's tools, its HTTP routes and its event-bus topics.
//!
//! Core reaches Buddy only through `refact_lsp::wiring::buddy`. [`install`] registers Buddy's
//! hooks there and its routes through `refact_lsp::wiring::http`; every binary calls it before
//! starting the engine, and `run_engine` refuses to start without it.

#![recursion_limit = "256"]

// The moved code keeps its `crate::...` paths into core through these re-exports.
pub(crate) use refact_lsp::{
    agents, app_state, at_commands, call_validation, caps, chat, coordination, custom_error,
    daemon_auth, event_bus_core, exec, ext, file_activity, file_filter, files_correction, git, host,
    knowledge_graph, knowledge_index, llm, memories, privacy, providers, runtime_settings,
    settings_files, stats, subchat, supervision, tasks, version, wiring, worktrees, yaml_configs,
};
// The integrations runtime, below this crate: moved code that names `crate::integrations` reaches
// it here.
#[allow(unused_imports)]
pub(crate) use refact_integrations_rt::integrations;
// Used only by tests.
#[cfg(test)]
pub(crate) use refact_lsp::{python_tool, test_tmp, tool_jobs};

#[cfg(not(test))]
pub(crate) use refact_lsp::global_context;

/// Core's global context. In this crate's tests its gcx fixtures install what an engine binary
/// would first ([`install_for_tests`]).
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

pub mod buddy;
pub mod organization;
pub mod trajectory_memos;

/// Core's tools, with Buddy's.
pub mod tools {
    pub use refact_lsp::tools::*;

    pub mod buddy;
    pub mod tool_buddy_create_draft;
    pub mod tool_buddy_create_issue;
    pub mod tool_buddy_get_context;
    pub mod tool_buddy_get_logs;
    pub mod tool_buddy_launch_investigation;
    pub mod tool_buddy_open_setup_flow;
    pub mod tool_buddy_open_view;
    pub mod tool_buddy_say;
    pub mod tool_organization;
}

/// Core's HTTP surface with the integration handlers (`refact_integrations_rt::http`), and the
/// handlers of Buddy's routes, which [`install`] registers.
pub mod http {
    pub use refact_integrations_rt::http::*;

    pub mod routers {
        pub use refact_integrations_rt::http::routers::*;

        pub mod v1 {
            pub use refact_integrations_rt::http::routers::v1::*;

            pub mod buddy;
            pub mod buddy_attention;
            pub mod buddy_companion;
            pub mod buddy_decisions;
            pub mod buddy_drafts;
            pub mod buddy_editorial;
            pub mod buddy_frontend_error;
            pub mod buddy_improvement;
            pub mod buddy_native_approvals;
            pub mod buddy_native_work;
            pub mod buddy_observability;
            pub mod buddy_operator;
            pub mod buddy_opportunities;
            pub mod buddy_supervision;
            pub mod organization;
        }
    }
}

/// Core's event bus, with Buddy's topics.
pub mod event_bus {
    pub use refact_lsp::event_bus::*;

    pub(crate) mod buddy;
}

/// Installs Buddy into core: its hooks (`refact_lsp::wiring::buddy`) and its HTTP routes
/// (`refact_lsp::wiring::http`). Call it before starting the engine; calling it again does
/// nothing.
pub fn install() {
    buddy::install();
}

/// What this crate's tests need from an engine binary: Buddy itself, the integrations runtime, a
/// builtin tool catalog (core's mirror of the factory, which core's own tests use; the factory
/// lives in `refact-tools`, above this crate) and core's test broker secret, which core's own
/// tests always use.
#[cfg(test)]
pub(crate) fn install_for_tests() {
    install();
    refact_integrations_rt::install();
    refact_lsp::wiring::tools::install(&refact_lsp::wiring::tools::core_test_tools::CoreTestTools);
    refact_lsp::event_bus::install_test_broker_secret();
}
