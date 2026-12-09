//! The engine entry point's install check, observed without starting an engine.

/// Asserts that `refact_server::run_foreground_workspace` gets past the startup install check.
/// Right after the check it reads the current directory, so with that directory removed it fails
/// there, before anything that would start an engine.
#[cfg(unix)]
pub async fn assert_foreground_passes_the_install_check() {
    let previous = std::env::current_dir().unwrap();
    let removed = tempfile::tempdir().unwrap();
    std::env::set_current_dir(removed.path()).unwrap();
    removed.close().unwrap();
    let error = refact_server::run_foreground_workspace().await.unwrap_err();
    std::env::set_current_dir(previous).unwrap();
    assert!(error.starts_with("read current directory"), "{error}");
}
