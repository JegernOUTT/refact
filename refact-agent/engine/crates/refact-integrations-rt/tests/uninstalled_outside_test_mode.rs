//! Outside test mode a missing integrations runtime is a wiring bug, not an empty configuration: a
//! query that reaches the seam without the runtime panics with `INTEGRATIONS_NOT_INSTALLED` instead
//! of answering as if no integration were configured, while functions that act keep returning that
//! error. This binary never installs the runtime, never calls `refact_lsp::test_mode::activate()`
//! and builds no test context (which would), so it sees what an engine that skipped
//! `refact_integrations_rt::install()` would see past the startup check.

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use refact_lsp::app_state::AppState;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::wiring::integrations::{self, INTEGRATIONS_NOT_INSTALLED};

fn message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default()
}

async fn refused<T>(query: impl std::future::Future<Output = T>) -> String {
    match AssertUnwindSafe(query).catch_unwind().await {
        Ok(_) => {
            panic!("a query without the integrations runtime must not answer outside test mode")
        }
        Err(panic) => message(panic),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_without_the_runtime_panic_outside_test_mode() {
    assert!(integrations::runtime().is_none());
    assert!(!refact_lsp::test_mode::active());

    let work = tempfile::tempdir().unwrap();
    let cmdline =
        CommandLine::from_iter_safe(["uninstalled-outside-test-mode", "--no-scheduler"]).unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    let app = AppState::from_gcx(gcx.clone()).await;

    for refusal in [
        refused(integrations::integrations_all(gcx.clone(), true)).await,
        refused(integrations::load_integrations(
            gcx.clone(),
            &["**/*".to_string()],
        ))
        .await,
        refused(integrations::mcp_skills::list(&app, "model", &[])).await,
        refused(integrations::expand_setup_prompt(
            gcx.clone(),
            "%ALL_INTEGRATIONS%".to_string(),
        ))
        .await,
    ] {
        assert!(refusal.contains(INTEGRATIONS_NOT_INSTALLED), "{refusal}");
        assert!(refusal.contains("only in test mode"), "{refusal}");
    }

    // Functions that act keep failing with their error.
    assert_eq!(
        integrations::send_notification(gcx, "notifier_telegram", None, "text").await,
        Err(INTEGRATIONS_NOT_INSTALLED.to_string())
    );
    assert!(!refact_lsp::test_mode::active());
}
