use crate::buddy::slot::BuddySlotExt;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use refact_runtime_api::event_bus::{ErrorCode, Topic};
use serde_json::Value;
use tower::ServiceExt;

use super::*;
use crate::buddy::outcome_runtime::WorkflowTerminal;
use crate::event_bus::buddy::common::test_support::Probe;

const QUIET: Duration = Duration::from_millis(600);
const SETTLE: Duration = Duration::from_secs(5);
const REPORT_SECRET: &str = "SENTINEL-REPORT-BODY-7f3a";
const LINK_SECRET: &str = "SENTINEL-STEERING-NOTE-91c2";

struct Fixture {
    gcx: Arc<GlobalContext>,
    runtime: OutcomeRuntime,
    _dir: tempfile::TempDir,
}

async fn fixture(token: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(dir.path()).unwrap();
    let root = base.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        base.join("cache"),
        base.join("config"),
    )
    .await;
    if token {
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token =
            Some("worker-test-token".into());
    }
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    let (tx, _) = tokio::sync::broadcast::channel(16);
    let mut service = crate::buddy::actor::BuddyService::new(
        root,
        crate::buddy::state::default_buddy_state(),
        crate::buddy::settings::BuddySettings::default(),
        vec![],
        crate::buddy::runtime_queue::RuntimeQueue::new(),
        tx,
        None,
    );
    service.enable_operator_from_settings();
    let runtime = service.outcome_runtime.clone().unwrap();
    *gcx.buddy.service().lock().await = Some(service);
    Fixture {
        gcx,
        runtime,
        _dir: dir,
    }
}

async fn publish(runtime: &OutcomeRuntime, terminal: WorkflowTerminal) -> String {
    let start = runtime.start_workflow("code_review", chrono::Utc::now().to_rfc3339());
    runtime
        .publish_report(
            start,
            "Review finished".into(),
            format!("Full report {REPORT_SECRET}"),
            vec![],
            terminal,
        )
        .await
        .unwrap()
        .value
        .id
}

async fn latest(probe: &mut Probe, topic: Topic) -> Value {
    let mut value = loop {
        let frame = tokio::time::timeout(SETTLE, probe.next_data())
            .await
            .expect("a frame");
        if frame.topic == topic {
            break frame.payload;
        }
    };
    while let Some(frame) = probe.next_data_within(QUIET).await {
        if frame.topic == topic {
            value = frame.payload;
        }
    }
    value
}

async fn next_snapshot(probe: &mut Probe) -> Value {
    loop {
        let frame = tokio::time::timeout(SETTLE, probe.next_data())
            .await
            .expect("a frame");
        if frame.payload.get("revision").is_some() {
            return frame.payload;
        }
    }
}

async fn quiet(probe: &mut Probe, topic: Topic) -> Option<Value> {
    while let Some(frame) = probe.next_data_within(QUIET).await {
        if frame.topic == topic {
            return Some(frame.payload);
        }
    }
    None
}

fn assert_same_shape(fixture: &Value, live: &Value, path: &str) {
    match (fixture, live) {
        (Value::Object(fixture), Value::Object(live)) => {
            let mut expected: Vec<_> = fixture.keys().collect();
            let mut actual: Vec<_> = live.keys().collect();
            expected.sort();
            actual.sort();
            assert_eq!(expected, actual, "keys at {path}");
            for (key, value) in fixture {
                assert_same_shape(value, &live[key.as_str()], &format!("{path}.{key}"));
            }
        }
        (Value::Array(fixture), Value::Array(live)) => {
            if let (Some(fixture), Some(live)) = (fixture.first(), live.first()) {
                assert_same_shape(fixture, live, &format!("{path}[0]"));
            }
        }
        (fixture, live) => assert_eq!(
            std::mem::discriminant(fixture),
            std::mem::discriminant(live),
            "type at {path}"
        ),
    }
}

fn panel_ids(payload: &Value, panel: &str) -> Vec<String> {
    payload["home"][panel]["data"]
        .as_array()
        .unwrap_or_else(|| panic!("no {panel} panel in {payload}"))
        .iter()
        .map(|entry| entry["value"]["id"].as_str().unwrap().to_string())
        .collect()
}

async fn subscribed(gcx: &Arc<GlobalContext>, topics: &[Topic]) -> Probe {
    let mut probe = Probe::open(gcx, "operator-probe").await;
    probe.subscribe(gcx, topics).await.unwrap();
    probe
}

