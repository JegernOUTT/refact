//! Registration seams for the subsystems that live in crates above `refact-lsp`.
//!
//! Core keeps the state and the catalog entries of these subsystems but not their runtimes;
//! each runtime crate installs its hooks here before the engine starts, and `run_engine`
//! refuses to start while any of them is missing.

pub mod http;
pub mod python;
pub mod tools;

/// Checks that every subsystem a full engine needs is installed; `run_engine` calls it first.
/// The error names every missing install, one per line.
pub fn require_installed() -> Result<(), String> {
    let missing: Vec<String> = [python::require_installed(), tools::require_installed()]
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
    /// The startup diagnostic in core's own tests, which install neither subsystem: both missing
    /// installs, one per line, the Python tool runtime first.
    pub(crate) fn nothing_installed() -> String {
        format!(
            "{}\n{}",
            super::python::require_installed().unwrap_err(),
            super::tools::require_installed().unwrap_err()
        )
    }

    #[test]
    fn the_startup_check_names_every_missing_install() {
        assert_eq!(super::require_installed(), Err(nothing_installed()));
        assert!(nothing_installed().contains("refact_python_tool::install()"));
        assert!(nothing_installed().contains("refact_tools::install()"));
    }
}
