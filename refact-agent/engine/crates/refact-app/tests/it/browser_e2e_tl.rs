use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_keepalive_fetch_outlives_navigation_without_stalling_idle() {
    use refact_lsp::refact_browser::{NetworkLoadState, NetworkWaitFilters, UrlMatcher};
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let monitor = case.runtime.network_monitor.clone();
    let target = case.tab.get_target_id();
    let endpoint = case.server.url("/slow-echo?ms=4000&tl=keepalive");
    let matcher = UrlMatcher::exact(&endpoint).unwrap();
    let request_cursor = monitor.request_cursor();
    case.tab
        .evaluate(
            &format!("fetch({endpoint:?}, {{keepalive: true}}); true"),
            false,
        )
        .unwrap();
    let started = monitor
        .wait_for_tab_entry(
            target,
            &matcher,
            &NetworkWaitFilters::default(),
            request_cursor,
            Duration::from_secs(2),
            false,
        )
        .unwrap();
    let request_id = started.request_id.unwrap();
    case.navigate("nav-destination.html");
    monitor
        .wait_for_load_state(
            target,
            NetworkLoadState::Networkidle,
            Duration::from_secs(2),
        )
        .unwrap();
    let entry = monitor
        .network_request_for_tab(target, &request_id)
        .unwrap();
    assert_eq!(
        entry.failure_text, None,
        "committing the new document must not invent a keepalive failure: {entry:?}"
    );
    assert_eq!(
        entry.timing.unwrap().response_end,
        None,
        "destination became idle while the old request was still pending"
    );
    assert!(
        entry.detached,
        "Chrome can stop reporting terminal events after commit"
    );
}

use refact_integrations_rt::integrations::browser_models::parse_browser_action_request;

