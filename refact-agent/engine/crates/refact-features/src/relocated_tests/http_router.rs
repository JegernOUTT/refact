//! v1 router tests of the routes review, apps and the scheduler register through
//! `refact_lsp::wiring::http`, relocated from `refact-lsp`'s router tests.
use axum::body::Body;
use axum::http::{Request, StatusCode};
use refact_lsp::http::routers::v1::make_v1_router;
use tower::ServiceExt;

use crate::app_state::AppState;

/// Split from core's `v1_router_routes_each_domain_and_keeps_shared_layers`: the scheduler
/// routes it listed exist once this crate is installed.
#[tokio::test]
async fn v1_router_routes_the_scheduler() {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let router = make_v1_router(app.clone()).with_state(app);
    for (method, uri) in [
        ("GET", "/scheduler/cron"),
        ("POST", "/scheduler/automation"),
        ("PUT", "/scheduler/automation/test"),
        ("DELETE", "/scheduler/automation/test"),
        ("POST", "/scheduler/automation/test/control"),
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
}

/// Every route this crate moved out of `make_v1_router`, with the methods it serves there.
const MOVED_ROUTES: &[(&str, &[&str])] = &[
    // review::http::router()
    ("/reviews/known/files", &["GET"]),
    ("/reviews/known/candidates/known/files", &["GET"]),
    ("/reviews/known/history", &["GET"]),
    ("/reviews/known/handoff", &["GET"]),
    ("/review-stacks/by-chat/known/prepare", &["POST"]),
    ("/review-stacks/by-chat/known/import", &["POST"]),
    ("/review-stacks/by-chat/known/refresh", &["POST"]),
    (
        "/review-stacks/by-chat/known/cumulative/known/files",
        &["GET"],
    ),
    ("/review-stacks/by-chat/known/history", &["GET"]),
    ("/review-stacks/by-chat/known/members/known", &["GET"]),
    ("/review-stacks/by-chat/known/cumulative/known", &["GET"]),
    ("/reviews/known/blobs/known", &["GET"]),
    ("/reviews/known/anchors", &["POST"]),
    ("/reviews/known/mutations", &["POST"]),
    ("/reviews/known/comments", &["POST"]),
    ("/reviews/known/activity", &["POST"]),
    ("/reviews/known/outbox", &["POST"]),
    ("/reviews/known/pr-sync", &["POST"]),
    ("/reviews/known/runs/known/cancel", &["POST"]),
    // scheduler_routes()
    ("/scheduler/automation", &["POST"]),
    ("/scheduler/automation/known", &["DELETE", "PUT"]),
    ("/scheduler/automation/known/control", &["POST"]),
    ("/scheduler/cron", &["GET", "POST"]),
    ("/scheduler/cron/known", &["DELETE", "PATCH"]),
    ("/scheduler/cron/known/run", &["POST"]),
    // .nest("/scheduler/credentials", automation_credentials::router())
    ("/scheduler/credentials", &["GET"]),
    ("/scheduler/credentials/create", &["POST"]),
    ("/scheduler/credentials/rotate", &["POST"]),
    ("/scheduler/credentials/remove", &["POST"]),
    // core_routes() and coordination_routes()
    ("/hooks/fire", &["POST"]),
    (
        "/apps/00000000-0000-4000-8000-000000000000/document",
        &["GET"],
    ),
    ("/apps/commands", &["POST"]),
];

/// Every method+path pair this crate moved out of `make_v1_router` is registered: each served
/// method reaches its handler (whatever the handler answers, the router does not refuse the
/// method), and a method the path does not serve is refused as such, not as an unknown path.
#[tokio::test]
async fn v1_router_registers_every_moved_route() {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let router = make_v1_router(app.clone()).with_state(app);
    for (uri, methods) in MOVED_ROUTES {
        for method in *methods {
            assert_ne!(
                route_status(&router, method, uri).await,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {uri}"
            );
        }
        let unserved = ["GET", "POST", "PUT", "DELETE", "PATCH"]
            .into_iter()
            .find(|method| !methods.contains(method))
            .unwrap();
        assert_eq!(
            route_status(&router, unserved, uri).await,
            StatusCode::METHOD_NOT_ALLOWED,
            "{unserved} {uri}"
        );
    }
}

async fn route_status(router: &axum::Router, method: &str, uri: &str) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        router.clone().oneshot(request),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} {uri} did not answer"))
    .unwrap()
    .status()
}

#[cfg(unix)]
#[tokio::test]
async fn automation_router_accepts_any_origin_or_peer() {
    let dir = tempfile::tempdir().unwrap();
    let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let cmdline = &mut std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline;
    cmdline.daemon_auth_token = Some("automation-router-token".into());
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = AppState::from_gcx(gcx).await;
    let runtime = crate::scheduler::automation_api::active(&app)
        .await
        .unwrap();
    let definition = serde_json::json!({"schema_version":1,"id":"private-automation","revision":1,
        "owner":{"kind":"project"},"description":"private automation","enabled":false,
        "trigger":{"kind":"continuous"},"action":{"kind":"collect","driver":{"type":"manual"}},
        "deliveries":[],"lifecycle":{"kind":"on_demand"},
        "policy":{"idempotent":false,"max_pending_events":10,"max_event_bytes":1024}});
    let initial = runtime
        .save(0, vec![serde_json::from_value(definition).unwrap()])
        .await
        .unwrap();
    assert_eq!(initial.definitions.len(), 1);
    let revision =
        serde_json::json!({"expected_catalog_revision":initial.revision,"expected_revision":1});
    let router = make_v1_router(app.clone()).with_state(app.clone());
    let (status, body) = automation_request(
        &router,
        "DELETE",
        "/scheduler/automation/private-automation",
        revision,
        None,
        Some("192.0.2.7:7"),
        Some("http://evil.example"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed"], true);
    assert!(runtime.list().unwrap().definitions.is_empty());
    runtime.shutdown().await;
    runtime.sources.shutdown().await;
}

async fn automation_request(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
    token: Option<&str>,
    peer: Option<&str>,
    origin: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:8001")
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    if let Some(peer) = peer {
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>().unwrap(),
        ));
    }
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}
