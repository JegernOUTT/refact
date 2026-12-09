use axum::http::{header, Method, Request, StatusCode};
use hyper::body::to_bytes;
use hyper::Body;
use serde_json::{json, Value};
use tower::ServiceExt;

fn routes(source: &str, prefix: &str) -> Vec<(Method, String)> {
    let registrations = regex::Regex::new(r#"\.route\(\s*"([^"]+)"\s*,\s*(post|get)\("#).unwrap();
    let routes = registrations
        .captures_iter(source)
        .flat_map(|entry| {
            let path = format!("{prefix}{}", &entry[1]);
            if &entry[2] == "get" {
                vec![(Method::GET, path.clone()), (Method::HEAD, path)]
            } else {
                vec![(Method::POST, path)]
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        registrations.find_iter(source).count(),
        source.matches(".route(").count()
    );
    routes
}

#[tokio::test]
async fn all_project_browser_routes_deny_cross_site_before_dispatch_or_body_read() {
    let source = include_str!("../v1_browser_project.rs");
    let router_source = source
        .split_once("pub fn router(")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    let shell_source = include_str!("shell/mod.rs")
        .split_once("pub(super) fn router(")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    let methods = routes(router_source, "/v1")
        .into_iter()
        .chain(routes(shell_source, "/v1/browser/project"));
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::make_refact_http_server(app);
    for (method, path) in methods {
        let request = Request::builder()
            .method(method.clone())
            .uri(&path)
            .header(header::HOST, "127.0.0.1:8123")
            .header(header::ORIGIN, "https://untrusted.example")
            .header("sec-fetch-site", "cross-site")
            .body(Body::wrap_stream(futures::stream::poll_fn(
                |_| -> std::task::Poll<Option<Result<&'static str, std::io::Error>>> {
                    panic!("untrusted body was read")
                },
            )))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store",
            "{method} {path}"
        );
        let body = to_bytes(response.into_body()).await.unwrap();
        if method != Method::HEAD || !body.is_empty() {
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["code"], "untrusted_caller", "{method} {path}");
        }
    }
}

#[tokio::test]
async fn browser_routes_report_registry_timeout_as_runtime_busy() {
    let project = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::make_refact_http_server(app.clone());
    let held = app.integrations.browser_runtimes.lock().await;
    for request in [
        Request::post("/v1/browser/project/events/subscribe")
            .body(Body::from("{}"))
            .unwrap(),
        Request::get("/v1/browser/project/favicon?runtime_id=test&tab_id=tab&rev=1")
            .body(Body::empty())
            .unwrap(),
    ] {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            router.clone().oneshot(request),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let error: Value =
            serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        assert_eq!(error["code"], "runtime_busy");
    }
    drop(held);
}

#[tokio::test]
async fn browser_subscription_reports_engine_shutdown() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    app.runtime
        .shutdown_flag
        .store(true, std::sync::atomic::Ordering::Release);
    let router = crate::http::routers::make_refact_http_server(app);
    let request = Request::post("/v1/browser/project/events/subscribe")
        .body(Body::from("{}"))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error: Value =
        serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
    assert_eq!(error["code"], "engine_shutting_down");
}
#[tokio::test]
async fn browser_routes_report_an_unavailable_project_scope_as_runtime_busy() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::make_refact_http_server(app);
    let dialog = json!({
        "runtime_id": "runtime-1", "tab_id": "tab-1", "dialog_id": "dialog-1", "accept": true,
    });
    let chooser = json!({
        "runtime_id": "runtime-1", "tab_id": "tab-1", "chooser_id": "chooser-1",
    });
    let find = json!({
        "runtime_id": "runtime-1", "tab_id": "tab-1", "query": "kiwi",
        "match_case": false, "whole_word": false, "action": "find", "find_seq": 1,
    });
    let mut requests =
        vec![
            Request::get("/v1/browser/project/favicon?runtime_id=runtime-1&tab_id=tab-1&rev=1")
                .body(Body::empty())
                .unwrap(),
        ];
    for (route, body) in [
        ("events/subscribe", json!({})),
        ("history/list", json!({})),
        ("dialog/respond", dialog),
        ("chooser/cancel", chooser),
        ("downloads/list", json!({})),
        ("find", find),
    ] {
        requests.push(
            Request::post(format!("/v1/browser/project/{route}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        );
    }
    let mut inconsistent = Vec::new();
    for request in requests {
        let route = request.uri().path().to_owned();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            router.clone().oneshot(request),
        )
        .await
        .unwrap()
        .unwrap();
        let status = response.status();
        let error: Value =
            serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        if status != StatusCode::SERVICE_UNAVAILABLE
            || error["code"] != "runtime_busy"
            || error["detail"] != "project root unavailable; open a project first"
        {
            inconsistent.push((route, status.as_u16(), error));
        }
    }
    assert!(inconsistent.is_empty(), "{inconsistent:#?}");
}
