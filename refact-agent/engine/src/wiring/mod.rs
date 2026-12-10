//! Registration seams for the subsystems that live in crates above `refact-lsp`.
//!
//! Core keeps the state and the catalog entries of these subsystems but not their runtimes;
//! each runtime crate installs its hooks here before the engine starts, and `run_engine`
//! (refact-server) refuses to start while any of them is missing.

pub mod agents;
pub mod buddy;
pub mod features;
pub mod http;
pub mod integrations;
pub mod python;
pub mod server;
pub mod slots;
pub mod tools;

/// Guards a seam's answer for a runtime that is not installed.
///
/// A seam may answer a query with an empty default ("nothing is configured") while its runtime is
/// not installed, but only in a test context: core's own unit tests, and engines whose test
/// fixtures switched [`crate::test_mode`] on. Anywhere else a missing install is a wiring bug that
/// the startup check ([`require_installed`]) should have stopped, so this panics with `message`
/// instead of letting an empty answer pass for an empty configuration.
///
/// Call it first in every fallback branch of a seam's forwarders, with the seam's name and its
/// "not installed" message; forwarders that act on something keep returning their own error.
#[track_caller]
pub fn uninstalled_fallback(seam: &'static str, message: &'static str) {
    if !crate::test_mode::active() {
        panic!("{message} (the {seam} seam answers without its runtime only in test mode)");
    }
}

/// Checks that every subsystem a full engine needs is installed; `run_engine` calls it first.
/// The error names every missing install, one per line.
pub fn require_installed() -> Result<(), String> {
    let missing: Vec<String> = [
        python::require_installed(),
        tools::require_installed(),
        integrations::require_installed(),
        agents::require_installed(),
        features::require_installed(),
        buddy::require_installed(),
        server::require_installed(),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing.join("\n"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    /// The startup diagnostic in core's own tests, which install no subsystem: every missing
    /// install, one per line, the Python tool runtime first.
    pub(crate) fn nothing_installed() -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}",
            super::python::require_installed().unwrap_err(),
            super::tools::require_installed().unwrap_err(),
            super::integrations::require_installed().unwrap_err(),
            super::agents::require_installed().unwrap_err(),
            super::features::require_installed().unwrap_err(),
            super::buddy::require_installed().unwrap_err(),
            super::server::require_installed().unwrap_err()
        )
    }

    #[test]
    fn core_tests_may_use_uninstalled_fallbacks() {
        // Core's own tests always run in test mode; the refusal outside it is checked by test
        // binaries of their own (`tests/uninstalled_outside_test_mode.rs` in refact-integrations-rt,
        // refact-agents-rt, refact-features and refact-buddy).
        super::uninstalled_fallback("test", "never shown");
    }

    #[test]
    fn the_startup_check_names_every_missing_install() {
        assert_eq!(super::require_installed(), Err(nothing_installed()));
        assert!(nothing_installed().contains("refact_python_tool::install()"));
        assert!(nothing_installed().contains("refact_tools::install()"));
        assert!(nothing_installed().contains("refact_integrations_rt::install()"));
        assert!(nothing_installed().contains("refact_agents_rt::install()"));
        assert!(nothing_installed().contains("refact_features::install()"));
        assert!(nothing_installed().contains("refact_buddy::install()"));
        assert!(nothing_installed().contains("refact_server::install()"));
    }
}
