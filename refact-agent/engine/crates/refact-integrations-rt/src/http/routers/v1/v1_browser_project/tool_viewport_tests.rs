use super::tests::{
    credited_frame_stream, gate_of, observe_page, open_served_tab, post, serve_fixture,
    stream_record_seq, tool_batch, FrameAcker, LiveProject,
};
use super::*;
use crate::event_bus_core::hub::Connection;

const VIEWER: &str = "dock";
const PANE: (u32, u32, f64) = (640, 480, 1.8);
const AGENT: (u32, u32) = (703, 517);

struct DockFrames {
    connection: Connection,
    acker: FrameAcker,
}

async fn subscribe(live: &LiveProject, tab_id: &str) -> DockFrames {
    let (connection, acker) = credited_frame_stream(&live.app, tab_id, 1).await.unwrap();
    DockFrames {
        connection,
        acker,
    }
}

/// Reads frames as the dock does, acknowledging every frame record right after reading it.
async fn frame_where(
    live: &LiveProject,
    _tab_id: &str,
    body: &mut DockFrames,
    budget: Duration,
    mut wanted: impl FnMut(&serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    tokio::time::timeout(budget, async {
        loop {
            let (frame, _, seq) = stream_record_seq(&mut body.connection).await;
            let _ = body
                .acker
                .ack(&live.app, &serde_json::to_value(seq).unwrap());
            if wanted(&frame) {
                return frame;
            }
        }
    })
    .await
    .ok()
}

fn interactive_at(frame: &serde_json::Value, (width, height): (u32, u32), dpr: f64) -> bool {
    let near = |value: &serde_json::Value, expected: f64, tolerance: f64| {
        value
            .as_f64()
            .is_some_and(|shown| (shown - expected).abs() <= tolerance)
    };
    frame["spatial_input"] != false
        && near(&frame["viewport"]["width"], f64::from(width), 1.0)
        && near(&frame["viewport"]["height"], f64::from(height), 1.0)
        && near(&frame["viewport"]["device_scale_factor"], dpr, 0.01)
}

async fn click(
    live: &LiveProject,
    tab_id: &str,
    (x, y): (u32, u32),
    token: Option<&serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut body = serde_json::json!({
        "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "viewer_id": VIEWER,
        "kind": "click", "x": x, "y": y,
    });
    if let Some(token) = token {
        body["spatial_revision"] = token.clone();
    }
    post(&live.router, "input", body).await
}

/// Clicks through the newest interactive frame of `view` at `dpr`, taking a fresh frame when
/// the page changed between the frame and the click, as the dock does.
async fn click_through_frame(
    live: &LiveProject,
    tab_id: &str,
    body: &mut DockFrames,
    view: (u32, u32),
    dpr: f64,
    at: (u32, u32),
) {
    let gate = gate_of(&live.ensured.runtime, tab_id).await;
    for _ in 0..8 {
        let frame = frame_where(live, tab_id, body, Duration::from_secs(10), |frame| {
            interactive_at(frame, view, dpr)
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "no interactive {view:?}@{dpr} frame arrived: {:?}",
                gate.spatial_changes()
            )
        });
        let token = &frame["spatial_revision"];
        assert!(
            token
                .as_str()
                .is_some_and(|token| token.parse::<u64>().is_ok()),
            "an interactive frame carries a numeric spatial revision: {frame}"
        );
        let (status, reply) = click(live, tab_id, at, Some(token)).await;
        if status == StatusCode::ACCEPTED {
            return;
        }
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert!(
            matches!(
                reply["code"].as_str(),
                Some("stale_frame" | "capture_pending")
            ),
            "{reply}"
        );
    }
    panic!("every click through a {view:?} frame was refused as stale");
}

async fn click_without_token(live: &LiveProject, tab_id: &str, at: (u32, u32)) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (status, reply) = click(live, tab_id, at, None).await;
        if status == StatusCode::ACCEPTED {
            return;
        }
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert!(
            Instant::now() < deadline,
            "tokenless coordinates stayed refused: {reply}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn clicks_map_through_an_agent_viewport_and_through_the_pane_once_it_ends_with_real_chrome() {
    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let live = LiveProject::start().await;
    let (url, server) = serve_fixture(concat!(
        "<!doctype html><title>agent viewport</title>",
        "<style>html,body{margin:0;height:100%}</style><script>window.hits=[];",
        "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
    ))
    .await;
    let tab = open_served_tab(&live.ensured.runtime, url).await;
    let tab_id = tab.get_target_id().to_string();
    let set_viewport = serde_json::json!([{
        "action": "set_viewport", "width": AGENT.0, "height": AGENT.1, "device_scale_factor": 1,
    }]);
    let report = tool_batch(&live.ensured.runtime, &tab_id, set_viewport.clone())
        .await
        .await
        .unwrap();
    assert!(report.steps[0].ok, "{report:?}");

    let (status, resized) = post(
        &live.router,
        "resize",
        serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "viewer_id": VIEWER,
            "claim": true, "width": PANE.0, "height": PANE.1, "device_scale_factor": PANE.2,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resized}");
    assert_eq!(
        resized["reason"], "tool_viewport_override_active",
        "{resized}"
    );
    let mut body = subscribe(&live, &tab_id).await;
    click_through_frame(&live, &tab_id, &mut body, AGENT, 1.0, (40, 30)).await;
    observe_page(&tab, "hits.join(';')", "40,30").await;
    click_without_token(&live, &tab_id, (60, 50)).await;
    observe_page(&tab, "hits.join(';')", "40,30;60,50").await;

    let report = tool_batch(
        &live.ensured.runtime,
        &tab_id,
        serde_json::json!([{"action": "clear_viewport"}]),
    )
    .await
    .await
    .unwrap();
    assert!(report.steps[0].ok, "{report:?}");
    click_through_frame(
        &live,
        &tab_id,
        &mut body,
        (PANE.0, PANE.1),
        PANE.2,
        (100, 80),
    )
    .await;
    observe_page(&tab, "hits.join(';')", "40,30;60,50;100,80").await;

    let report = tool_batch(&live.ensured.runtime, &tab_id, set_viewport)
        .await
        .await
        .unwrap();
    assert!(report.steps[0].ok, "{report:?}");
    click_through_frame(&live, &tab_id, &mut body, AGENT, 1.0, (680, 500)).await;
    observe_page(&tab, "hits.join(';')", "40,30;60,50;100,80;680,500").await;
    drop(body);
    server.abort();
    live.stop().await;
}
