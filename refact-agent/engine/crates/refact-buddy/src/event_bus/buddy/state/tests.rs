use crate::buddy::slot::BuddySlotExt;
use std::path::Path;
use std::time::Duration;

use refact_runtime_api::event_bus::{Cursor, DataEnvelope, DataType, ErrorCode};
use serde_json::{json, Value};

use super::super::common::test_support::Probe;
use super::*;
use crate::buddy::actor::BuddyService;
use crate::buddy::types::BuddyPage;

fn wire_fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/buddy.state.json")).unwrap()
}

async fn context(root: &Path) -> Arc<GlobalContext> {
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        root.join("cache"),
        root.join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
    gcx
}

async fn service(gcx: &Arc<GlobalContext>, root: &Path, storage: bool) {
    let mut service = BuddyService::new(
        root.to_path_buf(),
        crate::buddy::state::default_buddy_state(),
        BuddySettings::default(),
        Vec::new(),
        Default::default(),
        gcx.buddy_events_tx.as_ref().unwrap().clone(),
        None,
    );
    service.operator_features.storage = storage;
    *gcx.buddy.service().lock().await = Some(service);
}

async fn get(probe: &mut Probe, kind: DataType) -> DataEnvelope {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = probe.next_data().await;
            if frame.data_type == kind {
                return frame;
            }
        }
    })
    .await
    .expect("buddy data frame")
}

async fn subscribe(gcx: &Arc<GlobalContext>) -> Probe {
    let mut probe = Probe::open(gcx, "buddy-state-test").await;
    probe.subscribe(gcx, &[Topic::BuddyState]).await.unwrap();
    probe
}

#[tokio::test]
async fn editorial_text_never_enters_snapshot_delta_resume_or_gap_recovery() {
    const PRIVATE: &str = "SYNTHETIC_PRIVATE_EDITORIAL_TEXT";
    let dir = tempfile::tempdir().unwrap();
    let gcx = context(dir.path()).await;
    service(&gcx, dir.path(), false).await;
    start(&gcx);
    let mut direct = subscribe(&gcx).await;
    let before = get(&mut direct, DataType::Snapshot).await;
    let cursor = Cursor {
        epoch: before.epoch,
        seq: before.seq,
    };
    let speech: BuddySpeechItem = serde_json::from_value(json!({
        "editorial_delivery_required": true,
        "id": "fixture-speech", "scope": "global", "created_at": Utc::now().to_rfc3339(),
        "text": PRIVATE, "mood": PRIVATE, "dedupe_key": PRIVATE, "speech_intent": PRIVATE,
        "controls": [{"id":"fixture-control", "label":PRIVATE, "action": "noop", "action_param":PRIVATE}]
    })).unwrap();
    let tx = gcx.buddy_events_tx.as_ref().unwrap();
    {
        let mut buddy = gcx.buddy.service().lock().await;
        let svc = buddy.as_mut().unwrap();
        svc.active_speech = Some(speech.clone());
        svc.state.speech_decisions.push(SpeechDecisionRecord {
            at: Utc::now(),
            intent: Some("insight".into()),
            allowed: true,
            reason: "allowed".into(),
            preview: PRIVATE.into(),
            source: PRIVATE.into(),
        });
        tx.send(BuddyEvent::SpeechUpdated {
            speech: speech.clone(),
        })
        .unwrap();
    }
    let delta = get(&mut direct, DataType::Delta).await;
    let assert_safe = |frame: &DataEnvelope| assert!(!frame.payload.to_string().contains(PRIVATE));
    assert_safe(&delta);
    let speech_event = &delta.payload["event"];
    assert_eq!(speech_event["event_type"], "SpeechUpdated");
    assert_eq!(speech_event["speech"]["id"], "fixture-speech");
    assert_eq!(speech_event["speech"]["editorial_delivery_required"], true);
    assert_eq!(speech_event["speech"]["text"], "");
    assert_eq!(speech_event["speech"]["controls"], json!([]));

    let mut resumed = Probe::open(&gcx, "fixture-resumed").await;
    resumed
        .resume(&gcx, Topic::BuddyState, cursor.clone())
        .unwrap();
    assert_eq!(
        get(&mut resumed, DataType::Delta).await.payload,
        delta.payload
    );
    let mut late = subscribe(&gcx).await;
    let snapshot = get(&mut late, DataType::Snapshot).await;
    assert_safe(&snapshot);
    assert_eq!(
        snapshot.payload["snapshot"]["active_speech"],
        speech_event["speech"]
    );
    assert_eq!(snapshot.payload["speech_decisions"][0]["allowed"], true);

    gcx.workspace_changed_tx.as_ref().unwrap().send(()).unwrap();
    let after = get(&mut direct, DataType::Snapshot).await;
    assert_ne!(after.epoch, cursor.epoch);
    let mut gap = Probe::open(&gcx, "fixture-gap").await;
    gap.resume(&gcx, Topic::BuddyState, cursor).unwrap();
    assert_safe(&get(&mut gap, DataType::Gap).await);
    assert_eq!(
        get(&mut gap, DataType::Snapshot).await.payload,
        after.payload
    );
    assert_safe(&after);

    let mut ordinary = speech;
    ordinary.id = "ordinary-speech".into();
    ordinary.editorial_delivery_required = false;
    ordinary.text = "Plain Buddy speech".into();
    ordinary.mood = "happy".into();
    ordinary.dedupe_key = None;
    ordinary.speech_intent = None;
    ordinary.controls.clear();
    gcx.buddy
        .service()
        .lock()
        .await
        .as_mut()
        .unwrap()
        .active_speech = Some(ordinary.clone());
    tx.send(BuddyEvent::SpeechUpdated {
        speech: ordinary,
    })
    .unwrap();
    let ordinary = get(&mut direct, DataType::Delta).await;
    assert_eq!(
        ordinary.payload["event"]["speech"]["text"],
        "Plain Buddy speech"
    );
}

