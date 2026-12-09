use super::*;

type TestRuntime = Arc<tokio::sync::Mutex<BrowserRuntime>>;

async fn batch(
    runtime: &TestRuntime,
    target: Option<&Tab>,
    steps: serde_json::Value,
) -> ExecutionReport {
    use refact_integrations_rt::integrations::browser_models::parse_browser_action_request;
    let mut args = json!({"steps": steps, "page_context":"none", "network":"none"});
    if let Some(tab) = target {
        args["target"] = json!({"type":"id", "id":tab.get_target_id()});
    }
    execute_request_with_runtime(
        runtime.clone(),
        parse_browser_action_request(args).unwrap(),
        &ImagePolicy::browser_capture(),
    )
    .await
    .unwrap()
}

async fn ok_batch(
    runtime: &TestRuntime,
    target: Option<&Tab>,
    steps: serde_json::Value,
) -> ExecutionReport {
    let report = batch(runtime, target, steps).await;
    assert!(report.ok, "{report:?}");
    report
}

fn eval(tab: &Tab, js: &str) -> serde_json::Value {
    let response = tab
        .evaluate(&format!("JSON.stringify(({js}))"), false)
        .unwrap();
    serde_json::from_str(
        response
            .value
            .as_ref()
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("no value for {js}: {response:?}")),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn empty_media_clears_all_live_overrides() {
    let Some(case) = BrowserCase::start("input-events.html").await else {
        return;
    };
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let js =
        "[matchMedia('print').matches, matchMedia('(prefers-reduced-motion: reduce)').matches]";
    let initial = eval(&case.tab, js);
    ok_batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"emulate_media", "media":"print", "reduced_motion":"reduce"}]),
    )
    .await;
    assert_eq!(eval(&case.tab, js), json!([true, true]));
    ok_batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"emulate_media"}]),
    )
    .await;
    assert_eq!(
        eval(&case.tab, js),
        initial,
        "empty emulate_media must undo both overrides"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn reset_restores_session_start_viewport_and_user_agent() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(
        crate::browser_common::launch_chat_session(profile.path(), "g2-session-start"),
    ));
    let server = FixtureServer::start().await.unwrap();
    ok_batch(
        &runtime,
        None,
        json!([{"action":"open_tab", "url":server.url("input-events.html")}]),
    )
    .await;
    let a = runtime.lock().await.get_active_tab().unwrap();
    ok_batch(
        &runtime,
        None,
        json!([{"action":"open_tab", "url":server.url("states.html")}]),
    )
    .await;
    let b = runtime.lock().await.get_active_tab().unwrap();
    let js = "[innerWidth, innerHeight, devicePixelRatio, navigator.userAgent]";
    let initial = eval(&a, js);
    assert_eq!(
        initial.as_array().unwrap()[..3],
        [json!(1440), json!(900), json!(2)]
    );
    assert_eq!(eval(&b, js), initial);
    ok_batch(
        &runtime,
        Some(&a),
        json!([
            {"action":"set_viewport", "width":703, "height":517, "device_scale_factor":1},
            {"action":"set_user_agent", "user_agent":"G2 Fixture/1"}
        ]),
    )
    .await;
    assert_eq!(eval(&a, js), json!([703, 517, 1, "G2 Fixture/1"]));
    ok_batch(&runtime, Some(&a), json!([{"action":"reset"}])).await;
    assert_eq!(
        eval(&a, js),
        initial,
        "tab A must return to session-start emulation"
    );
    assert_eq!(
        eval(&b, js),
        initial,
        "tab B must return to session-start emulation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn launch_user_agent_survives_locale_and_unrelated_context_changes() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(
        crate::browser_common::launch_chat_session(profile.path(), "g2-launch-user-agent"),
    ));
    let server = FixtureServer::start().await.unwrap();
    ok_batch(
        &runtime,
        None,
        json!([{"action":"open_tab", "url":server.url("states.html")}]),
    )
    .await;
    let tab = runtime.lock().await.get_active_tab().unwrap();
    let launch_ua = eval(&tab, "navigator.userAgent");
    assert!(
        launch_ua.as_str().unwrap().contains("Windows"),
        "{launch_ua}"
    );
    let probe = "[navigator.userAgent,navigator.language]";
    let expected = json!([launch_ua, "de-DE"]);
    ok_batch(
        &runtime,
        Some(&tab),
        json!([{"action":"set_locale","locale":"de-DE"}]),
    )
    .await;
    assert_eq!(
        eval(&tab, probe),
        expected,
        "setting locale must keep launch UA"
    );
    ok_batch(
        &runtime,
        Some(&tab),
        json!([{"action":"set_timezone","timezone":"Europe/Berlin"}]),
    )
    .await;
    assert_eq!(
        eval(&tab, probe),
        expected,
        "setting timezone must keep launch UA"
    );

    let restored = ok_batch(
        &runtime,
        Some(&tab),
        json!([{"action":"set_user_agent","user_agent":""}]),
    )
    .await;
    assert_eq!(restored.steps[0].summary, "Restored launch user agent");
    assert_eq!(eval(&tab, probe), expected);

    let custom = "G2 UA Override/1";
    ok_batch(
        &runtime,
        Some(&tab),
        json!([
            {"action":"set_user_agent","user_agent":custom,"accept_language":"en-GB"},
            {"action":"set_timezone","timezone":"UTC"}
        ]),
    )
    .await;
    assert_eq!(eval(&tab, probe), json!([custom, "en-GB"]));
    let restored = ok_batch(
        &runtime,
        Some(&tab),
        json!([{"action":"set_user_agent","user_agent":""}]),
    )
    .await;
    assert_eq!(restored.steps[0].summary, "Restored launch user agent");
    assert_eq!(eval(&tab, probe), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn clock_is_target_tab_scoped_across_navigation_and_reset() {
    let Some(case) = BrowserCase::start("input-events.html").await else {
        return;
    };
    let b = case.runtime.open_tab().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let a = case.tab;
    let native = "[Date.now(), typeof globalThis.__refactClock, Function.prototype.toString.call(setTimeout).includes('[native code]')]";
    let initial = eval(&b, native);
    assert_eq!(initial[1], "undefined");
    let fixed = 1_735_689_600_000i64;
    ok_batch(
        &runtime,
        Some(&a),
        json!([
            {"action":"clock_install", "time":fixed}, {"action":"clock_pause_at", "time":fixed},
            {"action":"navigate", "url":case.server.url("states.html")}
        ]),
    )
    .await;
    assert_eq!(eval(&a, native), json!([fixed, "object", false]));
    let untouched = eval(&b, native);
    assert_eq!(
        untouched[1], "undefined",
        "clock on A changed B: {untouched}"
    );
    assert_eq!(untouched[2], true);
    assert!(untouched[0].as_i64().unwrap() >= initial[0].as_i64().unwrap());
    ok_batch(
        &runtime,
        Some(&b),
        json!([{"action":"clock_set_fixed_time", "time":fixed+1000}]),
    )
    .await;
    assert_eq!(eval(&b, "Date.now()"), json!(fixed + 1000));
    assert_eq!(eval(&a, "Date.now()"), json!(fixed));
    ok_batch(&runtime, Some(&b), json!([{"action":"reset"}])).await;
    for tab in [&a, &b] {
        let reset = eval(tab, native);
        assert_eq!(reset[2], true, "reset must restore native timers: {reset}");
        assert!(reset[0].as_i64().unwrap() > fixed + 1000);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn cpu_throttling_is_target_tab_scoped_and_reset_clears_it() {
    let Some(case) = BrowserCase::start("input-events.html").await else {
        return;
    };
    let b = case.runtime.open_tab().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let a = case.tab;
    let median = |tab: &Tab| {
        eval(tab, "(() => { const work = () => { let x = 1; for (let i=0;i<8000000;i++) x = Math.imul(x ^ i,1664525)+1 | 0; globalThis.g2CpuResult=x; }; work(); return Array.from({length:7}, () => { const t=performance.now(); work(); return performance.now()-t; }).sort((a,b)=>a-b)[3]; })()").as_f64().unwrap()
    };
    let b_before = median(&b);
    let a_before = median(&a);
    let applied = ok_batch(
        &runtime,
        Some(&a),
        json!([{"action":"set_cpu_throttling", "rate":8}]),
    )
    .await;
    let warning = applied.steps[0].data.as_ref().unwrap()["warning"]
        .as_str()
        .unwrap();
    assert!(warning.contains("same renderer") && warning.contains("same-site popups"));
    assert!(applied.steps[0].summary.contains(warning));
    let a_throttled = median(&a);
    let b_after = median(&b);
    assert!(
        a_throttled > a_before * 2.0,
        "A not throttled: {a_before} -> {a_throttled}"
    );
    assert!(
        b_after < b_before * 2.0,
        "B was throttled: {b_before} -> {b_after}"
    );
    ok_batch(
        &runtime,
        Some(&b),
        json!([{"action":"set_cpu_throttling", "rate":8}]),
    )
    .await;
    assert!(median(&b) > b_before * 2.0);
    ok_batch(&runtime, Some(&a), json!([{"action":"reset"}])).await;
    assert!(median(&a) < a_throttled / 2.0);
    assert!(median(&b) < b_before * 2.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn records_full_and_minimal_har_with_embedded_response() {
    let Some(mut case) = BrowserCase::start("states.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for (mode, header_size) in [("full", 0), ("minimal", -1)] {
        let url = case.server.url("/api/data");
        let report = ok_batch(&runtime, Some(&case.tab), json!([
            {"action":"start_har_recording","mode":mode,"content":"embed","url_filter":url},
            {"action":"navigate","url":format!("{}?mode={mode}",case.server.url("route-target.html"))},
            {"action":"eval","expression":"document.querySelector('#fetch-data').click(); true"},
            {"action":"wait_for_text","text":"origin","timeout_ms":3000},
            {"action":"wait_for_load_state","state":"networkidle","timeout_ms":3000},
            {"action":"stop_har_recording"}
        ])).await;
        let artifact = &report.steps[5].data.as_ref().unwrap()["artifact"];
        let har: serde_json::Value =
            serde_json::from_slice(&std::fs::read(artifact["path"].as_str().unwrap()).unwrap())
                .unwrap();
        let entries = har["log"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{har}");
        assert_eq!(entries[0]["request"]["url"], url);
        assert_eq!(entries[0]["request"]["method"], "GET");
        assert_eq!(entries[0]["response"]["status"], 200);
        assert_eq!(entries[0]["response"]["headersSize"], header_size);
        let body: serde_json::Value =
            serde_json::from_str(entries[0]["response"]["content"]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(body, json!({"source":"origin"}));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn explicit_websocket_modes_route_real_and_mock_frames() {
    let Some(mut case) = BrowserCase::start("states.html").await else {
        return;
    };
    case.setup_world();
    let echo = WsEchoServer::start().await.unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let pattern = "ws://**/ws-echo";
    ok_batch(&runtime, Some(&case.tab), json!([
        {"action":"route_web_socket","pattern":pattern,"mode":"intercept"},
        {"action":"navigate","url":format!("{}?ws={}", case.server.url("ws-intercept.html"), echo.url())},
        {"action":"wait_for_text","text":"echo:hello", "timeout_ms":5000}
    ])).await;
    assert_eq!(
        eval(&case.tab, "document.querySelector('#received').textContent"),
        "echo:hello"
    );
    ok_batch(
        &runtime,
        Some(&case.tab),
        json!([
            {"action":"unroute_web_socket","pattern":pattern},
            {"action":"route_web_socket","pattern":pattern,"mode":"mock"},
            {"action":"navigate","url":case.server.url("ws-echo.html")},
            {"action":"wait_for_web_socket_frame","pattern":pattern,"timeout_ms":5000},
            {"action":"send_web_socket_message","pattern":pattern,"text":"g2-mock-receipt"},
            {"action":"wait_for_text","text":"g2-mock-receipt", "timeout_ms":5000}
        ]),
    )
    .await;
    assert_eq!(
        eval(&case.tab, "document.querySelector('#received').textContent"),
        "g2-mock-receipt"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn reads_captured_pdf_using_bounded_binary_artifact_pages() {
    let Some(case) = BrowserCase::start("states.html").await else {
        return;
    };
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let printed = ok_batch(&runtime, Some(&case.tab), json!([{"action":"pdf"}])).await;
    let artifact = &printed.steps[0].data.as_ref().unwrap()["artifact"];
    let id = artifact["id"].as_str().unwrap();
    let refused = batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"read_artifact", "id":id}]),
    )
    .await;
    assert!(refused.steps[0]
        .error
        .as_ref()
        .unwrap()
        .contains("encoding: base64"));
    let saved = std::fs::read(artifact["path"].as_str().unwrap()).unwrap();
    assert!(saved.starts_with(b"%PDF-"), "unexpected saved artifact");
    let first = ok_batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"read_artifact","id":id,"limit":5,"encoding":"base64"}]),
    )
    .await;
    let first = first.steps[0].data.as_ref().unwrap();
    assert_eq!(first["next_offset"], 5);
    assert_eq!(first["total_bytes"], saved.len());
    let mut decoded = base64::prelude::BASE64_STANDARD
        .decode(first["content_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, b"%PDF-");
    let mut offset = 5usize;
    loop {
        let report = ok_batch(&runtime, Some(&case.tab), json!([{"action":"read_artifact","id":id,"offset":offset,"limit":32768,"encoding":"base64"}])).await;
        let page = report.steps[0].data.as_ref().unwrap();
        decoded.extend(
            base64::prelude::BASE64_STANDARD
                .decode(page["content_base64"].as_str().unwrap())
                .unwrap(),
        );
        assert_eq!(page["total_bytes"], saved.len());
        match page["next_offset"].as_u64() {
            Some(next) => {
                assert_eq!(next as usize, decoded.len());
                assert!(next as usize > offset);
                offset = next as usize;
            }
            None => break,
        }
    }
    assert_eq!(decoded, saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn narrow_emulation_clears_release_the_pane_and_keep_a_named_device() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(launch_browser(&profile)));
    let server = FixtureServer::start().await.unwrap();
    let url = server.url("states.html");
    ok_batch(&runtime, None, json!([{"action":"open_tab", "url":url}])).await;
    let a = runtime.lock().await.get_active_tab().unwrap();
    let js = "[innerWidth, innerHeight, devicePixelRatio, navigator.maxTouchPoints, navigator.userAgent, navigator.language, Intl.DateTimeFormat().resolvedOptions().timeZone]";
    let started = eval(&a, js);
    ok_batch(
        &runtime,
        None,
        json!([{"action":"open_tab", "device":"iPhone 13", "url":url}]),
    )
    .await;
    let phone = runtime.lock().await.get_active_tab().unwrap();
    let phone_started = eval(&phone, js);
    assert_ne!(started[4], phone_started[4]);
    assert_eq!(phone_started[3], 1);
    assert_eq!(
        eval(&a, js),
        started,
        "opening a device changed a different tab"
    );

    use refact_lsp::refact_browser::{
        PaneMetrics,
        tab_gate::{EffectiveEmulation, GateUse},
    };
    let pane = PaneMetrics {
        width: 560,
        height: 500,
        device_scale_factor: Some(1.0),
        zoom: 1.0,
    };
    let gate = {
        let mut rt = runtime.lock().await;
        rt.pane.remember(Some(a.get_target_id()), pane);
        rt.tab_gate(a.get_target_id())
    };
    gate.set_effective_emulation(EffectiveEmulation::Pane(pane));
    {
        let guard = gate
            .acquire(
                GateUse::Resize,
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        guard.update_view(|view| view.applied_pane = Some(pane));
        assert_eq!(guard.view().applied_pane, Some(pane));
    }
    ok_batch(
        &runtime,
        Some(&a),
        json!([
            {"action":"set_viewport","width":703,"height":517,"device_scale_factor":1.5},
            {"action":"set_locale","locale":"de-DE"},
            {"action":"set_timezone","timezone":"Pacific/Honolulu"},
            {"action":"set_user_agent","user_agent":"G2 Narrow Override/1"}
        ]),
    )
    .await;
    assert_eq!(
        eval(&a, js),
        json!([
            703,
            517,
            1.5,
            0,
            "G2 Narrow Override/1",
            "de-DE",
            "Pacific/Honolulu"
        ])
    );
    assert_eq!(
        eval(&phone, js).as_array().unwrap()[..5],
        phone_started.as_array().unwrap()[..5]
    );
    assert!(runtime.lock().await.context_state.viewport.is_some());
    ok_batch(
        &runtime,
        Some(&a),
        json!([
            {"action":"clear_viewport"},
            {"action":"set_user_agent","user_agent":""},
            {"action":"set_locale","locale":""},
            {"action":"set_timezone","timezone":""}
        ]),
    )
    .await;
    assert_eq!(eval(&a, js), started);
    assert_eq!(eval(&phone, js), phone_started);
    let rt = runtime.lock().await;
    assert!(rt.context_state.viewport.is_none());
    assert!(!rt.tab_devices.contains_key(a.get_target_id()));
    assert!(rt.tab_devices.contains_key(phone.get_target_id()));
    assert_eq!(rt.pane.desired(Some(a.get_target_id())), Some(pane));
    drop(rt);
    let guard = gate
        .acquire(
            GateUse::Resize,
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
    assert_eq!(
        guard.view().applied_pane,
        None,
        "pane must be eligible for re-application"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn canceling_completed_download_reports_failure_without_touching_saved_bytes() {
    let Some(mut case) = BrowserCase::start("download.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = ok_batch(
        &runtime,
        Some(&case.tab),
        json!([
            {"action":"eval","expression":"document.querySelector('#download').click(); true"},
            {"action":"wait_for_download","timeout_ms":5000,"save_as":"g2-finished.txt"}
        ]),
    )
    .await;
    let dl = report.steps[1].data.as_ref().unwrap();
    assert_eq!(dl["state"], "completed");
    let id = dl["guid"].as_str().unwrap();
    let saved = dl["local_path"].as_str().unwrap();
    assert_eq!(std::fs::read(saved).unwrap(), b"browser fixture download\n");
    let refused = batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"cancel_download","id":id}]),
    )
    .await;
    assert!(!refused.ok);
    assert_eq!(
        refused.steps[0].error.as_deref(),
        Some(format!("download {id} already completed; nothing to cancel").as_str())
    );
    assert_eq!(std::fs::read(saved).unwrap(), b"browser fixture download\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn native_launch_restores_client_hints_and_window_tracking() {
    use headless_chrome::types::Bounds;
    let Some(mut case) = BrowserCase::start("states.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let tab = case.tab;
    let ua = "[navigator.userAgent, navigator.userAgentData.brands.length]";
    let native = eval(&tab, ua);
    assert!(native[1].as_u64().unwrap() > 0);
    let width = || eval(&tab, "innerWidth").as_u64().unwrap();
    let resize = |size: f64| {
        tab.set_bounds(Bounds::Normal {
            left: None,
            top: None,
            width: Some(size),
            height: Some(700.0),
        })
        .unwrap();
    };
    for (undo, next) in [
        (
            json!([{"action":"clear_viewport"},{"action":"set_user_agent","user_agent":""}]),
            1015.0,
        ),
        (json!([{"action":"reset"}]), 1155.0),
    ] {
        let old_width = width();
        ok_batch(
            &runtime,
            Some(&tab),
            json!([
                {"action":"set_viewport","width":503,"height":401},
                {"action":"set_user_agent","user_agent":"G2 Native Restore/1"},
            ]),
        )
        .await;
        assert_eq!(eval(&tab, ua), json!(["G2 Native Restore/1", 0]));
        assert_eq!(width(), 503);
        ok_batch(&runtime, Some(&tab), undo).await;
        assert_eq!(eval(&tab, ua), native, "UA-CH should be restored");
        resize(next);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while width() == old_width && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            width(),
            next as u64,
            "native viewport no longer follows its window"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn clock_failed_first_call_is_not_installed_and_can_retry_without_navigation() {
    let Some(case) = BrowserCase::start("states.html").await else {
        return;
    };
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let tab = case.tab;
    let fixed = 1_735_689_600_000i64;
    eval(
        &tab,
        "(Object.defineProperty(globalThis, '__refactClock', {configurable:true, value:{}}), true)",
    );
    let failed = batch(
        &runtime,
        Some(&tab),
        json!([{"action":"clock_set_fixed_time", "time":fixed}]),
    )
    .await;
    assert!(!failed.ok, "{failed:?}");
    assert!(!runtime.lock().await.clock.is_installed());
    assert_eq!(eval(&tab, "delete globalThis.__refactClock"), true);
    ok_batch(
        &runtime,
        Some(&tab),
        json!([{"action":"clock_set_fixed_time", "time":fixed}]),
    )
    .await;
    assert_eq!(eval(&tab, "Date.now()"), fixed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn late_tab_adoption_and_close_do_not_inherit_or_keep_clock_and_cpu_state() {
    let Some(case) = BrowserCase::start("states.html").await else {
        return;
    };
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let a = case.tab;
    ok_batch(
        &runtime,
        Some(&a),
        json!([
            {"action":"clock_set_fixed_time","time":1_735_689_600_000i64},
            {"action":"set_cpu_throttling","rate":3},
        ]),
    )
    .await;
    let b = runtime.lock().await.open_tab().unwrap();
    ok_batch(
        &runtime,
        Some(&b),
        json!([{"action":"navigate","url":case.server.url("states.html")}]),
    )
    .await;
    assert_eq!(eval(&b, "typeof globalThis.__refactClock"), "undefined");
    {
        let rt = runtime.lock().await;
        assert!(rt.adopted_tab_target_ids.contains(b.get_target_id()));
        assert!(rt.clock.is_installed());
        assert_eq!(rt.cpu_throttled_tabs, [a.get_target_id().clone()].into());
    }
    ok_batch(
        &runtime,
        Some(&b),
        json!([{"action":"close_tab","tab":{"type":"id","id":a.get_target_id()}}]),
    )
    .await;
    let rt = runtime.lock().await;
    assert!(rt.find_tab(a.get_target_id()).is_none());
    assert!(!rt.clock.is_installed());
    assert!(rt.cpu_throttled_tabs.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn device_tab_context_changes_warn_when_the_selected_device_is_preserved() {
    let Some(case) = BrowserCase::start_chat("states.html").await else {
        return;
    };
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let url = case.server.url("states.html");
    let launch_tab = ok_batch(
        &runtime,
        Some(&case.tab),
        json!([{"action":"open_tab", "url":url}]),
    )
    .await;
    assert!(
        launch_tab.steps[0]
            .summary
            .starts_with("Opened new launch-emulated tab"),
        "a per-chat session opens tabs with its desktop launch profile: {launch_tab:?}"
    );
    let opened = ok_batch(
        &runtime,
        None,
        json!([{"action":"open_tab", "device":"iPhone 13", "url":url}]),
    )
    .await;
    assert!(opened.steps[0].summary.contains("iPhone 13"));
    let phone = runtime.lock().await.get_active_tab().unwrap();
    let probe = "[innerWidth,devicePixelRatio,navigator.userAgent]";
    let started = eval(&phone, probe);
    let changed = ok_batch(
        &runtime,
        Some(&phone),
        json!([
            {"action":"set_viewport","width":550,"height":550},
            {"action":"emulate_device","name":"desktop"},
            {"action":"set_user_agent","user_agent":"G2 Skipped/1"},
            {"action":"clear_viewport"}
        ]),
    )
    .await;
    for step in &changed.steps {
        let data = step.data.as_ref().unwrap();
        assert_eq!(data["device_override_preserved"], true);
        assert_eq!(data["target_tab_id"], phone.get_target_id().as_str());
        assert!(step.summary.contains(data["warning"].as_str().unwrap()));
    }
    assert_eq!(eval(&phone, probe), started);
    assert_eq!(eval(&case.tab, "navigator.userAgent"), "G2 Skipped/1");
}
