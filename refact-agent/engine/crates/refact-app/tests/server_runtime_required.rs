//! A binary that wires every runtime but the HTTP server must not start: the startup check names
//! only the missing `refact_server::install()`. The runtimes live in process-wide `OnceLock`s, so
//! this check has a process of its own, in which nothing installs the server until the end.

#[path = "support/engine_entry.rs"]
mod engine_entry;

#[tokio::test]
async fn an_otherwise_wired_engine_refuses_to_start_without_the_server() {
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();

    let missing = refact_lsp::wiring::server::require_installed().unwrap_err();
    assert!(missing.contains("refact_server::install()"), "{missing}");
    // Every other subsystem is installed, so the server is the whole diagnostic.
    assert_eq!(
        refact_lsp::wiring::require_installed(),
        Err(missing.clone())
    );
    assert_eq!(
        refact_server::run_foreground_workspace().await.unwrap_err(),
        missing
    );

    refact_server::install();
    assert_eq!(refact_lsp::wiring::require_installed(), Ok(()));
    #[cfg(unix)]
    engine_entry::assert_foreground_passes_the_install_check().await;
}
