//! An engine whose binary never called `refact_agents_rt::install()` must refuse to start, naming
//! the missing install, and what core hands to the runtime fails visibly. The runtime lives in a
//! process-wide `OnceLock`, so these checks have a process of their own, in which nothing installs
//! it.

use refact_lsp::wiring::agents::{self, AGENTS_RUNTIME_NOT_INSTALLED};

#[test]
fn the_startup_check_names_the_missing_agents_runtime() {
    let error = agents::require_installed().unwrap_err();
    assert!(error.contains("refact_agents_rt::install()"), "{error}");
    let error = refact_lsp::wiring::require_installed().unwrap_err();
    assert!(error.contains("refact_agents_rt::install()"), "{error}");
}

#[tokio::test]
async fn run_foreground_workspace_refuses_to_start_without_the_runtime() {
    let error = refact_lsp::run_foreground_workspace().await.unwrap_err();
    assert_eq!(error, refact_lsp::wiring::require_installed().unwrap_err());
    assert!(error.contains("refact_agents_rt::install()"), "{error}");
}

#[tokio::test]
async fn without_the_runtime_a_launch_fails_with_the_missing_install() {
    assert!(agents::runtime().is_none());
    let gcx = refact_lsp::global_context::tests::make_test_gcx().await;
    let app = refact_lsp::app_state::AppState::from_gcx(gcx).await;
    let (_guard, request) = refact_lsp::supervision::authority::test_fixtures::spawn_fixture();
    let error = agents::spawn_background_agent(app.clone(), request)
        .await
        .err();
    assert_eq!(error.as_deref(), Some(AGENTS_RUNTIME_NOT_INSTALLED));
    assert!(app.agents.list_all().await.is_empty());
}
