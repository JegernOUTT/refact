//! The fully installed router serves exactly the route table of the engine before the server split
//! (main 69323bfab): every path routed there is routed here with the same methods, and every
//! candidate path that was not routed is still not routed. The table is in `route_table_base.tsv`.
//! Fully installed means every crate that registers routes, in a real binary's order: the
//! integrations runtime, review/apps/scheduler (refact-features), Buddy and this crate.
//!
//! Scope: path and method classification only. Each of the 1,974 rows (435 routed, 1,539 falling
//! back to 404) is probed with TRACE, which no route serves, and compared on the fallback, the status
//! and the `Allow` methods. Handlers, middleware and layer order are not exercised here (the split's
//! review compared them with main).

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request};
use tower::ServiceExt;

/// What a TRACE probe of `path` observes: whether the router's 404 fallback answered, the status
/// and the methods an existing route allows. TRACE is routed nowhere, so no handler runs.
async fn probe(router: &axum::Router, path: &str) -> String {
    let mut request = Request::builder()
        .method(Method::TRACE)
        .uri(path)
        .header(header::HOST, "127.0.0.1:8001")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let mut allow: Vec<String> = response
        .headers()
        .get_all(header::ALLOW)
        .iter()
        .flat_map(|value| value.to_str().unwrap().split(','))
        .map(|method| method.trim().to_string())
        .filter(|method| !method.is_empty())
        .collect();
    allow.sort();
    allow.dedup();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let kind = if status == 404 && body.starts_with(b"no handler for") {
        "missing"
    } else {
        "routed"
    };
    format!("{path}\t{kind}\t{status}\t{}", allow.join(","))
}

#[tokio::test]
async fn the_installed_router_serves_the_route_table_of_the_engine_before_the_split() {
    // refact-app's binaries install these route-registering crates in this order, and
    // `wiring::http` applies the registered extensions in registration order.
    refact_integrations_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
    let dir = tempfile::tempdir().unwrap();
    let gcx = refact_lsp::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let app = refact_lsp::app_state::AppState::from_gcx(gcx).await;
    let router = refact_lsp::http::routers::make_refact_http_server(app);
    let expected: Vec<&str> = include_str!("route_table_base.tsv")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert!(
        expected
            .iter()
            .filter(|line| line.contains("\trouted\t"))
            .count()
            >= 435
    );
    let mut mismatches = Vec::new();
    for line in &expected {
        let path = line.split('\t').next().unwrap();
        let actual = probe(&router, path).await;
        if actual != *line {
            mismatches.push(format!("expected {line:?}, got {actual:?}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} route(s) differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