#[tokio::test]
async fn cached_snapshot_batch_and_draft_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let gcx = context(dir.path()).await;
    service(&gcx, dir.path(), false).await;
    start(&gcx);
    let mut probe = subscribe(&gcx).await;
    let first = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(first.payload["enabled"], true);
    assert_eq!(first.payload["service"], "ready");
    assert_eq!(first.payload["schema_version"], 1);
    assert_eq!(first.payload["revision"], 1);
    let fixture = wire_fixture();
    let mut snapshot = first.payload.clone();
    let state = &mut snapshot["snapshot"]["state"];
    let expected = &fixture["snapshot"]["snapshot"]["state"];
    assert!(state["identity"]["name"]
        .as_str()
        .is_some_and(|name| !name.is_empty()));
    assert!(state["identity"]["palette_index"].is_u64());
    assert_eq!(
        state["personality"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        expected["personality"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    state["identity"]["name"] = expected["identity"]["name"].clone();
    state["identity"]["palette_index"] = expected["identity"]["palette_index"].clone();
    state["personality"] = expected["personality"].clone();
    state["semantic"]["headline"] = expected["semantic"]["headline"].clone();
    for (section, field) in [
        ("identity", "created_at"),
        ("semantic", "last_active"),
        ("onboarding", "first_launch_at"),
    ] {
        state[section][field] = json!("2026-01-01T00:00:00+00:00");
    }
    // Production joins the storage paths with the platform's separator; the wire fixture spells
    // the same fields for a `/fixture` root.
    let buddy_dir = dir.path().join(".refact").join("buddy");
    let wire_storage = &fixture["snapshot"]["snapshot"]["storage"];
    let storage = std::mem::replace(&mut snapshot["snapshot"]["storage"], wire_storage.clone());
    assert_eq!(
        storage,
        json!({
            "project_root": dir.path().to_string_lossy(),
            "buddy_dir": buddy_dir.to_string_lossy(),
            "settings_path": buddy_dir.join("settings.json").to_string_lossy(),
        })
    );
    assert_eq!(
        storage
            .as_object()
            .unwrap()
            .keys()
            .collect::<std::collections::BTreeSet<_>>(),
        wire_storage
            .as_object()
            .unwrap()
            .keys()
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert_eq!(snapshot, fixture["snapshot"]);
    let tx = gcx.buddy_events_tx.as_ref().unwrap();
    let draft = gcx
        .buddy
        .service()
        .lock()
        .await
        .as_mut()
        .unwrap()
        .create_draft(
            DraftKind::Skill,
            "A sample draft".into(),
            "DRAFT_BODY_SENTINEL".into(),
            "EXPLANATION_SENTINEL".into(),
        )
        .unwrap();
    tx.send(BuddyEvent::NavigationRequest {
        page: BuddyPage::Buddy,
    })
    .unwrap();
    let delta = get(&mut probe, DataType::Delta).await;
    assert_eq!(
        delta.payload,
        json!({ "schema_version": 1, "revision": 2, "event": {
        "event_type": "Batch", "events": [
            { "event_type": "DraftCreated", "draft": {
                "id": draft.id, "title": "A sample draft", "kind": "skill",
                "created_at": draft.created_at, "expires_at": draft.expires_at,
            } },
            { "event_type": "NavigationRequest", "page": { "type": "buddy" } },
        ]
    } })
    );
    let mut normalized_delta = delta.payload.clone();
    let sample_draft = &mut normalized_delta["event"]["events"][0]["draft"];
    sample_draft["id"] = json!("00000000-0000-4000-8000-000000000003");
    sample_draft["created_at"] = json!("2026-01-01T00:00:00Z");
    sample_draft["expires_at"] = json!("2026-01-01T02:00:00Z");
    assert_eq!(normalized_delta, fixture["delta"]);
    gcx.buddy
        .service()
        .lock()
        .await
        .as_mut()
        .unwrap()
        .state
        .identity
        .name = "silent mutation".into();
    let mut subscriber = subscribe(&gcx).await;
    let cached = get(&mut subscriber, DataType::Snapshot).await;
    assert_eq!(cached.payload["revision"], 2);
    assert_ne!(
        cached.payload["snapshot"]["state"]["identity"]["name"],
        "silent mutation"
    );
    let active = &cached.payload["snapshot"]["active_drafts"];
    assert_eq!(active[0]["id"], draft.id);
    let wire = cached.payload.to_string();
    assert!(!wire.contains("DRAFT_BODY_SENTINEL"));
    assert!(!wire.contains("EXPLANATION_SENTINEL"));
    assert!(!wire.contains("yaml_or_json"));
    let mut foreign = Probe::open(&gcx, "foreign").await;
    assert_eq!(
        foreign
            .subscribe_scoped(&gcx, &[Topic::BuddyState], "other-project")
            .await,
        Err(ErrorCode::Unauthorized)
    );
}

#[tokio::test]
async fn disabled_default_and_workspace_detachment_are_snapshots() {
    let root = tempfile::tempdir().unwrap();
    let foreign = tempfile::tempdir().unwrap();
    let gcx = context(root.path()).await;
    start(&gcx);
    let mut probe = subscribe(&gcx).await;
    let empty = get(&mut probe, DataType::Snapshot).await;
    let payload = &empty.payload;
    assert_eq!(payload["enabled"], false);
    assert_eq!(payload["service"], "uninitialized");
    assert_eq!(payload["snapshot"]["active_drafts"], json!([]));
    assert_eq!(payload["conversations"]["entries"], json!([]));
    service(&gcx, root.path(), false).await;
    gcx.buddy_events_tx
        .as_ref()
        .unwrap()
        .send(BuddyEvent::ServiceChanged)
        .unwrap();
    let ready = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(ready.payload["service"], "ready");
    assert!(
        ready.payload["revision"].as_u64().unwrap() > empty.payload["revision"].as_u64().unwrap()
    );
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![foreign.path().to_path_buf()];
    gcx.workspace_changed_tx.as_ref().unwrap().send(()).unwrap();
    let detached = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(detached.payload["service"], "uninitialized");
    assert_eq!(detached.payload["snapshot"]["storage"], Value::Null);
    assert!(!detached
        .payload
        .to_string()
        .contains(root.path().to_str().unwrap()));
}

#[tokio::test]
async fn enabled_projection_does_not_fall_back_when_operator_store_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let gcx = context(dir.path()).await;
    service(&gcx, dir.path(), true).await;
    start(&gcx);
    let mut probe = subscribe(&gcx).await;
    let snapshot = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(snapshot.payload["service"], "ready");
    assert_eq!(
        snapshot.payload["opportunities"],
        json!({"authority":"work_items","opportunities":[],"next_after":null})
    );
    assert_eq!(
        snapshot.payload["briefing"],
        json!({"authority":"work_items","briefing":null})
    );
    gcx.buddy_events_tx
        .as_ref()
        .unwrap()
        .send(BuddyEvent::ServiceChanged)
        .unwrap();
    assert!(probe.next_data_within(COALESCE * 3).await.is_none());
}

#[tokio::test]
async fn durable_refresh_and_navigation_publish_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let gcx = context(dir.path()).await;
    service(&gcx, dir.path(), false).await;
    start(&gcx);
    let mut probe = subscribe(&gcx).await;
    let initial = get(&mut probe, DataType::Snapshot).await;
    let conv_dir = dir.path().join(".refact/buddy/chats/conversations");
    tokio::fs::create_dir_all(&conv_dir).await.unwrap();
    let tx = gcx.buddy_events_tx.as_ref().unwrap();
    let nav = BuddyEvent::NavigationRequest {
        page: BuddyPage::Buddy,
    };
    let entry = json!({"chat_id":"owned","title":"First","kind":"setup","messages":[]});
    tokio::fs::write(conv_dir.join("owned.json"), entry.to_string())
        .await
        .unwrap();
    tx.send(BuddyEvent::ConversationsChanged).unwrap();
    let only = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(
        only.payload["revision"].as_u64().unwrap(),
        initial.payload["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        only.payload["conversations"]["entries"][0]["title"],
        "First"
    );
    tx.send(nav.clone()).unwrap();
    let edge = get(&mut probe, DataType::Delta).await;
    assert_eq!(
        edge.payload["revision"].as_u64().unwrap(),
        only.payload["revision"].as_u64().unwrap() + 1
    );
    let entry = json!({"chat_id":"owned","title":"Renamed","kind":"setup","messages":[]});
    tokio::fs::write(conv_dir.join("owned.json"), entry.to_string())
        .await
        .unwrap();
    tx.send(BuddyEvent::ConversationsChanged).unwrap();
    tx.send(nav).unwrap();
    let refreshed = get(&mut probe, DataType::Snapshot).await;
    assert_eq!(
        refreshed.payload["conversations"]["entries"][0]["title"],
        "Renamed"
    );
    assert_eq!(
        refreshed.payload["revision"].as_u64().unwrap(),
        edge.payload["revision"].as_u64().unwrap() + 1
    );
    let mixed = get(&mut probe, DataType::Delta).await;
    assert_eq!(
        mixed.payload["revision"].as_u64().unwrap(),
        refreshed.payload["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        mixed.payload["event"],
        json!({"event_type":"Batch","events":[{"event_type":"NavigationRequest","page":{"type":"buddy"}}]})
    );
    assert_eq!(mixed.payload, wire_fixture()["mixed_delta"]);
    let mut later = subscribe(&gcx).await;
    let cached = get(&mut later, DataType::Snapshot).await;
    assert_eq!(cached.payload["revision"], mixed.payload["revision"]);
    assert_eq!(
        cached.payload["conversations"],
        refreshed.payload["conversations"]
    );
    assert!(later.next_data_within(COALESCE * 2).await.is_none());
}
