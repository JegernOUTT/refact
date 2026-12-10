//! An engine with every other subsystem installed but without review, apps and the scheduler
//! must refuse to start and name the missing install, through the shared startup check
//! (`wiring::require_installed`), the foreground workspace and the engine `run_with_cmdline`
//! starts (both in refact-server). The installs live in process-wide `OnceLock`s, so this check has
//! a process of its own, which never installs refact-features.

#[test]
fn startup_refuses_without_review_apps_and_the_scheduler() {
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_buddy::install();
    refact_server::install();
    let error = refact_lsp::wiring::require_installed().unwrap_err();
    assert_eq!(
        error,
        refact_lsp::wiring::features::require_installed().unwrap_err()
    );
    assert!(error.contains("refact_features::install()"), "{error}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let refused = runtime
        .block_on(refact_server::run_foreground_workspace())
        .unwrap_err();
    assert_eq!(refused, error);
    // The same check guards the engine every binary starts (`run_with_cmdline`).
    let cmdline = refact_lsp::global_context::CommandLine::from_iter_safe(["refact-lsp"]).unwrap();
    let refused = runtime
        .block_on(refact_server::run_engine(cmdline, false))
        .unwrap_err();
    assert_eq!(refused, error);
}
