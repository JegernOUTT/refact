//! Relocated from `refact-integrations-rt` (`relocated_tests/event_bus_browser_topics.rs`,
//! originally `refact-lsp`'s `src/http/routers/v1/event_bus.rs` tests): browser topics on the worker
//! event bus need the browser topic producers and the shell guard (refact-integrations-rt) and the
//! event-bus endpoint (this crate).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::Router;
use hyper::body::HttpBody;
use refact_runtime_api::event_bus::{
    ControlEnvelope, ControlRecord, ControlRequest, DataEnvelope, DataType, ErrorCode, Scope,
    Topic, TopicKey, WireRecord, MAX_ACK_BYTES,
};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::event_bus_core::{self as event_bus, hub::Partition, hub::Principal};

struct Feed {
    body: axum::body::BoxBody,
    buffer: Vec<u8>,
    seen: Vec<WireRecord>,
}

impl Feed {
    async fn record(&mut self) -> WireRecord {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                let frame: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let text = std::str::from_utf8(&frame).unwrap();
                let data = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .unwrap();
                let record: WireRecord = serde_json::from_str(data.trim_start()).unwrap();
                self.seen.push(record.clone());
                return record;
            }
            let chunk = tokio::time::timeout(Duration::from_secs(10), self.body.data())
                .await
                .expect("event bus frame in time")
                .expect("open event bus")
                .unwrap();
            self.buffer.extend_from_slice(&chunk);
        }
    }

    async fn until<T>(&mut self, mut pick: impl FnMut(&WireRecord) -> Option<T>) -> T {
        loop {
            let record = self.record().await;
            if let Some(found) = pick(&record) {
                return found;
            }
        }
    }
}

async fn loopback_worker() -> (Router, AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
    cmdline.http_host = Some("127.0.0.1".into());
    assert!(cmdline.daemon_auth_token.is_none());
    let app = AppState::from_gcx(gcx).await;
    let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
    (router, app, dir)
}

fn loopback_request(
    method: &str,
    uri: &str,
    host: &str,
    origin: Option<&str>,
    site: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host);
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    if let Some(site) = site {
        builder = builder.header("sec-fetch-site", site);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let mut request = builder.body(body).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
    request
}

fn browser_keys(project: &str) -> (Value, Value) {
    (
        json!({"topic": "browser.frame", "scope": {"kind": "project", "project_id": project, "resource_id": "tab-a"}}),
        json!({"topic": "browser.status", "scope": {"kind": "project", "project_id": project}}),
    )
}

async fn open_feed(router: &Router, request: Request<Body>) -> (Feed, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut feed = Feed {
        body: response.into_body(),
        buffer: Vec::new(),
        seen: Vec::new(),
    };
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = feed.record().await
    else {
        panic!("hello first");
    };
    (feed, hello.connection_id)
}

impl Feed {
    async fn frame(&mut self) -> DataEnvelope {
        self.until(|record| match record {
            WireRecord::Data(data)
                if data.topic == Topic::BrowserFrame && data.data_type == DataType::Snapshot =>
            {
                Some(data.clone())
            }
            _ => None,
        })
        .await
    }
}

