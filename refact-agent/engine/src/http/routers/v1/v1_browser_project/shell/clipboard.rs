use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_browser::shell::clipboard::{
    self, CopyAction, CopyError, EditCommand, FocusEmulation, Probe, COPY_TIMEOUT, MAX_COPY_CHARS,
    MAX_PASTE_CHARS, PASTE_SETTLE,
};
use refact_browser::shell::journal::HumanActivityKind;
use refact_browser::{KeyEventPayload, KeyEventType, KeyboardDispatch};
use serde::{Deserialize, Serialize};

use super::super::{blocking_within, Gesture, InputPlan, PlannedInput, RENDERER_DEADLINE};
use super::tab_target::{
    browser_error, confirm_current, fence_document, invalid, resolve, runtime_busy, send_plan,
    take_input_gate, Coordinates, InputGate, TabTarget,
};
use crate::app_state::AppState;

const TRANSACTION_LOCK_WAIT: Duration = Duration::from_secs(3);

impl InputPlan {
    pub(in crate::http::routers::v1::v1_browser_project) fn from_key_events(
        events: Vec<KeyEventPayload>,
    ) -> Self {
        let cleanup_capacity = events
            .iter()
            .filter(|event| event.event_type != KeyEventType::KeyUp)
            .count();
        Self {
            kind: "key",
            events: events
                .into_iter()
                .map(|event| PlannedInput::Key(KeyboardDispatch::Key(event)))
                .collect(),
            cleanup_capacity,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyBody {
    runtime_id: String,
    tab_id: String,
    action: CopyAction,
    spatial_revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasteBody {
    runtime_id: String,
    tab_id: String,
    text: String,
    #[serde(default)]
    html: Option<String>,
    spatial_revision: String,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum PasteMode {
    PasteEvent,
    InsertText,
}

#[derive(Serialize)]
struct PasteReply {
    mode: PasteMode,
}

async fn body_bytes(bytes: Result<Bytes, BytesRejection>) -> Result<Bytes, Response> {
    bytes.map_err(|error| super::error(error.status(), "invalid_request", error.body_text()))
}

async fn take_transaction(
    target: &TabTarget,
    skipped: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, Response> {
    tokio::time::timeout(
        TRANSACTION_LOCK_WAIT,
        clipboard::transaction_lock(&target.ownership).lock_owned(),
    )
    .await
    .map_err(|_| {
        runtime_busy(format!(
            "another clipboard operation is in progress; {skipped}; it is safe to retry"
        ))
    })
}

fn document(revision: &str) -> Option<Coordinates<'_>> {
    Some(Coordinates {
        revision: Some(revision),
    })
}

pub(super) async fn copy(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match body_bytes(bytes).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let body = match super::parse::<CopyBody>(bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let target = match resolve(&app, &body.runtime_id, &body.tab_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let gate = match take_input_gate(&app, &target, "the copy was not sent").await {
        Ok(gate) => gate,
        Err(response) => return response,
    };
    let transaction = match take_transaction(&target, "the copy was not sent").await {
        Ok(transaction) => transaction,
        Err(response) => return response,
    };
    let copied = copy_selection(&app, &target, &gate, body.action, &body.spatial_revision).await;
    drop(transaction);
    drop(gate);
    let copied = match copied {
        Ok(Ok(copied)) => copied,
        Ok(Err(CopyError::TooLarge)) => {
            return invalid(format!(
                "the selection is larger than {MAX_COPY_CHARS} characters and cannot be copied"
            ))
        }
        Err(response) => return response,
    };
    if let Err(response) = confirm_current(&target, "; the copy was sent").await {
        return response;
    }
    target
        .ownership
        .shell_journal()
        .record_human(&target.tab_id, HumanActivityKind::Clipboard);
    Json(copied).into_response()
}

async fn copy_selection(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    action: CopyAction,
    revision: &str,
) -> Result<Result<clipboard::Copied, CopyError>, Response> {
    fence_document(&gate.guard, Some(revision))?;
    let mut probe = Probe::begin(&target.ownership, &target.world, &target.tab_id);
    if let Err(error) = blocking_within(RENDERER_DEADLINE, || {
        probe.arm_copy(&target.world, &target.tab)
    }) {
        blocking_within(RENDERER_DEADLINE, || {
            probe.disarm(&target.world, &target.tab)
        });
        return Err(browser_error(
            &error,
            "the copy was not sent; it is safe to retry",
        ));
    }
    let plan = InputPlan::from_key_events(clipboard::command_events(action.command()));
    let sent = send_plan(app, target, gate, plan, document(revision)).await;
    let copied = match &sent {
        Ok(_) => Some(probe.copied(COPY_TIMEOUT).await),
        Err(_) => None,
    };
    blocking_within(RENDERER_DEADLINE, || {
        probe.disarm(&target.world, &target.tab)
    });
    sent?;
    Ok(copied.unwrap_or(Ok(clipboard::Copied::default())))
}

fn validate_paste(body: &PasteBody) -> Result<(), String> {
    if body.text.chars().count() > MAX_PASTE_CHARS {
        return Err(format!("text must be at most {MAX_PASTE_CHARS} characters"));
    }
    if let Some(html) = &body.html {
        if html.chars().count() > MAX_PASTE_CHARS {
            return Err(format!("html must be at most {MAX_PASTE_CHARS} characters"));
        }
    }
    if body.text.is_empty() && body.html.as_deref().is_none_or(str::is_empty) {
        return Err("there is nothing to paste".into());
    }
    Ok(())
}

pub(super) async fn paste(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match body_bytes(bytes).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let body = match super::parse::<PasteBody>(bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(detail) = validate_paste(&body) {
        return invalid(detail);
    }
    let target = match resolve(&app, &body.runtime_id, &body.tab_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let gate = match take_input_gate(&app, &target, "the paste was not sent").await {
        Ok(gate) => gate,
        Err(response) => return response,
    };
    let transaction = match take_transaction(&target, "the paste was not sent").await {
        Ok(transaction) => transaction,
        Err(response) => return response,
    };
    if let Err(response) = fence_document(&gate.guard, Some(body.spatial_revision.as_str())) {
        return response;
    }
    let focus = FocusEmulation::hold(&target.ownership, &target.tab);
    let mode = paste_text(&app, &target, &gate, &body).await;
    blocking_within(RENDERER_DEADLINE, || drop(focus));
    drop(transaction);
    drop(gate);
    let mode = match mode {
        Ok(mode) => mode,
        Err(response) => return response,
    };
    if let Err(response) = confirm_current(&target, "; the paste was sent").await {
        return response;
    }
    target
        .ownership
        .shell_journal()
        .record_human(&target.tab_id, HumanActivityKind::Clipboard);
    Json(PasteReply {
        mode,
    })
    .into_response()
}

async fn paste_text(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    body: &PasteBody,
) -> Result<PasteMode, Response> {
    let written = blocking_within(RENDERER_DEADLINE, || {
        clipboard::write(
            &target.browser,
            &target.world,
            &target.tab,
            &body.text,
            body.html.as_deref(),
        )
    });
    match written {
        Ok(()) => paste_event(app, target, gate, &body.spatial_revision).await,
        Err(error) => {
            tracing::debug!(%error, "Clipboard write failed; inserting plain text instead");
            insert_text(app, target, gate, &body.text, &body.spatial_revision).await
        }
    }
}

async fn paste_event(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    revision: &str,
) -> Result<PasteMode, Response> {
    let mut probe = Probe::begin(&target.ownership, &target.world, &target.tab_id);
    if let Err(error) = blocking_within(RENDERER_DEADLINE, || {
        probe.arm_paste(&target.world, &target.tab)
    }) {
        blocking_within(RENDERER_DEADLINE, || {
            probe.disarm(&target.world, &target.tab)
        });
        return Err(browser_error(
            &error,
            "the paste was not sent; it is safe to retry",
        ));
    }
    let plan = InputPlan::from_key_events(clipboard::command_events(EditCommand::Paste));
    let sent = send_plan(app, target, gate, plan, document(revision)).await;
    if sent.is_ok() {
        let _ = probe.pasted(PASTE_SETTLE).await;
    }
    blocking_within(RENDERER_DEADLINE, || {
        probe.disarm(&target.world, &target.tab)
    });
    sent.map(|_| PasteMode::PasteEvent)
}

async fn insert_text(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    text: &str,
    revision: &str,
) -> Result<PasteMode, Response> {
    if text.is_empty() {
        return Err(browser_error(
            "clipboard write refused",
            "the paste was not sent; the browser accepted no clipboard data",
        ));
    }
    let plan = InputPlan::new(Gesture::Text(text.to_owned()), 0).map_err(invalid)?;
    send_plan(app, target, gate, plan, document(revision))
        .await
        .map(|_| PasteMode::InsertText)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Instant;

    use axum::http::StatusCode;
    use headless_chrome::protocol::cdp::Emulation;
    use headless_chrome::Tab;
    use refact_browser::shell::clipboard::{
        command_events, focus_holds, transaction_lock, FocusEmulation,
    };
    use refact_browser::shell::journal::HumanActivityKind;
    use refact_browser::tab_gate::{CaptureState, GateUse};
    use serde_json::{json, Value};

    use super::super::super::tests::observe_page;
    use super::super::super::{InputSink, TabInput};
    use super::super::tab_target::support::{router, send, Site};
    use super::*;

    fn bytes(value: &Value) -> Vec<u8> {
        value.to_string().into_bytes()
    }

    fn pasting(text: String, html: Option<String>) -> PasteBody {
        PasteBody {
            runtime_id: "r".into(),
            tab_id: "t".into(),
            text,
            html,
            spatial_revision: "1".into(),
        }
    }

    async fn paste_with(site: &Site, revision: &str, mut body: Value) -> (StatusCode, Value) {
        body["spatial_revision"] = json!(revision);
        site.call("clipboard/paste", body).await
    }

    async fn copy_with(site: &Site, revision: &str, action: &str) -> (StatusCode, Value) {
        site.call(
            "clipboard/copy",
            json!({"action": action, "spatial_revision": revision}),
        )
        .await
    }

    fn select_text(site: &Site, text: &str) {
        site.eval(&format!(
            "(function () {{ var t = document.getElementById('target'); t.value = {text:?}; t.focus(); t.select(); }})(); 0"
        ));
    }

    async fn pasted_by_the_browser(site: &Site) -> String {
        tokio::task::block_in_place(|| {
            site.tab
                .call_method(Emulation::SetFocusEmulationEnabled {
                    enabled: true,
                })
                .unwrap()
        });
        site.eval("(function () { var t = document.getElementById('target'); t.value = ''; t.focus(); })(); 0");
        let (status, reply) = site
            .call(
                "input",
                json!({"kind": "key", "key": "v", "modifiers": ["Ctrl"], "commands": ["paste"]}),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let value = site.eval("document.getElementById('target').value");
                if !value.is_empty() {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the browser pastes what is on its clipboard")
    }

    async fn while_the_page_is_busy_and_the_view_moves(
        site: &Site,
        route: &'static str,
        mut body: Value,
        revision: &str,
    ) -> (StatusCode, Value) {
        let gate = site.gate().await;
        site.eval("setTimeout(() => { const end = Date.now() + 1500; while (Date.now() < end) {} }, 0); 0");
        tokio::time::sleep(Duration::from_millis(100)).await;
        body["spatial_revision"] = json!(revision);
        body.as_object_mut()
            .unwrap()
            .extend(site.fences().as_object().unwrap().clone());
        let request = site.spawn_post(route, body);
        site.wait_for_input_gate().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        gate.invalidate_spatial();
        request.await.unwrap()
    }

    fn assert_stale(status: StatusCode, reply: &Value) {
        assert_eq!(
            (status, reply["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_frame")),
            "{reply}"
        );
        assert_eq!(
            reply["detail"],
            "stale browser frame; the input was not sent"
        );
    }

    fn press_paste(tab: &Tab) {
        let mut input = TabInput(tab);
        for event in command_events(EditCommand::Paste) {
            let _ = input
                .send(PlannedInput::Key(KeyboardDispatch::Key(event)))
                .unwrap();
        }
    }

    #[test]
    fn a_command_plan_sends_the_press_with_its_command_and_reserves_its_release() {
        let plan = InputPlan::from_key_events(command_events(EditCommand::Copy));
        assert_eq!(plan.kind, "key");
        assert!(!plan.spatial());
        assert_eq!(plan.capacity(), 3);
        let keys: Vec<&KeyEventPayload> = plan
            .events
            .iter()
            .map(|event| match event {
                PlannedInput::Key(KeyboardDispatch::Key(key)) => key,
                _ => panic!("a command plan holds key events only"),
            })
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].event_type, KeyEventType::RawKeyDown);
        assert_eq!(keys[0].commands, Some(vec!["copy".to_owned()]));
        assert_eq!(keys[1].event_type, KeyEventType::KeyUp);
        assert_eq!(keys[1].commands, None);
    }

    #[test]
    fn paste_bodies_are_limited_by_characters_not_bytes() {
        assert!(validate_paste(&pasting("é".repeat(MAX_PASTE_CHARS), None)).is_ok());
        assert!(
            validate_paste(&pasting("é".repeat(MAX_PASTE_CHARS + 1), None))
                .unwrap_err()
                .contains("text must be at most")
        );
        assert!(
            validate_paste(&pasting("x".into(), Some("é".repeat(MAX_PASTE_CHARS + 1))))
                .unwrap_err()
                .contains("html must be at most")
        );
        assert!(validate_paste(&pasting(String::new(), None))
            .unwrap_err()
            .contains("nothing to paste"));
        assert!(validate_paste(&pasting(String::new(), Some(String::new()))).is_err());
        assert!(validate_paste(&pasting(String::new(), Some("<b>x</b>".into()))).is_ok());
    }

    #[test]
    fn paste_modes_use_the_contract_spelling() {
        let mode = |mode| {
            serde_json::to_value(PasteReply {
                mode,
            })
            .unwrap()
        };
        assert_eq!(mode(PasteMode::PasteEvent), json!({"mode": "paste_event"}));
        assert_eq!(mode(PasteMode::InsertText), json!({"mode": "insert_text"}));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_clipboard_requests_are_refused_before_any_browser_is_needed() {
        let (app, _project, router) = router().await;
        let copy = json!({"runtime_id": "runtime-1", "tab_id": "tab-1", "action": "copy", "spatial_revision": "1"});
        let paste = json!({"runtime_id": "runtime-1", "tab_id": "tab-1", "text": "hello", "spatial_revision": "1"});
        let mut cases: Vec<(String, &str, Value)> = Vec::new();
        for field in ["runtime_id", "tab_id", "action", "spatial_revision"] {
            let mut body = copy.clone();
            body.as_object_mut().unwrap().remove(field);
            cases.push((format!("copy without {field}"), "clipboard/copy", body));
        }
        for (field, value) in [
            ("action", json!("paste")),
            ("action", json!("Copy")),
            ("extra", json!(1)),
            ("tab_id", json!("bad id!")),
            ("spatial_revision", json!(5)),
            ("spatial_revision", json!(null)),
            ("spatial_revision", json!(["1"])),
            ("spatial_revision", json!(true)),
        ] {
            let mut body = copy.clone();
            body[field] = value;
            cases.push((format!("copy with bad {field}"), "clipboard/copy", body));
        }
        for field in ["runtime_id", "tab_id", "text", "spatial_revision"] {
            let mut body = paste.clone();
            body.as_object_mut().unwrap().remove(field);
            cases.push((format!("paste without {field}"), "clipboard/paste", body));
        }
        for (field, value) in [
            ("text", json!(5)),
            ("text", json!("x".repeat(MAX_PASTE_CHARS + 1))),
            ("text", json!("")),
            ("html", json!(true)),
            ("html", json!("y".repeat(MAX_PASTE_CHARS + 1))),
            ("extra", json!(1)),
            ("spatial_revision", json!(5)),
            ("spatial_revision", json!(null)),
            ("spatial_revision", json!(["1"])),
        ] {
            let mut body = paste.clone();
            body[field] = value;
            cases.push((format!("paste with bad {field}"), "clipboard/paste", body));
        }
        for (label, route, body) in cases {
            let (status, reply) = send(&router, route, bytes(&body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {reply}");
            assert_eq!(reply["code"], "invalid_request", "{label}");
        }
        let (status, reply) = send(&router, "clipboard/paste", vec![b'x'; 70 * 1024]).await;
        assert_eq!(
            (status, reply["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("invalid_request"))
        );
        for (route, body) in [("clipboard/copy", &copy), ("clipboard/paste", &paste)] {
            let (status, reply) = send(&router, route, bytes(body)).await;
            assert_eq!(
                (status, reply["code"].as_str()),
                (StatusCode::NOT_FOUND, Some("not_found")),
                "{route}"
            );
        }
        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
        for (route, body) in [("clipboard/copy", &copy), ("clipboard/paste", &paste)] {
            let (status, reply) = send(&router, route, bytes(body)).await;
            assert_eq!(
                (status, reply["code"].as_str()),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("engine_shutting_down")
                ),
                "{route}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn paste_over_http_delivers_a_trusted_paste_event_and_falls_back_to_insert_text_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let (status, reply) = paste_with(&site, &revision, json!({"text": "hello bridge"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "hello bridge"
        );
        assert_eq!(
            site.eval(
                "JSON.stringify(window.pasteEvents.map((e) => [e.trusted, e.target, e.text]))"
            ),
            r#"[[true,"target","hello bridge"]]"#
        );
        site.eval("window.readResult = 'pending'; navigator.clipboard.readText().then(() => { window.readResult = 'allowed'; }, (e) => { window.readResult = e.name; }); 0");
        observe_page(&site.tab, "window.readResult", "NotAllowedError").await;

        site.eval("document.getElementById('ce').focus(); 0");
        let (status, reply) = paste_with(
            &site,
            &revision,
            json!({"text": "plain part", "html": "<b>bold</b> html part"}),
        )
        .await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        assert_eq!(
            site.eval("document.getElementById('ce').innerHTML"),
            "<b>bold</b> html part"
        );

        let runtime = site.live.ensured.runtime.clone();
        let activity = runtime
            .lock()
            .await
            .ownership
            .shell_journal()
            .human_since(&site.tab_id, 0);
        assert!(
            activity
                .iter()
                .any(|a| a.kind == HumanActivityKind::Clipboard),
            "{activity:?}"
        );

        site.navigate("data:text/html,<input id=t>", &revision)
            .await;
        site.eval("document.getElementById('t').focus(); 0");
        let revision = site.revision().await;
        let (status, reply) = paste_with(&site, &revision, json!({"text": "fallback text"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "insert_text"}))
        );
        assert_eq!(
            site.eval("document.getElementById('t').value"),
            "fallback text"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn copy_over_http_returns_the_selection_or_the_page_data_and_never_a_password_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        let revision = site.revision().await;
        let copy = |action: &'static str| copy_with(&site, &revision, action);

        site.eval("window.selectSource(); 0");
        let (status, selected) = copy("copy").await;
        assert_eq!(status, StatusCode::OK, "{selected}");
        assert_eq!(selected["text"], "Copy this selection text");
        assert!(selected["html"]
            .as_str()
            .unwrap()
            .contains("Copy this selection text"));

        site.eval("window.copyMode = 'page'; window.selectSource(); 0");
        let (_, custom) = copy("copy").await;
        assert_eq!(
            custom,
            json!({"text": "PAGE-COPY-TEXT", "html": "<b>PAGE-COPY-HTML</b>"})
        );
        site.eval("window.copyMode = 'default'; 0");

        select_text(&site, "typed");
        let (_, cut) = copy("cut").await;
        assert_eq!(cut, json!({"text": "typed", "html": null}));
        assert_eq!(site.eval("document.getElementById('target').value"), "");

        site.eval(
            "(function () { var p = document.getElementById('pw'); p.focus(); p.select(); })(); 0",
        );
        let (status, password) = copy("copy").await;
        assert_eq!(
            (status, password),
            (StatusCode::OK, json!({"text": null, "html": null}))
        );
        assert_eq!(site.eval("document.getElementById('pw').value"), "hunter2");

        let runtime = site.live.ensured.runtime.clone();
        let activity = runtime
            .lock()
            .await
            .ownership
            .shell_journal()
            .human_since(&site.tab_id, 0);
        assert!(
            activity
                .iter()
                .any(|a| a.kind == HumanActivityKind::Clipboard),
            "{activity:?}"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn paste_over_http_is_fenced_to_the_document_its_revision_was_read_from_with_real_chrome()
    {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let first = site.revision().await;
        let (status, reply) = paste_with(&site, &first, json!({"text": "SENTINEL"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "SENTINEL"
        );

        site.navigate(
            &format!("{}/shell-clipboard.html?second", site.base),
            &first,
        )
        .await;
        site.eval("document.getElementById('target').focus(); 0");
        let (status, refused) = paste_with(&site, &first, json!({"text": "STALE-ONE"})).await;
        assert_stale(status, &refused);
        assert_eq!(site.eval("document.getElementById('target').value"), "");
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "0");
        assert_eq!(
            pasted_by_the_browser(&site).await,
            "SENTINEL",
            "a refused paste must not have written to the browser clipboard"
        );
        site.eval("document.getElementById('target').value = ''; window.pasteEvents.length = 0; 0");

        let second = site.revision().await;
        let (status, reply) = paste_with(&site, &second, json!({"text": "second document"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "second document"
        );
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "1");

        site.eval("history.pushState({}, '', '?spa'); 0");
        site.wait_until_retired(&second).await;
        let (status, refused) = paste_with(&site, &second, json!({"text": "STALE-TWO"})).await;
        assert_stale(status, &refused);
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "second document"
        );
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "1");
        assert_eq!(
            pasted_by_the_browser(&site).await,
            "second document",
            "a refused paste must not have written to the browser clipboard"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn paste_over_http_rechecks_the_revision_after_waiting_for_the_clipboard_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let (status, reply) = paste_with(&site, &revision, json!({"text": "SENTINEL"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        let (_, _, ownership) = site.parts().await;
        let serial = transaction_lock(&ownership).lock_owned().await;
        let gate = site.gate().await;
        let mut body = site.fences();
        body["text"] = json!("STALE-LOCK");
        body["spatial_revision"] = json!(revision);
        let request = site.spawn_post("clipboard/paste", body);
        site.wait_for_input_gate().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        gate.invalidate_spatial();
        drop(serial);
        let (status, refused) = request.await.unwrap();
        assert_stale(status, &refused);
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "SENTINEL"
        );
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "1");
        assert_eq!(
            pasted_by_the_browser(&site).await,
            "SENTINEL",
            "the request that waited for the clipboard must not have written to it"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn paste_over_http_rechecks_the_revision_right_before_the_key_when_the_page_delayed_the_write_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let (status, reply) = paste_with(&site, &revision, json!({"text": "SENTINEL"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        let (status, refused) = while_the_page_is_busy_and_the_view_moves(
            &site,
            "clipboard/paste",
            json!({"text": "STALE-BUSY"}),
            &revision,
        )
        .await;
        assert_stale(status, &refused);
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "SENTINEL",
            "no paste key may follow a write that finished after the view moved on"
        );
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "1");
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn paste_over_http_rechecks_the_revision_before_the_text_fallback_too_with_real_chrome() {
        let site = Site::open("/shell-clipboard.html").await;
        let first = site.revision().await;
        site.navigate("data:text/html,<input id=t>", &first).await;
        site.eval("document.getElementById('t').focus(); 0");
        let revision = site.revision().await;
        let (status, refused) = while_the_page_is_busy_and_the_view_moves(
            &site,
            "clipboard/paste",
            json!({"text": "STALE-FALLBACK"}),
            &revision,
        )
        .await;
        assert_stale(status, &refused);
        assert_eq!(site.eval("document.getElementById('t').value"), "");
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn copy_and_cut_over_http_are_fenced_to_the_document_their_revision_was_read_from_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        let first = site.revision().await;
        select_text(&site, "typed");
        let (status, cut) = copy_with(&site, &first, "cut").await;
        assert_eq!(
            (status, cut),
            (StatusCode::OK, json!({"text": "typed", "html": null}))
        );
        assert_eq!(site.eval("document.getElementById('target').value"), "");

        site.navigate(
            &format!("{}/shell-clipboard.html?second", site.base),
            &first,
        )
        .await;
        select_text(&site, "keep me");
        let (status, refused) = copy_with(&site, &first, "cut").await;
        assert_stale(status, &refused);
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "keep me"
        );
        assert_eq!(site.eval("String(window.copyEvents.length)"), "0");

        let second = site.revision().await;
        site.eval("history.pushState({}, '', '?spa'); 0");
        site.wait_until_retired(&second).await;
        for action in ["cut", "copy"] {
            let (status, refused) = copy_with(&site, &second, action).await;
            assert_stale(status, &refused);
        }
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "keep me"
        );
        assert_eq!(site.eval("String(window.copyEvents.length)"), "0");
        assert_eq!(
            pasted_by_the_browser(&site).await,
            "typed",
            "a refused copy or cut must not have written to the browser clipboard"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn cut_over_http_rechecks_the_revision_right_before_the_key_when_the_page_delayed_the_arming_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        let revision = site.revision().await;
        select_text(&site, "keep me");
        let (status, refused) = while_the_page_is_busy_and_the_view_moves(
            &site,
            "clipboard/copy",
            json!({"action": "cut"}),
            &revision,
        )
        .await;
        assert_stale(status, &refused);
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "keep me",
            "no cut key may follow arming that finished after the view moved on"
        );
        assert_eq!(site.eval("String(window.copyEvents.length)"), "0");
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn clipboard_requests_report_a_capture_in_flight_before_judging_the_revision_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let gate = site.gate().await;
        let answered = Arc::new(AtomicBool::new(false));
        {
            let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
            assert!(frame.begin_capture(revision.parse().unwrap()));
            frame.leave_capture_pending(Box::new({
                let answered = answered.clone();
                move || {
                    if answered.load(Ordering::Acquire) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }
            }));
        }
        let requests = || {
            [
                (
                    "clipboard/copy",
                    json!({"action": "cut", "spatial_revision": revision}),
                ),
                (
                    "clipboard/paste",
                    json!({"text": "NEVER", "spatial_revision": revision}),
                ),
            ]
        };
        for (route, body) in requests() {
            let (status, reply) = site.call(route, body).await;
            assert_eq!(
                (status, reply["code"].as_str()),
                (StatusCode::CONFLICT, Some("capture_pending")),
                "{route}: {reply}"
            );
        }
        assert_eq!(
            gate.settle_capture(Instant::now() + Duration::from_secs(11)),
            CaptureState::Unresolved
        );
        for (route, body) in requests() {
            let (status, reply) = site.call(route, body).await;
            assert_eq!(
                (status, reply["code"].as_str()),
                (StatusCode::CONFLICT, Some("capture_unresolved")),
                "{route}: {reply}"
            );
            assert!(
                reply["detail"]
                    .as_str()
                    .unwrap()
                    .contains("close and reopen the tab"),
                "{reply}"
            );
        }
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "0");
        assert_eq!(site.eval("String(window.copyEvents.length)"), "0");
        answered.store(true, Ordering::Release);
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn copy_and_cut_over_http_wait_for_a_paste_in_flight_so_the_paste_delivers_its_own_payload_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        let other = site
            .open_peer(&format!("{}/shell-clipboard.html", site.base))
            .await;
        let (browser, world, ownership) = site.parts().await;
        for (action, mode, expected) in [
            (
                "copy",
                "page",
                json!({"text": "PAGE-COPY-TEXT", "html": "<b>PAGE-COPY-HTML</b>"}),
            ),
            ("cut", "default", json!({"text": "theirs", "html": null})),
        ] {
            site.eval(
                "(function () { var t = document.getElementById('target'); t.value = ''; t.focus(); window.pasteEvents.length = 0; })(); 0",
            );
            site.eval_on(
                &other,
                &format!(
                    "(function () {{ window.copyMode = {mode:?}; window.copyEvents.length = 0; var t = document.getElementById('target'); t.value = 'theirs'; t.focus(); t.select(); }})(); 0"
                ),
            );
            let theirs = site.revision_of(&other.tab_id).await;
            let transaction = transaction_lock(&ownership).lock_owned().await;
            let focus = FocusEmulation::hold(&ownership, &site.tab);
            blocking_within(RENDERER_DEADLINE, || {
                clipboard::write(&browser, &world, &site.tab, "MINE", None)
            })
            .unwrap();
            let mut body = site.fences_for(&other.tab_id);
            body["action"] = json!(action);
            body["spatial_revision"] = json!(theirs);
            let request = site.spawn_post("clipboard/copy", body);
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert!(
                !request.is_finished(),
                "{action} on another tab must wait for the paste in flight"
            );
            assert_eq!(
                site.eval_on(&other, "String(window.copyEvents.length)"),
                "0",
                "{action} must not reach its page while the paste is in flight"
            );
            blocking_within(RENDERER_DEADLINE, || press_paste(&site.tab));
            observe_page(&site.tab, "document.getElementById('target').value", "MINE").await;
            drop(focus);
            drop(transaction);
            let (status, copied) = tokio::time::timeout(Duration::from_secs(8), request)
                .await
                .expect("the waiting request completes once the paste is done")
                .unwrap();
            assert_eq!((status, copied), (StatusCode::OK, expected), "{action}");
            assert_eq!(
                site.eval_on(&other, "String(window.copyEvents.length)"),
                "1"
            );
        }
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn an_aborted_paste_releases_the_focus_the_locks_and_the_probe_it_held_with_real_chrome()
    {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("window.swallowPaste = true; document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let (_, _, ownership) = site.parts().await;
        assert_eq!(focus_holds(&ownership), 0);
        let mut body = site.fences();
        body["text"] = json!("ABORTED");
        body["spatial_revision"] = json!(revision);
        let request = site.spawn_post("clipboard/paste", body);
        observe_page(
            &site.tab,
            "document.getElementById('target').value",
            "ABORTED",
        )
        .await;
        assert!(
            !request.is_finished(),
            "the paste still waits for the page to confirm it"
        );
        assert_eq!(
            focus_holds(&ownership),
            1,
            "the focus stays held until the paste ends"
        );
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(
            focus_holds(&ownership),
            0,
            "aborting the paste releases the focus it held"
        );
        assert_eq!(
            site.gate().await.holder(),
            None,
            "aborting the paste releases the tab"
        );
        tokio::time::timeout(
            Duration::from_millis(500),
            transaction_lock(&ownership).lock_owned(),
        )
        .await
        .expect("aborting the paste releases the clipboard lock");
        site.eval("window.swallowPaste = false; document.getElementById('target').value = ''; 0");
        let (status, reply) = paste_with(&site, &revision, json!({"text": "AFTER"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "AFTER"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_clipboard_request_that_cannot_get_the_transaction_lock_in_time_is_runtime_busy_and_sends_nothing_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("(function () { var t = document.getElementById('target'); t.value = 'keep'; t.focus(); t.select(); })(); 0");
        let revision = site.revision().await;
        let (_, _, ownership) = site.parts().await;
        let held = transaction_lock(&ownership).lock_owned().await;
        for (route, body, skipped) in [
            (
                "clipboard/copy",
                json!({"action": "cut", "spatial_revision": revision}),
                "the copy was not sent",
            ),
            (
                "clipboard/paste",
                json!({"text": "NEVER", "spatial_revision": revision}),
                "the paste was not sent",
            ),
        ] {
            let started = Instant::now();
            let (status, reply) =
                tokio::time::timeout(Duration::from_secs(8), site.call(route, body))
                    .await
                    .unwrap_or_else(|_| panic!("{route} must answer within its bound"));
            assert_eq!(
                (status, reply["code"].as_str()),
                (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
                "{route}: {reply}"
            );
            assert!(
                reply["detail"].as_str().unwrap().contains(skipped),
                "{route}: {reply}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{route} took {:?}",
                started.elapsed()
            );
            assert_eq!(site.gate().await.holder(), None, "{route}");
        }
        assert_eq!(site.eval("document.getElementById('target').value"), "keep");
        assert_eq!(
            site.eval("String(window.pasteEvents.length + window.copyEvents.length)"),
            "0"
        );
        drop(held);
        let (status, reply) = paste_with(&site, &revision, json!({"text": "NOW"})).await;
        assert_eq!(
            (status, reply),
            (StatusCode::OK, json!({"mode": "paste_event"}))
        );
        site.stop().await;
    }
}