async fn tl_batch(
    runtime: &Arc<tokio::sync::Mutex<BrowserRuntime>>,
    args: serde_json::Value,
) -> ExecutionReport {
    execute_request_with_runtime(
        runtime.clone(),
        parse_browser_action_request(args).unwrap(),
        &ImagePolicy::default(),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_tap_readback_agrees_with_delivered_pointerup() {
    let Some(mut case) = BrowserCase::start("input-events.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = tl_batch(&runtime, json!({"page_context":"none", "steps":[
        {"action":"eval", "expression":"(() => { const target = document.querySelector('#tap-target'); sessionStorage.removeItem('tl_pointerup'); target.addEventListener('pointerup', e => { sessionStorage.setItem('tl_pointerup', String(e.isTrusted)); const cover = document.createElement('div'); cover.style = 'position:fixed;inset:0;z-index:999999;background:black'; document.body.append(cover); }); })()"},
        {"action":"set_viewport", "width":390, "height":844, "device_scale_factor":1.0, "is_mobile":true, "has_touch":true},
        {"action":"tap", "locator":{"by":"css","value":"#tap-target"}}
    ]})).await;
    assert_eq!(
        case.tab
            .evaluate("sessionStorage.getItem('tl_pointerup')", false)
            .unwrap()
            .value,
        Some(json!("true")),
        "Chrome must deliver trusted pointerup before changing the hit target: {report:?}"
    );
    assert_eq!(
        case.tab
            .evaluate("window.recorded.tap.join(',')", false)
            .unwrap()
            .value,
        Some(json!("touchstart")),
        "the later touchend must still be blocked"
    );
    assert!(
        report.steps[2].ok,
        "a delivered tap must not be downgraded: {:?}",
        report.steps[2]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_har_filters_against_unmasked_query_and_keeps_artifact_masked() {
    let Some(mut case) = BrowserCase::start("states.html").await else {
        return;
    };
    case.setup_world();
    let raw_url = case.server.url("/api/data?token=tl-har-fixture-secret");
    let other_url = case.server.url("/api/data?token=tl-har-nonmatch");
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = tl_batch(&runtime, json!({"page_context":"none", "steps":[
        {"action":"start_har_recording", "mode":"full", "content":"omit", "url_filter":raw_url},
        {"action":"eval", "expression":format!("Promise.all([fetch({raw_url:?}),fetch({other_url:?})]).then(async rs => Promise.all(rs.map(r => r.text())))")},
        {"action":"wait_for_load_state", "state":"networkidle", "timeout_ms":3000},
        {"action":"stop_har_recording"}
    ]})).await;
    assert!(report.ok, "{:?}", report.steps);
    let path = report.steps[3].data.as_ref().unwrap()["artifact"]["path"]
        .as_str()
        .unwrap();
    let bytes = std::fs::read(path).unwrap();
    let har: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let entries = har["log"]["entries"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "only the exact raw query should match: {har}"
    );
    assert!(entries[0]["request"]["url"]
        .as_str()
        .is_some_and(|url| url.starts_with(&case.server.url("/api/data?[REDACTED]"))));
    assert_eq!(entries[0]["response"]["status"], 200);
    let artifact = String::from_utf8(bytes).unwrap();
    assert!(!artifact.contains("tl-har-fixture-secret") && !artifact.contains("tl-har-nonmatch"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_search_ref_beyond_output_cap_is_explicitly_invalidated() {
    let Some(mut case) = BrowserCase::start("g1-large-list.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = tl_batch(&runtime, json!({"page_context":"snapshot", "steps":[
        {"action":"search_snapshot", "pattern":"^Row 5999$", "regex":true},
        {"action":"eval", "expression":"(() => { const original = document.querySelector('#rows button:last-child'); original.textContent = 'Original renamed'; const decoy = original.cloneNode(true); decoy.textContent = 'Row 5999'; document.querySelector('#rows').prepend(decoy); history.pushState(null, '', '?tl=changed'); return original.isConnected; })()"}
    ]})).await;
    assert!(
        report.ok
            && report
                .page
                .as_ref()
                .and_then(|page| page.snapshot.as_ref())
                .is_some(),
        "managed batch must capture the changed page: {:?}",
        report.steps
    );
    let data = report.steps[0].data.as_ref().unwrap();
    assert!(data["searched_nodes"].as_u64().unwrap() >= 6000);
    let matches = data["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    let reference = &matches[0]["reference"];
    let result = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"get_text", "locator":{"by":"ref","value":reference}}
        ]}),
    )
    .await;
    assert!(
        !result.ok,
        "a stale ref must not resolve to a same-name decoy: {:?}",
        result.steps
    );
    let error = result.steps[0].error.as_deref().unwrap();
    assert!(
        error.contains(reference.as_str().unwrap())
            && error.contains("stale")
            && error.contains("search_snapshot again"),
        "{error}"
    );
    let fresh = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"search_snapshot", "pattern":"^Original renamed$", "regex":true}
        ]}),
    )
    .await;
    let fresh_ref = &fresh.steps[0].data.as_ref().unwrap()["matches"][0]["reference"];
    assert!(fresh_ref.is_string() && fresh_ref != reference);
    let result = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"get_text", "locator":{"by":"ref","value":fresh_ref}}
        ]}),
    )
    .await;
    assert!(
        result.ok,
        "re-search must restore an actionable ref: {:?}",
        result.steps
    );
    assert_eq!(
        result.steps[0].data.as_ref().unwrap()["text"],
        "Original renamed"
    );
}

type TlRuntime = Arc<tokio::sync::Mutex<BrowserRuntime>>;

const TL_PROFILE_PROBE: &str =
    "JSON.stringify([innerWidth, innerHeight, devicePixelRatio, navigator.userAgent])";

