//! The chrome tool's description and help text. Core keeps them because the browser controller
//! answers help requests with the same text; the chrome tool itself lives in `refact-tools`.

const CHROME_HELP: &str = include_str!("chrome_help.md");

const CHROME_HELP_TOPICS: &str = "overview, locators, navigation, input, forms, waits, network, routes, websockets, har, tabs, frames, dialogs, uploads, downloads, emulation, devices, clock, screenshots, artifacts, screencast, assertions, readouts, handlers, cdp, authenticators, reset, sessions, discovery, troubleshooting";

pub const CHROME_DESCRIPTION: &str = concat!(
    "Text-first batched browser automation. You read pages as text, not as pictures. Prefer the typed `request`: ONE call can carry many steps, unlike one-action-per-call servers. ",
    "The loop is: navigate -> read the returned snapshot refs -> act by ref -> repeat. Any batch that changes the page attaches a ref-annotated ARIA snapshot under `page.snapshot` automatically, so you do NOT need an `accessibility_snapshot` step after navigating; screenshots are opt-in and cost far more than the text tree. ",
    "Each `[ref=eN]` handle in that snapshot is an element address: act with `locator.by=ref`; refs come from the most recent snapshot. Use an explicit `accessibility_snapshot` step only to re-read a page that did NOT change, or to scope to a subtree with `locator`/`depth`.\n",
    "Canonical batch: {\"steps\":[{\"action\":\"navigate\",\"url\":\"https://example.com\"},{\"action\":\"click\",\"locator\":{\"by\":\"ref\",\"value\":\"e5\"}},{\"action\":\"fill\",\"locator\":{\"by\":\"ref\",\"value\":\"e7\"},\"text\":\"hi\"}]} Pass this object as `request`; e5/e7 stand for handles minted by the snapshot the previous batch returned.\n",
    "TUTORIAL: run {\"steps\":[{\"action\":\"help\"}]} for the full tutorial covering every action, parameter, and gotcha, or {\"action\":\"help\",\"topic\":\"<name>\"} for one section. Topics: ",
    "overview, locators, navigation, input, forms, waits, network, routes, websockets, har, tabs, frames, dialogs, uploads, downloads, emulation, devices, clock, screenshots, artifacts, screencast, assertions, readouts, handlers, cdp, authenticators, reset, sessions, discovery, troubleshooting",
    ". help answers from documentation and never launches the browser, so it is free to consult before a run.\n",
    "Capability groups, each with a help topic: navigation and tabs; locator-driven input plus a mouse_*/tap coordinate escape hatch; forms; waits; assertions (expect, expect_poll); readouts (bounding_box, count, input_value, all_texts, element_state); inspection and snapshots; screenshots, pdf, and filmstrip capture; network interception (route, HAR, WebSocket) and http_request; emulation, devices, storage, and cookies; the fake clock; locator handlers and dialogs; coverage and virtual authenticators; cdp_send and reset. The `action` enum below is the authoritative action list.\n",
    "Locators are ref-first with a fallback vocabulary (role, test_id, text, label, placeholder, alt_text, title, css, xpath, id, name, autocomplete) composable with nth/first/last, filter, and/or, and an outermost-first `frames` chain. Non-selecting actions are strict: ambiguous locators fail loudly with the match count.\n",
    "Page report: a page-changing batch returns `page` with the final URL and title, `page.status` for a non-2xx main document, `page.console` error/warning COUNTS (full text stays in `console` and `tab_log`), and `page.snapshot`, inlined when small and otherwise a `text/yaml` artifact plus the head, `lines`, `bytes`, and `truncated:true`. Locator-driven actions report `locator_echo`, a canonical locator generated for the element actually acted on.\n",
    "`page_context` picks the page-changed context: `snapshot` (the default) attaches the ref-annotated ARIA snapshot and NO image, `screenshot` attaches a policy-sized image instead, `both` attaches each, `none` attaches only the page header. `attach_screenshot` is the tri-state override and wins over `page_context`: true = always attach, false = never attach, omitted = follow `page_context`. `network` controls per-request report volume: `summary` (the default) emits one `method url status bytes ms` line per request, `full` keeps headers, `none` drops per-request entries.\n",
    "Click, hover, fill, clear, check, and uncheck auto-wait for actionability. Never use `wait_seconds` for readiness; use `wait_for_response`, `wait_for_load_state`, `wait_for_selector`, or `wait_for_function`.\n",
    "Result: one JSON object with `tool`, `summary`, `completion` (steps_requested/reported, failed, unknown, skipped, incomplete) plus `ok`, `steps`, `page`. Under a tight budget it is reduced as JSON: failed and effect-unknown steps are prioritized, with explicit aggregate verdicts and omission counts when step details cannot fit. If even the minimum verdict cannot fit, delivery fails explicitly rather than reporting success. At most 64 steps per call; invalid requests are rejected before the browser starts.\n",
    "Shared browser tabs: your calls default to your own tab; give it a short human name via the request-level `tab_name`. The user watches and can take a tab over (then every step on it fails with an explicit error); `human_activity` in a report lists what the user did meanwhile on the tabs you touched; a page step on a tab with a dialog waiting for the user fails with `dialog_pending` (answer it with `handle_dialog`); `reset` only clears what your chat registered. See help topics tabs, dialogs and reset.\n",
    "Recovery: if `recovery.state_lost` is true, nothing interrupted was retried; resend with `acknowledge_session_generation` set to the report's `session_generation`, then navigate again (old refs and tab ids are invalid).\n",
    "Large redacted reports may include `full_report.id`. Read it with `read_artifact` using that opaque id and byte `offset`/`limit` (default 8192, maximum 32768). The result's `content_base64` encodes the exact UTF-8 bytes; decode and concatenate chunks using `next_offset`. Retrieval is scoped to the current runtime, does not create another report artifact, and expired or evicted ids fail explicitly. Managed artifacts are bounded to 64 files, 32 MiB total, 8 MiB per file, with one-hour idle TTL. Secure managed storage is supported on Unix and Windows."
);

pub fn chrome_help_text(topic: Option<&str>) -> String {
    let sections = chrome_help_sections();
    let index = format!(
        "chrome help topics: {}\nCall {{\"action\":\"help\",\"topic\":\"<name>\"}} for one section.",
        CHROME_HELP_TOPICS
    );
    let Some(topic) = topic.map(str::trim).filter(|topic| !topic.is_empty()) else {
        let overview = sections
            .iter()
            .find(|(name, _)| name == "overview")
            .map(|(_, body)| body.as_str())
            .unwrap_or_default();
        return format!("{index}\n\n## overview\n{overview}");
    };
    match sections
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(topic))
    {
        Some((name, body)) => format!("## {name}\n{body}"),
        None => format!("Unknown help topic {topic:?}.\n\n{index}"),
    }
}

fn chrome_help_sections() -> Vec<(String, String)> {
    let mut sections = Vec::new();
    for chunk in CHROME_HELP.split("\n## ").skip(1) {
        let (name, body) = chunk.split_once('\n').unwrap_or((chunk, ""));
        sections.push((name.trim().to_string(), body.trim().to_string()));
    }
    sections
}