#[tokio::test]
async fn operator_snapshot_carries_status_home_panels_and_change_state() {
    let f = fixture(false).await;
    let work_id = publish(&f.runtime, WorkflowTerminal::Completed).await;
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let payload = latest(&mut probe, Topic::BuddyOperator).await;
    assert_same_shape(
        &serde_json::from_str(include_str!("../fixtures/buddy.operator.json")).unwrap(),
        &payload,
        "$",
    );
    let object = payload.as_object().unwrap();
    let mut keys: Vec<_> = object.keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "change_seq",
            "changes_floor",
            "home",
            "home_failed",
            "recent_changes",
            "revision",
            "schema_version",
            "status"
        ]
    );
    assert_eq!(payload["schema_version"], 1);
    let status = &payload["status"];
    assert_eq!(status["schema_version"], 1);
    assert_eq!(status["mode"], "enabled");
    assert_eq!(status["project"], serde_json::json!(f.runtime.project()));
    assert_eq!(status["worker"], serde_json::json!(f.runtime.worker()));
    assert!(status.get("unavailable_reason").is_none());
    assert_eq!(payload["home_failed"], false);
    for panel in ["needs_you", "delivered"] {
        let envelope = &payload["home"][panel];
        assert_eq!(envelope["schema_version"], 1);
        assert_eq!(envelope["project"], serde_json::json!(f.runtime.project()));
        assert!(envelope["data"].is_array());
    }
    let mut all = panel_ids(&payload, "needs_you");
    all.extend(panel_ids(&payload, "delivered"));
    assert!(all.contains(&work_id));
    let expected_delivered = f
        .runtime
        .search_work_with_attention(
            None,
            HOME_DELIVERED_SCAN,
            Some("delivered".into()),
            None,
            Some("all".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        payload["home"]["delivered"]["data"],
        serde_json::to_value(&expected_delivered.entries).unwrap()
    );
    let high_water = *f.runtime.subscribe_changes().borrow();
    assert!(high_water > 0);
    assert_eq!(payload["change_seq"], high_water);
    assert_eq!(payload["changes_floor"], high_water);
    assert_eq!(payload["recent_changes"], serde_json::json!([]));
    assert!(!payload.to_string().contains(REPORT_SECRET));
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn store_write_publishes_once_with_attributed_change_and_reads_publish_nothing() {
    // Other stores opening or closing can wake a home refresh during this single write.
    if refact_lsp::test_mode::run_in_isolated_process().await {
        return;
    }
    let f = fixture(false).await;
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let initial = latest(&mut probe, Topic::BuddyOperator).await;
    let revision = initial["revision"].as_u64().unwrap();
    let floor = initial["change_seq"].as_u64().unwrap();

    let work_id = publish(&f.runtime, WorkflowTerminal::Completed).await;
    let changed = latest(&mut probe, Topic::BuddyOperator).await;
    assert_eq!(changed["revision"].as_u64().unwrap(), revision + 1);
    let high_water = *f.runtime.subscribe_changes().borrow();
    assert_eq!(changed["change_seq"], high_water);
    assert_eq!(changed["changes_floor"], floor);
    assert!(panel_ids(&changed, "delivered").contains(&work_id));
    let recent = changed["recent_changes"].as_array().unwrap();
    assert!(recent
        .iter()
        .any(|entry| entry["work_id"] == work_id.as_str()
            && entry["change_seq"].as_u64().unwrap() > floor));
    assert!(recent
        .iter()
        .all(|entry| entry["change_seq"].as_u64().unwrap() <= high_water));

    let before = *f.runtime.subscribe_changes().borrow();
    f.runtime.get_work_item(work_id.clone()).await.unwrap();
    f.runtime.get_read_state(work_id.clone()).await.unwrap();
    f.runtime.desk_actions(work_id.clone()).await.unwrap();
    f.runtime
        .search_work_with_attention(None, 50, None, None, None)
        .await
        .unwrap();
    f.runtime
        .with_store(|store| store.change_high_water())
        .await
        .unwrap();
    assert_eq!(*f.runtime.subscribe_changes().borrow(), before);
    assert!(quiet(&mut probe, Topic::BuddyOperator).await.is_none());
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn read_mark_is_attributed_to_its_work_item() {
    let f = fixture(false).await;
    let work_id = publish(&f.runtime, WorkflowTerminal::Completed).await;
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let initial = latest(&mut probe, Topic::BuddyOperator).await;
    let item = f
        .runtime
        .get_work_item(work_id.clone())
        .await
        .unwrap()
        .unwrap();
    f.runtime
        .mark_work_read(
            work_id.clone(),
            item.value.current_artifact_id.clone().unwrap(),
            item.value.current_artifact_revision.unwrap(),
        )
        .await
        .unwrap();
    let changed = latest(&mut probe, Topic::BuddyOperator).await;
    assert!(changed["change_seq"].as_u64() > initial["change_seq"].as_u64());
    assert_eq!(
        changed["recent_changes"],
        serde_json::json!([{"work_id": work_id, "change_seq": changed["change_seq"]}])
    );
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn second_subscriber_gets_the_cached_snapshot_without_a_recompute() {
    let f = fixture(false).await;
    super::start(&f.gcx);
    let mut first = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let snapshot = latest(&mut first, Topic::BuddyOperator).await;
    let mut second = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let cached = latest(&mut second, Topic::BuddyOperator).await;
    assert_eq!(cached, snapshot);
    assert!(quiet(&mut first, Topic::BuddyOperator).await.is_none());
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn foreign_project_scope_is_refused() {
    let f = fixture(true).await;
    super::start(&f.gcx);
    let mut probe = Probe::open(&f.gcx, "foreign-probe").await;
    for topic in [
        Topic::BuddyOperator,
        Topic::BuddySupervision,
        Topic::BuddyEditorial,
    ] {
        assert_eq!(
            probe.subscribe_scoped(&f.gcx, &[topic], "foreign").await,
            Err(ErrorCode::Unauthorized)
        );
    }
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn snooze_expiry_republishes_home_from_a_one_shot_deadline() {
    let f = fixture(false).await;
    let work_id = publish(
        &f.runtime,
        WorkflowTerminal::Blocked {
            failure_class: None,
        },
    )
    .await;
    let item = f
        .runtime
        .get_work_item(work_id.clone())
        .await
        .unwrap()
        .unwrap();
    f.runtime
        .snooze_work(
            work_id.clone(),
            item.value.current_artifact_id.clone().unwrap(),
            item.value.current_artifact_revision.unwrap(),
            Some(60),
        )
        .await
        .unwrap();
    let until = (chrono::Utc::now() + chrono::Duration::milliseconds(1500)).to_rfc3339();
    let id = work_id.clone();
    f.runtime
        .with_store(move |store| store.rewrite_snooze_until(&id, &until))
        .await
        .unwrap();
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let snoozed = next_snapshot(&mut probe).await;
    assert!(!panel_ids(&snoozed, "needs_you").contains(&work_id));
    let woke = next_snapshot(&mut probe).await;
    assert_eq!(
        woke["revision"].as_u64().unwrap(),
        snoozed["revision"].as_u64().unwrap() + 1
    );
    assert!(panel_ids(&woke, "needs_you").contains(&work_id));
    assert_eq!(woke["change_seq"], snoozed["change_seq"]);
    assert!(quiet(&mut probe, Topic::BuddyOperator).await.is_none());
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn runtime_shutdown_republishes_unavailable_status() {
    let f = fixture(false).await;
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyOperator]).await;
    let enabled = latest(&mut probe, Topic::BuddyOperator).await;
    assert_eq!(enabled["status"]["mode"], "enabled");
    f.gcx
        .buddy
        .service()
        .lock()
        .await
        .as_mut()
        .unwrap()
        .outcome_runtime = None;
    f.runtime.shutdown().await;
    let unavailable = latest(&mut probe, Topic::BuddyOperator).await;
    assert_eq!(unavailable["status"]["mode"], "unavailable");
    assert_eq!(unavailable["home"], Value::Null);
    assert_eq!(unavailable["change_seq"], 0);
}

#[tokio::test]
async fn unauthenticated_transport_publishes_no_owner_mandates_or_metrics() {
    let f = fixture(false).await;
    let project = f.runtime.project();
    f.runtime
        .with_store(move |store| {
            store.put_document(
                crate::buddy::supervision::LINKS,
                "m-1",
                &serde_json::json!({"schema_version": 1, "project": project, "note": LINK_SECRET}),
                None,
            )
        })
        .await
        .unwrap();
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddySupervision, Topic::BuddyEditorial]).await;
    let supervision = latest(&mut probe, Topic::BuddySupervision).await;
    assert_eq!(supervision["privileged"], false);
    assert_eq!(supervision["context"]["schema_version"], 1);
    assert_eq!(supervision["context"]["authenticated_owner"], Value::Null);
    assert_eq!(
        supervision["context"]["project"],
        serde_json::json!(f.runtime.project())
    );
    assert_eq!(supervision["mandates"], serde_json::json!([]));
    assert_eq!(supervision["truncated"], false);
    assert!(!supervision.to_string().contains(LINK_SECRET));
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyEditorial]).await;
    let editorial = latest(&mut probe, Topic::BuddyEditorial).await;
    assert_eq!(editorial["privileged"], false);
    assert_eq!(editorial["metrics"], Value::Null);
    for payload in [&supervision, &editorial] {
        let text = payload.to_string();
        for sentinel in [LINK_SECRET, "authenticated-user", "operator-http-v1", "m-1"] {
            assert!(!text.contains(sentinel), "{sentinel} leaked into {text}");
        }
    }
    f.runtime.shutdown().await;
}

