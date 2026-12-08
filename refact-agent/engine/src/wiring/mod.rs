//! Registration seams for the subsystems that live in crates above `refact-lsp`.
//!
//! Core keeps the state and the catalog entries of these subsystems but not their runtimes;
//! each runtime crate installs its hooks here before the engine starts, and `run_engine`
//! refuses to start while any of them is missing.

pub mod http;
pub mod python;

/// Checks that every subsystem a full engine needs is installed; `run_engine` calls it first.
pub fn require_installed() -> Result<(), String> {
    python::require_installed()
}
