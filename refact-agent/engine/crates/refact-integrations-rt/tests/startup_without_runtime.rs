//! An engine whose binary never called `refact_integrations_rt::install()` must refuse to start,
//! naming the missing install. The runtime lives in a process-wide `OnceLock`, so this check has a
//! process of its own, in which nothing installs it.

#[test]
fn the_startup_check_names_the_missing_integrations_runtime() {
    let error = refact_lsp::wiring::integrations::require_installed().unwrap_err();
    assert!(
        error.contains("refact_integrations_rt::install()"),
        "{error}"
    );
    let error = refact_lsp::wiring::require_installed().unwrap_err();
    assert!(
        error.contains("refact_integrations_rt::install()"),
        "{error}"
    );
}

#[tokio::test]
async fn run_foreground_workspace_refuses_to_start_without_the_runtime() {
    let error = refact_lsp::run_foreground_workspace().await.unwrap_err();
    assert_eq!(error, refact_lsp::wiring::require_installed().unwrap_err());
    assert!(
        error.contains("refact_integrations_rt::install()"),
        "{error}"
    );
}

#[tokio::test]
async fn without_the_runtime_an_engine_sees_no_integration() {
    assert!(refact_lsp::wiring::integrations::runtime().is_none());
    let gcx = refact_lsp::global_context::tests::make_test_gcx().await;
    let (loaded, errors) =
        refact_lsp::wiring::integrations::load_integrations(gcx.clone(), &["**/*".to_string()])
            .await;
    assert!(loaded.is_empty() && errors.is_empty());
    assert_eq!(
        refact_lsp::wiring::integrations::send_notification(gcx, "notifier_telegram", None, "hi")
            .await,
        Err(refact_lsp::wiring::integrations::INTEGRATIONS_NOT_INSTALLED.to_string())
    );
}
