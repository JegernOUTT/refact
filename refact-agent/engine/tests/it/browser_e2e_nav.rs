use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn only_opener_signal_arms_popup_grace_and_real_popup_is_adopted() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let report = execute_steps_with_runtime(
        &mut case.runtime,
        &[click("#plain"), click("#plain"), click("#popup")],
        &ImagePolicy::default(),
    );
    assert!(report.ok, "pointer/popups: {report:?}");
    for step in &report.steps[..2] {
        assert_eq!(step.data.as_ref().unwrap()["popup_requested"], false);
        assert_eq!(step.data.as_ref().unwrap()["popup_grace_waited"], false);
    }
    assert_eq!(
        report.steps[2].data.as_ref().unwrap()["popup_requested"],
        true
    );
    assert_eq!(
        report.steps[2].data.as_ref().unwrap()["popup_grace_waited"],
        true
    );
    assert_eq!(report.new_tabs.len(), 1);
    let popup = &report.new_tabs[0];
    assert_eq!(popup.opened_by_step, Some(2));
    assert_eq!(
        popup.opener.as_ref().unwrap().tab_id,
        *case.tab.get_target_id()
    );
}

fn click(selector: &str) -> BrowserStep {
    BrowserStep::Click {
        locator: BrowserLocator::css(selector),
        timeout_ms: Some(1_500),
    }
}