fn probed_profile(report: &ExecutionReport, step: usize) -> serde_json::Value {
    serde_json::from_str(
        report.steps[step].data.as_ref().unwrap()["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap()
}

fn assert_desktop_profile(value: &serde_json::Value, context: &str) {
    let desktop = refact_lsp::refact_browser::devices::lookup("desktop").unwrap();
    assert_eq!(value[0], desktop.viewport.width, "{context}: {value}");
    assert_eq!(value[1], desktop.viewport.height, "{context}: {value}");
    assert_eq!(
        value[2], desktop.viewport.device_scale_factor,
        "{context}: {value}"
    );
    assert_eq!(value[3], desktop.user_agent.as_str(), "{context}: {value}");
}

async fn tl_eval_value(runtime: &TlRuntime, expression: &str) -> serde_json::Value {
    let report = tl_batch(
        runtime,
        json!({"page_context":"none", "steps":[{"action":"eval", "expression":expression}]}),
    )
    .await;
    assert!(report.ok, "{report:?}");
    report.steps[0].data.as_ref().unwrap()["value"].clone()
}

async fn tl_arm_busy_page(tab: &Tab, busy_ms: u64) -> std::time::Instant {
    let armed = tab
        .evaluate(&format!("window.__busy({busy_ms})"), false)
        .unwrap();
    assert_eq!(armed.value, Some(json!("armed")), "{armed:?}");
    let armed_at = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(150)).await;
    armed_at
}

async fn tl_busy_page_state(
    runtime: &TlRuntime,
    armed_at: std::time::Instant,
    busy_ms: u64,
) -> serde_json::Value {
    tokio::time::sleep_until(tokio::time::Instant::from_std(
        armed_at + Duration::from_millis(busy_ms + 700),
    ))
    .await;
    let state = tl_batch(
        runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression":"JSON.stringify({loopDone: window.__loopDone, agentRan: window.__agentRanAt !== null, freedAt: window.__freedAt ?? null})"}
        ]}),
    )
    .await;
    assert!(
        state.ok,
        "the tab must stay usable once the page is free again: {state:?}"
    );
    serde_json::from_str(
        state.steps[0].data.as_ref().unwrap()["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_eval_deadline_on_a_busy_page_never_terminates_the_pages_own_script() {
    let Some(mut case) = BrowserCase::start("tl-busy-page.html").await else {
        return;
    };
    case.setup_world();
    let tab = case.tab.clone();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let armed_at = tl_arm_busy_page(&tab, 5_000).await;
    let started = std::time::Instant::now();
    let busy = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression":"window.__agentRanAt = performance.now(); 'agent-side-effect'", "timeout_ms":600}
        ]}),
    )
    .await;
    let elapsed = started.elapsed();
    let state = tl_busy_page_state(&runtime, armed_at, 5_000).await;
    assert_eq!(
        state["loopDone"], true,
        "the agent's eval deadline must not kill the page's own running script: {busy:?}"
    );
    assert_eq!(
        state["agentRan"], true,
        "the queued eval still runs once the page is free, so the report has to say it may: {busy:?}"
    );
    assert!(!busy.ok, "{busy:?}");
    assert!(elapsed < Duration::from_secs(5), "eval waited {elapsed:?}");
    assert_eq!(
        busy.steps[0].outcome.as_deref(),
        Some("effect_unknown"),
        "{busy:?}"
    );
    let recovery = busy
        .recovery
        .as_ref()
        .expect("an unknown effect is a recovery");
    assert!(
        recovery.effect_unknown && !recovery.retry_safe && !recovery.state_lost,
        "{recovery:?}"
    );
    let error = busy.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("may still run"), "{error}");
    assert!(!error.contains("terminated"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_poll_deadlines_on_a_busy_page_never_terminate_the_pages_own_script() {
    let Some(mut case) = BrowserCase::start("tl-busy-page.html").await else {
        return;
    };
    case.setup_world();
    let tab = case.tab.clone();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for (label, step) in [
        (
            "wait_for_function",
            json!({"action":"wait_for_function", "expression":"window.__loopDone === 'never'", "timeout_ms":600}),
        ),
        (
            "expect_poll",
            json!({"action":"expect_poll", "expression":"window.__loopDone", "expected":"never", "matcher":"equals", "timeout_ms":600}),
        ),
    ] {
        let armed_at = tl_arm_busy_page(&tab, 4_000).await;
        let report = tl_batch(&runtime, json!({"page_context":"none", "steps":[step]})).await;
        let state = tl_busy_page_state(&runtime, armed_at, 4_000).await;
        assert_eq!(
            state["loopDone"], true,
            "{label}: a poll deadline must not kill the page's own running script: {report:?}"
        );
        assert!(!report.ok, "{label}: {report:?}");
        let error = report.steps[0].error.as_deref().unwrap_or_default();
        assert!(!error.contains("terminated"), "{label}: {error}");
        assert!(error.contains("busy"), "{label}: {error}");
        assert_eq!(
            report.steps[0].outcome.as_deref(),
            Some("effect_unknown"),
            "{label}: a poll that never reached a busy page may run later: {report:?}"
        );
        let recovery = report
            .recovery
            .as_ref()
            .unwrap_or_else(|| panic!("{label}: an unknown effect is a recovery: {report:?}"));
        assert!(
            recovery.effect_unknown && !recovery.retry_safe && !recovery.state_lost,
            "{label}: {recovery:?}"
        );
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn assert_returned_after_page_freed(
    freed_at_ms: u64,
    returned_at_ms: u64,
    report: &ExecutionReport,
) {
    assert!(
        returned_at_ms >= freed_at_ms,
        "the batch returned {}ms before the page freed up, so the race was never hit: {report:?}",
        freed_at_ms.saturating_sub(returned_at_ms)
    );
}

#[test]
fn the_race_oracle_accepts_a_batch_that_returned_once_the_page_was_free() {
    assert_returned_after_page_freed(1_000, 1_000, &ExecutionReport::default());
    assert_returned_after_page_freed(1_000, 1_150, &ExecutionReport::default());
}

#[test]
#[should_panic(expected = "the race was never hit")]
fn the_race_oracle_rejects_a_batch_that_returned_before_the_page_was_free() {
    assert_returned_after_page_freed(1_300, 1_000, &ExecutionReport::default());
}

const TL_EVAL_TIMEOUT_MS: u64 = 600;
const TL_EVAL_SETTLE_GRACE_MS: u64 = 1_000;
const TL_PRE_STEP_PAGE_PROBE_MS: u64 = 250;
const TL_BUSY_PROBE_WINDOW_MS: u64 = 300;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_eval_the_page_runs_just_after_its_deadline_is_still_an_unknown_effect() {
    let Some(mut case) = BrowserCase::start("tl-busy-page.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    assert_eq!(tl_eval_value(&runtime, "1 + 1").await, 2);
    let busy_ms = TL_PRE_STEP_PAGE_PROBE_MS
        + TL_EVAL_TIMEOUT_MS
        + TL_EVAL_SETTLE_GRACE_MS
        + TL_BUSY_PROBE_WINDOW_MS / 2;
    let arm_busy_page = format!(
        "window.__busy({busy_ms}); window.addEventListener('message', function freed(event) {{ if (event.data !== 'tl-busy') return; window.removeEventListener('message', freed); window.__freedAt = Date.now(); }}); 'armed'"
    );
    let armed_at = std::time::Instant::now();
    let late = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression":arm_busy_page},
            {"action":"eval", "expression":"window.__agentRanAt = performance.now(); 'agent-side-effect'", "timeout_ms":TL_EVAL_TIMEOUT_MS}
        ]}),
    )
    .await;
    let returned_at_ms = unix_ms();
    let state = tl_busy_page_state(&runtime, armed_at, busy_ms).await;
    assert_eq!(late.steps.len(), 2, "{late:?}");
    assert!(
        late.steps[0].ok,
        "the page was armed inside the batch: {late:?}"
    );
    assert_eq!(
        state["agentRan"], true,
        "the page freed up shortly after the deadline and ran the queued eval: {late:?}"
    );
    assert!(!late.ok, "{late:?}");
    let freed_at_ms = state["freedAt"]
        .as_u64()
        .expect("the busy loop records when it ended");
    assert_returned_after_page_freed(freed_at_ms, returned_at_ms, &late);
    assert_eq!(
        late.steps[1].outcome.as_deref(),
        Some("effect_unknown"),
        "an eval that ran after its deadline must not read as a promise left pending: {late:?}"
    );
    let recovery = late
        .recovery
        .as_ref()
        .expect("an unknown effect is a recovery");
    assert!(
        recovery.effect_unknown && !recovery.retry_safe && !recovery.state_lost,
        "{recovery:?}"
    );
    let error = late.steps[1].error.as_deref().unwrap_or_default();
    assert!(error.contains("may still run"), "{error}");
    assert!(!error.contains("left pending"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_staged_calls_leave_nothing_behind_for_failing_predicates() {
    let Some(mut case) = BrowserCase::start("tl-poll-frames.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for (label, expression) in [
        ("a throwing predicate", "el => { throw new Error('boom'); }"),
        ("a predicate that does not compile", "el => {"),
    ] {
        let failed = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"wait_for_function", "locator":{"by":"css", "value":"#top"},
                 "expression":expression, "timeout_ms":800}
            ]}),
        )
        .await;
        assert!(!failed.ok, "{label}: {failed:?}");
        let left = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"eval", "expression":"JSON.stringify(Object.getOwnPropertyNames(window).filter(name => name.startsWith('__refact_staged_')))"}
            ]}),
        )
        .await;
        assert!(left.ok, "{label}: {left:?}");
        assert_eq!(
            left.steps[0].data.as_ref().unwrap()["value"],
            "[]",
            "{label}: the staging slot must not outlive the call"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_the_staging_slot_is_gone_before_the_predicate_runs() {
    let Some(mut case) = BrowserCase::start("tl-poll-frames.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"wait_for_function", "locator":{"by":"css", "value":"#top"},
             "expression":"el => Object.getOwnPropertyNames(window).every(name => !name.startsWith('__refact_staged_'))",
             "timeout_ms":800}
        ]}),
    )
    .await;
    assert!(
        report.ok,
        "the predicate must not see the slot that carried its element: {report:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_staged_polls_do_not_run_through_overridable_page_built_ins() {
    let Some(mut case) = BrowserCase::start("tl-hostile-builtins.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    assert_eq!(tl_eval_value(&runtime, "window.__canary").await, "live");
    let baseline = tl_eval_value(&runtime, "window.__seen.length")
        .await
        .as_u64()
        .unwrap();
    assert!(baseline >= 1, "the page spies must be live: {baseline}");

    let polled = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"wait_for_function", "locator":{"by":"css", "value":"#target"},
             "expression":"el => el.id === 'target'", "timeout_ms":800},
            {"action":"expect", "locator":{"by":"css", "value":"#target"},
             "matcher":{"type":"to_have_js_property", "name":"id", "expected":"target"},
             "timeout_ms":800}
        ]}),
    )
    .await;
    assert!(polled.ok, "{polled:?}");

    let observed = tl_eval_value(
        &runtime,
        &format!("JSON.stringify(window.__seen.slice({baseline}))"),
    )
    .await;
    assert_eq!(
        observed, "[]",
        "the staged calls must not go through Function.prototype.apply/call, JSON.parse, Reflect.apply, Object.defineProperty or Reflect.defineProperty"
    );
    assert_eq!(
        tl_eval_value(
            &runtime,
            &format!(
                "Function.prototype.call.call(function () {{}}, null) === undefined && window.__seen.length > {baseline}"
            ),
        )
        .await,
        true,
        "the spies still observe page-world calls"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_staged_predicates_see_the_pages_own_globals() {
    let Some(mut case) = BrowserCase::start("tl-hostile-builtins.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"wait_for_function", "locator":{"by":"css", "value":"#target"},
             "expression":"el => target === 'page-target' && slot === 'page-slot' && args === 'page-args'",
             "timeout_ms":800}
        ]}),
    )
    .await;
    assert!(
        report.ok,
        "a predicate must resolve names against the page, not against the engine's wrapper: {report:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_pending_promise_eval_says_it_may_still_settle() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let pending = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression":"new Promise(() => {})", "timeout_ms":600}
        ]}),
    )
    .await;
    assert!(!pending.ok, "{pending:?}");
    assert!(pending.recovery.is_none(), "{pending:?}");
    let error = pending.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("left pending"), "{error}");
    assert!(error.contains("may still settle later"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_runaway_predicates_on_main_and_iframe_elements_are_stopped_inside_the_page() {
    let Some(mut case) = BrowserCase::start("tl-poll-frames.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for (label, locator) in [
        ("main frame", json!({"by":"css", "value":"#top"})),
        (
            "iframe",
            json!({"by":"css", "value":"#inner", "frames":[{"by":"css", "value":"#fr"}]}),
        ),
    ] {
        let started = std::time::Instant::now();
        let runaway = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"wait_for_function", "locator":locator,
                 "expression":"el => { while (true) {} }", "timeout_ms":800}
            ]}),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(!runaway.ok, "{label}: {runaway:?}");
        assert!(elapsed < Duration::from_secs(5), "{label}: {elapsed:?}");
        let error = runaway.steps[0].error.as_deref().unwrap_or_default();
        assert!(error.contains("still running"), "{label}: {error}");
        assert!(error.contains("terminated"), "{label}: {error}");
        assert!(!error.contains("-3260"), "{label}: {error}");
        assert!(runaway.recovery.is_none(), "{label}: {runaway:?}");
        let alive = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"eval", "expression":"1 + 1"}
            ]}),
        )
        .await;
        assert!(alive.ok, "{label}: the tab must stay usable: {alive:?}");
        assert_eq!(alive.steps[0].data.as_ref().unwrap()["value"], 2);
    }
    let spinning = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"expect", "locator":{"by":"css", "value":"#top"},
             "matcher":{"type":"to_have_js_property", "name":"spin", "expected":"x"},
             "timeout_ms":800}
        ]}),
    )
    .await;
    assert!(!spinning.ok, "{spinning:?}");
    let error = spinning.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("still running"), "{error}");
    assert!(!error.contains("-32000"), "{error}");
    assert!(spinning.recovery.is_none(), "{spinning:?}");
    let alive = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression":"1 + 1"}
        ]}),
    )
    .await;
    assert!(
        alive.ok,
        "a looping getter must not hang the tab: {alive:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_staging_cannot_be_hijacked_through_replaced_page_globals() {
    let Some(mut case) = BrowserCase::start("tl-hostile-staging.html").await else {
        return;
    };
    case.setup_world();
    let page = case.server.url("tl-hostile-staging.html");
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for mode in [
        "Object.defineProperty",
        "Reflect.defineProperty",
        "globalThis",
    ] {
        let loaded = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"navigate", "url": page}
            ]}),
        )
        .await;
        assert!(loaded.ok, "{mode}: {loaded:?}");
        assert_eq!(
            tl_eval_value(&runtime, "window.__intercepted.length").await,
            0,
            "{mode}: a fresh document starts unhijacked"
        );
        assert_eq!(
            tl_eval_value(&runtime, &format!("window.__hijack({mode:?})")).await,
            format!("hijacked {mode}")
        );
        assert_eq!(
            tl_eval_value(&runtime, &format!("window.__control({mode:?})")).await,
            "decoy",
            "{mode}: the hijack is live, a page-world stager is redirected to the decoy"
        );
        let baseline = tl_eval_value(&runtime, "window.__intercepted.length")
            .await
            .as_u64()
            .unwrap();
        assert!(
            baseline >= 1,
            "{mode}: the control must be seen: {baseline}"
        );

        let polled = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"wait_for_function", "locator":{"by":"css", "value":"#target"},
                 "expression":"el => el.id === 'target'", "timeout_ms":800},
                {"action":"expect", "locator":{"by":"css", "value":"#target"},
                 "matcher":{"type":"to_have_js_property", "name":"id", "expected":"target"},
                 "timeout_ms":800}
            ]}),
        )
        .await;
        assert!(
            polled.ok,
            "{mode}: the predicate must get the element it was staged for, not what the page swapped in: {polled:?}"
        );
        assert_eq!(
            tl_eval_value(
                &runtime,
                &format!("JSON.stringify(window.__intercepted.slice({baseline}))"),
            )
            .await,
            "[]",
            "{mode}: the page must not see the staging"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_staged_string_arguments_arrive_unchanged() {
    let Some(mut case) = BrowserCase::start("tl-poll-frames.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for name in [
        "plain",
        "quote\"slash\\",
        "line\nbreak\r\ttab",
        "separators\u{2028}\u{2029}",
        "</script><!--",
        "__proto__",
        "constructor",
        "emoji😀ünï",
    ] {
        let defined = tl_eval_value(
            &runtime,
            &format!(
                "Object.defineProperty(document.querySelector('#top'), {}, {{ value: 'arrived', configurable: true }}); 'defined'",
                serde_json::to_string(name).unwrap()
            ),
        )
        .await;
        assert_eq!(defined, "defined", "{name:?}");
        let read = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"expect", "locator":{"by":"css", "value":"#top"},
                 "matcher":{"type":"to_have_js_property", "name":name, "expected":"arrived"},
                 "timeout_ms":800}
            ]}),
        )
        .await;
        assert!(
            read.ok,
            "{name:?} must reach the page exactly as it was sent: {read:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_per_chat_session_opens_desktop_tabs_and_reset_returns_to_that_profile() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let server = FixtureServer::start().await.unwrap();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(
        crate::browser_common::launch_chat_session(profile.path(), "tl-chat-session"),
    ));
    let opened = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"open_tab", "url": server.url("states.html")},
            {"action":"eval", "expression": TL_PROFILE_PROBE}
        ]}),
    )
    .await;
    assert!(opened.ok, "{opened:?}");
    assert_desktop_profile(
        &probed_profile(&opened, 1),
        "a per-chat session opens desktop tabs without a device",
    );
    assert!(
        !opened.steps[0].summary.contains("native"),
        "{:?}",
        opened.steps[0]
    );

    let reset = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"set_viewport", "width":703, "height":517, "device_scale_factor":1},
            {"action":"set_user_agent", "user_agent":"TL Fixture/1"},
            {"action":"reset"},
            {"action":"eval", "expression": TL_PROFILE_PROBE}
        ]}),
    )
    .await;
    assert!(reset.ok, "{reset:?}");
    assert_desktop_profile(
        &probed_profile(&reset, 3),
        "reset returns to the session's launch profile",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_chat_session_reconnects_with_its_desktop_profile_intact() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let server = FixtureServer::start().await.unwrap();
    let runtime = crate::browser_common::launch_chat_session(profile.path(), "tl-reconnect-chat");
    let epoch = runtime.ownership.connection_epoch();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(runtime));
    let opened = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"open_tab", "url": server.url("states.html")},
            {"action":"eval", "expression": TL_PROFILE_PROBE}
        ]}),
    )
    .await;
    assert!(opened.ok, "{opened:?}");
    assert_desktop_profile(&probed_profile(&opened, 1), "before the connection drops");

    let outcome = {
        let mut runtime = runtime.lock().await;
        runtime.checkpoint_document_identity().unwrap();
        runtime.browser.disconnect_transport();
        runtime.reconnect_same_process().unwrap_or_else(|error| {
            panic!("a live per-chat session must reattach to its Chrome: {error}")
        })
    };
    assert!(outcome.same_state_verified, "{outcome:?}");
    assert_eq!(outcome.connection_epoch, epoch + 1);

    let next = tl_batch(
        &runtime,
        json!({"page_context":"none", "steps":[
            {"action":"eval", "expression": TL_PROFILE_PROBE}
        ]}),
    )
    .await;
    assert!(next.ok, "{next:?}");
    assert_desktop_profile(
        &probed_profile(&next, 0),
        "the launch profile is engine state and survives the reattachment",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_project_runtime_keeps_the_native_launch_profile() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    fn no_wake() {}
    let profile = tempdir().unwrap();
    let mut runtime = BrowserRuntime::launch(
        profile.path().to_path_buf(),
        e2e_launch_options(discover_chrome()),
    )
    .unwrap();
    runtime.enable_project_visibility(Arc::new(std::sync::atomic::AtomicBool::new(false)), no_wake);
    runtime.reattach("project-browser:tl-native");
    refact_lsp::refact_browser::setup_recording_for_runtime(&mut runtime).unwrap();
    let launch = runtime
        .launch_emulation
        .as_ref()
        .expect("recorded at creation");
    assert!(!launch.has_overrides(), "{launch:?}");
    let tab = runtime
        .get_active_tab()
        .expect("the primary tab is adopted");
    let width = tab.evaluate("innerWidth", false).unwrap().value;
    assert_ne!(width, Some(json!(1440)), "project tabs stay native");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn tl_scoped_search_counts_only_frames_inside_the_searched_subtree() {
    let Some(mut case) = BrowserCase::start("tl-scoped-frames.html").await else {
        return;
    };
    case.setup_world();
    let runtime: TlRuntime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let scope_ref = |report: &ExecutionReport, name: &str| -> String {
        report.steps[0].data.as_ref().unwrap()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|found| found["name"] == name)
            .unwrap_or_else(|| panic!("no {name} in {report:?}"))["reference"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let insert_late_frame = "document.querySelector('[aria-label=\"Late scope\"]').append(document.createElement('iframe')); 'inserted'";
    for (name, complete, before) in [
        ("Plain scope", true, None),
        ("Framed scope", false, None),
        ("Nested scope", false, None),
        ("Open shadow scope", false, None),
        ("Closed shadow scope", false, None),
        ("Pending scope", false, None),
        ("Late scope", true, None),
        ("Late scope", false, Some(insert_late_frame)),
    ] {
        if let Some(before) = before {
            assert_eq!(tl_eval_value(&runtime, before).await, "inserted");
        }
        let found = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"search_snapshot", "pattern":"scope", "include_frames":true}
            ]}),
        )
        .await;
        assert!(found.ok, "{found:?}");
        let subtree = scope_ref(&found, name);
        let scoped = tl_batch(
            &runtime,
            json!({"page_context":"none", "steps":[
                {"action":"search_snapshot", "pattern":".", "regex":true, "subtree":subtree, "include_frames":true}
            ]}),
        )
        .await;
        assert!(scoped.ok, "{name}: {scoped:?}");
        let data = scoped.steps[0].data.as_ref().unwrap();
        assert_eq!(
            data["complete"], complete,
            "{name}: only frames inside the searched subtree make it incomplete: {data}"
        );
        assert_eq!(data["truncated"], !complete, "{name}: {data}");
        let reasons = data["incomplete"].as_array().unwrap();
        assert_eq!(
            reasons.iter().any(|reason| reason
                .as_str()
                .is_some_and(|reason| reason.contains("child frames inside a scoped subtree"))),
            !complete,
            "{name}: {data}"
        );
        let warned = data["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|warning| warning.contains("Frame expansion omitted"))
            })
        });
        assert_eq!(
            warned, !complete,
            "{name}: the omission warning belongs to subtrees that hold frames: {data}"
        );
    }
}
