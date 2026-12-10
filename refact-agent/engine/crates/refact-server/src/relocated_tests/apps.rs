//! An apps-topic test that subscribes through refact-server's event-bus endpoint, relocated from
//! `refact-lsp` (`apps/tests.rs`); the apps topics are refact-features', installed with this
//! crate's test engines (`install_for_tests`).

use serde_json::json;

#[tokio::test]
async fn apps_bus_authorization_and_legacy_routes_return_not_found() {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use hyper::body::HttpBody;
    use tower::ServiceExt;

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
    let peer = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 54321)));
    for path in ["/apps", "/apps/subscribe"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .extension(peer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    for observation in [false, true] {
        let request = |uri: &str| {
            let builder = Request::builder().uri(uri).extension(peer);
            if observation {
                builder.header("x-refact-observation", "1")
            } else {
                builder
            }
        };
        let initial = router
            .clone()
            .oneshot(request("/event-bus").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let mut stream = initial.into_body();
        let first = stream.data().await.unwrap().unwrap();
        let hello: serde_json::Value =
            serde_json::from_slice(first.strip_prefix(b"data:").unwrap()).unwrap();
        let conn = &hello["payload"]["connection_id"];
        let project = &hello["payload"]["identity"]["project_id"];
        let call = |key: serde_json::Value| {
            let wire = json!({"connection_id":conn,"request_id":1,"replace":[key]});
            router.clone().oneshot(
                request("/event-bus/control")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(wire.to_string()))
                    .unwrap(),
            )
        };
        for topic in ["apps.catalog", "apps.views"] {
            let key = |scope: serde_json::Value| json!({"topic":topic,"scope":scope});
            if observation {
                let response = call(key(json!({"kind":"project","project_id":project})))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            } else {
                for (scope, expected) in [
                    (
                        json!({"kind":"project","project_id":"wrong-project"}),
                        StatusCode::FORBIDDEN,
                    ),
                    (
                        json!({"kind":"project","project_id":project,"variant":"invalid-selector"}),
                        StatusCode::BAD_REQUEST,
                    ),
                    (
                        json!({"kind":"project","project_id":project,"chat_id":"missing-chat"}),
                        if topic == "apps.views" {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::BAD_REQUEST
                        },
                    ),
                ] {
                    assert_eq!(
                        call(key(scope)).await.unwrap().status(),
                        expected,
                        "{topic}"
                    );
                }
            }
        }
    }
}
