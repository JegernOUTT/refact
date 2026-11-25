use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_browser::shell::find::{self, FindAction, FindRequest};
use refact_browser::shell::journal::HumanActivityKind;
use serde::Deserialize;

use super::super::blocking_within;
use super::tab_target::{browser_error, confirm_current, invalid, resolve, take_input_gate};
use crate::app_state::AppState;

const FIND_DEADLINE: Duration = Duration::from_secs(8);
const SKIPPED: &str = "the search was not applied; it is safe to retry";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindBody {
    runtime_id: String,
    tab_id: String,
    query: String,
    match_case: bool,
    whole_word: bool,
    action: FindAction,
    find_seq: u64,
}

pub(super) async fn handle(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(error) => return super::error(error.status(), "invalid_request", error.body_text()),
    };
    let body = match super::parse::<FindBody>(bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request = FindRequest {
        query: body.query,
        match_case: body.match_case,
        whole_word: body.whole_word,
        action: body.action,
        find_seq: body.find_seq,
    };
    if let Err(detail) = request.validate() {
        return invalid(detail);
    }
    let target = match resolve(&app, &body.runtime_id, &body.tab_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let gate = match take_input_gate(&app, &target, SKIPPED).await {
        Ok(gate) => gate,
        Err(response) => return response,
    };
    let result = blocking_within(FIND_DEADLINE, || {
        find::run(&target.ownership, &target.world, &target.tab, &request)
    });
    drop(gate);
    if let Err(response) =
        confirm_current(&target, "; the search was applied to a replaced browser").await
    {
        return response;
    }
    match result {
        Ok(reply) => {
            target
                .ownership
                .shell_journal()
                .record_human(&target.tab_id, HumanActivityKind::Find);
            Json(reply).into_response()
        }
        Err(error) => browser_error(&error, SKIPPED),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use axum::http::StatusCode;
    use refact_browser::shell::journal::HumanActivityKind;
    use refact_browser::tab_gate::GateUse;
    use serde_json::{json, Value};

    use super::super::super::tests::{gate_of, post};
    use super::super::tab_target::support::{router, send, Site};

    fn valid() -> Value {
        json!({
            "runtime_id": "runtime-1", "tab_id": "tab-1", "query": "kiwi",
            "match_case": false, "whole_word": false, "action": "find", "find_seq": 1,
        })
    }

    fn bytes(value: &Value) -> Vec<u8> {
        value.to_string().into_bytes()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_find_requests_are_refused_before_any_browser_is_needed() {
        let (_app, _project, router) = router().await;
        let mut cases = Vec::new();
        for field in [
            "runtime_id",
            "tab_id",
            "query",
            "match_case",
            "whole_word",
            "action",
            "find_seq",
        ] {
            let mut body = valid();
            body.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), body));
        }
        for (field, value) in [
            ("action", json!("previous")),
            ("action", json!("Find")),
            ("find_seq", json!(-1)),
            ("find_seq", json!("1")),
            ("query", json!(5)),
            ("match_case", json!("no")),
            ("query", json!("x".repeat(1001))),
            ("tab_id", json!("not valid!")),
            ("runtime_id", json!("")),
            ("extra", json!(true)),
        ] {
            let mut body = valid();
            body[field] = value;
            cases.push((format!("bad {field}"), body));
        }
        for (label, body) in cases {
            let (status, reply) = send(&router, "find", bytes(&body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {reply}");
            assert_eq!(reply["code"], "invalid_request", "{label}");
        }
        let (status, reply) = send(&router, "find", vec![b'x'; 70 * 1024]).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{reply}");
        assert_eq!(reply["code"], "invalid_request");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_valid_find_request_needs_a_running_browser_and_honours_shutdown() {
        let (app, _project, router) = router().await;
        let (status, body) = send(&router, "find", bytes(&valid())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "not_found");
        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
        let (status, body) = send(&router, "find", bytes(&valid())).await;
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
    async fn find_over_http_counts_cycles_clears_and_fences_with_real_chrome() {
        let site = Site::open("/shell-find.html").await;
        let find = |action: &'static str, find_seq: u64, query: &'static str| {
            site.call(
                "find",
                json!({"query": query, "match_case": false, "whole_word": false, "action": action, "find_seq": find_seq}),
            )
        };
        let (status, first) = find("find", 1, "kiwi").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(
            first,
            json!({"find_seq": 1, "matches": 10, "active": 1, "capped": false})
        );
        assert_eq!(site.eval("String(CSS.highlights.size)"), "2");
        let (_, next) = find("next", 2, "kiwi").await;
        assert_eq!(
            (next["find_seq"].as_u64(), next["active"].as_u64()),
            (Some(2), Some(2))
        );
        let (_, back) = find("prev", 3, "kiwi").await;
        assert_eq!(back["active"], 1);
        let (_, wrapped) = find("prev", 4, "kiwi").await;
        assert_eq!(wrapped["active"], 10);
        let (status, cleared) = find("clear", 5, "").await;
        assert_eq!(
            (status, cleared),
            (
                StatusCode::OK,
                json!({"find_seq": 5, "matches": 0, "active": 0, "capped": false})
            )
        );
        assert_eq!(site.eval("String(CSS.highlights.size)"), "0");

        let runtime = site.live.ensured.runtime.clone();
        let activity = runtime
            .lock()
            .await
            .ownership
            .shell_journal()
            .human_since(&site.tab_id, 0);
        assert!(
            activity.iter().any(|a| a.kind == HumanActivityKind::Find),
            "{activity:?}"
        );

        let gate = gate_of(&runtime, &site.tab_id).await;
        for (use_, holder) in [(GateUse::Tool, "agent"), (GateUse::Frame, "user")] {
            let held = gate.acquire(use_, Instant::now()).unwrap();
            let started = Instant::now();
            let (status, busy) = find("find", 6, "kiwi").await;
            assert_eq!(status, StatusCode::CONFLICT, "{busy}");
            assert_eq!(
                (busy["code"].as_str(), busy["holder"].as_str()),
                (Some("tab_busy"), Some(holder))
            );
            assert!(
                started.elapsed() >= std::time::Duration::from_secs(2),
                "the request waits for the gate first"
            );
            drop(held);
        }
        let (status, again) = find("find", 7, "kiwi").await;
        assert_eq!(
            (status, again["matches"].as_u64()),
            (StatusCode::OK, Some(10))
        );

        let mut other_runtime = site.fences();
        other_runtime["runtime_id"] = json!("another-runtime");
        let mut gone = site.fences();
        gone["tab_id"] = json!("no-such-tab");
        for (fences, expected, code) in [
            (other_runtime, StatusCode::CONFLICT, "stale_runtime"),
            (gone, StatusCode::GONE, "tab_gone"),
        ] {
            let mut body = valid();
            body.as_object_mut()
                .unwrap()
                .extend(fences.as_object().unwrap().clone());
            let (status, reply) = post(&site.live.router, "find", body).await;
            assert_eq!(
                (status, reply["code"].as_str()),
                (expected, Some(code)),
                "{reply}"
            );
        }
        site.stop().await;
    }
}
