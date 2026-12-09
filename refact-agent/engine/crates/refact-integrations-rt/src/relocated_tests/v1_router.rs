//! The integration routes join core's v1 router. Split from `refact-lsp`'s `src/http/routers/v1.rs`
//! (`router_tests::v1_router_routes_each_domain_and_keeps_shared_layers`), which checked the MCP
//! marketplace route while the integration handlers lived in core.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http::routers::v1::make_v1_router;

#[tokio::test]
async fn v1_router_serves_the_integration_routes_but_not_the_retired_ones() {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let mut sources = crate::ext::extensions_marketplace::load_all_sources(&app.paths.config_dir)
        .await
        .unwrap();
    for source in &mut sources {
        source.enabled = matches!(
            source.source_kind,
            crate::ext::extensions_marketplace::MarketplaceSourceKind::BuiltinEmbedded
        );
    }
    crate::ext::extensions_marketplace::save_sources_db(
        &app.paths.config_dir,
        &crate::ext::extensions_marketplace::ExtensionsMarketplaceSourcesDb {
            sources,
        },
    )
    .await
    .unwrap();
    for source in
        crate::http::routers::v1::mcp_marketplace_sources::load_sources(&app.paths.config_dir)
            .await
            .sources
    {
        let _configured =
            crate::http::routers::v1::mcp_marketplace_sources::handle_v1_mcp_marketplace_sources_configure(
                axum::extract::State(app.clone()),
                axum::extract::Path(source.id),
                hyper::body::Bytes::from_static(br#"{"enabled":false}"#),
            )
            .await
            .unwrap();
    }
    let router = make_v1_router(app.clone()).with_state(app);
    for (method, uri) in [
        ("GET", "/mcp/marketplace"),
        ("POST", "/integration-get"),
        ("POST", "/mcp/server/detail"),
        ("POST", "/mcp/oauth/start"),
        ("POST", "/browser/action"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        assert_ne!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {uri}"
        );
    }
    for (method, uri) in [
        ("GET", "/integrations"),
        ("GET", "/integrations-filtered/mcp"),
        ("GET", "/mcp/project-config"),
        ("GET", "/mcp-server-info"),
        ("GET", "/mcp/oauth/status"),
        ("GET", "/mcp/interactions"),
        ("POST", "/browser/status"),
        ("POST", "/browser/element-pick/result"),
        ("POST", "/browser/annotate/result"),
        ("POST", "/browser/project/status"),
        ("POST", "/browser/project/frame"),
        ("POST", "/browser/project/frames/subscribe"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}
