use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use super::events::{Cursor, Read, ShellEvent, ShellEvents};
use super::find::{run, FindAction, FindReply, FindRequest};
use super::page_scripts::live::{until, Live};

const FIELDS: &str =
    include_str!("../../../../tests/browser_fixtures/shell-find-parity-fields.html");
const ACCENTS: &str =
    include_str!("../../../../tests/browser_fixtures/shell-find-parity-accents.html");
const VISIBILITY: &str =
    include_str!("../../../../tests/browser_fixtures/shell-find-parity-visibility.html");

static SEQ: AtomicU64 = AtomicU64::new(1);

fn cap_page() -> String {
    format!(
        "<!doctype html><meta charset=\"utf-8\"><style>.closed{{display:none}}</style><body><p>{}</p><div id=\"more\" class=\"closed\"><p>{}</p></div></body>",
        "needle ".repeat(999),
        "needle ".repeat(5)
    )
}

fn parity() -> Live {
    Live::start_with(
        None,
        vec![
            ("/fields.html".into(), FIELDS.into()),
            ("/accents.html".into(), ACCENTS.into()),
            ("/visibility.html".into(), VISIBILITY.into()),
            ("/cap.html".into(), cap_page()),
        ],
    )
}

fn find(live: &Live, query: &str, action: FindAction, options: (bool, bool)) -> FindReply {
    run(
        live.ownership(),
        live.world(),
        &live.tab,
        &FindRequest {
            query: query.into(),
            match_case: options.0,
            whole_word: options.1,
            action,
            find_seq: SEQ.fetch_add(1, Ordering::Relaxed),
        },
    )
    .unwrap()
}

fn count(live: &Live, query: &str, options: (bool, bool)) -> usize {
    find(live, query, FindAction::Find, options).matches
}

fn utility_json(live: &Live, expression: &str) -> Value {
    let frames = live.frames();
    let text = live.utility(&frames[0], &format!("JSON.stringify({expression})"));
    serde_json::from_str(text.as_str().expect("the utility script returns text")).unwrap()
}

fn highlights(live: &Live) -> Vec<(String, u64, u64)> {
    let rows = utility_json(
        live,
        "(() => { const set = CSS.highlights.get('refact-find'); return set ? [...set].map((range) => [range.toString(), range.startOffset, range.endOffset]) : []; })()",
    );
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().to_owned(),
                row[1].as_u64().unwrap(),
                row[2].as_u64().unwrap(),
            )
        })
        .collect()
}

fn highlighted_texts(live: &Live) -> Vec<String> {
    highlights(live)
        .into_iter()
        .map(|(text, _, _)| text)
        .collect()
}

fn highlight_count(live: &Live) -> u64 {
    utility_json(
        live,
        "(() => { const set = CSS.highlights.get('refact-find'); return set ? set.size : 0; })()",
    )
    .as_u64()
    .unwrap()
}

fn next_update(
    hub: &ShellEvents,
    cursor: &mut Cursor,
    tab_id: &str,
    wanted: impl Fn(usize, usize, bool) -> bool,
) -> Option<(usize, usize, bool)> {
    loop {
        match hub.next(cursor) {
            Read::Event(envelope) => {
                if let ShellEvent::FindUpdated {
                    tab_id: id,
                    matches,
                    active,
                    capped,
                    ..
                } = envelope.event.as_ref()
                {
                    if id == tab_id && wanted(*matches, *active, *capped) {
                        return Some((*matches, *active, *capped));
                    }
                }
            }
            _ => return None,
        }
    }
}

fn no_update(hub: &ShellEvents, cursor: &mut Cursor, tab_id: &str) -> bool {
    std::thread::sleep(Duration::from_millis(900));
    next_update(hub, cursor, tab_id, |_, _, _| true).is_none()
}

