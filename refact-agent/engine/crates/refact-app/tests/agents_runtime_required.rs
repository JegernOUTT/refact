//! A binary that wires every runtime but the background-agent one must not start: the startup
//! check names only the missing `refact_agents_rt::install()`. The runtimes live in process-wide
//! `OnceLock`s, so this check has a process of its own, in which nothing installs the agents
//! runtime until the end.

#[path = "support/engine_entry.rs"]
mod engine_entry;

#[tokio::test]
async fn an_otherwise_wired_engine_refuses_to_start_without_the_agents_runtime() {
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
    assert!(refact_lsp::wiring::agents::runtime().is_none());

    let missing = refact_lsp::wiring::agents::require_installed().unwrap_err();
    assert!(missing.contains("refact_agents_rt::install()"), "{missing}");
    // Every other subsystem is installed, so the agents runtime is the whole diagnostic.
    assert_eq!(
        refact_lsp::wiring::require_installed(),
        Err(missing.clone())
    );
    assert_eq!(
        refact_server::run_foreground_workspace().await.unwrap_err(),
        missing
    );

    refact_agents_rt::install();
    assert_eq!(refact_lsp::wiring::require_installed(), Ok(()));
    #[cfg(unix)]
    engine_entry::assert_foreground_passes_the_install_check().await;
}
