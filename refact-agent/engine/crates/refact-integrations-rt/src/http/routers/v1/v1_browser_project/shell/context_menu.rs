use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_browser::shell::context_menu::{history_flags, Outcome, Probe, REPORT_TIMEOUT};
use refact_browser::shell::copy_image;
use refact_browser::shell::journal::HumanActivityKind;
use refact_browser::tab_gate::CaptureState;
use refact_browser::MouseButton;
use serde::Deserialize;

use super::super::{
    blocking_within, coordinate_capture_state, finite_coord, key_chord, modifier_mask, viewers,
    Gesture, InputPlan, RENDERER_DEADLINE,
};
use super::tab_target::{
    browser_error, invalid, lock_current, resolve, send_plan, take_input_gate, Coordinates,
    InputGate, TabTarget,
};
use crate::app_state::AppState;

const SKIPPED: &str = "the context menu probe was not sent";
const CONTEXT_MENU_KEY: &str = "ContextMenu";

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Source {
    Pointer,
    Keyboard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextMenuBody {
    runtime_id: String,
    tab_id: String,
    #[serde(default)]
    viewer_id: Option<String>,
    #[serde(default)]
    spatial_revision: Option<String>,
    x: f64,
    y: f64,
    modifiers: Vec<String>,
    #[serde(default)]
    source: Option<Source>,
}

fn plan_for(body: &ContextMenuBody, source: Source) -> Result<InputPlan, String> {
    let mask = modifier_mask(&body.modifiers)?;
    let gesture = match source {
        Source::Pointer => Gesture::Click {
            x: finite_coord("x", Some(body.x))?,
            y: finite_coord("y", Some(body.y))?,
            button: MouseButton::Right,
        },
        Source::Keyboard => Gesture::Key(key_chord(CONTEXT_MENU_KEY, mask)?),
    };
    InputPlan::new(gesture, mask)
}

pub(super) async fn handle(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(error) => return super::error(error.status(), "invalid_request", error.body_text()),
    };
    let body = match super::parse::<ContextMenuBody>(bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Some(id) = &body.viewer_id {
        if let Err(error) = viewers::validate(id) {
            return invalid(error.message);
        }
    }
    let source = body.source.unwrap_or(Source::Pointer);
    let plan = match plan_for(&body, source) {
        Ok(plan) => plan,
        Err(detail) => return invalid(detail),
    };
    let target = match resolve(&app, &body.runtime_id, &body.tab_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let gate = match take_input_gate(&app, &target, SKIPPED).await {
        Ok(gate) => gate,
        Err(response) => return response,
    };
    let coordinates = (source == Source::Pointer).then(|| Coordinates {
        revision: body.spatial_revision.as_deref(),
    });
    match probe(
        &app,
        &target,
        &gate,
        plan,
        coordinates,
        body.spatial_revision.as_deref(),
        source == Source::Keyboard,
    )
    .await
    {
        Ok(outcome) => finish(&target, gate, &body, outcome).await,
        Err(response) => response,
    }
}

async fn probe(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    plan: InputPlan,
    coordinates: Option<Coordinates<'_>>,
    spatial_revision: Option<&str>,
    keyboard: bool,
) -> Result<Outcome, Response> {
    copy_image::invalidate(&target.ownership, &target.tab_id);
    let image_revision = spatial_revision.filter(|revision| {
        gate.guard.accepts_spatial(revision)
            && coordinate_capture_state(&gate.guard, true) == CaptureState::Clear
    });
    let mut probe = Probe::begin(&target.ownership, &target.world, &target.tab_id);
    let armed = blocking_within(RENDERER_DEADLINE, || {
        probe.arm(&target.world, &target.tab, keyboard)
    });
    if let Err(error) = armed {
        blocking_within(RENDERER_DEADLINE, || {
            probe.disarm(&target.world, &target.tab)
        });
        return Err(browser_error(
            &error,
            "the input was not sent; it is safe to retry",
        ));
    }
    let sent = send_plan(app, target, gate, plan, coordinates).await;
    let report = match &sent {
        Ok(_) => probe.report(REPORT_TIMEOUT).await,
        Err(_) => None,
    };
    blocking_within(RENDERER_DEADLINE, || {
        probe.disarm(&target.world, &target.tab)
    });
    sent?;
    match report {
        None => Ok(Outcome::timed_out()),
        Some(mut report) => {
            let (back, forward) = blocking_within(RENDERER_DEADLINE, || history_flags(&target.tab))
                .map_err(|error| browser_error(&error, "the menu hit could not be completed"))?;
            let menu_token = image_revision
                .filter(|revision| {
                    gate.guard.accepts_spatial(revision)
                        && coordinate_capture_state(&gate.guard, true) == CaptureState::Clear
                })
                .zip(report.image_hit.take())
                .and_then(|(revision, image)| {
                    copy_image::issue(
                        &target.ownership,
                        target.fence.epoch,
                        &target.tab_id,
                        revision,
                        image,
                    )
                });
            let mut outcome = Outcome::reported(report, back, forward);
            outcome.menu_token = menu_token;
            Ok(outcome)
        }
    }
}

async fn finish(
    target: &TabTarget,
    gate: InputGate,
    body: &ContextMenuBody,
    outcome: Outcome,
) -> Response {
    let key = viewers::TabKey::new(&target.runtime_id, &target.tab_id);
    if let Some(id) = body.viewer_id.as_deref() {
        viewers::input(&key, &target.tab, id);
    }
    drop(gate);
    let mut runtime = match lock_current(target, "; the input was sent").await {
        Ok(runtime) => runtime,
        Err(response) => return response,
    };
    if body.viewer_id.is_some() {
        viewers::sync(&key, &mut runtime, &target.tab);
    }
    drop(runtime);
    target
        .ownership
        .shell_journal()
        .record_human(&target.tab_id, HumanActivityKind::ContextMenu);
    Json(outcome).into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use axum::http::StatusCode;
    use refact_browser::tab_gate::GateUse;
    use refact_browser::{KeyboardDispatch, MouseEventType, PaneMetrics};
    use serde_json::{json, Value};

    use super::super::super::tests::{gate_of, post};
    use super::super::super::PlannedInput;
    use super::super::tab_target::support::{router, send, Site};
    use super::*;

    fn menu(x: f64, y: f64, modifiers: &[&str], source: Option<Source>) -> ContextMenuBody {
        ContextMenuBody {
            runtime_id: "runtime-1".into(),
            tab_id: "tab-1".into(),
            viewer_id: None,
            spatial_revision: None,
            x,
            y,
            modifiers: modifiers.iter().map(|m| (*m).into()).collect(),
            source,
        }
    }

    fn valid() -> Value {
        json!({"runtime_id": "runtime-1", "tab_id": "tab-1", "x": 10.0, "y": 20.0, "modifiers": []})
    }

    fn bytes(value: &Value) -> Vec<u8> {
        value.to_string().into_bytes()
    }

    #[test]
    fn a_pointer_menu_presses_and_releases_the_right_button_at_the_point() {
        let plan = plan_for(&menu(12.5, 34.0, &["Shift"], None), Source::Pointer).unwrap();
        assert!(plan.spatial());
        let mice: Vec<_> = plan
            .events
            .iter()
            .map(|event| match event {
                PlannedInput::Mouse(payload) => payload,
                PlannedInput::Key(_) => panic!("a pointer menu sends no keys"),
            })
            .collect();
        assert_eq!(mice.len(), 3);
        assert_eq!(mice[0].event_type, MouseEventType::Moved);
        for (index, kind, buttons) in [
            (1, MouseEventType::Pressed, 2),
            (2, MouseEventType::Released, 0),
        ] {
            assert_eq!(mice[index].event_type, kind);
            assert_eq!(mice[index].button, Some(MouseButton::Right));
            assert_eq!(mice[index].buttons, Some(buttons));
        }
        assert!(mice
            .iter()
            .all(|m| (m.x, m.y, m.modifiers) == (12.5, 34.0, 8)));
    }

    #[test]
    fn a_keyboard_menu_presses_the_menu_key_and_ignores_the_pointer_position() {
        let body = menu(-5.0, 1e9, &[], Some(Source::Keyboard));
        let plan = plan_for(&body, Source::Keyboard).unwrap();
        assert!(!plan.spatial());
        let keys: Vec<_> = plan
            .events
            .iter()
            .filter_map(|event| match event {
                PlannedInput::Key(KeyboardDispatch::Key(key)) => Some(key),
                _ => None,
            })
            .collect();
        assert!(!keys.is_empty());
        assert!(keys.iter().all(|key| key.code == "ContextMenu"
            && key
                .commands
                .as_ref()
                .is_none_or(|commands| commands.is_empty())));
    }

    #[test]
    fn menu_requests_are_validated_before_anything_is_dispatched() {
        let refused = |body: ContextMenuBody, source| plan_for(&body, source).err().unwrap();
        assert!(refused(menu(-1.0, 0.0, &[], None), Source::Pointer).contains("x must be"));
        assert!(refused(menu(0.0, 20_001.0, &[], None), Source::Pointer).contains("y must be"));
        assert!(
            refused(menu(0.0, 0.0, &["Hyper"], None), Source::Pointer).contains("unknown modifier")
        );
        assert!(refused(menu(0.0, 0.0, &["Hyper"], None), Source::Keyboard)
            .contains("unknown modifier"));
        let five = ["Alt", "Ctrl", "Meta", "Shift", "Alt"];
        assert!(plan_for(&menu(0.0, 0.0, &five, None), Source::Pointer).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_menu_requests_are_refused_before_any_browser_is_needed() {
        let (_app, _project, router) = router().await;
        let mut cases = Vec::new();
        for field in ["runtime_id", "tab_id", "x", "y", "modifiers"] {
            let mut body = valid();
            body.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), body));
        }
        for (field, value) in [
            ("source", json!("touch")),
            ("modifiers", json!(["Hyper"])),
            ("x", json!(-1.0)),
            ("y", json!(1e9)),
            ("x", json!("10")),
            ("viewer_id", json!("bad id!")),
            ("spatial_revision", json!(5)),
            ("extra", json!(true)),
            ("tab_id", json!("")),
        ] {
            let mut body = valid();
            body[field] = value;
            cases.push((format!("bad {field}"), body));
        }
        for (label, body) in cases {
            let (status, reply) = send(&router, "context_menu", bytes(&body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {reply}");
            assert_eq!(reply["code"], "invalid_request", "{label}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_valid_menu_request_needs_a_running_browser_and_honours_shutdown() {
        let (app, _project, router) = router().await;
        let (status, body) = send(&router, "context_menu", bytes(&valid())).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
        let (status, body) = send(&router, "context_menu", bytes(&valid())).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("engine_shutting_down")
            )
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn context_menu_over_http_dispatches_a_trusted_right_click_and_reports_the_hit() {
        let site = Site::open("/shell-contextmenu.html").await;
        let at = |selector: &str, modifiers: Value| {
            let (x, y) = site.center(selector);
            json!({"x": x, "y": y, "modifiers": modifiers})
        };
        let (status, link) = site.call("context_menu", at("#link", json!([]))).await;
        assert_eq!(status, StatusCode::OK, "{link}");
        assert_eq!(
            (link["prevented"].as_bool(), link["timed_out"].as_bool()),
            (Some(false), Some(false))
        );
        assert_eq!(
            link["hit"]["link"],
            json!({"url": "https://example.com/docs?page=1", "text": "Docs link"})
        );
        assert_eq!(
            link["hit"]["frame_url"],
            format!("{}/shell-contextmenu.html", site.base)
        );
        assert_eq!(link["hit"]["can_go_forward"], false);
        assert_eq!(
            link["hit"]["can_go_back"].as_bool(),
            Some(site.eval("String(history.length > 1)") == "true")
        );
        assert_eq!(
            site.eval("JSON.stringify(window.contexts.map((c) => [c.trusted, c.target, c.prevented, c.button, c.shift]))"),
            r#"[[true,"link",false,2,false]]"#
        );

        let (_, prevented) = site
            .call("context_menu", at("#prevented", json!(["Shift"])))
            .await;
        assert_eq!(
            (
                prevented["prevented"].as_bool(),
                prevented["timed_out"].as_bool()
            ),
            (Some(true), Some(false))
        );
        assert!(prevented["hit"]["frame_url"].is_string());
        assert_eq!(
            site.eval("JSON.stringify(window.contexts.slice(-1).map((c) => [c.target, c.prevented, c.shift]))"),
            r#"[["prevented",true,true]]"#
        );

        let (_, editable) = site.call("context_menu", at("#pw", json!([]))).await;
        assert_eq!(
            editable["hit"]["editable"],
            json!({"kind": "input", "is_password": true})
        );

        site.eval("document.getElementById('text').focus(); 0");
        let (status, keyboard) = site
            .call(
                "context_menu",
                json!({"x": 0.0, "y": 0.0, "modifiers": [], "source": "keyboard"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{keyboard}");
        assert_eq!(
            keyboard["hit"]["editable"],
            json!({"kind": "input", "is_password": false})
        );
        assert_eq!(site.eval("window.contexts.slice(-1)[0].target"), "text");

        let before = site.eval("String(window.contexts.length)");
        let mut stale = at("#plain", json!([]));
        stale["spatial_revision"] = json!("999999");
        let (status, refused) = site.call("context_menu", stale).await;
        assert_eq!(
            (status, refused["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_frame")),
            "{refused}"
        );
        assert_eq!(
            site.eval("String(window.contexts.length)"),
            before,
            "nothing was dispatched"
        );

        let key = viewers::TabKey::new(&site.live.ensured.runtime_id, &site.tab_id);
        let size = PaneMetrics {
            width: 800,
            height: 600,
            device_scale_factor: None,
            zoom: 1.0,
        };
        {
            let gate = gate_of(&site.live.ensured.runtime, &site.tab_id).await;
            let _held = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
            viewers::resize(&key, &site.tab, "viewer-a", size, false);
            viewers::resize(&key, &site.tab, "viewer-b", size, true);
        }
        assert!(!viewers::owns(&key, &site.tab, "viewer-a").owner);
        assert!(viewers::owns(&key, &site.tab, "viewer-b").owner);
        let mut viewed = at("#plain", json!([]));
        viewed["viewer_id"] = json!("viewer-a");
        let (status, reply) = site.call("context_menu", viewed).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert!(
            viewers::owns(&key, &site.tab, "viewer-a").owner,
            "an accepted menu request counts as the viewer's interaction"
        );
        assert!(!viewers::owns(&key, &site.tab, "viewer-b").owner);

        let (status, bad_viewer) = site
            .call(
                "context_menu",
                json!({"x": 1.0, "y": 1.0, "modifiers": [], "viewer_id": "bad id!"}),
            )
            .await;
        assert_eq!(
            (status, bad_viewer["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );

        let mut other = valid();
        other.as_object_mut().unwrap().extend(
            json!({"runtime_id": "another-runtime", "tab_id": site.tab_id})
                .as_object()
                .unwrap()
                .clone(),
        );
        let (status, stale_runtime) = post(&site.live.router, "context_menu", other).await;
        assert_eq!(
            (status, stale_runtime["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_runtime"))
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn context_menu_over_http_times_out_conservatively_when_the_page_swallows_the_event() {
        let site = Site::open("/stopper.html").await;
        let (x, y) = site.center("#hit");
        let started = Instant::now();
        let (status, reply) = site
            .call("context_menu", json!({"x": x, "y": y, "modifiers": []}))
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(
            reply,
            json!({"prevented": true, "timed_out": true, "hit": null})
        );
        assert!(started.elapsed() >= Duration::from_millis(300));
        site.stop().await;
    }
}
