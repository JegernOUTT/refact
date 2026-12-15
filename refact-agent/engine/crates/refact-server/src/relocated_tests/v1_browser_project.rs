//! The browser frame topic over refact-server's worker HTTP bus with real Chrome (credits and
//! acks), relocated from `refact-integrations-rt` (`http/routers/v1/v1_browser_project.rs`). Its
//! live-browser fixture is shared through `v1_browser_project::test_support`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::Engine;
use hyper::body::to_bytes;
use refact_integrations_rt::http::routers::v1::v1_browser_project::test_support::{
    bus_key, open_served_tab, serve_fixture, LiveProject,
};
use refact_runtime_api::event_bus::{ControlEnvelope, ControlRecord, DataType, Topic, WireRecord};
use tower::ServiceExt;

use crate::http::routers::v1::v1_browser_project::START_DEADLINE;
use crate::integrations::browser_runtime::project_browser::{
    ensure_project_runtime, ProjectBrowserScope,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_credited_frame_subscription_over_the_worker_http_bus_waits_for_http_acks_with_real_chrome(
) {
    use hyper::body::HttpBody as _;
    use refact_runtime_api::event_bus::Seq;

    struct Sse {
        body: axum::body::BoxBody,
        buffer: Vec<u8>,
    }

    impl Sse {
        async fn record(&mut self) -> WireRecord {
            loop {
                if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                    let event: Vec<u8> = self.buffer.drain(..end + 2).collect();
                    let text = String::from_utf8(event).unwrap();
                    if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data:")) {
                        return serde_json::from_str(data.trim_start()).unwrap();
                    }
                    continue;
                }
                let chunk = self.body.data().await.expect("open event bus").unwrap();
                self.buffer.extend_from_slice(&chunk);
            }
        }

        /// The next whole frame record and the sequence it is acknowledged by.
        async fn frame(&mut self) -> (serde_json::Value, Seq) {
            let mut parts = Vec::new();
            let mut began = false;
            loop {
                match self.record().await {
                    WireRecord::Data(record) if record.topic == Topic::BrowserFrame => {
                        match record.data_type {
                            DataType::Snapshot => return (record.payload, record.seq),
                            DataType::SnapshotBegin => {
                                parts.clear();
                                began = true;
                            }
                            DataType::SnapshotChunk if began => parts.extend(
                                base64::prelude::BASE64_STANDARD
                                    .decode(record.payload["data"].as_str().unwrap())
                                    .unwrap(),
                            ),
                            DataType::SnapshotEnd if began => {
                                return (serde_json::from_slice(&parts).unwrap(), record.seq)
                            }
                            _ => {
                                parts.clear();
                                began = false;
                            }
                        }
                    }
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) => panic!("unexpected topic error: {error:?}"),
                    _ => {}
                }
            }
        }
    }

    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let cache = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let mut gcx = crate::global_context::tests::make_test_gcx().await;
    {
        let gcx = Arc::get_mut(&mut gcx).unwrap();
        gcx.cache_dir = cache.path().to_path_buf();
        gcx.cmdline.http_host = Some("127.0.0.1".into());
    }
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::make_refact_http_server(app.clone());
    let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
    let ensured = ensure_project_runtime(
        &app,
        &scope,
        crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
        Instant::now() + START_DEADLINE,
    )
    .await
    .unwrap();
    crate::wiring::integrations::start_browser_topics(&app);
    let live = LiveProject {
        _cache: cache,
        _project: project,
        app,
        router,
        scope,
        ensured,
    };
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>animated</title><style>body{margin:0;height:100vh}</style>",
        "<script>let n=0;function tick(){document.body.style.background=",
        "'hsl('+(n++%360)+',70%,50%)';requestAnimationFrame(tick)}",
        "requestAnimationFrame(tick)</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let key = bus_key(&live.app, Topic::BrowserFrame, Some(tab.get_target_id()));
    let bus =
        |method: &str, path: &str, body: Option<serde_json::Value>| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:8001");
            let body = match body {
                Some(body) => {
                    builder = builder
                        .header(header::ORIGIN, "http://127.0.0.1:8001")
                        .header("sec-fetch-site", "same-origin")
                        .header(header::CONTENT_TYPE, "application/json");
                    Body::from(body.to_string())
                }
                None => Body::empty(),
            };
            let mut request = builder.body(body).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 41000)),
            ));
            request
        };
    let response = live
        .router
        .clone()
        .oneshot(bus("GET", "/v1/event-bus", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut sse = Sse {
        body: response.into_body(),
        buffer: Vec::new(),
    };
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = sse.record().await
    else {
        panic!("hello first");
    };
    let mut interest = serde_json::to_value(&key).unwrap();
    interest["credits"] = 1.into();
    let control = serde_json::json!({
        "connection_id": hello.connection_id, "request_id": 1, "replace": [interest],
    });
    let response = live
        .router
        .clone()
        .oneshot(bus("POST", "/v1/event-bus/control", Some(control)))
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body()).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let ack = |seq: Seq| {
        bus(
            "POST",
            "/v1/event-bus/ack",
            Some(serde_json::json!({
                "connection_id": hello.connection_id, "topic": "browser.frame",
                "scope": key.scope, "seq": seq.to_string(),
            })),
        )
    };
    let (_, mut seq) = tokio::time::timeout(Duration::from_secs(12), sse.frame())
        .await
        .expect("the first frame");
    for round in 0..3 {
        let delivered = Instant::now();
        assert!(
            tokio::time::timeout(Duration::from_millis(1_200), sse.frame())
                .await
                .is_err(),
            "round {round}: the animated page repaints, but an unacked frame holds the credit"
        );
        let response = live.router.clone().oneshot(ack(seq)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "round {round}");
        let response = live.router.clone().oneshot(ack(seq)).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "round {round}: a frame is acked once"
        );
        let (_, next) = tokio::time::timeout(Duration::from_secs(1), sse.frame())
            .await
            .unwrap_or_else(|_| panic!("round {round}: the ack releases the next frame"));
        assert!(
            delivered.elapsed() < Duration::from_millis(2_900),
            "round {round}: the frame followed the ack, not the 3 s regrant"
        );
        assert_ne!(next, seq);
        seq = next;
    }
    drop(sse);
    server.abort();
    live.stop().await;
}
