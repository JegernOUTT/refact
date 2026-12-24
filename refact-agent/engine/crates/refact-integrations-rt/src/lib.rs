//! Integrations, split out of `refact-lsp`: MCP servers (clients, OAuth, prompts, skills, sampling,
//! interactions, marketplace, config sharing and the LiteLLM MCP gateway), the browser runtime,
//! controller and project shell, command-line tools and services, notifiers and the buddy
//! operator's MCP resources, with their HTTP routes and the browser event-bus topics. Core keeps
//! the state it shares with them and reaches them through `refact_lsp::wiring::integrations`;
//! their routes join core's v1 router through `refact_lsp::wiring::http`. [`install`] connects
//! both and must run before the engine starts.

#![recursion_limit = "256"]

// The moved code keeps its `crate::…` paths: core's modules are visible here under their names.
pub(crate) use refact_lsp::{
    app_state, at_commands, background_tasks, browser_settings, call_validation, caps, chat,
    coordination, custom_error, daemon_auth, event_bus_core, exec, ext, files_correction,
    files_in_workspace, host, nicer_logs, postprocessing, privacy, scratchpads, subchat, wiring,
    worktrees, yaml_configs,
};
#[cfg(test)]
pub(crate) use refact_lsp::{test_paths, test_tmp};

pub mod integrations;
#[cfg(test)]
mod relocated_tests;
mod routes;

pub mod http {
    //! Core's HTTP layer, with the integration handlers.
    pub use refact_lsp::http::*;

    pub mod routers {
        pub use refact_lsp::http::routers::*;

        pub mod v1 {
            pub use refact_lsp::http::routers::v1::*;

            pub(crate) mod chat_mcp_leases;
            pub mod mcp_config_sharing;
            pub(crate) mod mcp_interactions;
            pub(crate) mod mcp_marketplace;
            pub mod mcp_marketplace_sources;
            pub mod mcp_oauth;
            pub mod mcp_server_info;
            pub mod v1_browser;
            pub mod v1_browser_project;
            pub mod v1_integrations;
        }
    }
}

pub mod providers {
    //! Core's providers, with the LiteLLM MCP gateway.
    pub use refact_lsp::providers::*;

    pub mod litellm_mcp;
}

pub mod event_bus {
    //! Core's event bus, with the browser topics.
    pub use refact_lsp::event_bus::*;

    pub mod browser_topics;
}

pub mod tools {
    //! Core's tools, with the MCP integration helpers the `manage_mcp` tool and the Python tool's
    //! MCP functions share.
    pub use refact_lsp::tools::*;

    pub mod tool_manage_mcp;
}

#[cfg(not(test))]
pub(crate) use refact_lsp::global_context;

/// Core's global context. In this crate's tests its gcx fixtures also install this crate's runtime
/// and core's test catalog, and switch test mode on, as core's own tests run.
#[cfg(test)]
pub(crate) mod global_context {
    pub(crate) use refact_lsp::global_context::*;

    pub(crate) mod tests {
        use std::path::PathBuf;
        use std::sync::Arc;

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

/// Installs the integrations runtime into core and contributes the integration routes to the v1
/// router. Call it before starting the engine (every `refact-app` binary does); calling it again
/// does nothing.
pub fn install() {
    integrations::runtime::install();
    refact_lsp::wiring::http::register("integrations", routes::extend);
}

/// What the engines in this crate's tests need: this crate's runtime and routes, core's test tool
/// catalog (the builtin tools live in `refact-tools`, above this crate), the test broker secret and
/// test mode, as core's own tests run.
#[cfg(test)]
pub(crate) fn install_for_tests() {
    install();
    refact_lsp::wiring::tools::install(&refact_lsp::wiring::tools::core_test_tools::CoreTestTools);
    refact_lsp::event_bus_core::install_test_broker_secret();
    refact_lsp::test_mode::activate();
}

#[cfg(test)]
mod install_tests {
    #[test]
    fn install_satisfies_the_integrations_check_and_is_idempotent() {
        super::install();
        super::install();
        assert_eq!(
            refact_lsp::wiring::integrations::require_installed(),
            Ok(())
        );
        assert!(refact_lsp::wiring::integrations::runtime().is_some());
        assert_eq!(
            refact_lsp::wiring::http::registered()
                .iter()
                .filter(|name| **name == "integrations")
                .count(),
            1
        );
    }
}