#[tokio::test]
async fn authenticated_transport_publishes_owner_bounded_mandates_and_metrics() {
    let f = fixture(true).await;
    let project = f.runtime.project();
    f.runtime
        .with_store(move |store| {
            for n in 0..=MANDATES_CAP {
                store.put_document(
                    crate::buddy::supervision::LINKS,
                    &format!("m-{n}"),
                    &serde_json::json!({"schema_version": 1, "project": project, "note": LINK_SECRET}),
                    None,
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    super::start(&f.gcx);
    let mut probe = subscribed(&f.gcx, &[Topic::BuddySupervision]).await;
    let supervision = latest(&mut probe, Topic::BuddySupervision).await;
    assert_same_shape(
        &serde_json::from_str(include_str!("../fixtures/buddy.supervision.json")).unwrap(),
        &supervision,
        "$",
    );
    assert_eq!(supervision["privileged"], true);
    assert_eq!(
        supervision["context"]["authenticated_owner"],
        serde_json::json!({
            "source_kind": "external",
            "source_id": "authenticated-user",
            "source_version": "operator-http-v1"
        })
    );
    let mandates = supervision["mandates"].as_array().unwrap();
    assert_eq!(mandates.len(), MANDATES_CAP);
    assert_eq!(supervision["truncated"], true);
    assert_eq!(mandates[0]["mandate_id"], format!("m-{MANDATES_CAP}"));
    assert!(mandates.iter().all(|entry| entry["status"].is_null()));
    assert!(!supervision.to_string().contains(LINK_SECRET));
    let mut probe = subscribed(&f.gcx, &[Topic::BuddyEditorial]).await;
    let editorial = latest(&mut probe, Topic::BuddyEditorial).await;
    assert_same_shape(
        &serde_json::from_str(include_str!("../fixtures/buddy.editorial.json")).unwrap(),
        &editorial,
        "$",
    );
    assert_eq!(editorial["privileged"], true);
    assert_eq!(
        editorial["metrics"],
        serde_json::json!({"generated":0,"eligible":0,"selected":0,"delivered":0,"skipped":0})
    );
    f.runtime.shutdown().await;
}

#[test]
fn journal_keeps_latest_change_per_work_and_moves_the_floor_on_overflow() {
    let mut journal = Journal::default();
    journal.absorb(
        5,
        vec![
            (Some("a".into()), 2),
            (Some("a".into()), 4),
            (None, 3),
            (Some("b".into()), 5),
            (Some("late".into()), 9),
        ],
    );
    assert_eq!(journal.floor, 0);
    assert_eq!(journal.high_water, 5);
    let recent: Vec<_> = journal
        .recent
        .iter()
        .map(|entry| (entry.work_id.clone(), entry.change_seq))
        .collect();
    assert_eq!(
        recent,
        [(None, 3), (Some("a".into()), 4), (Some("b".into()), 5)]
    );
    journal.absorb(4, vec![(Some("c".into()), 4)]);
    assert_eq!(journal.high_water, 5);
    let many = (6..=6 + RECENT_CHANGES_CAP as u64)
        .map(|seq| (Some(format!("w{seq}")), seq))
        .collect();
    journal.absorb(6 + RECENT_CHANGES_CAP as u64, many);
    assert_eq!(journal.floor, 6 + RECENT_CHANGES_CAP as u64);
    assert!(journal.recent.is_empty());
    for seq in 100..100 + RECENT_CHANGES_CAP as u64 + 3 {
        journal.absorb(seq, vec![(Some(format!("x{seq}")), seq)]);
    }
    assert_eq!(journal.recent.len(), RECENT_CHANGES_CAP);
    assert_eq!(journal.floor, 102);
}

#[test]
fn a_missing_evicted_hint_forces_full_invalidation() {
    let mut journal = Journal::default();
    let high_water = RECENT_CHANGES_CAP as u64 + 1;
    journal.absorb(
        high_water,
        (2..=high_water)
            .map(|seq| (Some(format!("w{seq}")), seq))
            .collect(),
    );
    assert_eq!(journal.floor, high_water);
    assert!(journal.recent.is_empty());
}

#[tokio::test]
async fn retired_operator_supervision_and_editorial_reads_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let app = AppState::from_gcx(gcx).await;
    let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
    for uri in [
        "/buddy/operator/status",
        "/buddy/supervision/context",
        "/buddy/supervision/mandates/m-1",
        "/buddy/supervision/mandates/m-1/status",
        "/buddy/editorial/metrics",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "GET {uri} must be retired, got {}",
            response.status()
        );
    }
    for (method, uri) in [
        ("GET", "/buddy/work"),
        ("GET", "/buddy/work/missing"),
        ("GET", "/buddy/work/missing/read"),
        ("GET", "/buddy/work/missing/snooze"),
        ("GET", "/buddy/operator/diagnostics"),
        ("POST", "/buddy/operator/reopen"),
        ("POST", "/buddy/supervision/mandates"),
        ("POST", "/buddy/editorial/claim"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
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