#[tokio::test]
async fn browser_frames_on_the_worker_bus_are_credited_until_acked() {
    let (router, app, _dir) = loopback_worker().await;
    let project = event_bus::project_id(&app.gcx).to_owned();
    let local = "127.0.0.1:8001";
    let origin = Some("http://127.0.0.1:8001");
    let (mut feed, id) = open_feed(
        &router,
        loopback_request("GET", "/event-bus", local, None, None, None),
    )
    .await;
    let (_, mut status) = browser_keys(&project);
    status["credits"] = json!(1);
    let control = json!({"connection_id": id, "request_id": 1, "replace": [status]});
    let response = router
        .clone()
        .oneshot(loopback_request(
            "POST",
            "/event-bus/control",
            local,
            origin,
            Some("same-origin"),
            Some(control),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "credits are refused on a topic without flow control"
    );
    let key = TopicKey {
        topic: Topic::BrowserFrame,
        scope: Scope::Project {
            project_id: project.clone(),
            chat_id: None,
            resource_id: Some("tab-a".into()),
            variant: None,
        },
    };
    let operator = Principal::new("engine-operator".into());
    let credited = ControlRequest {
        connection_id: id.clone(),
        request_id: 2,
        replace: Some(vec![refact_runtime_api::event_bus::Interest {
            topic: key.topic,
            scope: key.scope.clone(),
            cursor: None,
            credits: Some(1),
        }]),
        reset: None,
    };
    app.gcx
        .event_bus
        .commit(&operator, credited, |_| Ok(Partition::Project))
        .unwrap();
    let hub = app.gcx.event_bus.clone();
    hub.replace(Partition::Project, key.clone(), &json!({"n": 0}))
        .unwrap();
    let first = feed.frame().await;
    for n in 1..=3 {
        hub.replace(Partition::Project, key.clone(), &json!({"n": n}))
            .unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(300), feed.frame())
            .await
            .is_err(),
        "an unacked frame holds the lane"
    );
    let ack = |seq: &str| {
        loopback_request(
            "POST",
            "/event-bus/ack",
            local,
            origin,
            None,
            Some(
                json!({"connection_id": id, "topic": "browser.frame", "scope": key.scope, "seq": seq}),
            ),
        )
    };
    let seq = first.seq.to_string();
    for (host, origin, site) in [
        (local, Some("https://evil.example"), Some("cross-site")),
        ("evil.example:8001", Some("http://evil.example:8001"), None),
    ] {
        let wire =
            json!({"connection_id": id, "topic": "browser.frame", "scope": key.scope, "seq": seq});
        let response = router
            .clone()
            .oneshot(loopback_request(
                "POST",
                "/event-bus/ack",
                host,
                origin,
                site,
                Some(wire),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(
        router.clone().oneshot(ack(&seq)).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let response = router.clone().oneshot(ack(&seq)).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"code": "not_found"})
    );
    let newest = feed.frame().await;
    assert_eq!(newest.payload, json!({"n": 3}));
    let mut oversized = ack(&seq);
    *oversized.body_mut() = Body::from(format!(
        r#"{{"connection_id":"{id}","topic":"browser.frame","scope":{},"seq":"1","pad":"{}"}}"#,
        serde_json::to_string(&key.scope).unwrap(),
        "x".repeat(MAX_ACK_BYTES)
    ));
    assert_ne!(
        router.clone().oneshot(oversized).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn cross_site_and_rebinding_callers_cannot_read_worker_browser_topics() {
    let (router, app, _dir) = loopback_worker().await;
    let project = event_bus::project_id(&app.gcx);
    let (frame, status) = browser_keys(project);
    let selection = json!({"topic": "browser.selection", "scope": frame["scope"]});
    let health = event_bus::project_key(&app.gcx, Topic::WorkerHealth);
    let status_key: TopicKey = serde_json::from_value(status.clone()).unwrap();
    let local = "127.0.0.1:8001";
    let trusted = (local, Some("http://127.0.0.1:8001"), Some("same-origin"));
    let cross_site = (local, Some("https://evil.example"), Some("cross-site"));
    let cross_site_originless = (local, None, Some("cross-site"));
    let rebinding_get = ("evil.example:8001", None, None);
    let rebinding_post = ("evil.example:8001", Some("http://evil.example:8001"), None);
    let cases = [
        ("cross-site stream", cross_site, trusted),
        ("cross-site control", trusted, cross_site),
        ("cross-site stream and control", cross_site, cross_site),
        (
            "originless cross-site",
            cross_site_originless,
            cross_site_originless,
        ),
        ("rebinding stream", rebinding_get, trusted),
        ("rebinding control", trusted, rebinding_post),
        (
            "rebinding stream and control",
            rebinding_get,
            rebinding_post,
        ),
    ];
    let hub = &app.gcx.event_bus;
    for (case, (get_host, get_origin, get_site), (post_host, post_origin, post_site)) in cases {
        let (mut feed, id) = open_feed(
            &router,
            loopback_request("GET", "/event-bus", get_host, get_origin, get_site, None),
        )
        .await;
        let post = |wire| {
            router.clone().oneshot(loopback_request(
                "POST",
                "/event-bus/control",
                post_host,
                post_origin,
                post_site,
                Some(wire),
            ))
        };
        let wire = json!({"connection_id": id, "request_id": 1, "replace": [health]});
        assert_eq!(post(wire).await.unwrap().status(), StatusCode::OK, "{case}");
        hub.replace(Partition::Project, health.clone(), &json!({"case": case}))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::SubscriptionAck(_),
            ..
        }) = feed.record().await
        else {
            panic!("{case}: expected a subscription ack");
        };
        let WireRecord::Data(data) = feed.record().await else {
            panic!("{case}: expected the health snapshot");
        };
        assert_eq!(data.topic, Topic::WorkerHealth, "{case}");
        assert_eq!(data.payload, json!({"case": case}));

        for (key, topic) in [
            (&frame, Topic::BrowserFrame),
            (&status, Topic::BrowserStatus),
            (&selection, Topic::BrowserSelection),
        ] {
            let wire = json!({"connection_id": id, "request_id": 2, "replace": [health, key]});
            assert_eq!(
                post(wire).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "{case} {topic:?}"
            );
            let WireRecord::Control(ControlEnvelope {
                record: ControlRecord::TopicError(error),
                ..
            }) = feed.record().await
            else {
                panic!("{case}: expected a per-topic refusal for {topic:?}");
            };
            assert_eq!(error.code, ErrorCode::Unauthorized);
            assert_eq!(error.topic, topic);
            assert_eq!(error.request_id, Some(2));
        }
        assert_eq!(
            hub.current_keys(&id),
            std::collections::BTreeSet::from([health.clone()])
        );
    }

    let (mut feed, id) = open_feed(
        &router,
        loopback_request("GET", "/event-bus", local, trusted.1, trusted.2, None),
    )
    .await;
    let wire = json!({"connection_id": id, "request_id": 1, "replace": [status]});
    let post = |(host, origin, site)| {
        router.clone().oneshot(loopback_request(
            "POST",
            "/event-bus/control",
            host,
            origin,
            site,
            Some(wire.clone()),
        ))
    };
    assert_eq!(post(trusted).await.unwrap().status(), StatusCode::OK);
    hub.replace(Partition::Project, status_key, &json!({"running": true}))
        .unwrap();
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::SubscriptionAck(_),
        ..
    }) = feed.record().await
    else {
        panic!("expected a browser status subscription ack");
    };
    let WireRecord::Data(data) = feed.record().await else {
        panic!("expected the browser status snapshot");
    };
    assert_eq!(data.topic, Topic::BrowserStatus);
    assert_eq!(data.payload, json!({"running": true}));
    assert_eq!(
        post(cross_site).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let wire = json!({"connection_id": id, "request_id": 2, "reset": [status]});
    let response = router
        .oneshot(loopback_request(
            "POST",
            "/event-bus/control",
            cross_site.0,
            cross_site.1,
            cross_site.2,
            Some(wire),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_supervised_broker_keeps_browser_access() {
    let (router, app, _dir) = loopback_worker().await;
    let request = |method, uri, body| {
        let mut request = loopback_request(method, uri, "daemon.example:8001", None, None, body);
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", event_bus::TEST_BROKER_SECRET)).unwrap(),
        );
        request
    };
    let (_feed, id) = open_feed(&router, request("GET", "/event-bus", None)).await;
    let (_, status) = browser_keys(event_bus::project_id(&app.gcx));
    let wire = json!({"connection_id": id, "request_id": 1, "replace": [status]});
    let response = router
        .oneshot(request("POST", "/event-bus/control", Some(wire)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