fn eval(expression: &str) -> BrowserStep {
    BrowserStep::Eval {
        expression: expression.to_string(),
        timeout_ms: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn locator_terminal_receipt_survives_cross_document_commit() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let report = execute_request_with_runtime(
        runtime.clone(),
        serde_json::from_value(json!({"page_context": "none", "steps": [
            click("#plain"),
            click("#anchor"),
            click("#detach-after"),
            click("#cancelled-nav"),
            eval("[window.plainHits, location.hash, !!document.querySelector('#detach-after'), window.cancelled]"),
            click("#navigate"),
            BrowserStep::WaitForLoadState {
                state: BrowserLoadState::Load,
                timeout_ms: Some(3_000),
            },
            eval("window.loadedMarker"),
        ]})).unwrap(),
        &ImagePolicy::default(),
    ).await.unwrap();
    assert!(
        report.ok,
        "cross-document click/controls failed: {report:?}"
    );
    assert!(report.recovery.is_none());
    assert_eq!(
        report.tab_id.as_deref(),
        Some(case.tab.get_target_id().as_str())
    );
    assert_eq!(
        report.steps[4].data.as_ref().unwrap()["value"],
        json!([1, "#anchor", false, 1])
    );
    assert_eq!(
        report.steps[5].data.as_ref().unwrap()["navigation"]["url"],
        case.server.url("nav-destination.html")
    );
    assert_eq!(
        report.steps[7].data.as_ref().unwrap()["value"],
        "destination loaded"
    );
    assert!(runtime.lock().await.recovery_fence.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn pre_terminal_detachment_stays_unknown_without_session_loss() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let report = execute_steps_with_runtime(
        &mut case.runtime,
        &[
            click("#detach-before"),
            eval("throw new Error('must not run')"),
        ],
        &ImagePolicy::default(),
    );
    assert!(
        !report.ok,
        "missing terminal delivery counted as success: {report:?}"
    );
    assert_eq!(report.steps[0].outcome.as_deref(), Some("effect_unknown"));
    assert!(report.steps[1].skipped);
    let recovery = report.recovery.expect("effect-unknown recovery");
    assert!(recovery.effect_unknown);
    assert!(!recovery.state_lost);
    assert!(!recovery.retry_safe);
    assert!(case.runtime.recovery_fence.is_none());

    let destination = case.server.url("nav-destination.html");
    let report = execute_steps_with_runtime(
        &mut case.runtime,
        &[
            click("#detach-and-navigate"),
            eval("throw new Error('must not run')"),
        ],
        &ImagePolicy::default(),
    );
    assert_eq!(
        report.steps[0].outcome.as_deref(),
        Some("effect_unknown"),
        "{report:?}"
    );
    assert!(report.steps[1].skipped);
    assert!(!report.recovery.unwrap().state_lost);
    case.tab.wait_until_navigated().unwrap();
    assert_eq!(case.tab.get_url(), destination);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn pointer_clicks_through_handler_without_consuming_explicit_dismiss_target() {
    let Some(mut case) = BrowserCase::start("slow-network.html").await else {
        return;
    };
    case.setup_world();
    let report = execute_steps_with_runtime(
        &mut case.runtime,
        &[
            eval("const hidden = document.querySelector('#accept-all').cloneNode(true); hidden.id = 'hidden-accept-all'; hidden.hidden = true; document.body.prepend(hidden)"),
            click("#accept-all"),
            eval("!document.querySelector('#overlay') && !!document.querySelector('#hidden-accept-all')"),
        ],
        &ImagePolicy::default(),
    );
    assert!(
        report.ok,
        "explicit dismiss target was consumed: {report:?}"
    );
    assert_eq!(report.steps[2].data.as_ref().unwrap()["value"], true);
    assert!(report.locator_handlers.is_empty());

    case.navigate("interstitial.html");
    let report = execute_steps_with_runtime(
        &mut case.runtime,
        &[
            BrowserStep::AddLocatorHandler {
                name: "gate".to_string(),
                locator: BrowserLocator::css("#interstitial"),
                handler: LocatorHandlerAction::Steps {
                    steps: vec![click("#close")],
                },
                times: Some(1),
                no_wait_after: false,
            },
            eval("document.querySelector('#show').click(); 'open'"),
            click("#target"),
            eval("document.querySelector('#target').textContent"),
        ],
        &ImagePolicy::default(),
    );
    assert!(report.ok, "click after interstitial: {report:?}");
    assert_eq!(report.steps[2].data.as_ref().unwrap()["delivered"], true);
    assert_eq!(report.steps[3].data.as_ref().unwrap()["value"], "clicked");
    assert_eq!(report.locator_handlers.len(), 1);
    assert_eq!(report.locator_handlers[0].name, "dismiss_overlays");
    assert!(report.locator_handlers[0].ok);
    assert!(report.recovery.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn reports_and_network_idle_are_isolated_to_the_requested_tab() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let tab_a = case.tab.clone();
    let tab_b = case.runtime.open_tab().unwrap();
    let base = case.server.base_url.clone();
    tab_b
        .navigate_to(&case.server.url("nav-source.html"))
        .unwrap()
        .wait_until_navigated()
        .unwrap();
    refact_lsp::refact_browser::setup_recording_for_tab(&mut case.runtime, tab_b.clone()).unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let policy = ImagePolicy::default();
    let call = |tab: &Tab, steps: Vec<BrowserStep>| {
        let request = serde_json::from_value(json!({
            "target": {"type":"id", "id":tab.get_target_id()},
            "page_context":"none", "network":"full", "steps":steps
        }))
        .unwrap();
        execute_request_with_runtime(runtime.clone(), request, &policy)
    };
    tab_b
        .evaluate(
            "console.log('only-tab-b'); fetch('/nav-destination.html')",
            true,
        )
        .unwrap();
    tab_b
        .evaluate("fetch('/slow-echo?ms=5000&pending=B'); 1", false)
        .unwrap();
    tab_a
        .evaluate("console.log('only-tab-a'); fetch('/nav-source.html')", true)
        .unwrap();
    let report_a = call(
        &tab_a,
        vec![
            BrowserStep::WaitForLoadState {
                state: BrowserLoadState::Networkidle,
                timeout_ms: Some(2_000),
            },
            eval("document.title"),
            BrowserStep::TabLog,
        ],
    )
    .await
    .unwrap();
    assert!(
        report_a.ok && report_a.stabilized,
        "tab B's pending request must not stall tab A: {report_a:?}"
    );
    assert!(report_a.console.iter().any(|e| e.text == "only-tab-a"));
    assert!(!report_a.console.iter().any(|e| e.text == "only-tab-b"));
    let log = report_a.steps[2].data.as_ref().unwrap()["entries"].to_string();
    assert!(
        log.contains("only-tab-a") && !log.contains("only-tab-b"),
        "{log}"
    );
    let a_url = format!("{base}/nav-source.html");
    let b_url = format!("{base}/nav-destination.html");
    assert!(
        report_a.network.iter().any(|e| e.url == a_url),
        "{report_a:?}"
    );
    assert!(!report_a.network.iter().any(|e| e.url == b_url));
    let report_b = call(
        &tab_b,
        vec![
            BrowserStep::Navigate {
                url: case.server.url("nav-source.html"),
                timeout_ms: Some(2_000),
            },
            BrowserStep::TabLog,
        ],
    )
    .await
    .unwrap();
    assert!(
        report_b.ok && report_b.stabilized,
        "old document's pending request must not stall tab B after commit: {report_b:?}"
    );
    assert!(report_b.console.iter().any(|e| e.text == "only-tab-b"));
    assert!(!report_b.console.iter().any(|e| e.text == "only-tab-a"));
    assert!(
        report_b.network.iter().any(|e| e.url == b_url),
        "{report_b:?}"
    );
    assert!(!report_b
        .network
        .iter()
        .any(|e| e.url == a_url && e.resource_type == "Fetch"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn delivered_pointer_with_slow_commit_reports_pending_and_preserves_batch_order() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let slow_base = format!("http://{}/slow", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/slow",
        axum::routing::get(|| async {
            tokio::time::sleep(Duration::from_millis(6_000)).await;
            (
                [(axum::http::header::CACHE_CONTROL, "no-store")],
                axum::response::Html("<!doctype html><title>slow document</title>"),
            )
        }),
    );
    let server = tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(app.into_make_service()),
    );
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    for (case_index, (click_timeout, explicit_load)) in
        [(30_000, true), (5_000, true), (30_000, false)]
            .into_iter()
            .enumerate()
    {
        let slow_url = format!("{slow_base}?case={case_index}");
        let mut steps = vec![
            BrowserStep::Navigate {
                url: case.server.url("nav-source.html"),
                timeout_ms: None,
            },
            eval(&format!(
                "document.querySelector('#navigate').href = {}",
                json!(slow_url)
            )),
            BrowserStep::Click {
                locator: BrowserLocator::css("#navigate"),
                timeout_ms: Some(click_timeout),
            },
        ];
        if explicit_load {
            steps.push(BrowserStep::WaitForLoadState {
                state: BrowserLoadState::Load,
                timeout_ms: Some(12_000),
            });
        }
        steps.push(eval("location.href"));
        let report = execute_request_with_runtime(
            runtime.clone(),
            serde_json::from_value(json!({"steps":steps,"page_context":"none"})).unwrap(),
            &ImagePolicy::default(),
        )
        .await
        .unwrap();
        if !report.ok {
            server.abort();
            let _ = server.await;
            panic!(
                "delivered pointer action with slow commit: {:?}",
                report.steps
            );
        }
        let pointer = report.steps[2].data.as_ref().unwrap();
        let navigation = &pointer["navigation"];
        assert_eq!(navigation["tab_id"], *case.tab.get_target_id());
        assert_eq!(navigation["frame_id"], *case.tab.get_target_id());
        assert!(navigation["loader_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        match navigation["kind"].as_str() {
            Some("pending") => {}
            Some("cross_document") => assert_eq!(navigation["url"], slow_url),
            _ => panic!("case {case_index}: {pointer}"),
        }
        assert_eq!(pointer["delivered"], true);
        assert_eq!(
            report.steps.last().unwrap().data.as_ref().unwrap()["value"],
            slow_url
        );
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn pending_pointer_wait_bounds_hung_page_and_follows_aborts_and_replacements() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route("/hang", axum::routing::get(|| async { std::future::pending::<axum::response::Html<&'static str>>().await }))
        .route("/no-document", axum::routing::get(|| async { tokio::time::sleep(Duration::from_secs(1)).await; axum::http::StatusCode::NO_CONTENT }))
        .route("/replace", axum::routing::get(|| async { axum::response::Html("<!doctype html><script>location.replace('/final')</script><img src='/never-load'>") }))
        .route("/never-load", axum::routing::get(|| async { std::future::pending::<axum::http::StatusCode>().await }))
        .route("/final", axum::routing::get(|| async { axum::response::Html("<!doctype html><title>replacement</title>") }));
    let server = tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(app.into_make_service()),
    );
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let source = case.server.url("nav-source.html");
    let policy = ImagePolicy::default();
    let call = |steps| {
        execute_request_with_runtime(
            runtime.clone(),
            serde_json::from_value(json!({"steps":steps,"page_context":"none"})).unwrap(),
            &policy,
        )
    };
    let prepare = |path| {
        vec![
            BrowserStep::Navigate {
                url: source.clone(),
                timeout_ms: None,
            },
            eval(&format!(
                "document.querySelector('#navigate').href = {}",
                json!(format!("{base}{path}"))
            )),
            click("#navigate"),
            BrowserStep::TabLog,
            BrowserStep::WaitForLoadState {
                state: BrowserLoadState::Load,
                timeout_ms: Some(5_000),
            },
            eval("location.href"),
        ]
    };
    let started = std::time::Instant::now();
    let hung = call(prepare("/hang")).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(11),
        "hung page exceeded step budgets: {:?}",
        started.elapsed()
    );
    assert!(
        hung.steps[2].ok && hung.steps[3].ok && !hung.steps[4].ok && hung.steps[5].skipped,
        "{:?}",
        hung.steps
    );
    assert!(hung.recovery.is_none());
    let mut no_receipt = prepare("/hang");
    no_receipt.truncate(4);
    no_receipt[1] = eval(&format!(
        "document.querySelector('#detach-before').onmousedown = function() {{ this.remove(); location.href = {} }}; true",
        json!(format!("{base}/hang?no-receipt"))
    ));
    no_receipt[2] = click("#detach-before");
    let no_receipt = call(no_receipt).await.unwrap();
    assert_eq!(
        no_receipt.steps[2].outcome.as_deref(),
        Some("effect_unknown"),
        "{:?}",
        no_receipt.steps
    );
    assert!(no_receipt.steps[3].skipped);
    let error = no_receipt.steps[2].error.as_deref().unwrap();
    assert!(error.contains("no trusted terminal receipt"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(!no_receipt.recovery.unwrap().state_lost);
    let aborted = call(prepare("/no-document")).await.unwrap();
    assert!(aborted.ok, "{:?}", aborted.steps);
    assert_eq!(aborted.steps[5].data.as_ref().unwrap()["value"], source);
    let redirect = call(prepare("/replace")).await.unwrap();
    assert!(redirect.ok, "{:?}", redirect.steps);
    assert_eq!(
        redirect.steps[5].data.as_ref().unwrap()["value"],
        format!("{base}/final")
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn local_navigate_timeout_cannot_authenticate_old_page_url_transport_marker() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let prior = case.server.url("nav-source.html?label=connectionclosed");
    let slow = case.server.url("slow-echo?ms=3000");
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let policy = ImagePolicy::default();
    let call = |steps| {
        execute_request_with_runtime(
            runtime.clone(),
            serde_json::from_value(json!({"steps":steps,"page_context":"none"})).unwrap(),
            &policy,
        )
    };
    let report = call(vec![
        BrowserStep::Navigate {
            url: prior.clone(),
            timeout_ms: None,
        },
        BrowserStep::Navigate {
            url: slow,
            timeout_ms: Some(600),
        },
    ])
    .await
    .unwrap();
    assert!(!report.steps[1].ok, "{report:?}");
    let error = report.steps[1].error.as_deref().unwrap();
    assert!(error.contains("600ms"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(runtime.lock().await.recovery_fence.is_none());
    let followup = call(vec![eval("location.href")]).await.unwrap();
    assert_eq!(followup.steps[0].data.as_ref().unwrap()["value"], prior);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn frame_lifecycle_flood_does_not_make_committed_pointer_navigation_pending() {
    let Some(mut case) = BrowserCase::start("nav-source.html").await else {
        return;
    };
    case.setup_world();
    let destination = case.server.url("nav-many-frames.html");
    let browser = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let steps = vec![
        eval(&format!(
            "document.querySelector('#navigate').href = {}",
            json!(destination)
        )),
        click("#navigate"),
        BrowserStep::WaitForLoadState {
            state: BrowserLoadState::Load,
            timeout_ms: Some(5_000),
        },
        BrowserStep::GetText {
            locator: BrowserLocator::css("h1"),
        },
        eval("[document.title, window.framesLoaded]"),
    ];
    let report = execute_request_with_runtime(
        browser,
        serde_json::from_value(json!({"steps": steps, "page_context": "snapshot"})).unwrap(),
        &ImagePolicy::default(),
    )
    .await
    .unwrap();
    assert!(report.ok, "{:?}", report.steps);
    assert!(report.steps[3]
        .data
        .as_ref()
        .unwrap()
        .to_string()
        .contains("Many frame destination"));
    assert_eq!(
        report.steps[4].data.as_ref().unwrap()["value"],
        json!(["Many frame destination", 30])
    );
    assert!(report
        .page
        .as_ref()
        .is_some_and(|page| page.snapshot.is_some()));
    assert_eq!(report.title.as_deref(), Some("Many frame destination"));
}
