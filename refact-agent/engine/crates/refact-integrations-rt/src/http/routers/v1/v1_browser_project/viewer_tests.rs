use super::*;
use super::tests::{
    credited_frame_stream, frame_stream, gate_of, observe_page, open_served_tab, post,
    ready_status, serve_fixture, stream_record_seq, tool_batch, FrameAcker, LiveProject,
};
use crate::event_bus_core::hub::Connection;
use refact_runtime_api::event_bus::ErrorCode;
use axum::http::Request;
use hyper::body::to_bytes;
use refact_browser::tab_gate::SpatialChange;
use tower::ServiceExt;

#[tokio::test]
async fn resize_bounds_aspect_ratio_in_both_orientations() {
    let app =
        crate::app_state::AppState::from_gcx(crate::global_context::tests::make_test_gcx().await)
            .await;
    for (width, height) in [(287, 2615), (2615, 287), (119, 600), (700, 4097)] {
        let response = router(app.clone())
            .with_state(app.clone())
            .oneshot(
                Request::post("/browser/project/resize")
                    .body(Body::from(
                        serde_json::json!({"width": width, "height": height}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{width}x{height}: {body:?}"
        );
    }
    for (width, height) in [(320, 1900), (720, 120), (4096, 4096)] {
        assert!(validate_pane(width, height, None).is_ok());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_timeout_keeps_detail_and_adds_tab_busy_code() {
    let gate = Arc::new(TabGate::default());
    let _held = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
    let Err(error) = take_gate_within(&gate, GateUse::Input, INPUT_SKIPPED, Duration::ZERO) else {
        panic!("an input must not take the held gate");
    };
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let value: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"code":"tab_busy", "holder":"agent", "detail":"this tab is busy with another browser action; the input was not sent"})
    );
}

#[tokio::test]
async fn viewer_release_validates_its_viewer_id_and_is_idempotent_for_unknown_ids() {
    let app =
        crate::app_state::AppState::from_gcx(crate::global_context::tests::make_test_gcx().await)
            .await;
    let router = crate::http::routers::make_refact_http_server(app);
    for _ in 0..2 {
        let (status, body) = post(
            &router,
            "viewer/release",
            serde_json::json!({"runtime_id":"r","tab_id":"t","viewer_id":"abc"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    for body in [
        serde_json::json!({"runtime_id":"r","tab_id":"t","viewer_id":""}),
        serde_json::json!({"runtime_id":"r","tab_id":"t","viewer_id":"x/y"}),
        serde_json::json!({"runtime_id":"r","tab_id":"t"}),
        serde_json::json!({"runtime_id":"r","tab_id":"t","viewer_id":"abc","credits":1}),
    ] {
        let (status, _) = post(&router, "viewer/release", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}

#[test]
fn busy_runtime_without_ownership_record_keeps_a_successful_minimal_status() {
    let project = tempfile::tempdir().unwrap();
    let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
    let runtime_id = "unregistered-dock-status-unit-runtime";
    let response = status_json(&busy_runtime_status(&scope, runtime_id));
    assert_eq!(
        response,
        serde_json::json!({
            "project_id": scope.project_id(), "running": true, "busy": true,
            "runtime_id": runtime_id, "connected": false, "tabs": [],
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn status_returns_a_snapshot_while_runtime_is_held_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let runtime = live.ensured.runtime.clone();
    let tab_id = {
        let mut rt = runtime.lock().await;
        rt.context_state.viewport = Some(refact_browser::ViewportState::default());
        rt.get_active_tab().unwrap().get_target_id().clone()
    };
    let fresh = ready_status(&live.app).await;
    assert!(fresh.get("snapshot_age_ms").is_none());
    assert!(
        fresh["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tab_id"] == tab_id && t["tool_viewport_override"] == true),
        "{fresh}"
    );
    let held = runtime.lock().await;
    let cached = tokio::time::timeout(UI_LOCK_WAIT + Duration::from_secs(1), bus_status(&live.app))
        .await
        .expect("status must not wait for the held runtime");
    let BusStatus::Busy(cached, _) = cached.0 else {
        panic!("a held runtime reports a busy status");
    };
    let cached = status_json(&cached);
    assert_eq!(cached["busy"], true);
    assert!(
        cached.get("snapshot_age_ms").is_none(),
        "pushed status has no request age"
    );
    assert_eq!(cached["tabs"], fresh["tabs"]);
    assert_eq!(cached["runtime_id"], fresh["runtime_id"]);
    drop(held);
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn two_viewers_share_one_cast_ack_and_handoff_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let runtime = live.ensured.runtime.clone();
    let runtime_id = &live.ensured.runtime_id;
    let tab = runtime.lock().await.get_active_tab().unwrap();
    let tab_id = tab.get_target_id();
    let tab_gate = runtime.lock().await.tab_gate(tab_id);
    let resize = |id, width, claim| {
        post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": runtime_id, "tab_id": tab_id, "viewer_id": id,
                "width": width, "height": 440, "device_scale_factor": 1, "claim": claim,
            }),
        )
    };
    let width = || {
        blocking(|| {
            tab.evaluate("innerWidth", false)
                .unwrap()
                .value
                .unwrap()
                .as_u64()
                .unwrap()
        })
    };

    assert_eq!(resize(Some("a"), 640, false).await.1["applied"], true);
    let mut a = subscribe_viewer(&live, tab_id, Some("a"), Some(1)).await;
    let (first, _) = a.next().await;
    assert_eq!(first["pane_owner"], true);
    let held = runtime.lock().await;
    let first_seq = first["seq"].clone();
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(100), async {
            a.ack(&live.app, &first_seq)
        })
        .await
        .unwrap(),
        Ok(()),
        "an ack never waits for the runtime"
    );
    drop(held);

    let (status, stale) = post(&live.router, "input", serde_json::json!({
        "runtime_id":runtime_id,"tab_id":tab_id,"viewer_id":"a","kind":"click","x":5,"y":5,"spatial_revision":"not-a-revision",
    })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        stale,
        serde_json::json!({"code":"stale_frame","detail":"stale browser frame; the input was not sent"})
    );
    assert_eq!(
        tab_gate
            .input_health(
                Instant::now(),
                runtime.lock().await.ownership.connection_epoch(),
                true
            )
            .pending_events,
        0
    );
    assert_eq!(resize(Some("a"), 640, true).await.1["applied"], true);

    let mut b = subscribe_viewer(&live, tab_id, Some("b"), Some(1)).await;
    let (meta, _) = b.next().await;
    assert_eq!(b.ack(&live.app, &meta["seq"]), Ok(()));
    assert_eq!(
        meta["pane_owner"], false,
        "a second viewer joins the running producer without displacing the owner"
    );
    assert_eq!(meta["viewport"]["width"], 640.0);
    let (status, refused) = resize(Some("b"), 600, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refused["applied"], false);
    assert_eq!(refused["reason"], viewers::OWNED_BY_ANOTHER);
    assert_eq!(width(), 640, "non-owner resize did not dispatch");
    assert_eq!(resize(None, 620, false).await.1["applied"], true);
    assert_eq!(width(), 620, "legacy resize keeps last-wins behavior");
    assert_eq!(resize(Some("b"), 600, true).await.1["applied"], true);
    assert_eq!(width(), 600);

    async fn wait_owner(
        app: &AppState,
        frames: &mut ViewerFrames,
        owner: bool,
        want_width: f64,
        min_raster_width: u64,
    ) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let (meta, _) = frames.next().await;
                assert_eq!(frames.ack(app, &meta["seq"]), Ok(()));
                if meta["pane_owner"] == owner
                    && meta["viewport"]["width"] == want_width
                    && meta["width"]
                        .as_u64()
                        .is_some_and(|width| width >= min_raster_width)
                {
                    break;
                }
            }
        })
        .await
        .expect("ownership and pane size update on an existing subscription");
    }
    wait_owner(&live.app, &mut b, true, 600.0, 0).await;
    wait_owner(&live.app, &mut a, false, 600.0, 0).await;
    drop(b);
    let (status, released) = post(
        &live.router,
        "viewer/release",
        serde_json::json!({"runtime_id": runtime_id, "tab_id": tab_id, "viewer_id": "b"}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{released}");
    wait_owner(&live.app, &mut a, true, 640.0, 640).await;
    let stale_ack = (a.ack_target(), first_seq);
    drop(a);
    frames::wait_for_producer_stop(tab_id).await;
    assert_eq!(
        stale_ack.0.ack(&live.app, &stale_ack.1),
        Err(ErrorCode::NotFound),
        "an ack of a closed subscription matches nothing"
    );
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn retrying_partial_tab_adoption_does_not_duplicate_console_events() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let tab = {
        let mut rt = live.ensured.runtime.lock().await;
        let tab = blocking(|| rt.browser.new_tab().unwrap());
        rt.context_state.viewport = Some(refact_browser::ViewportState {
            width: 11_000_000,
            height: 600,
            device_scale_factor: 1.0,
            ..Default::default()
        });
        let error =
            blocking(|| refact_browser::setup_recording_for_tab(&mut rt, tab.clone())).unwrap_err();
        assert!(
            error.contains("Failed to set viewport"),
            "must fail after listener installation: {error}"
        );
        assert!(!rt.adopted_tab_target_ids.contains(tab.get_target_id()));
        rt.context_state.viewport = None;
        blocking(|| refact_browser::setup_recording_for_tab(&mut rt, tab.clone())).unwrap();
        tab
    };
    let buffer = live
        .ensured
        .runtime
        .lock()
        .await
        .buffers
        .raw_console_entries
        .clone();
    blocking(|| {
        tab.evaluate(
            "console.log('dock-adoption-marker'); console.log('dock-adoption-barrier'); 0",
            false,
        )
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if buffer.lock().unwrap().iter().any(|(id, entry)| {
                id == tab.get_target_id() && entry.text == "dock-adoption-barrier"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the adopted tab emits console records");
    let count = buffer
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, entry)| id == tab.get_target_id() && entry.text == "dock-adoption-marker")
        .count();
    assert_eq!(
        count, 1,
        "the failed setup must not leave a duplicate console listener"
    );
    drop(tab);
    live.stop().await;
}

/// A viewer's frame subscription on the bus. The bus does not name subscribers: like the GUI,
/// a viewer derives its pane ownership from each frame's owner.
struct ViewerFrames {
    connection: Connection,
    acker: Option<FrameAcker>,
    viewer: Option<String>,
}

impl ViewerFrames {
    async fn next(&mut self) -> (serde_json::Value, hyper::body::Bytes) {
        let (mut frame, jpeg, seq) = stream_record_seq(&mut self.connection).await;
        if let Some(viewer) = &self.viewer {
            frame["pane_owner"] = frame
                .get("owner_viewer_id")
                .is_none_or(|owner| owner == viewer.as_str())
                .into();
        }
        frame["seq"] = serde_json::to_value(seq).unwrap();
        (frame, jpeg)
    }

    fn ack_target(&self) -> FrameAcker {
        self.acker.clone().expect("a credited subscription")
    }

    fn ack(&self, app: &AppState, seq: &serde_json::Value) -> Result<(), ErrorCode> {
        self.ack_target().ack(app, seq)
    }
}

async fn subscribe_viewer(
    live: &LiveProject,
    tab_id: &str,
    viewer: Option<&str>,
    credits: Option<u32>,
) -> ViewerFrames {
    let (connection, acker) = match credits {
        Some(credits) => {
            let (connection, acker) = credited_frame_stream(&live.app, tab_id, credits)
                .await
                .unwrap();
            (connection, Some(acker))
        }
        None => (frame_stream(&live.app, tab_id).await.unwrap(), None),
    };
    ViewerFrames {
        connection,
        acker,
        viewer: viewer.map(str::to_owned),
    }
}

async fn frame_where(
    body: &mut ViewerFrames,
    budget: Duration,
    mut wanted: impl FnMut(&serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    tokio::time::timeout(budget, async {
        loop {
            let (frame, _) = body.next().await;
            if wanted(&frame) {
                return frame;
            }
        }
    })
    .await
    .ok()
}

fn restarts_since(gate: &TabGate, revision: u64) -> Vec<(u64, SpatialChange)> {
    gate.spatial_changes()
        .into_iter()
        .filter(|(at, reason)| *at > revision && *reason == SpatialChange::ScreencastStopped)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_slow_frame_consumer_keeps_the_newest_frames_instead_of_ending_the_cast_with_real_chrome()
{
    use headless_chrome::protocol::cdp::types::Event;
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>animated</title><style>body{margin:0;height:100vh}</style>",
        "<script>let n=0;function tick(){document.body.style.background=",
        "'hsl('+(n++%360)+',70%,50%)';requestAnimationFrame(tick)}",
        "requestAnimationFrame(tick)</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&live.ensured.runtime, &tab_id).await;
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = tab
        .add_event_listener(Arc::new({
            let sent = sent.clone();
            move |event: &Event| {
                if matches!(event, Event::PageScreencastFrame(_)) {
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            }
        }))
        .unwrap();
    let mut slow = subscribe_viewer(&live, &tab_id, None, Some(1)).await;
    let (first, _) = slow.next().await;
    let before = gate
        .spatial_changes()
        .last()
        .map_or(0, |(revision, _)| *revision);
    let mut seqs = vec![first["seq"].clone()];
    assert_eq!(slow.ack(&live.app, &first["seq"]), Ok(()));
    let until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < until {
        let (frame, _) = tokio::time::timeout(Duration::from_secs(5), slow.next())
            .await
            .expect("the cast keeps delivering to a slow consumer");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(slow.ack(&live.app, &frame["seq"]), Ok(()));
        seqs.push(frame["seq"].clone());
    }
    tab.remove_event_listener(&counter).unwrap();
    let (sent, delivered) = (sent.load(Ordering::Relaxed), seqs.len());
    assert!(
        sent > delivered + 8,
        "Chrome must outpace the consumer for frames to be skipped: {sent} sent, {delivered} delivered"
    );
    assert!(delivered >= 10, "the stream kept delivering: {delivered}");
    assert_eq!(
        restarts_since(&gate, before),
        [],
        "the slow consumer never restarted the cast: {:?}",
        gate.spatial_changes()
    );
    drop(slow);
    server.abort();
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_cast_started_as_chrome_answers_a_navigation_still_delivers_the_page_with_real_chrome() {
    use refact_browser::project_frame_stream::{ProjectFrameStream, StreamControl, StreamFailure};
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>swapped</title><style>body{margin:0;height:100vh}</style>",
        "<script>let n=0;function tick(){document.body.style.background=",
        "'hsl('+(n++%360)+',70%,50%)';requestAnimationFrame(tick)}",
        "requestAnimationFrame(tick)</script>"
    ))
    .await;
    for round in 0..5 {
        let (tab, ownership, world, gate, viewer) = {
            let mut rt = live.ensured.runtime.lock().await;
            let tab = blocking(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
            })
            .unwrap();
            let gate = rt.tab_gate(tab.get_target_id());
            let epoch = rt.ownership.connection_epoch();
            let viewer = blocking(|| {
                rt.ownership.acquire_visibility(
                    epoch,
                    &tab,
                    LeaseKind::Viewer,
                    Instant::now() + Duration::from_secs(5),
                )
            })
            .unwrap();
            (
                tab,
                rt.ownership.clone(),
                rt.world_manager.clone(),
                gate,
                viewer,
            )
        };
        let until = Instant::now() + Duration::from_secs(10);
        let (result, shown) = tokio::task::spawn_blocking({
            let url = url.clone();
            move || {
                tab.navigate_to(&url).unwrap();
                let stream = ProjectFrameStream::reserve(tab, ownership, world, gate).unwrap();
                let mut shown = false;
                let result = stream.run(
                    78,
                    &StreamControl::new(640),
                    move || {
                        if Instant::now() >= until {
                            Err(StreamFailure::Stopped)
                        } else {
                            Ok(())
                        }
                    },
                    || {},
                    Arc::new(|| {}),
                    |frame| {
                        if frame.url != url {
                            return Ok(true);
                        }
                        shown = true;
                        Err(StreamFailure::Stopped)
                    },
                );
                (result, shown)
            }
        })
        .await
        .unwrap();
        assert_eq!(
            (result, shown),
            (Err(StreamFailure::Stopped), true),
            "round {round}: a cast started the moment Chrome answers a navigation must show the new page"
        );
        drop(viewer);
    }
    server.abort();
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn withheld_acks_across_a_navigation_and_a_resize_never_restart_the_cast_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (first, first_server) = serve_fixture(concat!(
        "<!doctype html><title>first</title><style>body{margin:0;height:100vh}</style>",
        "<script>let n=0;function tick(){document.body.style.background=",
        "'hsl('+(n++%360)+',70%,50%)';requestAnimationFrame(tick)}",
        "requestAnimationFrame(tick)</script>"
    ))
    .await;
    let (second, second_server) = serve_fixture(concat!(
        "<!doctype html><title>second</title><style>body{margin:0;height:100vh}</style>",
        "<script>let n=0;function tick(){document.body.style.background=",
        "'hsl('+(n++%360)+',30%,40%)';requestAnimationFrame(tick)}",
        "requestAnimationFrame(tick)</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, first).await;
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&live.ensured.runtime, &tab_id).await;
    let resize = |width: u32| {
        post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "viewer_id": "slow",
                "width": width, "height": 400, "device_scale_factor": 1,
            }),
        )
    };
    let (status, resized) = resize(640).await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let mut body = subscribe_viewer(&live, &tab_id, Some("slow"), Some(1)).await;
    let taken = frame_where(&mut body, Duration::from_secs(8), |_| true)
        .await
        .expect("a first frame takes the only credit");
    let held = Instant::now();
    let before = gate
        .spatial_changes()
        .last()
        .map_or(0, |(revision, _)| *revision);
    let (status, navigated) = post(
        &live.router,
        "navigate",
        serde_json::json!({"url": second, "tab_id": tab_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{navigated}");
    let (status, resized) = resize(600).await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let latest = frame_where(&mut body, Duration::from_secs(8), |_| true)
        .await
        .expect("the regranted credit delivers a frame");
    assert!(
        held.elapsed() >= Duration::from_secs(2),
        "no record before the ack timeout: {:?} after {taken}",
        held.elapsed()
    );
    assert_eq!(
        restarts_since(&gate, before),
        [],
        "renderer frames kept the cast alive while every credit was out: {:?}",
        gate.spatial_changes()
    );
    assert_eq!(latest["url"], second.as_str(), "{latest}");
    assert_eq!(
        latest["viewport"]["width"], 600.0,
        "the newest frame, not a stale one: {latest}"
    );
    assert_eq!(body.ack(&live.app, &latest["seq"]), Ok(()));
    drop(body);
    first_server.abort();
    second_server.abort();
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_claim_refused_by_a_busy_tab_changes_neither_owner_nor_pane_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let runtime = live.ensured.runtime.clone();
    let tab = runtime.lock().await.get_active_tab().unwrap();
    let tab_id = tab.get_target_id().to_string();
    let tab_gate = gate_of(&runtime, &tab_id).await;
    let resize = |id: &str, width: u32, claim: bool| {
        post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "viewer_id": id,
                "width": width, "height": 440, "device_scale_factor": 1, "claim": claim,
            }),
        )
    };
    let width = || {
        blocking(|| {
            tab.evaluate("innerWidth", false)
                .unwrap()
                .value
                .unwrap()
                .as_u64()
                .unwrap()
        })
    };
    let (status, owned) = resize("a", 640, false).await;
    assert_eq!(
        (status, &owned["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let mut a = subscribe_viewer(&live, &tab_id, Some("a"), None).await;
    frame_where(&mut a, Duration::from_secs(8), |frame| {
        frame["pane_owner"] == true
    })
    .await
    .expect("a owns the pane");

    let held = tab_gate.acquire(GateUse::Tool, Instant::now()).unwrap();
    let (status, refused) = resize("b", 600, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "tab_busy", "{refused}");
    drop(held);
    let watched = Instant::now();
    while watched.elapsed() < Duration::from_millis(1_500) {
        assert_eq!(width(), 640, "the refused claim never reaches Chrome");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, late_a) = resize("a", 640, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(late_a["applied"], true, "a still owns the pane: {late_a}");
    let epoch = owned["owner_epoch"]
        .as_u64()
        .expect("owner_epoch on viewer replies");
    assert_eq!(
        late_a["owner_epoch"], epoch,
        "a refused claim leaves the owner epoch"
    );

    let (status, claimed) = resize("b", 600, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(claimed["applied"], true, "{claimed}");
    assert_eq!(claimed["owner_epoch"], epoch + 1, "{claimed}");
    assert_eq!(width(), 600);
    let (status, denied) = resize("a", 640, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(denied["applied"], false, "{denied}");
    assert_eq!(denied["reason"], viewers::OWNED_BY_ANOTHER);
    assert_eq!(
        denied["owner_epoch"],
        epoch + 1,
        "a denial carries the epoch: {denied}"
    );
    assert_eq!(
        width(),
        600,
        "a former owner cannot write its old size after a claim"
    );
    frame_where(&mut a, Duration::from_secs(8), |frame| {
        frame["pane_owner"] == false && frame["owner_epoch"] == epoch + 1
    })
    .await
    .expect("a's frames announce the handoff with the new epoch");
    drop(a);
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_tool_viewport_set_during_a_released_capture_turns_interactive_again_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>tool viewport</title><script>window.hits=[];",
        "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&live.ensured.runtime, &tab_id).await;
    let (status, resized) = post(
        &live.router,
        "resize",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id,
            "width": 640, "height": 480, "device_scale_factor": 1,
        }),
    )
    .await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let mut body = subscribe_viewer(&live, &tab_id, None, None).await;
    frame_where(&mut body, Duration::from_secs(8), |frame| {
        frame["spatial_input"] != false && frame["viewport"]["width"] == 640.0
    })
    .await
    .expect("the pane is interactive first");

    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let capture = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
    assert!(capture.begin_capture(gate.spatial_revision().unwrap()));
    capture.leave_capture_pending(Box::new({
        let answered = answered.clone();
        move || {
            if answered.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }));
    drop(capture);
    let report = tool_batch(
        &live.ensured.runtime,
        &tab_id,
        serde_json::json!([{"action": "set_viewport", "width": 500, "height": 400}]),
    )
    .await
    .await
    .unwrap();
    assert!(report.steps[0].ok, "{report:?}");
    answered.store(true, Ordering::Release);
    let frame = frame_where(&mut body, Duration::from_secs(10), |frame| {
        frame["spatial_input"] != false && frame["viewport"]["width"] == 500.0
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the tool viewport never became interactive again: {:?}",
            gate.spatial_changes()
        )
    });
    let (status, ack) = post(
        &live.router,
        "input",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
            "x": 40, "y": 30, "spatial_revision": frame["spatial_revision"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    observe_page(&tab, "hits.join(';')", "40,30").await;
    drop(body);
    server.abort();
    live.stop().await;
}

fn page_width(tab: &headless_chrome::Tab) -> u64 {
    blocking(|| {
        tab.evaluate("innerWidth", false)
            .unwrap()
            .value
            .unwrap()
            .as_u64()
            .unwrap()
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn start_applies_the_size_of_the_owner_elected_after_a_passive_handoff_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let runtime = live.ensured.runtime.clone();
    let runtime_id = live.ensured.runtime_id.clone();
    let tab = runtime.lock().await.get_active_tab().unwrap();
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&runtime, &tab_id).await;
    let resize = |id: &str, width: u32, claim: bool| {
        post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": runtime_id, "tab_id": tab_id, "viewer_id": id,
                "width": width, "height": 440, "device_scale_factor": 1, "claim": claim,
            }),
        )
    };
    let (status, owned) = resize("a", 640, true).await;
    assert_eq!(status, StatusCode::OK, "{owned}");
    assert_eq!(owned["applied"], true, "{owned}");
    let mut a = subscribe_viewer(&live, &tab_id, Some("a"), None).await;
    frame_where(&mut a, Duration::from_secs(8), |frame| {
        frame["pane_owner"] == true
    })
    .await
    .expect("a owns the pane");
    let (status, refused) = resize("b", 600, false).await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(refused["reason"], viewers::OWNED_BY_ANOTHER, "{refused}");
    assert_eq!(page_width(&tab), 640);

    drop(a);
    frames::wait_for_producer_stop(&tab_id).await;
    let (status, refused) = resize("b", 600, false).await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(
        refused["reason"],
        viewers::OWNED_BY_ANOTHER,
        "a keeps the pane during its reconnect grace: {refused}"
    );
    tokio::time::sleep(Duration::from_millis(2_300)).await;
    assert_eq!(
        gate.acquire(GateUse::Resize, Instant::now())
            .unwrap()
            .view()
            .applied_pane
            .map(|pane| pane.width),
        Some(640),
        "a's size is still the one applied"
    );
    let (status, started) = post(&live.router, "start", serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(
        page_width(&tab),
        600,
        "after a's reconnect grace b owns the pane, so /start writes b's pending size"
    );
    let (status, kept) = resize("b", 600, false).await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["applied"], true, "b is the owner: {kept}");
    drop(tab);
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_real_late_capture_answer_that_restores_older_metrics_is_repaired_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>clobber</title><style>body{margin:0;height:100vh}</style>",
        "<script>window.hits=[];addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))",
        "</script>"
    ))
    .await;
    let runtime = live.ensured.runtime.clone();
    let tab = open_served_tab(&runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&runtime, &tab_id).await;
    let (status, resized) = post(
        &live.router,
        "resize",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id,
            "width": 640, "height": 480, "device_scale_factor": 1,
        }),
    )
    .await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let mut body = subscribe_viewer(&live, &tab_id, None, None).await;
    frame_where(&mut body, Duration::from_secs(8), |frame| {
        frame["spatial_input"] != false && frame["viewport"]["width"] == 640.0
    })
    .await
    .expect("the pane is interactive first");

    blocking(|| {
        tab.evaluate(
            "setTimeout(() => { const end = Date.now() + 1500; while (Date.now() < end) {} }, 0); 0",
            false,
        )
    })
    .unwrap();
    let capture = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
    assert!(capture.begin_capture(gate.spatial_revision().unwrap()));
    let pending = blocking(|| {
        tab.send_method(Page::CaptureScreenshot {
            format: Some(Page::CaptureScreenshotFormatOption::Jpeg),
            quality: Some(50),
            clip: Some(Page::Viewport {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
                scale: 1.0,
            }),
            from_surface: Some(true),
            capture_beyond_viewport: Some(false),
            optimize_for_speed: Some(true),
        })
    })
    .unwrap();
    let reply = std::sync::Mutex::new(Some(pending));
    capture.leave_capture_pending(Box::new(move || {
        let mut call = reply.lock().unwrap();
        match call.take().map(PendingTargetCall::poll) {
            Some(TargetCallPoll::Pending(next)) => {
                *call = Some(next);
                Poll::Pending
            }
            _ => Poll::Ready(()),
        }
    }));
    drop(capture);

    let tool = gate
        .acquire(GateUse::Tool, Instant::now() + Duration::from_secs(1))
        .unwrap();
    gate.set_effective_emulation(refact_browser::tab_gate::EffectiveEmulation::Unknown);
    blocking(|| {
        tab.call_method(
            headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride {
                width: 500,
                height: 400,
                device_scale_factor: 1.0,
                mobile: false,
                scale: None,
                screen_width: None,
                screen_height: None,
                position_x: None,
                position_y: None,
                dont_set_visible_size: None,
                screen_orientation: None,
                viewport: None,
                display_feature: None,
                device_posture: None,
            },
        )
    })
    .unwrap();
    runtime.lock().await.context_state.viewport = Some(refact_browser::ViewportState {
        width: 500,
        height: 400,
        device_scale_factor: 1.0,
        ..Default::default()
    });
    tokio::time::timeout(Duration::from_secs(8), async {
        while gate.capture_state() != CaptureState::Clear {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stream settles Chrome's late answer");
    gate.set_effective_emulation(refact_browser::tab_gate::EffectiveEmulation::ToolContext {
        dpr: 1.0,
    });
    drop(tool);

    let frame = frame_where(&mut body, Duration::from_secs(10), |frame| {
        frame["spatial_input"] != false && frame["viewport"]["width"] == 500.0
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "the tool viewport Chrome dropped was never applied again: width {}, {:?}",
            page_width(&tab),
            gate.spatial_changes()
        )
    });
    assert_eq!(page_width(&tab), 500);
    let (status, ack) = post(
        &live.router,
        "input",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
            "x": 40, "y": 30, "spatial_revision": frame["spatial_revision"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    observe_page(&tab, "hits.join(';')", "40,30").await;
    drop(body);
    server.abort();
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tokenless_coordinates_recover_through_a_snapshot_after_a_late_capture_answer_with_real_chrome(
) {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>snapshot</title><script>window.hits=[];",
        "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let gate = gate_of(&live.ensured.runtime, &tab_id).await;
    let (status, resized) = post(
        &live.router,
        "resize",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "width": 640, "height": 480,
        }),
    )
    .await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let click = |x: f64| {
        post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
                "x": x, "y": 40.0,
            }),
        )
    };
    let (status, ack) = click(10.0).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    observe_page(&tab, "hits.join(';')", "10,40").await;

    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let capture = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
    assert!(capture.begin_capture(gate.spatial_revision().unwrap()));
    capture.leave_capture_pending(Box::new({
        let answered = answered.clone();
        move || {
            if answered.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }));
    drop(capture);
    let (status, refused) = click(20.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "capture_pending", "{refused}");
    answered.store(true, Ordering::Release);
    let (status, refused) = click(21.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["code"], "capture_pending",
        "Chrome's late answer may have restored other metrics: {refused}"
    );
    let mut frames = frame_stream(&live.app, &tab_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, answer) = click(30.0).await;
            if status == StatusCode::ACCEPTED {
                break;
            }
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["code"], "capture_pending", "{answer}");
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                super::tests::stream_record(&mut frames),
            )
            .await;
        }
    })
    .await
    .expect("a published frame without a device scale factor verifies the pane");
    drop(frames);
    observe_page(&tab, "hits.join(';')", "10,40;30,40").await;
    drop(tab);
    server.abort();
    live.stop().await;
}