fn assert_no_focus_or_edit_events(live: &Live) {
    let events = live.json("window.events");
    let others: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event.as_str().unwrap())
        .filter(|event| !event.starts_with("select:"))
        .collect();
    assert!(
        others.is_empty(),
        "find must not focus a field or fire input, change or focus events: {others:?}"
    );
    assert_eq!(live.eval("document.activeElement.nodeName"), "BODY");
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_counts_text_input_and_textarea_values_but_never_passwords() {
    let live = parity();
    live.open("/fields.html");
    let all = find(&live, "kiwi", FindAction::Find, (false, false));
    assert_eq!((all.matches, all.active, all.capped), (12, 1, false));
    for (query, options, expected) in [
        ("kiwi", (true, false), 10),
        ("KIWI", (true, false), 2),
        ("kiwi", (false, true), 12),
        ("kiw", (false, true), 0),
        ("kiw", (false, false), 12),
        ("exampl", (false, false), 2),
        ("exampl", (false, true), 0),
        ("example", (false, true), 2),
        ("kiwi value", (false, false), 4),
        ("4242", (false, false), 1),
        ("kiwi@example.com", (false, false), 1),
        ("third KIWI and kiwi", (false, false), 1),
        ("third kiwi and kiwi", (true, false), 0),
        ("second line", (false, false), 1),
        ("first kiwi second", (false, false), 0),
        ("kiwi password", (false, false), 0),
        ("kiwi masked", (false, false), 0),
        ("kiwi hidden", (false, false), 0),
        ("kiwi display none", (false, false), 0),
        ("kiwi invisible", (false, false), 0),
        ("kiwi button", (false, false), 0),
        ("cafe", (false, false), 2),
        ("cafe", (true, false), 0),
        ("caf\u{e9}", (true, false), 1),
        ("Caf\u{e9}", (true, false), 1),
    ] {
        assert_eq!(
            count(&live, query, options),
            expected,
            "{query} {options:?}"
        );
    }
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_selects_the_active_field_match_without_focus_or_input_events() {
    let live = parity();
    live.open("/fields.html");
    let initial = live.json("window.selections()");
    let first = find(&live, "kiwi", FindAction::Find, (false, false));
    assert_eq!((first.matches, first.active), (12, 1));
    assert_eq!(live.json("window.selections()"), initial);
    let order = [
        ("text", Some("5-9")),
        ("untyped", Some("8-12")),
        ("search", Some("7-11")),
        ("tel", Some("4-8")),
        ("url", Some("8-12")),
        ("email", None),
        ("readonly", Some("9-13")),
        ("disabled", Some("9-13")),
        ("area", Some("6-10")),
        ("area", Some("29-33")),
        ("area", Some("38-42")),
    ];
    for (step, (field, range)) in order.iter().enumerate() {
        let reply = find(&live, "kiwi", FindAction::Next, (false, false));
        assert_eq!(reply.active, step + 2, "#{field}");
        let mut wanted = initial.clone();
        if let Some(range) = range {
            wanted[*field] = json!(range);
        }
        assert_eq!(
            live.json("window.selections()"),
            wanted,
            "match {} sits in #{field}",
            step + 2
        );
        assert_no_focus_or_edit_events(&live);
    }
    let wrapped = find(&live, "kiwi", FindAction::Next, (false, false));
    assert_eq!(wrapped.active, 1);
    assert_eq!(live.json("window.selections()"), initial);
    find(&live, "kiwi", FindAction::Next, (false, false));
    find(&live, "", FindAction::Clear, (false, false));
    assert_eq!(live.json("window.selections()"), initial);
    assert_no_focus_or_edit_events(&live);
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_restores_the_previous_field_selection_but_never_overwrites_a_newer_one() {
    let live = parity();
    live.open("/fields.html");
    live.eval(
        "(() => { document.getElementById('text').setSelectionRange(2, 4, 'backward'); document.getElementById('area').setSelectionRange(1, 3, 'forward'); window.events.length = 0; })(); 0",
    );
    let preset = live.json("window.selections()");
    assert_eq!(preset["text"], "2-4");
    assert_eq!(preset["area"], "1-3");
    find(&live, "kiwi", FindAction::Find, (false, false));
    find(&live, "kiwi", FindAction::Next, (false, false));
    assert_eq!(live.json("window.selections()")["text"], "5-9");
    find(&live, "kiwi", FindAction::Next, (false, false));
    let moved = live.json("window.selections()");
    assert_eq!(
        moved["text"], "2-4",
        "the field left behind gets its selection back"
    );
    assert_eq!(moved["untyped"], "8-12");
    assert_eq!(live.eval("window.direction('text')"), "backward");
    find(&live, "kiwi", FindAction::Next, (false, false));
    live.eval("document.getElementById('search').setSelectionRange(1, 1); 0");
    find(&live, "kiwi", FindAction::Next, (false, false));
    let after_page_change = live.json("window.selections()");
    assert_eq!(
        after_page_change["search"], "1-1",
        "a selection the page changed meanwhile must not be overwritten"
    );
    assert_eq!(after_page_change["tel"], "4-8");
    for _ in 0..5 {
        find(&live, "kiwi", FindAction::Next, (false, false));
    }
    assert_eq!(live.json("window.selections()")["area"], "6-10");
    find(&live, "", FindAction::Clear, (false, false));
    let cleared = live.json("window.selections()");
    assert_eq!(cleared["area"], "1-3");
    assert_eq!(live.eval("window.direction('area')"), "forward");
    assert_eq!(cleared["text"], "2-4");
    assert_eq!(live.eval("window.direction('text')"), "backward");
    assert_eq!(cleared["search"], "1-1");
    assert_eq!(cleared["tel"], "0-0");
    assert_no_focus_or_edit_events(&live);
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_selects_accent_folded_field_matches_at_their_original_offsets() {
    let live = parity();
    live.open("/fields.html");
    let reply = find(&live, "cafe", FindAction::Find, (false, false));
    assert_eq!((reply.matches, reply.active), (2, 1));
    assert_eq!(live.json("window.selections()")["accent"], "0-4");
    let next = find(&live, "cafe", FindAction::Next, (false, false));
    assert_eq!(next.active, 2);
    assert_eq!(
        live.json("window.selections()")["accent"],
        "13-18",
        "the decomposed match keeps its combining mark inside the selection"
    );
    assert_no_focus_or_edit_events(&live);
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_scrolls_the_field_and_the_text_inside_it_to_the_active_match() {
    let live = parity();
    live.open("/fields.html");
    let first = find(&live, "needle", FindAction::Find, (false, false));
    assert_eq!((first.matches, first.active), (4, 1));
    let tolerance = 1.5;
    let number = |view: &Value, key: &str| view[key].as_f64().unwrap();
    for (step, field) in ["narrow", "lines", "wrapped", "deep"].iter().enumerate() {
        if step > 0 {
            find(&live, "needle", FindAction::Next, (false, false));
        }
        let view = live.json(&format!("window.fieldView('{field}', 'needle')"));
        assert_eq!(view["selection"], view["range"], "#{field}: {view}");
        match *field {
            "narrow" => {
                assert!(number(&view, "scrollLeft") > 0.0, "{view}");
                assert!(
                    number(&view, "left") >= number(&view, "scrollLeft") - tolerance
                        && number(&view, "right")
                            <= number(&view, "scrollLeft") + number(&view, "room") + tolerance,
                    "the match must be inside the visible text of the input: {view}"
                );
            }
            "lines" | "wrapped" => {
                assert!(number(&view, "scrollTop") > 0.0, "{view}");
                assert!(
                    number(&view, "rowTop") >= number(&view, "scrollTop") - tolerance
                        && number(&view, "rowBottom")
                            <= number(&view, "scrollTop")
                                + number(&view, "clientHeight")
                                + tolerance,
                    "the matching line must be inside the visible rows of the textarea: {view}"
                );
            }
            _ => {
                let pane = live.json("window.paneView()");
                let field_box = pane["field"].as_array().unwrap();
                let pane_box = pane["pane"].as_array().unwrap();
                assert!(
                    field_box[0].as_f64().unwrap() >= pane_box[0].as_f64().unwrap()
                        && field_box[1].as_f64().unwrap() <= pane_box[1].as_f64().unwrap(),
                    "the field must be scrolled into its scroller: {pane}"
                );
            }
        }
        assert!(
            number(&view, "top") >= 0.0 && number(&view, "bottom") <= number(&view, "viewport"),
            "the field must be inside the page viewport: {view}"
        );
    }
    assert_no_focus_or_edit_events(&live);
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_live_counts_follow_typing_into_a_field_without_touching_the_caret() {
    let live = parity();
    live.open("/fields.html");
    let hub = live.ownership().shell_events().unwrap();
    let tab_id = live.tab_id();
    assert_eq!(count(&live, "kiwi", (false, false)), 12);
    for _ in 0..4 {
        find(&live, "kiwi", FindAction::Next, (false, false));
    }
    assert_eq!(live.json("window.selections()")["tel"], "4-8");
    let (mut cursor, _) = hub.begin(None);
    live.eval(
        "(() => { const field = document.getElementById('text'); field.value = 'nothing'; field.dispatchEvent(new Event('input', { bubbles: true, composed: true })); })(); 0",
    );
    let removed = until(|| next_update(hub, &mut cursor, &tab_id, |matches, _, _| matches == 11));
    assert_eq!(
        removed,
        (11, 4, false),
        "the active tel match keeps its identity and moves up by one number"
    );
    live.eval(
        "(() => { const field = document.getElementById('url'); field.value = 'kiwi kiwi'; field.dispatchEvent(new Event('input', { bubbles: true, composed: true })); })(); 0",
    );
    let added = until(|| next_update(hub, &mut cursor, &tab_id, |matches, _, _| matches == 12));
    assert_eq!(added, (12, 4, false));
    let selections = live.json("window.selections()");
    assert_eq!(selections["tel"], "4-8", "the active match stays selected");
    assert_eq!(
        selections["text"], "7-7",
        "the edited field keeps the page's caret"
    );
    live.eval("document.getElementById('password').type = 'text'; 0");
    let unmasked = until(|| next_update(hub, &mut cursor, &tab_id, |matches, _, _| matches == 13));
    assert_eq!(
        unmasked,
        (13, 4, false),
        "a field that stops being a password becomes searchable"
    );
    live.eval("document.getElementById('password').type = 'password'; 0");
    let masked = until(|| next_update(hub, &mut cursor, &tab_id, |matches, _, _| matches == 12));
    assert_eq!(masked, (12, 4, false));
    live.eval("document.getElementById('tel').dispatchEvent(new Event('input', { bubbles: true, composed: true })); 0");
    assert!(no_update(hub, &mut cursor, &tab_id));
    assert_eq!(live.json("window.selections()")["tel"], "4-8");
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_ignores_accents_and_case_but_match_case_keeps_accents() {
    let live = parity();
    live.open("/accents.html");
    let cafes: Vec<&str> = vec![
        "caf\u{e9}",
        "Caf\u{e9}",
        "CAF\u{c9}",
        "Cafe\u{301}",
        "cafe\u{301}",
        "cafe",
        "Cafe",
        "cafe",
        "caf\u{e9}",
        "caf\u{e9}",
        "caf\u{e9}",
    ];
    let cases: Vec<(&str, (bool, bool), Vec<&str>)> = vec![
        ("cafe", (false, false), cafes.clone()),
        ("CAFE", (false, false), cafes.clone()),
        ("caf\u{e9}", (false, false), cafes.clone()),
        ("cafe", (true, false), vec!["cafe", "cafe"]),
        ("Cafe", (true, false), vec!["Cafe"]),
        (
            "caf\u{e9}",
            (true, false),
            vec![
                "caf\u{e9}",
                "cafe\u{301}",
                "caf\u{e9}",
                "caf\u{e9}",
                "caf\u{e9}",
            ],
        ),
        (
            "angstrom",
            (false, false),
            vec!["\u{c5}ngstr\u{f6}m", "angstrom", "A\u{30a}ngstro\u{308}m"],
        ),
        ("Angstrom", (true, false), vec![]),
        (
            "\u{c5}ngstr\u{f6}m",
            (true, false),
            vec!["\u{c5}ngstr\u{f6}m", "A\u{30a}ngstro\u{308}m"],
        ),
        ("lodz", (false, false), vec!["\u{141}\u{f3}d\u{17a}"]),
        ("aesop", (false, false), vec!["\u{c6}sop"]),
        ("oeuvre", (false, false), vec!["\u{153}uvre"]),
        ("strasse", (false, false), vec!["Stra\u{df}e"]),
        ("ore", (false, false), vec!["\u{d8}re"]),
        ("davo", (false, false), vec!["\u{111}avo"]),
        ("resume", (false, false), vec!["Re\u{301}sume\u{301}"]),
        (
            "R\u{e9}sum\u{e9}",
            (true, false),
            vec!["Re\u{301}sume\u{301}"],
        ),
        (
            "\u{435}\u{43b}\u{43a}\u{430}",
            (false, false),
            vec!["\u{401}\u{43b}\u{43a}\u{430}"],
        ),
        (
            "\u{438}\u{43e}\u{433}\u{443}\u{440}\u{442}",
            (false, false),
            vec!["\u{438}\u{43e}\u{433}\u{443}\u{440}\u{442}"],
        ),
        (
            "\u{439}\u{43e}\u{433}\u{443}\u{440}\u{442}",
            (false, false),
            vec!["\u{439}\u{43e}\u{433}\u{443}\u{440}\u{442}"],
        ),
        ("cafe across", (false, false), vec!["caf\u{e9} across"]),
    ];
    for (query, options, expected) in cases {
        let reply = find(&live, query, FindAction::Find, options);
        assert_eq!(reply.matches, expected.len(), "{query:?} {options:?}");
        assert_eq!(
            highlighted_texts(&live),
            expected,
            "{query:?} {options:?}: the highlights must cover the original characters"
        );
    }
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_maps_folded_matches_back_to_original_offsets_including_astral_text() {
    let live = parity();
    live.open("/accents.html");
    let reply = find(&live, "cafe", FindAction::Find, (false, false));
    assert_eq!(reply.matches, 11);
    let expected: Vec<(String, u64, u64)> = [
        ("caf\u{e9}", 3, 7),
        ("Caf\u{e9}", 23, 27),
        ("CAF\u{c9}", 42, 46),
        ("Cafe\u{301}", 0, 5),
        ("cafe\u{301}", 21, 26),
        ("cafe", 6, 10),
        ("Cafe", 12, 16),
        ("cafe", 25, 29),
        ("caf\u{e9}", 3, 7),
        ("caf\u{e9}", 10, 14),
        ("caf\u{e9}", 0, 1),
    ]
    .iter()
    .map(|(text, start, end)| ((*text).to_owned(), *start, *end))
    .collect();
    assert_eq!(highlights(&live), expected);
    let split = live.json(
        "(() => { const bold = document.querySelector('#split b').firstChild; const set = CSS.highlights.get('refact-find'); const last = [...set].pop(); return [last.startContainer.data, last.endContainer === bold]; })()",
    );
    assert_eq!(split, json!(["caf", true]));
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_whole_word_still_applies_to_accent_folded_matches() {
    let live = parity();
    live.open("/accents.html");
    let whole = find(&live, "cafe", FindAction::Find, (false, true));
    assert_eq!(whole.matches, 10, "cafeteria is not a whole word");
    assert_eq!(
        highlighted_texts(&live),
        vec![
            "caf\u{e9}",
            "Caf\u{e9}",
            "CAF\u{c9}",
            "Cafe\u{301}",
            "cafe\u{301}",
            "cafe",
            "Cafe",
            "caf\u{e9}",
            "caf\u{e9}",
            "caf\u{e9}",
        ]
    );
    assert_eq!(count(&live, "caf", (false, true)), 0);
    assert_eq!(count(&live, "caf", (false, false)), 11);
    assert_eq!(
        count(&live, "caf\u{e9}", (false, true)),
        10,
        "an accented query is bounded by the same word edges"
    );
    assert_eq!(count(&live, "cafe", (true, true)), 1);
    assert_eq!(highlighted_texts(&live), vec!["cafe"]);
    assert_eq!(count(&live, "angstrom", (false, true)), 3);
    assert_eq!(count(&live, "angstro", (false, true)), 0);
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_live_counts_follow_attribute_only_visibility_changes() {
    let live = parity();
    live.open("/visibility.html");
    let hub = live.ownership().shell_events().unwrap();
    let tab_id = live.tab_id();
    let first = find(&live, "kiwi", FindAction::Find, (false, false));
    assert_eq!((first.matches, first.active), (2, 1));
    let (mut cursor, _) = hub.begin(None);
    let steps = [
        ("document.getElementById('panel').className = ''", 3),
        (
            "document.getElementById('styled').style.display = 'none'",
            2,
        ),
        (
            "document.getElementById('flagged').removeAttribute('hidden')",
            3,
        ),
        (
            "document.getElementById('details').setAttribute('open', '')",
            4,
        ),
        (
            "document.getElementById('dialog').setAttribute('open', '')",
            5,
        ),
        ("document.getElementById('masked').className = ''", 6),
        ("document.getElementById('panel').className = 'closed'", 5),
        (
            "document.getElementById('details').removeAttribute('open')",
            4,
        ),
    ];
    for (change, expected) in steps {
        live.eval(&format!("{change}; 0"));
        let update = until(|| {
            next_update(hub, &mut cursor, &tab_id, |matches, _, _| {
                matches == expected
            })
        });
        assert_eq!(update, (expected, 1, false), "{change}");
        assert_eq!(highlight_count(&live) as usize, expected, "{change}");
    }
    live.eval("document.getElementById('noise').className = 'other'; 0");
    live.eval("document.getElementById('noise').setAttribute('class', 'other'); 0");
    live.eval("document.getElementById('styled').style.color = 'red'; 0");
    assert!(
        no_update(hub, &mut cursor, &tab_id),
        "attribute writes that change nothing visible must not publish a count"
    );
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_drops_the_active_match_when_an_attribute_hides_it() {
    let live = parity();
    live.open("/visibility.html");
    let hub = live.ownership().shell_events().unwrap();
    let tab_id = live.tab_id();
    let first = find(&live, "kiwi", FindAction::Find, (false, false));
    assert_eq!((first.matches, first.active), (2, 1));
    assert_eq!(
        utility_json(
            &live,
            "[...CSS.highlights.get('refact-find-active')].map((range) => range.startContainer.parentElement.id)",
        ),
        json!(["base"])
    );
    let (mut cursor, _) = hub.begin(None);
    live.eval("document.getElementById('base').hidden = true; 0");
    let hidden = until(|| next_update(hub, &mut cursor, &tab_id, |matches, _, _| matches == 1));
    assert_eq!(hidden, (1, 0, false));
    assert_eq!(highlight_count(&live), 1);
    let next = find(&live, "kiwi", FindAction::Next, (false, false));
    assert_eq!((next.matches, next.active), (1, 1));
}

#[test]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
fn real_chrome_find_keeps_the_global_cap_when_an_attribute_reveals_more_matches() {
    let live = parity();
    live.open("/cap.html");
    let hub = live.ownership().shell_events().unwrap();
    let tab_id = live.tab_id();
    let before = find(&live, "needle", FindAction::Find, (false, false));
    assert_eq!((before.matches, before.capped), (999, false));
    assert_eq!(highlight_count(&live), 999);
    let (mut cursor, _) = hub.begin(None);
    live.eval("document.getElementById('more').className = ''; 0");
    let revealed = until(|| next_update(hub, &mut cursor, &tab_id, |_, _, capped| capped));
    assert_eq!(
        (revealed.0, revealed.2),
        (1000, true),
        "1,004 matches exist but at most 1,000 are reported"
    );
    assert_eq!(
        highlight_count(&live),
        1000,
        "the painted matches follow the cap"
    );
    live.eval("document.getElementById('more').className = 'closed'; 0");
    let hidden = until(|| next_update(hub, &mut cursor, &tab_id, |_, _, capped| !capped));
    assert_eq!((hidden.0, hidden.2), (999, false));
    assert_eq!(highlight_count(&live), 999);
}
