//! Runs in its own process, so nothing has installed Buddy when it starts.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

async fn user_activity_status(app: &refact_lsp::app_state::AppState) -> StatusCode {
    refact_lsp::http::routers::v1::make_v1_router(app.clone())
        .with_state(app.clone())
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/buddy/user_activity")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

/// Without `refact_buddy::install()` the engine refuses to start, naming the missing install, and
/// Buddy's routes do not exist; `install()` satisfies the startup check, adds the routes once and
/// is idempotent.
#[tokio::test]
async fn the_engine_needs_install_and_fails_loudly_without_it() {
    let error = refact_lsp::wiring::buddy::require_installed().unwrap_err();
    assert!(error.contains("refact_buddy::install()"), "{error}");
    assert!(refact_lsp::wiring::buddy::hooks().is_none());
    let startup = refact_lsp::wiring::require_installed().unwrap_err();
    assert!(startup.contains("refact_buddy::install()"), "{startup}");
    assert!(!refact_lsp::wiring::http::registered().contains(&"buddy"));

    let gcx = refact_lsp::global_context::tests::make_test_gcx().await;
    let app = refact_lsp::app_state::AppState::from_gcx(gcx).await;
    assert_eq!(user_activity_status(&app).await, StatusCode::NOT_FOUND);
    assert!(app.buddy_event_sink.snapshot().await.is_none());

    refact_buddy::install();
    refact_buddy::install();
    assert!(refact_lsp::wiring::buddy::require_installed().is_ok());
    assert!(refact_lsp::wiring::buddy::hooks().is_some());
    let registered = refact_lsp::wiring::http::registered();
    assert_eq!(
        registered.iter().filter(|name| **name == "buddy").count(),
        1,
        "{registered:?}"
    );
    assert_ne!(user_activity_status(&app).await, StatusCode::NOT_FOUND);
}
