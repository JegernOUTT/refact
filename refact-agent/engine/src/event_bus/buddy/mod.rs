use std::sync::Arc;

use refact_runtime_api::event_bus::Topic;

use crate::global_context::GlobalContext;

pub(crate) mod common;
mod native;
mod operator;
mod state;

pub(crate) use common::BuddyBusTasks;

pub(crate) fn broker_denied(topic: Topic) -> bool {
    matches!(topic, Topic::BuddySupervision | Topic::BuddyEditorial)
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    state::start(gcx);
    native::start(gcx);
    operator::start(gcx);
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, BoxBody};
    use axum::extract::ConnectInfo;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use hyper::body::HttpBody;
    use refact_runtime_api::event_bus::Topic;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::app_state::AppState;

    const BUDDY_TOPICS: [Topic; 8] = [
        Topic::BuddyState,
        Topic::BuddyWork,
        Topic::BuddyAttention,
        Topic::BuddyDecisions,
        Topic::BuddyApprovals,
        Topic::BuddySupervision,
        Topic::BuddyEditorial,
        Topic::BuddyOperator,
    ];

    async fn router(token: Option<&str>) -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let cmdline = &mut std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.daemon_auth_token = token.map(Into::into);
        cmdline.http_host = Some("127.0.0.1".into());
        let app = AppState::from_gcx(gcx).await;
        (
            crate::http::routers::v1::make_v1_router(app.clone()).with_state(app),
            dir,
        )
    }

    fn loopback(mut request: Request<Body>) -> Request<Body> {
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:9".parse::<std::net::SocketAddr>().unwrap()));
        request
    }

    async fn hello(body: &mut BoxBody) -> (String, String) {
        let first = body.data().await.unwrap().unwrap();
        let data = first.strip_prefix(b"data:").expect("SSE data frame");
        let hello: Value = serde_json::from_slice(data).unwrap();
        assert_eq!(hello["type"], "hello");
        (
            hello["payload"]["connection_id"].as_str().unwrap().into(),
            hello["payload"]["identity"]["project_id"]
                .as_str()
                .unwrap()
                .into(),
        )
    }

    async fn control(
        router: &Router,
        auth: Option<&str>,
        origin: &str,
        connection: &str,
        request_id: u64,
        key: Value,
    ) -> StatusCode {
        let wire = json!({"connection_id": connection, "request_id": request_id, "replace": [key]});
        let mut request = Request::builder()
            .method("POST")
            .uri("/event-bus/control")
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = auth {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        router
            .clone()
            .oneshot(loopback(request.body(Body::from(wire.to_string())).unwrap()))
            .await
            .unwrap()
            .status()
    }

    async fn open(router: &Router, token: &str) -> (BoxBody, String, String) {
        let response = router
            .clone()
            .oneshot(loopback(
                Request::builder()
                    .uri("/event-bus")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let (connection, project) = hello(&mut body).await;
        (body, connection, project)
    }

    #[tokio::test]
    async fn buddy_topics_authorize_only_the_authenticated_workers_own_project_with_an_exact_scope() {
        const TOKEN: &str = "buddy-worker-token";
        let (router, _dir) = router(Some(TOKEN)).await;
        let unauthenticated = router
            .clone()
            .oneshot(loopback(
                Request::builder()
                    .uri("/event-bus")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::FORBIDDEN);
        for topic in BUDDY_TOPICS {
            let (_stream, connection, project) = open(&router, TOKEN).await;
            let own = |extra: Value| {
                let mut scope = json!({"kind": "project", "project_id": project});
                scope
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                scope
            };
            let cases = [
                (Some(TOKEN), "http://localhost", own(json!({})), StatusCode::OK, "own project"),
                (
                    Some(TOKEN),
                    "http://localhost",
                    json!({"kind": "project", "project_id": "another-project"}),
                    StatusCode::FORBIDDEN,
                    "foreign project",
                ),
                (
                    Some(TOKEN),
                    "http://localhost",
                    own(json!({"chat_id": "some-chat"})),
                    StatusCode::BAD_REQUEST,
                    "chat selector",
                ),
                (
                    Some(TOKEN),
                    "http://localhost",
                    own(json!({"resource_id": "some-resource"})),
                    StatusCode::BAD_REQUEST,
                    "resource selector",
                ),
                (
                    Some(TOKEN),
                    "http://localhost",
                    own(json!({"variant": "some-variant"})),
                    StatusCode::BAD_REQUEST,
                    "variant selector",
                ),
                (
                    Some(TOKEN),
                    "https://foreign.invalid",
                    own(json!({})),
                    StatusCode::FORBIDDEN,
                    "cross-origin",
                ),
                (
                    Some("wrong-token"),
                    "http://localhost",
                    own(json!({})),
                    StatusCode::FORBIDDEN,
                    "wrong credential",
                ),
                (None, "http://localhost", own(json!({})), StatusCode::FORBIDDEN, "no credential"),
            ];
            for (n, (auth, origin, scope, expected, why)) in cases.into_iter().enumerate() {
                let key = json!({"topic": topic.name(), "scope": scope});
                assert_eq!(
                    control(&router, auth, origin, &connection, n as u64 + 1, key).await,
                    expected,
                    "{} / {why}",
                    topic.name()
                );
            }
        }
    }

    #[tokio::test]
    async fn the_daemon_broker_cannot_read_the_operator_privileged_buddy_topics() {
        let secret = crate::event_bus::TEST_BROKER_SECRET;
        let (router, _dir) = router(None).await;
        let (_stream, connection, project) = open(&router, secret).await;
        let scope = json!({"kind": "project", "project_id": project});
        for (n, topic) in BUDDY_TOPICS.into_iter().enumerate() {
            let expected = if super::broker_denied(topic) {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            };
            let key = json!({"topic": topic.name(), "scope": scope});
            assert_eq!(
                control(
                    &router,
                    Some(secret),
                    "http://localhost",
                    &connection,
                    n as u64 + 1,
                    key
                )
                .await,
                expected,
                "{}",
                topic.name()
            );
        }
        assert!(super::broker_denied(Topic::BuddySupervision));
        assert!(super::broker_denied(Topic::BuddyEditorial));
        assert!(!super::broker_denied(Topic::BuddyApprovals));
    }

    #[tokio::test]
    async fn the_observation_principal_cannot_read_any_buddy_topic() {
        let (router, _dir) = router(None).await;
        let observe = |uri: &str| {
            loopback(
                Request::builder()
                    .uri(uri)
                    .header("x-refact-observation", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = router.clone().oneshot(observe("/event-bus")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let (connection, project) = hello(&mut body).await;
        let project_scope = json!({"kind": "project", "project_id": project});
        let ask = |topic: Topic, request_id: u64| {
            let router = router.clone();
            let wire = json!({
                "connection_id": connection, "request_id": request_id,
                "replace": [{"topic": topic.name(), "scope": project_scope}],
            });
            async move {
                router
                    .oneshot(loopback(
                        Request::builder()
                            .method("POST")
                            .uri("/event-bus/control")
                            .header("x-refact-observation", "1")
                            .header(header::HOST, "localhost")
                            .header(header::ORIGIN, "http://localhost")
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(wire.to_string()))
                            .unwrap(),
                    ))
                    .await
                    .unwrap()
                    .status()
            }
        };
        for (n, topic) in BUDDY_TOPICS.into_iter().enumerate() {
            assert_eq!(
                ask(topic, n as u64 + 1).await,
                StatusCode::FORBIDDEN,
                "{}",
                topic.name()
            );
        }
        assert_eq!(
            ask(Topic::EngineIdentity, 100).await,
            StatusCode::OK,
            "the observation principal keeps its identity subscription"
        );
    }
}