fn spawn_frame_reader(
    mut body: ViewerFrames,
) -> (
    Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader = tokio::spawn({
        let frames = frames.clone();
        async move {
            loop {
                let (frame, _) = body.next().await;
                frames.lock().unwrap().push(frame);
            }
        }
    });
    (frames, reader)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_same_document_commit_stays_fenced_until_its_post_commit_frame_is_published_with_real_chrome(
) {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>spa</title><style>body{margin:0;height:100vh;background:#c31}",
        "</style><script>window.hits=[];",
        "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let runtime_id = live.ensured.runtime_id.clone();
    let (status, resized) = post(
        &live.router,
        "resize",
        serde_json::json!({
            "runtime_id": runtime_id, "tab_id": tab_id, "viewer_id": "slow",
            "width": 640, "height": 480, "device_scale_factor": 1,
        }),
    )
    .await;
    assert_eq!(
        (status, &resized["applied"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    let mut body = subscribe_viewer(&live, &tab_id, Some("slow"), Some(1)).await;
    let first = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (frame, _) = body.next().await;
            if frame["spatial_input"] != false {
                break frame;
            }
            assert_eq!(body.ack(&live.app, &frame["seq"]), Ok(()));
        }
    })
    .await
    .expect("an interactive frame takes the only credit");
    let click = |x: f64, token: Option<serde_json::Value>| {
        let mut request = serde_json::json!({
            "runtime_id": runtime_id, "tab_id": tab_id, "kind": "click", "x": x, "y": 40.0,
        });
        if let Some(token) = token {
            request["spatial_revision"] = token;
        }
        post(&live.router, "input", request)
    };
    let hits = || blocking(|| super::tests::eval_string(&tab, "hits.join(';')"));
    let gate = gate_of(&live.ensured.runtime, &tab_id).await;
    let committed = |url: &'static str| {
        blocking(|| {
            tab.evaluate(
                &format!(
                    "document.body.style.background = '#13c'; history.pushState({{}}, '', '{url}'); 0"
                ),
                false,
            )
        })
        .unwrap();
    };

    // While the viewer withholds its ack it still shows the pre-commit image: the token of that
    // image is refused once the commit retired it, and nothing is dispatched.
    let before: u64 = first["spatial_revision"].as_str().unwrap().parse().unwrap();
    committed("?spa");
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.spatial_revision() == Some(before) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a same-document commit retires the painted token");
    let (status, refused) = click(20.0, Some(first["spatial_revision"].clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "stale_frame", "{refused}");
    assert_eq!(hits(), "", "nothing refused was dispatched");
    assert_eq!(body.ack(&live.app, &first["seq"]), Ok(()));
    let taken = frame_where(&mut body, Duration::from_secs(8), |frame| {
        frame["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("?spa"))
            && frame["spatial_input"] != false
    })
    .await
    .expect("the returned credit delivers the post-commit frame");
    let (status, accepted) = click(40.0, Some(taken["spatial_revision"].clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    observe_page(&tab, "hits.join(';')", "40,40").await;
    drop(body);

    // Tokenless coordinates wait for a frame captured after the commit to be published.
    frames::wait_for_producer_stop(&tab_id).await;
    committed("?again");
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let (status, refused) = click(20.0, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["code"], "capture_pending",
        "no frame captured after the commit was published yet: {refused}"
    );
    assert_eq!(hits(), "40,40", "nothing refused was dispatched");
    let mut body = subscribe_viewer(&live, &tab_id, Some("slow"), None).await;
    frame_where(&mut body, Duration::from_secs(8), |frame| {
        frame["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("?again"))
            && frame["spatial_input"] != false
    })
    .await
    .expect("the published post-commit frame");
    let (status, accepted) = click(30.0, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    observe_page(&tab, "hits.join(';')", "40,40;30,40").await;
    drop(body);
    server.abort();
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_late_post_commit_capture_on_a_tab_without_a_pane_still_lets_tokenless_input_recover_with_real_chrome(
) {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>default</title><style>body{margin:0;height:100vh;background:#c31}",
        "</style><script>window.hits=[];",
        "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let runtime_id = live.ensured.runtime_id.clone();
    let click = |x: f64| {
        post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": runtime_id, "tab_id": tab_id, "kind": "click", "x": x, "y": 40.0,
            }),
        )
    };
    let mut body = subscribe_viewer(&live, &tab_id, None, None).await;
    frame_where(&mut body, Duration::from_secs(8), |_| true)
        .await
        .expect("a first frame of the tab");
    let (frames, reader) = spawn_frame_reader(body);
    let (status, ack) = click(10.0).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    observe_page(&tab, "hits.join(';')", "10,40").await;

    blocking(|| {
        tab.evaluate(
            concat!(
                "document.body.style.background = '#13c'; history.pushState({}, '', '?late'); ",
                "const end = Date.now() + 1500; while (Date.now() < end) {} 0"
            ),
            false,
        )
    })
    .unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, answer) = click(30.0).await;
            if status == StatusCode::ACCEPTED {
                break answer;
            }
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["code"], "capture_pending", "{answer}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    let seen = frames.lock().unwrap().clone();
    assert!(
        recovered.is_ok(),
        "tokenless input never recovered on a tab without a pane; frames: {:?}",
        seen.iter()
            .map(|frame| (frame["spatial_revision"].clone(), frame["url"].clone()))
            .collect::<Vec<_>>()
    );
    observe_page(&tab, "hits.join(';')", "10,40;30,40").await;
    assert!(
        seen.iter().any(|frame| frame["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("?late"))),
        "the viewer received a frame of the new address"
    );
    reader.abort();
    server.abort();
    live.stop().await;
}
