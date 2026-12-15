use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BoxBody};
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use hyper::body::HttpBody;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::refresh::sse_test_support::next_axum_sse_frame;
use super::*;
use crate::caps::{ChatModelRecord, CodeAssistantCaps};
use crate::codegraph::cg_status::CodeGraphStatus;
use crate::yaml_configs::customization_types::ModeConfig;

const AUTH: &str = "client-state-test-token";

async fn app(token: Option<&str>) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let inner = Arc::get_mut(&mut gcx).unwrap();
    inner.cmdline.daemon_auth_token = token.map(str::to_owned);
    (AppState::from_gcx(gcx).await, dir)
}

async fn request(
    app: &AppState,
    token: Option<&str>,
    peer: &str,
    cursor: Option<&str>,
) -> Response {
    let mut req = Request::builder().uri("/client-state/subscribe");
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(cursor) = cursor {
        req = req.header("last-event-id", cursor);
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    router().with_state(app.clone()).oneshot(req).await.unwrap()
}

async fn subscribe(app: &AppState, cursor: Option<&str>) -> BoxBody {
    let response = request(app, Some(AUTH), "127.0.0.1:9000", cursor).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    response.into_body()
}

#[derive(Debug)]
struct Message {
    event: String,
    id: String,
    data: Value,
}

async fn next(body: &mut BoxBody) -> Message {
    let frame = next_axum_sse_frame(body, Duration::from_secs(2)).await;
    Message {
        event: frame.event,
        id: frame.id.expect("missing client-state SSE cursor"),
        data: serde_json::from_str(&frame.data).unwrap(),
    }
}

fn publish_caps(app: &AppState, caps_version: i64) {
    let caps = CodeAssistantCaps {
        caps_version,
        ..Default::default()
    };
    app.runtime
        .client_state
        .publish(SectionUpdate::Caps(CapsMetadata::from_caps(&caps)));
}

#[tokio::test]
async fn fresh_snapshot_then_changes_and_quiet_when_unchanged() {
    let (app, _dir) = app(Some(AUTH)).await;
    let mut body = subscribe(&app, None).await;
    let first = next(&mut body).await;
    assert_eq!(first.event, "snapshot");
    assert!(first.id.ends_with(":0"));
    assert_eq!(
        first.data,
        json!({"schema_version":1,"sections":{"caps":null,"modes":null,"indexing":null}})
    );

    publish_caps(&app, 7);
    let caps = next(&mut body).await;
    assert_eq!(caps.event, "change");
    assert!(caps.id.ends_with(":1"));
    assert_eq!(caps.data["schema_version"], 1);
    assert_eq!(caps.data["section"], "caps");
    assert_eq!(caps.data["value"]["caps_version"], 7);

    publish_caps(&app, 7);
    assert!(tokio::time::timeout(Duration::from_millis(30), body.data())
        .await
        .is_err());

    app.runtime.client_state.invalidate(Section::Caps);
    let invalidated = next(&mut body).await;
    assert!(invalidated.id.ends_with(":2"));
    assert_eq!(
        invalidated.data,
        json!({"schema_version":1,"section":"caps","value":null})
    );
}

#[tokio::test]
async fn caps_load_failure_is_distinct_from_pending_on_live_stream_and_reconnect() {
    let (app, _dir) = app(Some(AUTH)).await;
    let mut live = subscribe(&app, None).await;
    assert!(next(&mut live).await.data["sections"]["caps"].is_null());

    app.runtime
        .client_state
        .publish_caps_unavailable_if_absent();
    let failure = next(&mut live).await;
    assert_eq!(failure.event, "change");
    assert_eq!(failure.data["section"], "caps");
    let mut reconnect = subscribe(&app, None).await;
    assert_eq!(
        next(&mut reconnect).await.data["sections"]["caps"],
        json!({"status":"unavailable","last_error":"Model capabilities could not be loaded."})
    );
}

#[tokio::test]
async fn resume_replays_retained_changes_once_then_follows_pushes() {
    let (app, _dir) = app(Some(AUTH)).await;
    publish_caps(&app, 5);
    let saved = next(&mut subscribe(&app, None).await).await;
    assert_eq!(saved.event, "snapshot");
    assert_eq!(saved.data["sections"]["caps"]["caps_version"], 5);
    app.runtime
        .client_state
        .publish(SectionUpdate::Modes(ModesMetadata::from_modes([])));
    let hub = &app.runtime.client_state;
    assert!(hub.project_indexing(
        hub.workspace_generation(),
        IndexingState::TurnedOff,
        0,
        Some(IndexingMetadata::default()),
    ));

    let mut resumed = subscribe(&app, Some(&saved.id)).await;
    let modes = next(&mut resumed).await;
    assert_eq!(modes.event, "change");
    assert!(modes.id.ends_with(":2"));
    assert_eq!(
        modes.data,
        json!({"schema_version":1,"section":"modes","value":{"modes":[]}})
    );
    let indexing = next(&mut resumed).await;
    assert_eq!(indexing.event, "change");
    assert!(indexing.id.ends_with(":3"));
    assert_eq!(indexing.data["section"], "indexing");
    assert_eq!(indexing.data["value"]["state"], "turned_off");

    let mut live = subscribe(&app, Some(&indexing.id)).await;
    publish_caps(&app, 6);
    let live_a = next(&mut live).await;
    let live_b = next(&mut resumed).await;
    assert_eq!(live_a.event, "change");
    assert!(live_a.id.ends_with(":4"));
    assert_eq!(live_a.id, live_b.id);
    assert_eq!(live_a.data, live_b.data);
    assert_eq!(live_a.data["value"]["caps_version"], 6);
}

#[tokio::test]
async fn stale_reconnect_and_slow_live_stream_both_reset_to_latest_snapshot() {
    let (app, _dir) = app(Some(AUTH)).await;
    let mut slow = subscribe(&app, None).await;
    let first = next(&mut slow).await;
    for rev in 1..=70 {
        publish_caps(&app, rev);
    }
    let mut resumed = subscribe(&app, Some(&first.id)).await;
    let recovery = next(&mut resumed).await;
    let slow_recovery = next(&mut slow).await;
    assert_eq!(recovery.event, "snapshot");
    assert_eq!(slow_recovery.event, "snapshot");
    assert_eq!(recovery.id, slow_recovery.id);
    assert!(recovery.id.ends_with(":70"));
    assert_eq!(recovery.data, slow_recovery.data);
    assert_eq!(recovery.data["sections"]["caps"]["caps_version"], 70);

    publish_caps(&app, 71);
    let change = next(&mut slow).await;
    assert_eq!(change.event, "change");
    assert!(change.id.ends_with(":71"));
    assert_eq!(change.data["value"]["caps_version"], 71);
}

#[tokio::test]
async fn cursor_cannot_select_another_worker_or_a_future_version() {
    let (old, _old_dir) = app(Some(AUTH)).await;
    let (current, _current_dir) = app(Some(AUTH)).await;
    publish_caps(&old, 42);
    let old = next(&mut subscribe(&old, None).await).await;
    publish_caps(&current, 9);
    publish_caps(&current, 10);
    let local = next(&mut subscribe(&current, None).await).await;
    let future = format!("{}:3", local.id.split_once(':').unwrap().0);

    for cursor in [&*old.id, &*future, "unusable-cursor"] {
        let mut body = subscribe(&current, Some(cursor)).await;
        let fenced = next(&mut body).await;
        assert_eq!(fenced.event, "snapshot");
        assert_eq!(fenced.id, local.id);
        assert_eq!(fenced.data["sections"]["caps"]["caps_version"], 10);
    }
}

#[tokio::test]
async fn daemon_token_guards_managed_streams_and_standalone_streams_are_open() {
    let (managed, _dir) = app(Some(AUTH)).await;
    publish_caps(&managed, 4);
    let managed_cursor = next(&mut subscribe(&managed, None).await).await.id;
    for token in [None, Some("other-token")] {
        let response = request(&managed, token, "127.0.0.1:9000", Some(&managed_cursor)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let denied = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&denied).unwrap()["code"],
            "unauthorized"
        );
    }

    let (local, _dir) = app(None).await;
    for peer in ["192.0.2.1:9000", "127.0.0.1:9000"] {
        let response = request(&local, None, peer, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{peer}");
        assert_eq!(next(&mut response.into_body()).await.event, "snapshot");
    }
}

#[tokio::test]
async fn worker_shutdown_ends_idle_streams_and_refuses_new_subscribers() {
    let (app, _dir) = app(Some(AUTH)).await;
    let mut body = subscribe(&app, None).await;
    assert_eq!(next(&mut body).await.event, "snapshot");
    assert!(tokio::time::timeout(Duration::from_millis(30), body.data())
        .await
        .is_err());
    app.runtime.client_state.close();
    assert!(tokio::time::timeout(Duration::from_secs(2), body.data())
        .await
        .unwrap()
        .is_none());
    let response = request(&app, Some(AUTH), "127.0.0.1:9000", None).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn authorized_snapshots_contain_only_allowlisted_projection_data() {
    let (app, _dir) = app(Some(AUTH)).await;
    let mut caps = CodeAssistantCaps {
        customization: "excluded-caps-customization".into(),
        ..Default::default()
    };
    caps.defaults.chat_default_model = "test/model".into();
    let mut model = ChatModelRecord {
        supports_tools: true,
        ..Default::default()
    };
    model.base.name = "model".into();
    model.base.endpoint = "excluded-model-endpoint".into();
    model.base.auth_token = "excluded-model-token".into();
    model.base.api_key = "excluded-model-key".into();
    model
        .base
        .extra_headers
        .insert("excluded-header".into(), "excluded-header-value".into());
    model.scratchpad_patch = json!({"secret":"excluded-model-internal"});
    caps.chat_models
        .insert("test/model".into(), Arc::new(model));

    let public_mode: ModeConfig = serde_json::from_value(json!({
        "schema_version":1,"id":"agent","title":"Agent","tools":["excluded-tool"],
        "prompt":"excluded-mode-prompt","plan_template":"excluded-mode-template"
    }))
    .unwrap();
    let private_mode: ModeConfig = serde_json::from_value(json!({
        "schema_version":1,"id":"excluded-specific-mode","specific":true
    }))
    .unwrap();
    let status = CodeGraphStatus {
        counts: refact_codegraph::Counts {
            files: 5,
            ..Default::default()
        },
        queued: 2,
        cross_file_edges: 0,
        cross_file_ready: false,
        throughput_files_per_min: 1.0,
        eta_seconds: None,
        state: "indexing".into(),
        error: "excluded-index-diagnostic".into(),
        parse_failures: 1,
        parse_failure_paths: vec!["excluded-private-file".into()],
        parse_failure_note: "excluded-index-note".into(),
    };

    let hub = &app.runtime.client_state;
    hub.publish(SectionUpdate::Caps(CapsMetadata::from_caps(&caps)));
    hub.publish(SectionUpdate::Modes(ModesMetadata::from_modes([
        &public_mode,
        &private_mode,
    ])));
    assert!(hub.project_indexing(
        hub.workspace_generation(),
        IndexingState::Indexing,
        status.queued,
        Some(IndexingMetadata::from_producer(
            IndexingState::Indexing,
            status.queued,
            status.throughput_files_per_min,
            None,
            None,
            Some(status.parse_failures),
        )),
    ));

    let snapshot = next(&mut subscribe(&app, None).await).await;
    let sections = &snapshot.data["sections"];
    assert_eq!(sections["caps"]["chat_default_model"], "test/model");
    assert_eq!(
        sections["caps"]["chat_models"]["test/model"]["supports_tools"],
        true
    );
    let modes = sections["modes"]["modes"].as_array().unwrap();
    assert_eq!(modes.len(), 1);
    assert_eq!(modes[0]["id"], "agent");
    assert_eq!(modes[0]["tools_count"], 1);
    let indexing = &sections["indexing"];
    assert_eq!(indexing["queued"], 2);
    assert_eq!(indexing["counts"], Value::Null);
    assert_eq!(indexing["cross_file_edges"], Value::Null);
    assert_eq!(indexing["parse_failures"], 1);
    assert!(!snapshot.data.to_string().contains("excluded-"));

    let mut resumed = subscribe(&app, Some(&snapshot.id)).await;
    assert!(hub.project_indexing(
        hub.workspace_generation(),
        IndexingState::Indexing,
        status.queued,
        Some(IndexingMetadata::from_codegraph(&status)),
    ));
    let measured = next(&mut resumed).await;
    assert_eq!(measured.data["value"]["counts"]["files"], 5);
    assert_eq!(measured.data["value"]["cross_file_edges"], 0);
}

#[tokio::test]
async fn workspace_boundary_uses_latest_seed_and_rejects_old_indexing_publications() {
    let (app, _dir) = app(Some(AUTH)).await;
    let hub = &app.runtime.client_state;
    let old = hub.workspace_generation();
    assert!(hub.project_indexing(
        old,
        IndexingState::Indexing,
        4,
        Some(IndexingMetadata::from_producer(
            IndexingState::Indexing,
            4,
            1.0,
            Some(240),
            None,
            Some(23)
        )),
    ));
    let mut body = subscribe(&app, None).await;
    let initial = next(&mut body).await;
    assert_eq!(initial.data["sections"]["indexing"]["parse_failures"], 23);
    assert!(hub.project_indexing(old, IndexingState::Indexing, 3, None));
    publish_caps(&app, 9);
    hub.reset_workspace();
    let failed = || IndexingMetadata::workspace_seed(IndexingState::Error, 0);
    assert!(!hub.project_indexing(old, IndexingState::Error, 0, Some(failed())));
    let boundary = next(&mut body).await;
    assert_eq!(boundary.event, "snapshot");
    assert!(boundary.id.ends_with(":0"));
    assert_ne!(
        initial.id.split_once(':').unwrap().0,
        boundary.id.split_once(':').unwrap().0
    );
    let sections = &boundary.data["sections"];
    assert!(sections["caps"].is_null());
    assert_eq!(sections["indexing"]["state"], "indexing");
    assert_eq!(sections["indexing"]["queued"], 3);
    assert!(sections["indexing"]["parse_failures"].is_null());
    assert!(sections["indexing"]["eta_seconds"].is_null());

    // A stale result must poison neither the current section nor the next boundary's seed.
    let replayed = next(&mut subscribe(&app, Some(&initial.id)).await).await;
    assert_eq!(replayed.id, boundary.id);
    assert_eq!(replayed.data, boundary.data);
    hub.reset_workspace();
    assert_eq!(next(&mut body).await.data, boundary.data);
    let current = hub.workspace_generation();
    assert!(hub.project_indexing(current, IndexingState::Error, 0, Some(failed())));
    assert_eq!(next(&mut body).await.data["value"]["state"], "error");
}
