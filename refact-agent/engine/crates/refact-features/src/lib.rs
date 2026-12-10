//! Review, apps and the scheduler, split out of `refact-lsp`: the review workspace with its
//! readiness preflight and launch rules, supervised apps and their views, the cron and automation
//! runtimes, and their HTTP routes, event-bus topics and tools. Core reaches them through
//! `refact_lsp::wiring::features` and the route registry `refact_lsp::wiring::http`; [`install`]
//! connects both and must run before the engine starts.

#![recursion_limit = "256"]

// The moved code keeps its `crate::…` paths: core's modules are visible here under their names.
pub(crate) use refact_lsp::{
    agents, app_state, at_commands, call_validation, chat, coordination, custom_error,
    daemon_auth, event_bus_core, exec, files_correction, host, privacy, scratchpads, test_mode,
    tool_jobs, wiring, worktrees,
};
// The integrations live in refact-integrations-rt, below this crate; production code reaches them
// through `wiring::integrations`, tests set their test hooks directly.
#[cfg(test)]
pub(crate) use refact_integrations_rt::integrations;
#[cfg(test)]
pub(crate) use refact_lsp::{caps, test_paths, yaml_configs};

pub mod apps;
mod hooks;
mod owned;
pub mod review;
pub mod scheduler;
#[cfg(test)]
mod relocated_tests;
#[cfg(test)]
mod test_tools;

pub mod event_bus {
    //! The event-bus topics of review, apps and the scheduler. Core's bus infrastructure is
    //! `crate::event_bus_core`; core dispatches these topics' keys here through
    //! `refact_lsp::wiring::features`.
    pub mod apps_topics;
    pub mod review_topics;
    pub mod scheduler_topics;
}

pub mod http {
    //! The v1 routes of review, apps and the scheduler, added to core's router through
    //! `refact_lsp::wiring::http` (see `hooks::routes`).
    pub mod routers {
        pub mod v1 {
            pub mod apps;
            pub mod automation_credentials;
            pub mod hooks;
            pub mod scheduler;
        }
    }
}

pub mod tools {
    //! Core's tools, with the tools of review, apps and the scheduler.
    pub use refact_lsp::tools::*;
    pub mod tool_app;
    #[cfg(test)]
    mod tool_app_source;
    pub mod tool_cron_create;
    pub mod tool_cron_delete;
    mod tool_cron_list;
    pub mod tool_cron_update;
    pub mod tool_review;
    pub mod tool_schedule;
}

#[cfg(not(test))]
pub(crate) use refact_lsp::global_context;

/// Core's global context. In this crate's tests its gcx fixtures install the integrations runtime,
/// the background-agent runtime, review, apps and the scheduler, the HTTP server (whose
/// `/event-bus` endpoint the topic tests drive) and the test tool catalog (`test_tools`) first and
/// switch test mode on, as core's own tests always run.
#[cfg(test)]
pub(crate) mod global_context {
    pub(crate) use refact_lsp::global_context::*;

    pub(crate) mod tests {
        use std::path::PathBuf;
        use std::sync::Arc;

        pub(crate) use refact_lsp::global_context::tests::*;

        pub(crate) async fn make_test_gcx() -> Arc<super::GlobalContext> {
            refact_integrations_rt::install();
            refact_agents_rt::install();
            crate::install();
            refact_server::install();
            crate::test_tools::install();
            refact_lsp::test_mode::activate();
            refact_lsp::global_context::tests::make_test_gcx().await
        }

        pub(crate) async fn make_test_gcx_with_dirs(
            cache_dir: PathBuf,
            config_dir: PathBuf,
        ) -> Arc<super::GlobalContext> {
            refact_integrations_rt::install();
            refact_agents_rt::install();
            crate::install();
            refact_server::install();
            crate::test_tools::install();
            refact_lsp::test_mode::activate();
            refact_lsp::global_context::tests::make_test_gcx_with_dirs(cache_dir, config_dir).await
        }
    }
}

/// Installs review, apps and the scheduler into core: their hooks and their HTTP routes. Call it
/// before starting the engine (every `refact-app` binary does); calling it again does nothing.
pub fn install() {
    refact_lsp::wiring::features::install(&hooks::Features);
    refact_lsp::wiring::http::register("refact-features", hooks::routes);
}
