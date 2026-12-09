use super::*;

use std::time::Instant;

use refact_integrations_rt::integrations::browser_models::parse_browser_action_request;

fn g1_steps(steps: serde_json::Value) -> Vec<BrowserStep> {
    parse_browser_action_request(json!({ "steps": steps }))
        .unwrap_or_else(|error| panic!("g1 steps must parse: {error}"))
        .steps
}

fn g1_run(case: &mut BrowserCase, steps: serde_json::Value) -> ExecutionReport {
    execute_steps_with_runtime(
        &mut case.runtime,
        &g1_steps(steps),
        &ImagePolicy::browser_capture(),
    )
}

fn g1_data(report: &ExecutionReport, index: usize) -> &serde_json::Value {
    report.steps[index]
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("step {index} returned no data: {report:?}"))
}

fn g1_assertion(
    report: &ExecutionReport,
    index: usize,
) -> &refact_integrations_rt::integrations::browser_models::BrowserAssertionResult {
    report.steps[index]
        .assertion
        .as_ref()
        .unwrap_or_else(|| panic!("step {index} returned no assertion: {report:?}"))
}

fn g1_eval(case: &mut BrowserCase, expression: &str) -> serde_json::Value {
    let report = g1_run(
        case,
        json!([{ "action": "eval", "expression": expression }]),
    );
    assert!(report.ok, "eval {expression} failed: {report:?}");
    g1_data(&report, 0)["value"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn search_snapshot_finds_an_actionable_match_beyond_the_snapshot_output_cap() {
    let Some(mut case) = BrowserCase::start("g1-large-list.html").await else {
        return;
    };
    case.setup_world();
    assert_eq!(
        g1_eval(
            &mut case,
            "document.querySelectorAll('#rows button').length"
        ),
        json!(6000)
    );

    let report = g1_run(
        &mut case,
        json!([{ "action": "search_snapshot", "pattern": "^Row 5999$", "regex": true }]),
    );
    assert!(report.ok, "search failed: {report:?}");
    let result = g1_data(&report, 0);
    let matches = result["matches"].as_array().expect("matches array");
    assert_eq!(
        matches.len(),
        1,
        "the last of 6000 buttons lies past the 4096-node snapshot output cap and must still be found: {result}"
    );
    assert_eq!(matches[0]["role"], "button");
    assert_eq!(matches[0]["name"], "Row 5999");
    assert_eq!(
        result["truncated"], false,
        "every node was searched: {result}"
    );
    assert!(
        result["searched_nodes"]
            .as_u64()
            .is_some_and(|nodes| nodes >= 6000),
        "{result}"
    );
    assert_eq!(result["searched_nodes"], result["total_nodes"], "{result}");

    let reference = matches[0]["reference"]
        .as_str()
        .expect("match ref")
        .to_string();
    let read = g1_run(
        &mut case,
        json!([{ "action": "get_text", "locator": { "by": "ref", "value": reference } }]),
    );
    assert!(
        read.ok,
        "a ref returned past the output cap must resolve: {read:?}"
    );
    assert_eq!(g1_data(&read, 0)["text"], "Row 5999");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn navigate_enforces_timeout_ms_while_the_document_has_not_committed() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let slow = case.server.url("slow-echo?ms=4000");

    let started = Instant::now();
    let report = g1_run(
        &mut case,
        json!([{ "action": "navigate", "url": slow, "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();

    assert!(
        !report.ok,
        "a 4s document must not satisfy timeout_ms=600: {report:?}"
    );
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 600ms"), "{error}");
    assert!(error.contains("not committed"), "{error}");
    assert!(
        error.contains("still shows") && error.contains("/g1-assertions.html"),
        "the failure must name the page that stayed current: {error}"
    );
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "a navigation timeout must not read as a dead CDP transport: {error}"
    );
    assert_ne!(
        report.steps[0].outcome.as_deref(),
        Some("effect_unknown"),
        "{report:?}"
    );
    assert!(report.recovery.is_none(), "{report:?}");
    assert!(
        elapsed < Duration::from_millis(3_000),
        "navigate must give up near timeout_ms, waited {elapsed:?}"
    );

    let kept = g1_run(
        &mut case,
        json!([{ "action": "get_text", "locator": { "by": "css", "value": "#h" } }]),
    );
    assert!(
        kept.ok,
        "the stopped navigation must keep the current page: {kept:?}"
    );
    assert_eq!(g1_data(&kept, 0)["text"], "Hello");
    assert!(
        kept.url
            .as_deref()
            .is_some_and(|url| url.ends_with("/g1-assertions.html")),
        "{kept:?}"
    );

    let fixture = case.server.url("g1-assertions.html");
    let after = g1_run(
        &mut case,
        json!([
            { "action": "navigate", "url": fixture },
            { "action": "get_text", "locator": { "by": "css", "value": "#h" } }
        ]),
    );
    assert!(
        after.ok,
        "the tab must stay usable after a navigation timeout: {after:?}"
    );
    assert_eq!(g1_data(&after, 1)["text"], "Hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn eval_timeouts_report_a_timeout_and_leave_the_page_evaluable() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();

    let runaway = g1_run(
        &mut case,
        json!([{ "action": "eval", "expression": "while (true) {}", "timeout_ms": 600 }]),
    );
    assert!(!runaway.ok, "{runaway:?}");
    assert_eq!(
        runaway.steps[0].summary, "Eval timed out after 600ms",
        "{runaway:?}"
    );
    let error = runaway.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("terminated"), "{error}");
    assert!(
        !error.contains("-32603") && !error.contains("Internal error"),
        "raw CDP errors must not leak for a timeout: {error}"
    );
    assert!(runaway.recovery.is_none(), "{runaway:?}");
    assert_eq!(g1_eval(&mut case, "1 + 1"), json!(2));

    let started = Instant::now();
    let pending = g1_run(
        &mut case,
        json!([{ "action": "eval", "expression": "new Promise(() => {})", "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();
    assert!(!pending.ok, "{pending:?}");
    assert_eq!(
        pending.steps[0].summary, "Eval timed out after 600ms",
        "{pending:?}"
    );
    let error = pending.steps[0].error.as_deref().unwrap_or_default();
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "an unsettled promise must not read as a dead CDP transport: {error}"
    );
    assert!(pending.recovery.is_none(), "{pending:?}");
    assert!(elapsed < Duration::from_secs(5), "eval waited {elapsed:?}");
    assert_eq!(g1_eval(&mut case, "2 + 2"), json!(4));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn readouts_report_defaults_caps_and_truncation_explicitly() {
    let Some(mut case) = BrowserCase::start("g1-readouts.html").await else {
        return;
    };
    case.setup_world();
    let report = g1_run(
        &mut case,
        json!([
            { "action": "all_texts", "locator": { "by": "css", "value": ".row" } },
            { "action": "all_texts", "locator": { "by": "css", "value": ".row" }, "limit": 600 },
            { "action": "all_texts", "locator": { "by": "css", "value": "#small" } },
            { "action": "extract_links" },
            { "action": "extract_links", "limit": 600 },
            { "action": "extract_links", "locator": { "by": "css", "value": "#rows" }, "limit": 5 },
            { "action": "extract_links", "locator": { "by": "css", "value": ".row:first-child" } },
            { "action": "get_html", "locator": { "by": "css", "value": "#big" } },
            { "action": "get_html", "locator": { "by": "css", "value": "#small" } }
        ]),
    );
    assert!(report.ok, "readouts failed: {report:?}");

    let defaulted = g1_data(&report, 0);
    assert_eq!(
        defaulted["texts"].as_array().unwrap().len(),
        50,
        "{defaulted}"
    );
    assert_eq!(defaulted["total"], 600);
    assert_eq!(defaulted["returned"], 50);
    assert_eq!(defaulted["truncated"], true);
    assert_eq!(defaulted["limit"], 50);
    assert_eq!(defaulted["max_limit"], 500);

    let capped = g1_data(&report, 1);
    assert_eq!(capped["texts"].as_array().unwrap().len(), 500);
    assert_eq!(capped["returned"], 500);
    assert_eq!(capped["truncated"], true);
    assert_eq!(
        capped["limit"], 500,
        "a limit above the cap must report the cap it used: {capped}"
    );
    assert_eq!(capped["max_limit"], 500);

    let complete = g1_data(&report, 2);
    assert_eq!(complete["texts"], json!(["tiny"]));
    assert_eq!(complete["total"], 1);
    assert_eq!(complete["truncated"], false);

    let links = g1_data(&report, 3);
    assert_eq!(links["links"].as_array().unwrap().len(), 50, "{links}");
    assert_eq!(links["total"], 600);
    assert_eq!(links["returned"], 50);
    assert_eq!(links["truncated"], true);
    assert_eq!(links["limit"], 50);
    assert_eq!(links["max_limit"], 500);

    let capped_links = g1_data(&report, 4);
    assert_eq!(capped_links["links"].as_array().unwrap().len(), 500);
    assert_eq!(capped_links["truncated"], true);
    assert_eq!(capped_links["limit"], 500);

    let scoped_links = g1_data(&report, 5);
    assert_eq!(scoped_links["links"].as_array().unwrap().len(), 5);
    assert_eq!(scoped_links["total"], 600);
    assert_eq!(scoped_links["truncated"], true);

    let one_link = g1_data(&report, 6);
    assert_eq!(one_link["total"], 1);
    assert_eq!(one_link["returned"], 1);
    assert_eq!(one_link["truncated"], false);

    let big = g1_data(&report, 7);
    assert_eq!(big["truncated"], true, "{big}");
    assert!(
        big["total_chars"]
            .as_u64()
            .is_some_and(|chars| chars > 6000),
        "{big}"
    );
    assert!(
        big["html"].as_str().is_some_and(|html| html.len() < 6000),
        "{big}"
    );
    let small = g1_data(&report, 8);
    assert_eq!(small["html"], "<p id=\"small\">tiny</p>");
    assert_eq!(small["truncated"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn expect_text_arrays_of_one_or_two_items_compare_every_match_as_a_list() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let report = g1_run(
        &mut case,
        json!([
            { "action": "expect", "locator": { "by": "css", "value": "#list li" },
              "matcher": { "type": "to_have_text", "expected": ["a", "b"] } },
            { "action": "expect", "locator": { "by": "css", "value": "#list li" },
              "matcher": { "type": "to_contain_text", "expected": ["b"] } },
            { "action": "expect", "locator": { "by": "css", "value": "#list li" },
              "matcher": { "type": "to_have_text", "expected": ["a", { "source": "^b$" }] } },
            { "action": "expect", "locator": { "by": "css", "value": "#h" },
              "matcher": { "type": "to_have_text", "expected": { "source": "^hel", "flags": "i" } } },
            { "action": "expect", "locator": { "by": "css", "value": "#list li" },
              "matcher": { "type": "to_have_text", "expected": ["a"] },
              "timeout_ms": 200, "soft": true }
        ]),
    );
    assert!(report.ok, "array expectations failed: {report:?}");
    for index in 0..4 {
        assert!(
            g1_assertion(&report, index).passed,
            "step {index}: {report:?}"
        );
    }
    assert_eq!(g1_assertion(&report, 0).expected, json!(["a", "b"]));
    assert_eq!(g1_assertion(&report, 0).received, json!(["a", "b"]));
    assert_eq!(g1_assertion(&report, 1).expected, json!(["b"]));
    let one_of_two = g1_assertion(&report, 4);
    assert!(
        !one_of_two.passed,
        "a one-item list must not match two elements: {report:?}"
    );
    assert_eq!(one_of_two.expected, json!(["a"]));
    assert_eq!(one_of_two.received, json!(["a", "b"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn expect_to_have_values_reads_every_selected_option_of_a_multi_select() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let report = g1_run(
        &mut case,
        json!([
            { "action": "expect", "locator": { "by": "css", "value": "#multi" },
              "matcher": { "type": "to_have_values", "expected": ["a", "b"] }, "timeout_ms": 1000 },
            { "action": "expect", "locator": { "by": "css", "value": "input.v" },
              "matcher": { "type": "to_have_values", "expected": ["x", "y"] }, "timeout_ms": 1000 },
            { "action": "expect", "locator": { "by": "css", "value": "#multi" },
              "matcher": { "type": "to_have_values", "expected": ["a"] },
              "timeout_ms": 200, "soft": true }
        ]),
    );
    assert!(report.ok, "to_have_values failed: {report:?}");
    assert!(g1_assertion(&report, 0).passed, "{report:?}");
    assert_eq!(g1_assertion(&report, 0).received, json!(["a", "b"]));
    assert!(g1_assertion(&report, 1).passed, "{report:?}");
    let partial = g1_assertion(&report, 2);
    assert!(
        !partial.passed,
        "a subset of the selection must not match: {report:?}"
    );
    assert_eq!(partial.received, json!(["a", "b"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn locator_bound_js_reads_page_world_expando_properties() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    assert_eq!(
        g1_eval(&mut case, "document.querySelector('#h').jsprop"),
        json!("jp")
    );
    let report = g1_run(
        &mut case,
        json!([
            { "action": "expect", "locator": { "by": "css", "value": "#h" },
              "matcher": { "type": "to_have_js_property", "name": "jsprop", "expected": "jp" },
              "timeout_ms": 1000 },
            { "action": "expect", "locator": { "by": "css", "value": "#h" },
              "matcher": { "type": "to_have_js_property", "name": "jsobj", "expected": { "n": 1, "s": "two" } },
              "timeout_ms": 1000 },
            { "action": "expect", "locator": { "by": "css", "value": "#h" },
              "matcher": { "type": "to_have_js_property", "name": "id", "expected": "h" },
              "timeout_ms": 1000 },
            { "action": "wait_for_function", "locator": { "by": "css", "value": "#h" },
              "expression": "el => el.jsprop === 'jp' && typeof globalThis.__refact_injected__ === 'undefined'",
              "timeout_ms": 1500 }
        ]),
    );
    assert!(
        report.ok,
        "page-world properties must be visible: {report:?}"
    );
    assert_eq!(g1_assertion(&report, 0).received, json!("jp"));
    assert_eq!(
        g1_assertion(&report, 1).received,
        json!({ "n": 1, "s": "two" })
    );

    let thrown = g1_run(
        &mut case,
        json!([{ "action": "wait_for_function", "locator": { "by": "css", "value": "#h" },
                 "expression": "el => { throw new Error('boom from predicate'); }",
                 "timeout_ms": 3000 }]),
    );
    assert!(!thrown.ok, "{thrown:?}");
    let error = thrown.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("boom from predicate"), "{error}");
    assert_eq!(
        g1_data(&thrown, 0)["attempts"],
        1,
        "a thrown predicate fails without retrying: {thrown:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn clear_and_empty_fill_verify_an_emptied_contenteditable() {
    let Some(mut case) = BrowserCase::start("g1-editable.html").await else {
        return;
    };
    case.setup_world();
    let filled = g1_run(
        &mut case,
        json!([
            { "action": "fill", "locator": { "by": "css", "value": "#editor" }, "text": "abc" },
            { "action": "eval", "expression": "document.querySelector('#editor').textContent" }
        ]),
    );
    assert!(filled.ok, "{filled:?}");
    assert_eq!(g1_data(&filled, 1)["value"], "abc");

    let cleared = g1_run(
        &mut case,
        json!([
            { "action": "clear", "locator": { "by": "css", "value": "#editor" } },
            { "action": "eval", "expression": "JSON.stringify([document.querySelector('#editor').textContent, document.querySelector('#editor').innerText])" }
        ]),
    );
    assert!(
        cleared.ok,
        "clearing a contenteditable must verify as empty: {cleared:?}"
    );
    assert_eq!(cleared.steps[0].verified, Some(true));
    assert_eq!(
        g1_data(&cleared, 1)["value"],
        "[\"\",\"\\n\"]",
        "{cleared:?}"
    );

    let refilled = g1_run(
        &mut case,
        json!([
            { "action": "fill", "locator": { "by": "css", "value": "#editor" }, "text": "xyz" },
            { "action": "fill", "locator": { "by": "css", "value": "#editor" }, "text": "" },
            { "action": "eval", "expression": "document.querySelector('#editor').textContent" }
        ]),
    );
    assert!(
        refilled.ok,
        "fill('') must verify an emptied contenteditable: {refilled:?}"
    );
    assert_eq!(refilled.steps[1].verified, Some(true));
    assert_eq!(g1_data(&refilled, 2)["value"], "");

    let rewritten = g1_run(
        &mut case,
        json!([{ "action": "fill", "locator": { "by": "css", "value": "#shouting" }, "text": "abc" }]),
    );
    assert!(
        !rewritten.ok,
        "a non-empty mismatch must still fail verification: {rewritten:?}"
    );
    assert!(
        rewritten.steps[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Verification failed")),
        "{rewritten:?}"
    );

    let sticky = g1_run(
        &mut case,
        json!([{ "action": "clear", "locator": { "by": "css", "value": "#sticky" } }]),
    );
    assert!(
        !sticky.ok,
        "a page that refills the editor must fail clear verification: {sticky:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn set_input_files_with_no_paths_clears_the_selection() {
    let Some(mut case) = BrowserCase::start("upload.html").await else {
        return;
    };
    case.setup_world();
    let file = case._profile.path().join("g1-upload.txt");
    std::fs::write(&file, "g1 upload fixture\n").unwrap();
    let path = file.to_string_lossy().into_owned();
    assert_eq!(
        g1_eval(
            &mut case,
            "window.__g1_changes = 0; document.querySelector('#visible-file').addEventListener('change', () => window.__g1_changes += 1); true"
        ),
        json!(true)
    );

    let selected = g1_run(
        &mut case,
        json!([
            { "action": "set_input_files", "locator": { "by": "css", "value": "#visible-file" }, "paths": [path] },
            { "action": "eval", "expression": "document.querySelector('#visible-file').files.length" }
        ]),
    );
    assert!(selected.ok, "{selected:?}");
    assert_eq!(g1_data(&selected, 1)["value"], 1);

    let cleared = g1_run(
        &mut case,
        json!([
            { "action": "set_input_files", "locator": { "by": "css", "value": "#visible-file" }, "paths": [] },
            { "action": "eval", "expression": "JSON.stringify([document.querySelector('#visible-file').files.length, document.querySelector('#visible-file').value, window.__g1_changes])" }
        ]),
    );
    assert!(cleared.ok, "{cleared:?}");
    assert_eq!(g1_data(&cleared, 1)["value"], "[0,\"\",2]", "{cleared:?}");

    let not_a_file_input = g1_run(
        &mut case,
        json!([{ "action": "set_input_files", "locator": { "by": "css", "value": "button" }, "paths": [] }]),
    );
    assert!(!not_a_file_input.ok, "{not_a_file_input:?}");
    assert!(
        not_a_file_input.steps[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("requires <input type=\"file\">")),
        "{not_a_file_input:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn navigate_timeout_covers_the_load_event_of_a_committed_document() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let slow_load = case.server.url("g1-slow-load.html");

    let started = Instant::now();
    let report = g1_run(
        &mut case,
        json!([{ "action": "navigate", "url": slow_load, "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();

    assert!(
        !report.ok,
        "a load event held open past timeout_ms must fail the step: {report:?}"
    );
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 600ms"), "{error}");
    assert!(
        error.contains("committed but the load event was not observed"),
        "{error}"
    );
    assert!(error.contains("/g1-slow-load.html"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(report.recovery.is_none(), "{report:?}");
    assert!(
        elapsed < Duration::from_millis(2_500),
        "the load phase must end near timeout_ms, waited {elapsed:?}"
    );

    let current = g1_run(
        &mut case,
        json!([{ "action": "get_text", "locator": { "by": "css", "value": "#slow-load" } }]),
    );
    assert!(
        current.ok,
        "the committed page must be current: {current:?}"
    );
    assert_eq!(g1_data(&current, 0)["text"], "slow load");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_navigation_that_was_never_sent_leaves_the_pages_own_navigation_alone() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let own = case.server.url("slow-echo?ms=1500&own=1");
    case.tab
        .evaluate(
            &format!(
                "location.href = {}; 1",
                serde_json::to_string(&own).unwrap()
            ),
            false,
        )
        .unwrap();
    let other = case.server.url("g1-editable.html");

    let report = g1_run(
        &mut case,
        json!([{ "action": "navigate", "url": other, "timeout_ms": 0 }]),
    );

    assert!(!report.ok, "{report:?}");
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 0ms"), "{error}");
    assert!(error.contains("not sent"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(report.recovery.is_none(), "{report:?}");

    let deadline = Instant::now() + Duration::from_secs(8);
    while !case.tab.get_url().contains("own=1") {
        assert!(
            Instant::now() < deadline,
            "an unsent navigate must not stop the page's own navigation; url is {}",
            case.tab.get_url()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn main_world_reads_report_page_errors_and_never_await_page_getters() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    assert_eq!(
        g1_eval(
            &mut case,
            "const h = document.querySelector('#h'); Object.defineProperty(h, 'boom', { get() { throw new Error('underlying connection is closed'); } }); Object.defineProperty(h, 'later', { get() { return new Promise(() => {}); } }); true"
        ),
        json!(true)
    );

    let thrown = g1_run(
        &mut case,
        json!([{ "action": "expect", "locator": { "by": "css", "value": "#h" },
                 "matcher": { "type": "to_have_js_property", "name": "boom", "expected": "x" },
                 "timeout_ms": 1000 }]),
    );
    assert!(!thrown.ok, "{thrown:?}");
    let error = thrown.steps[0].error.as_deref().unwrap_or_default();
    assert!(
        error.contains("connection") && error.contains("closed"),
        "{error}"
    );
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "a page exception must not read as a dead CDP transport: {error}"
    );
    assert!(thrown.recovery.is_none(), "{thrown:?}");
    assert_ne!(thrown.steps[0].outcome.as_deref(), Some("effect_unknown"));

    let started = Instant::now();
    let pending = g1_run(
        &mut case,
        json!([{ "action": "expect", "locator": { "by": "css", "value": "#h" },
                 "matcher": { "type": "to_have_js_property", "name": "later", "expected": "x" },
                 "timeout_ms": 800 }]),
    );
    let elapsed = started.elapsed();
    assert!(!pending.ok, "{pending:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "a promise-returning getter must not hang the sample: {elapsed:?}"
    );
    assert!(pending.recovery.is_none(), "{pending:?}");
    assert!(
        g1_assertion(&pending, 0).received.is_object(),
        "the getter's promise is compared as an object: {pending:?}"
    );

    let started = Instant::now();
    let predicate = g1_run(
        &mut case,
        json!([{ "action": "wait_for_function", "locator": { "by": "css", "value": "#h" },
                 "expression": "el => new Promise(() => {})", "timeout_ms": 800 }]),
    );
    let elapsed = started.elapsed();
    assert!(!predicate.ok, "{predicate:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "a never-settling predicate must end near timeout_ms: {elapsed:?}"
    );
    let error = predicate.steps[0].error.as_deref().unwrap_or_default();
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(predicate.recovery.is_none(), "{predicate:?}");

    let plain = g1_run(
        &mut case,
        json!([{ "action": "expect", "locator": { "by": "css", "value": "#h" },
                 "matcher": { "type": "to_have_js_property", "name": "jsprop", "expected": "jp" },
                 "timeout_ms": 1000 }]),
    );
    assert!(plain.ok, "{plain:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn function_valued_evals_time_out_near_their_budget() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();

    let started = Instant::now();
    let pending = g1_run(
        &mut case,
        json!([{ "action": "eval", "expression": "() => new Promise(() => {})", "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();
    assert!(!pending.ok, "{pending:?}");
    assert_eq!(
        pending.steps[0].summary, "Eval timed out after 600ms",
        "{pending:?}"
    );
    let error = pending.steps[0].error.as_deref().unwrap_or_default();
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(pending.recovery.is_none(), "{pending:?}");
    assert!(elapsed < Duration::from_secs(5), "eval waited {elapsed:?}");
    assert_eq!(g1_eval(&mut case, "3 + 3"), json!(6));

    let started = Instant::now();
    let runaway = g1_run(
        &mut case,
        json!([{ "action": "eval", "expression": "() => { while (true) {} }", "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();
    assert!(!runaway.ok, "{runaway:?}");
    assert_eq!(
        runaway.steps[0].summary, "Eval timed out after 600ms",
        "{runaway:?}"
    );
    let error = runaway.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("terminated"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "{error}"
    );
    assert!(runaway.recovery.is_none(), "{runaway:?}");
    assert!(elapsed < Duration::from_secs(5), "eval waited {elapsed:?}");
    assert_eq!(g1_eval(&mut case, "4 + 4"), json!(8));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn search_snapshot_flags_frames_it_did_not_search() {
    let Some(mut case) = BrowserCase::start("g1-frames.html").await else {
        return;
    };
    case.setup_world();
    let report = g1_run(
        &mut case,
        json!([
            { "action": "search_snapshot", "pattern": "Inside frame button",
              "include_frames": true },
            { "action": "search_snapshot", "pattern": "Inside frame button",
              "include_frames": true, "max_frame_depth": 0 }
        ]),
    );
    assert!(report.ok, "{report:?}");

    let covered = g1_data(&report, 0);
    assert_eq!(covered["matches"].as_array().unwrap().len(), 1, "{covered}");
    assert_eq!(covered["truncated"], false, "{covered}");
    assert_eq!(covered["complete"], true, "{covered}");

    let skipped = g1_data(&report, 1);
    assert!(
        skipped["matches"].as_array().unwrap().is_empty(),
        "{skipped}"
    );
    assert_eq!(
        skipped["truncated"], true,
        "a frame skipped by max_frame_depth leaves the search incomplete: {skipped}"
    );
    assert_eq!(skipped["complete"], false, "{skipped}");
    assert!(
        skipped["incomplete"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| reason
                .as_str()
                .is_some_and(|reason| reason.contains("depth")))),
        "{skipped}"
    );
}

async fn g1_request(
    runtime: &Arc<tokio::sync::Mutex<BrowserRuntime>>,
    steps: serde_json::Value,
) -> ExecutionReport {
    execute_request_with_runtime(
        runtime.clone(),
        parse_browser_action_request(json!({ "steps": steps, "page_context": "none" }))
            .unwrap_or_else(|error| panic!("g1 request must parse: {error}")),
        &ImagePolicy::default(),
    )
    .await
    .unwrap_or_else(|error| panic!("g1 request failed outright: {error}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn untrusted_page_text_never_fences_the_runtime() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let markers = serde_json::to_string(
        &refact_lsp::refact_browser::TRANSPORT_DEAD_MARKERS
            .join(" / ")
            .repeat(30),
    )
    .unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let seeded = g1_request(
        &runtime,
        json!([{ "action": "eval", "expression": format!(
            "const text = {markers}; document.querySelector('#h').markers = text; document.querySelector('#list').innerHTML = '<li></li><li></li>'; document.querySelectorAll('#list li').forEach(li => li.textContent = text); true"
        ) }]),
    )
    .await;
    assert!(seeded.ok, "{seeded:?}");

    for (source, steps) in [
        (
            "a property value",
            json!([{ "action": "expect", "locator": { "by": "css", "value": "#h" },
                     "matcher": { "type": "to_have_js_property", "name": "markers", "expected": "x" },
                     "timeout_ms": 300 }]),
        ),
        (
            "a thrown predicate error",
            json!([{ "action": "wait_for_function", "locator": { "by": "css", "value": "#h" },
                     "expression": "el => { throw new Error(el.markers); }", "timeout_ms": 1000 }]),
        ),
        (
            "a thrown eval error",
            json!([{ "action": "eval",
                     "expression": "throw new Error(document.querySelector('#h').markers)" }]),
        ),
        (
            "element previews",
            json!([{ "action": "get_text", "locator": { "by": "css", "value": "#list li" } }]),
        ),
    ] {
        let failed = g1_request(&runtime, steps).await;
        assert!(!failed.ok, "{source}: {failed:?}");
        let error = failed.steps[0].error.as_deref().unwrap_or_default();
        assert!(
            !refact_lsp::refact_browser::is_transport_dead_error(error),
            "{source}: page text must not read as a transport loss: {error}"
        );
        assert!(failed.recovery.is_none(), "{source}: {failed:?}");
        assert!(
            runtime.lock().await.recovery_fence.is_none(),
            "{source}: the runtime must not be fenced"
        );
        let next = g1_request(
            &runtime,
            json!([{ "action": "eval", "expression": "6 * 7" }]),
        )
        .await;
        assert!(
            next.ok,
            "{source}: the next request must run without acknowledgment: {next:?}"
        );
        assert_eq!(g1_data(&next, 0)["value"], 42);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_real_transport_loss_still_fences_the_runtime() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let cancel = case.runtime.browser.cancellation_handle();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        cancel.cancel();
    });
    let outcome = execute_request_with_runtime(
        runtime.clone(),
        parse_browser_action_request(json!({
            "steps": [{ "action": "eval", "expression": "new Promise(() => {})", "timeout_ms": 20000 }],
            "page_context": "none"
        }))
        .unwrap(),
        &ImagePolicy::default(),
    )
    .await;
    closer.join().unwrap();
    match &outcome {
        Ok(report) => {
            assert!(!report.ok, "{report:?}");
            assert!(
                report
                    .recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.state_lost),
                "a closed connection is a transport loss: {report:?}"
            );
        }
        Err(error) => assert!(
            refact_lsp::refact_browser::is_transport_dead_error(error),
            "{error}"
        ),
    }
    assert!(
        runtime.lock().await.recovery_fence.is_some(),
        "a real connection loss must fence the runtime: {outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn navigate_timeout_bounds_the_wait_for_a_busy_tab() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let target_id = case.tab.get_target_id().to_string();
    let gate = case.runtime.tab_gate(&target_id);
    let other = case.server.url("g1-editable.html");
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let held = gate
        .acquire(
            refact_lsp::refact_browser::tab_gate::GateUse::Input,
            Instant::now() + Duration::from_secs(1),
        )
        .expect("the idle tab gate is free");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(3_000));
        drop(held);
    });

    let started = Instant::now();
    let report = g1_request(
        &runtime,
        json!([{ "action": "navigate", "url": other, "timeout_ms": 600 }]),
    )
    .await;
    let elapsed = started.elapsed();
    release.join().unwrap();

    assert!(!report.ok, "{report:?}");
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 600ms"), "{error}");
    assert!(error.contains("not sent"), "{error}");
    assert!(
        elapsed < Duration::from_millis(2_500),
        "waiting for the busy tab must count against timeout_ms, waited {elapsed:?}"
    );
    assert!(report.recovery.is_none(), "{report:?}");
    let current = g1_request(
        &runtime,
        json!([{ "action": "eval", "expression": "location.pathname" }]),
    )
    .await;
    assert_eq!(
        g1_data(&current, 0)["value"],
        "/g1-assertions.html",
        "{current:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn eval_results_serialize_within_the_eval_budget() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();

    let started = Instant::now();
    let slow = g1_run(
        &mut case,
        json!([{ "action": "eval",
                 "expression": "({ toJSON() { const end = Date.now() + 4000; while (Date.now() < end) {} return 1; } })",
                 "timeout_ms": 600 }]),
    );
    let elapsed = started.elapsed();
    assert!(
        !slow.ok,
        "a slow toJSON must not outlive the eval budget: {slow:?}"
    );
    assert_eq!(
        slow.steps[0].summary, "Eval timed out after 600ms",
        "{slow:?}"
    );
    assert!(
        slow.steps[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("terminated")),
        "{slow:?}"
    );
    assert!(
        elapsed < Duration::from_millis(3_500),
        "serialization waited {elapsed:?}"
    );
    assert!(slow.recovery.is_none(), "{slow:?}");
    assert_eq!(g1_eval(&mut case, "5 + 5"), json!(10));

    let throwing = g1_run(
        &mut case,
        json!([{ "action": "eval",
                 "expression": "({ toJSON() { throw new Error('no json for you'); } })" }]),
    );
    assert!(
        !throwing.ok,
        "a failed serialization must not report a null value: {throwing:?}"
    );
    assert!(
        throwing.steps[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("no json for you")),
        "{throwing:?}"
    );

    let plain = g1_run(
        &mut case,
        json!([{ "action": "eval", "expression": "({ a: 1, nested: [1, 2] })" }]),
    );
    assert!(plain.ok, "{plain:?}");
    assert_eq!(
        g1_data(&plain, 0)["value"],
        json!({ "a": 1, "nested": [1, 2] })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_navigate_timeout_quoting_markers_from_the_page_url_is_not_fenced() {
    let Some(mut case) =
        BrowserCase::start("g1-assertions.html?label=connectionclosed&other=CONNECTIONCLOSED")
            .await
    else {
        return;
    };
    case.setup_world();
    let slow = case.server.url("slow-echo?ms=4000");
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));

    let report = g1_request(
        &runtime,
        json!([{ "action": "navigate", "url": slow, "timeout_ms": 600 }]),
    )
    .await;

    assert!(!report.ok, "{report:?}");
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 600ms"), "{error}");
    assert!(error.contains("g1-assertions.html"), "{error}");
    assert!(
        !refact_lsp::refact_browser::is_transport_dead_error(error),
        "the page URL must not read as a transport loss: {error}"
    );
    assert!(report.recovery.is_none(), "{report:?}");
    assert!(
        runtime.lock().await.recovery_fence.is_none(),
        "a page URL must not fence the runtime"
    );
    let next = g1_request(
        &runtime,
        json!([{ "action": "eval", "expression": "6 * 7" }]),
    )
    .await;
    assert!(
        next.ok,
        "the next request must run without acknowledgment: {next:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_closed_download_session_still_fences_the_runtime() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_url = format!(
        "ws://{}/devtools/browser/download-monitor",
        listener.local_addr().unwrap()
    );
    let session = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = tokio_tungstenite::tungstenite::accept(stream).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let _ = socket.close(None);
        let _ = socket.flush();
    });
    let downloads = tempdir().unwrap();
    case.runtime.download_monitor = Arc::new(
        refact_lsp::refact_browser::DownloadMonitor::connect(
            &ws_url,
            downloads.path().join("downloads"),
        )
        .unwrap(),
    );
    session.join().unwrap();
    assert!(
        case.tab.is_transport_open(),
        "only the download session closes; the tab stays connected"
    );
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));

    let report = g1_request(
        &runtime,
        json!([{ "action": "wait_for_download", "timeout_ms": 3000 }]),
    )
    .await;

    assert!(!report.ok, "{report:?}");
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Download CDP session closed"), "{error}");
    assert!(
        report
            .recovery
            .as_ref()
            .is_some_and(|recovery| recovery.state_lost),
        "a lost download session is a transport loss: {report:?}"
    );
    assert!(
        runtime.lock().await.recovery_fence.is_some(),
        "a lost download session must fence the runtime"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_zero_timeout_navigate_never_touches_the_tab_gate() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let target_id = case.tab.get_target_id().to_string();
    let gate = case.runtime.tab_gate(&target_id);
    let other = case.server.url("g1-editable.html");
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let changes = gate.spatial_changes();

    let report = g1_request(
        &runtime,
        json!([{ "action": "navigate", "url": other, "timeout_ms": 0 }]),
    )
    .await;

    assert!(!report.ok, "{report:?}");
    let error = report.steps[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("Timed out after 0ms"), "{error}");
    assert!(error.contains("not sent"), "{error}");
    assert_eq!(
        gate.spatial_changes(),
        changes,
        "a navigation that dispatches nothing must not advance the spatial revision"
    );
    assert_eq!(gate.holder(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_connection_lost_after_commit_still_fences_the_runtime() {
    let Some(mut case) = BrowserCase::start("g1-assertions.html").await else {
        return;
    };
    case.setup_world();
    let slow_load = case.server.url("g1-slow-load.html");
    let cancel = case.runtime.browser.cancellation_handle();
    let runtime = Arc::new(tokio::sync::Mutex::new(case.runtime));
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(900));
        cancel.cancel();
    });

    let outcome = execute_request_with_runtime(
        runtime.clone(),
        parse_browser_action_request(json!({
            "steps": [{ "action": "navigate", "url": slow_load, "timeout_ms": 1500 }],
            "page_context": "none"
        }))
        .unwrap(),
        &ImagePolicy::default(),
    )
    .await;
    closer.join().unwrap();

    match &outcome {
        Ok(report) => {
            assert!(!report.ok, "{report:?}");
            assert!(
                report
                    .recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.state_lost),
                "a connection lost while reading the committed page is a transport loss: {report:?}"
            );
        }
        Err(error) => assert!(
            refact_lsp::refact_browser::is_transport_dead_error(error),
            "{error}"
        ),
    }
    assert!(
        runtime.lock().await.recovery_fence.is_some(),
        "the runtime must be fenced: {outcome:?}"
    );
}
