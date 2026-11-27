# chrome tool tutorial

## overview

Text-first batched browser automation. You read pages as text, not as pictures.

The loop is: navigate -> read the returned snapshot refs -> act by ref -> repeat. Any batch that
changes the page attaches a ref-annotated ARIA snapshot under `page.snapshot` automatically, so you
do NOT need an `accessibility_snapshot` step after navigating. Screenshots are opt-in and cost far
more than the text tree.

Each `[ref=eN]` handle in that snapshot is an element address: act with `locator.by=ref`. Refs come
from the most recent snapshot. Use an explicit `accessibility_snapshot` step only to re-read a page
that did NOT change, or to scope to a subtree with `locator`/`depth`.

Canonical batch:

```json
{"steps":[
  {"action":"navigate","url":"https://example.com"},
  {"action":"click","locator":{"by":"ref","value":"e5"}},
  {"action":"fill","locator":{"by":"ref","value":"e7"},"text":"hi"}
]}
```

Pass this object as `request`; e5/e7 stand for handles minted by the snapshot the previous batch
returned. ONE call can carry many steps, unlike one-action-per-call servers.

Batch semantics: steps run in order and the first failing step stops the batch. Every step that was
not reached is still listed in `steps[]` with `skipped: true` and `ok: false`, so `steps.length`
always equals the number of steps you sent. Set batch-level `continue_on_error: true` to keep
running independent steps (endpoint probes, several `open_tab` candidates) after a failure; the
batch still reports `ok: false` and each failure keeps its own `error`. Soft assertions and
`click_if_exists` do not stop a batch for ordinary failures. Transport loss always stops the batch,
including with `continue_on_error`: interrupted actions are never replayed, their effects may be
unknown, and remaining steps are skipped. If `recovery.state_lost` is true, inspect the partial
results and submit a new request with `acknowledge_session_generation` set to the reported
`session_generation`, followed by an explicit navigate/open_tab/set_content step. Old tab ids and
refs are invalid after replacement; do not blindly retry actions with uncertain effects.

Page report: a page-changing batch returns `page` with the final URL and title, `page.status` when
the main document answered with a non-2xx status, `page.console` error/warning COUNTS (full text
stays in `console` and `tab_log`), and `page.snapshot`. Snapshots inline their YAML when small; a
large tree is written to a `text/yaml` artifact and `page.snapshot` carries the head plus
`{artifact:{kind,mime,path,bytes}}`, `lines`, `bytes`, and `truncated:true`. When the tree contains
iframes, `page.snapshot.frames` lists each child frame's id, url, name and depth. Locator-driven
actions report `locator_echo`: a canonical Playwright-style locator GENERATED for the element that
was actually acted on (it may name a role/name/nth you never sent), so a run stays auditable after
the refs expire and you can re-target the same element without a ref.

`page_context` picks the page-changed context: `snapshot` (the default) attaches the ref-annotated
ARIA snapshot and NO image, `screenshot` attaches a policy-sized image instead, `both` attaches
each, `none` attaches only the page header. The snapshot is attached only when the batch actually
changed the page.

`attach_screenshot` is the tri-state screenshot override and wins over `page_context`: true = always
attach, false = never attach, omitted = follow `page_context`. An explicit `screenshot` step still
returns its own image even when false, and still adds the report screenshot under the default
`snapshot` mode.

`network` controls per-request report volume: `summary` (the default) emits one
`method url status bytes ms` line per request, `full` keeps request and response headers, `none`
drops per-request entries. Route interception telemetry and the detail returned by
wait_for_request and wait_for_response stay visible in every mode. A fetch or beacon still in
flight when its document is replaced is reported once as `detached` (its completion was not
observed) instead of failed, and `network_request` shows the entry updated if its completion
arrives later. A detached request stops counting toward networkidle, but a redirect it receives
after the navigation committed is a new request that does count.

Batch-level `block_service_workers` bypasses service workers so route interception sees every
request.

`help` is this tutorial: `{"action":"help"}` returns the topic index plus this overview, and
`{"action":"help","topic":"<name>"}` returns one section. A batch containing only `help` steps is
answered from documentation and never launches the browser.

## locators

Ref-first element address or composable fallback locator.

Fallback vocabulary: `ref`; `role` with name/description, exact or regex, and
checked/pressed/selected/expanded/disabled/level/include_hidden filters; `test_id` with configurable
`attribute` (defaults to data-testid); `text`, `label`, `placeholder`, `alt_text`, `title`, `css`,
`xpath`, `id`, `name`, and `autocomplete`.

Compose with zero-based `nth` (-1 is last), `first`/`last`, `locator` (nested, evaluated under each
outer match), `filter` (has/has_not/has_text/has_not_text/visible), `and`/`or`, or an outermost-first
`frames` chain.

`exact` is a case-sensitive whole-string match; a regex ignores it. Regex options are
`{source, flags}` objects: `regex`, `name_regex`, and `description_regex`.

Non-selecting actions are strict: ambiguous locators fail loudly with the match count.
`within` is a deprecated CSS scope kept for compatibility; use `locator` for chaining.

## navigation

navigate, reload, go_back, go_forward. Chromium cannot reload a top-level `data:` document;
use `navigate` with its URL to open it again.

`navigate` with `timeout_ms` spends at most that long on the whole navigation, load event included,
and otherwise fails with `Timed out after Nms`. The error says whether the navigation was sent and
committed and names the page the tab now shows: a navigation still waiting for its response is
stopped, a committed page whose load event is late is left loading. Stopping is tab-wide, so a
response that commits at that very moment can be cut short; the error then names the page that
committed. Waiting for a busy tab counts against `timeout_ms` too. The browser connection gives up
on a single command after about 30s, so a response that takes longer than that ends as a lost
connection even with a larger `timeout_ms`. Without `timeout_ms` it waits for the response as long
as the browser connection allows, then up to 5000ms for the load event, and a late load event
succeeds with `load_event: not_observed`.

`set_content` replaces the whole document with raw html, so fixtures need no server or file; it waits
for `wait_until` (domcontentloaded, load, or networkidle; load by default) and re-bootstraps refs
like a navigation, so take a fresh accessibility_snapshot afterwards.

`page_content` returns the full serialized document including its doctype, inline under 8KB and
otherwise as an artifact path.

`add_script_tag` and `add_style_tag` inject into the current document and take exactly one of `url`
or `content`, plus an optional `script_type` such as module; both wait for a url to finish loading
and fail the step if it errors.

`add_init_script` evaluates `content` before any page script on every later navigation in this
session and mints the id it returns, so never send it an id; `remove_init_script` takes that id, and
`reset` drops every init script.

## input

click, click_if_exists, hover, focus, blur, scroll_to, press_key, drag_and_drop, drop_files.

`drag_and_drop` accepts source/target locators or refs plus optional `source_position` and
`target_position`.

Click, hover, fill, clear, check, and uncheck auto-wait for actionability.

Successful locator `click`, `click_if_exists`, `hover`, and `tap` report `data.delivered: true`.
`data.navigation` is null when no navigation was observed, or an object with `kind`: `same_document`
(with `url`), `cross_document` (with `tab_id`, `frame_id`, `loader_id`, and committed `url`), or
`pending` (with the IDs, before commit). Pending navigation does not make the pointer delivery
uncertain. A following `wait_for_load_state` on that tab waits for this loader; implicit page work
waits for its commit. `data.popup_requested` indicates an observed opener signal, and
`data.popup_grace_waited` indicates that automatic popup adoption entered its grace period.

Coordinate mouse escape hatch: mouse_move, mouse_down, mouse_up, mouse_click_xy, mouse_drag_xy, and
mouse_wheel use main-frame viewport CSS pixels and bypass locator resolution. Use these only for
canvas, map, and vision-driven UIs with no addressable element; locator/ref actions remain the
default. Locator handlers and overlay auto-dismiss do NOT guard `mouse_*` coordinate actions: an
overlay that would be dismissed before a locator action will still swallow a coordinate click.

Touch and low-level keyboard: `tap` takes either a locator (full actionability and hit-target checks,
like click) or x/y coordinates, and requires touch emulation from an earlier set_viewport step with
`has_touch` true **and** `is_mobile` true (or use `emulate_device`). The committed managed context is checked at the tap step, before input; an earlier configuration step in the same batch is supported. Non-mobile touch-only configuration is refused rather than timing out. Dirty/partially applied context must be reset before tapping. `insert_text` types into the focused element with one input event and no key
events, which suits IME-style entry but skips keyboard shortcuts; it focuses an optional locator
first. `press_sequentially` focuses its locator and then sends real per-character key events with an
optional `delay_ms` (default 0) for inputs driven by keystroke handlers such as autocomplete; prefer
`fill` for ordinary form entry.

`dispatch_event` sends a synthetic DOM event to a locator regardless of visibility, inferring the
event class from `event_type` (click gives MouseEvent, keydown KeyboardEvent, dragstart DragEvent,
and so on); `event_init` supplies the initialisation properties, with bubbles, cancelable, and
composed defaulting to true.

## forms

fill, clear, select_option, check, uncheck.

`fill` takes `clear_first` (defaults true) and `verify` (defaults true); `clear` takes `verify`.

## waits

`wait_for_function` is the way to wait on arbitrary app state: it evaluates `expression` until the
result is truthy, defaults to 100/250/500/1000ms poll intervals unless `polling_ms` fixes one, and a
thrown expression fails immediately instead of retrying.

With a `locator`, the function runs in the page's own JavaScript world without a user gesture and
sees properties set by page scripts; a returned Promise is awaited only until the step timeout. Write `expression` as a function — `el => el.textContent.includes('Ready')` —
because only a function is handed the element, which the step re-resolves on every retry so a
re-rendered node is tolerated; a plain expression is evaluated without the element being passed to
it. Without a `locator` both a plain expression and a zero-argument function work.

wait_for_popup, wait_for_selector, wait_for_navigation, wait_for_url, wait_for_text,
wait_for_network_idle, wait_for_load_state, wait_for_element_hidden, wait_for_element_stable.

Put `wait_for_popup` immediately before the popup-producing click in ONE batch; the returned popup
becomes active for later steps.

`wait_for_url` reads a plain-string `pattern` as a case-sensitive substring of the current URL, and a
`{source, flags}` pattern as a regex just like wait_for_request. Plain text is never globbed here,
unlike the glob `pattern` used by route and wait_for_request.

`wait_for_selector` takes an optional `state`: attached (the default, any match in the DOM), visible
(a match with a non-empty box), hidden (no visible match, including no match at all), or detached
(no match). Every state stays non-strict, so several matches never fail the step.

`wait_for_console_message` is the active console wait: it blocks until a console entry matches
optional `contains` and `level` (log, warning, or error, where error also covers uncaught page
errors), returns that entry redacted, and sees messages produced earlier in the same batch.
`tab_log` stays the passive read of buffered output.

Never use `wait_seconds` for readiness; use `wait_for_response`, `wait_for_load_state`, or
`wait_for_selector` for genuine synchronization.

## network

`wait_for_request` and `wait_for_response` accept a URL string or `{source,flags}` regex; both also
take an optional `method` filter and wait_for_response an optional `status`, so a wait can skip an
early 404 and land on the following 200 for the same pattern. Completed requests also appear in the
report.

`http_request` sends an HTTP call that shares the page's cookie jar in both directions: matching
cookies for the target domain and path are attached, and response Set-Cookie headers are written back
into the browser, so a logged-in page and the API call see the same session. Send `url` plus optional
`method`, `headers`, and exactly one of `body`, `body_json` (auto application/json), or `form` (auto
urlencoded); http and https only. Results carry status, final URL after redirects,
content-type/content-length (set `full_headers=true` for every header), and the body inline when it
stays under 8KB, otherwise an artifact path. Cookie values are never inlined, only the count and
names. Set `fail_on_status=true` to fail the step on a non-2xx status.

`set_network_conditions` takes latency_ms, download_kbps, upload_kbps, an optional offline flag, and
an optional `preset` of slow-3g, fast-3g, or slow-4g using Chrome DevTools values; explicit
parameters override the preset and omitted bandwidth stays unlimited. `set_cpu_throttling` takes
`rate`, a slowdown multiplier where 1 is off. Refact sends the change to the request's target (or
active) tab, and it persists through that tab's navigations. Chrome shares throttling across tabs in
the same renderer process, such as same-site popups. `reset` clears network and CPU throttling on
all tabs. After a browser relaunch, acknowledge the new session generation before throttling.

## routes

route/unroute/list_routes control HTTP interception.

`route` registers a persistent `{pattern,handler}` with fulfill, abort, continue, fallback, or
fetch_and_fulfill; `unroute` removes one pattern or all routes; `list_routes` returns active routes
in evaluation order with `order` and `times_remaining`.

Several routes may share a pattern: the newest matching route runs first, a `fallback` handler hands
the request to the next older matching route, then to the HAR replay, then to the network. Optional
`times` on a route expires it after that many matches, including matches consumed by a traversed
fallback.

`fulfill` takes `body`, or `path` to serve a file (relative paths stay inside the runtime artifact
directory and may not escape it, content type inferred from the extension unless `content_type` is
set), or `json` for a JSON body; status defaults to 200.

`fetch_and_fulfill` performs the real request from the engine (up to 20 redirects, forwarding the
page's own request headers) and fulfills with the real response, optionally overriding `status`,
`response_headers`, and `body`.

Cookie, Host, and Content-Length request headers keep their original values on continue and
fetch_and_fulfill.

Text route bodies are UTF-8 and encoded to base64 on the CDP wire; set `body_base64=true` when `body`
already contains base64 binary data.

URL patterns are globs (`*`, `**`, `{a,b}`) or `{source,flags}` regexes; `?` is literal and
JavaScript route predicates are not supported. Page-level routes may not observe requests served by
a service worker.

`abort` reasons: failed, aborted, timedout, accessdenied, connectionclosed, connectionreset,
connectionrefused, connectionaborted, connectionfailed, namenotresolved, internetdisconnected,
addressunreachable, blockedbyclient, blockedbyresponse.

## websockets

`route_web_socket` and `unroute_web_socket` install page-level WebSocket routing.
`send_web_socket_message` supplies mock page messages and `wait_for_web_socket_frame` waits for
observed traffic.

WebSocket routes take `mode`: "mock" (default) answers the page entirely from send_web_socket_message
and never reaches the real server, while "intercept" connects to the real server and relays both
directions.

Per-direction `on_page_message` and `on_server_message` take "forward" (default, relay and report),
"capture" (report and satisfy wait_for_web_socket_frame but do NOT relay), or "drop" (block the
frame; it is reported as dropped and never satisfies wait_for_web_socket_frame).

`close_web_socket` simulates a server-side close with an optional `code` and `reason` delivered to
the page's onclose. Frame reports carry the page-requested subprotocols per socket, and frame
payloads are redacted. A report lists only the sockets of the tab it reports on, and
`wait_for_web_socket_frame` waits for frames of the batch's current tab; routed requests in
`intercepted_requests` are likewise those of the reported tab.

## har

`start_har_recording` and `stop_har_recording` write a runtime-owned HAR artifact.
`start_har_recording` `update` names an existing HAR to record into, replacing matched method+url
entries and appending new ones. `route_from_har` replays it with `not_found` abort or fallback for
misses. HAR output is returned as a path and summary, never inlined.

`mode` is full or minimal; `content` is omit, embed, or attach; `url_filter` narrows what is
recorded or replayed. When recording, it matches the URL the page requested (query string
included); the HAR file itself keeps URLs and headers masked.

## tabs

open_tab, close_tab, switch_tab, list_tabs.

`open_tab` accepts optional `device`/`url`/`name`; `close_tab` accepts an optional `tab` and
otherwise closes active. Closing active selects the preceding tab in adoption order, the next tab when closing
the first, or leaves no active tab.

`target` on the request and `tab` on a step take `{"type":"active"}` or `{"type":"id","id":"..."}`.

In the shared project browser each chat works in its own tab: without an explicit `target`, a call
continues in the tab this chat used last, claims the active tab if no chat owns it yet, and otherwise
opens a fresh tab for this chat. Other chats' tabs are only reached with an explicit
`{"type":"id"}` target. Every report carries `tab_id`, the tab the batch ended on. Give a tab a
short human name (1-64 characters, no control characters) with `name` on `open_tab` or with the
request-level `tab_name`, which names the tab the call ends on; `list_tabs` shows the names.

The user sees which tab a batch works on and each step, and can take a tab over. A taken-over tab is
never a default target; targeting it, `switch_tab` or `close_tab` on it, or any further step of a
running batch on it fails with "The user has taken over tab <id>"; `list_tabs` shows it with
`agent_access: "user_only"` and no URL or title; `new_tabs` and `cdp_send` target listings never
carry its URL or title. Reports carry `human_activity` when the user acted on a tab this batch
touched while it ran: one entry per tab and kind (`navigate`, `pointer`, `key`, `text`, `wheel`,
`zoom`, ...) with `count`, `first_ms` and `last_ms`, never what was typed or clicked; moving the
pointer without a button is not recorded. Re-read the page before relying on earlier observations
when it is present. When the user zoomed the report's tab, `warnings` says so: screenshots, page
widths and coordinates then reflect that zoom.

## frames

Locators take an outermost-first `frames` chain. Each owner must resolve to exactly one iframe or
frame element. Same-process frames are supported; out-of-process frames fail explicitly.

## dialogs

`handle_dialog` with `accept` and optional `prompt_text` answers the dialog that is open on the
tab right now, if there is one; otherwise it arms the next dialog. Unarmed dialogs that open
during a batch auto-dismiss except beforeunload, which is accepted.

In the shared project browser a dialog that opened while no batch was running can be waiting for
the user. A page step on that tab waits up to 2 s for the user to answer it, then fails with
`outcome: "dialog_pending"` and the dialog kind plus a redacted message; nothing is dispatched.
Answer it with `handle_dialog`, or let the user answer it, and retry.

## uploads

`set_input_files` sets files on a file input directly; `paths: []` clears the selection and fires
input and change like a user clearing it. `expect_file_chooser` arms the chooser for a
flow that opens one: it claims the next chooser that opens on the same tab within 10 s, in the same
batch. `drop_files` delivers files to a drop target as if dragged from outside the page.

Every `paths` entry of these three steps is checked before the batch runs, so a rejected path fails
the call without the page being touched: the path must exist, resolve inside a workspace folder or
the refact config directory, and pass the privacy rules. Give absolute paths, because a relative one
resolves against the daemon's working directory. `drop_files` and `expect_file_chooser` take regular
files only; a directory is accepted just by `set_input_files` against a `webkitdirectory` input, and
it may not contain symbolic links.

## downloads

`wait_for_download` waits for a download and takes an optional `save_as`; `cancel_download` cancels
one by `id` or the latest in-progress download. A completed `id` fails without changing the
receipt or saved file. Failed downloads report `failure_reason`.

## emulation

set_viewport, emulate_media, set_locale, set_timezone, set_user_agent, set_geolocation, set_offline,
and set_extra_http_headers persist across adopted tabs and popups.

Window vs viewport: `set_viewport` is device-metrics emulation (it changes what the page measures,
not the window on screen); `set_window_bounds` moves and resizes the actual OS window with
x/y/width/height, any subset. `set_window_bounds` needs a headed browser: in headless there is no OS
window, so it succeeds without applying and tells you to use set_viewport. `reset` does not touch
window bounds.

`emulate_media` takes color_scheme (light, dark, no-preference), reduced_motion (reduce,
no-preference), forced_colors (active, none), contrast (more, less, custom, no-preference), and
`media`. Omit every field to clear all media overrides. `clear_viewport` removes the context
viewport override, restoring the launch viewport and allowing the dock to apply its pane size
again. Explicit devices on individual tabs keep their own viewport and user agent until `reset`.
Send an empty `locale`, `timezone`, or `user_agent` string to restore that launch setting without
resetting the other overrides.

Cookie state uses get_cookies, set_cookies, clear_cookies. In an owned named session,
unfiltered `clear_cookies` and `storage_state` cover all cookies in the selected browser context.
Shared sessions retain page-URL scope. Web storage uses get_storage, set_storage, clear_storage
with `kind` local or session.

`storage_state` and `set_storage_state` use Playwright's
`{cookies,origins:[{origin,local_storage}]}` login-reuse shape, and `indexed_db` true additionally
snapshots or restores IndexedDB best-effort: every database and object store of the current origin,
capped at 200 records per store with `truncated` flagged, values must survive JSON round-trip so
Blob, File, and ArrayBuffer entries are lost, and restore recreates each named database from
scratch.

`grant_permissions` state granted, denied, or prompt and `clear_permissions` control origin
permissions. `set_http_credentials` shares the lazy Fetch path with routing. Cookie, storage, and
credential values are redacted in reports.

## devices

`emulate_device` applies one named Playwright device (viewport, DPR, mobile, touch, and user agent
together). `list_devices` returns the 200+ names with an optional `filter`. mobile, tablet, and
desktop stay as aliases accepted by both emulate_device and open_tab. An unknown name is a hard error
listing the closest matches. Popups from a device tab use context or launch emulation, not the
opener’s device override.

## clock

`clock_install` pins fake time (optional `time` as unix ms or ISO string, current time by default)
and must run before the page caches Date.

`clock_fast_forward` jumps ahead firing each due timer AT MOST ONCE while `clock_run_for` advances
firing ALL callbacks along the way, so a 60s interval fires once under fast_forward and 60 times
under run_for.

`clock_pause_at` stops time at an instant, `clock_resume` restarts it, `clock_set_fixed_time` freezes
Date.now while leaving timers running, and `clock_set_system_time` shifts time silently without
firing timers.

`ticks` takes milliseconds or "MM:SS"/"HH:MM:SS". Clock actions apply only to the request's target
(or active) tab and persist through that tab's navigations. Other tabs keep their own clock state.
`reset` clears clocks on all tabs.

## screenshots

Screenshots support full_page, clip, type, quality, scale, omit_background, animations, caret, mask,
mask_color, and style. `screenshot_element` uses locator or ref.

`screenshot_elements` takes `locators` plus `compose` (grid composes one labeled contact sheet,
separate returns one image per locator).

`capture_element_states` captures one locator across `states` (default, hover, focus, active) as a
labeled strip.

`pdf` supports Chromium print options (landscape, print_background, scale, format, width, height,
margins, page_ranges, prefer_css_page_size, tagged, outline) and returns an artifact ID and path.
If the PDF exceeds the per-artifact quota, print smaller `page_ranges` or use a smaller `scale`.

## artifacts

PDF, coverage, HAR, large snapshots, oversized CDP results, and oversized http_request bodies are
written to the runtime artifact directory and returned as artifact metadata rather than inlined.
Managed artifacts include an opaque `id`; HARs explicitly written to an existing or named file
return the path instead.

Use `read_artifact` with an opaque artifact `id`. For PNGs, PDFs, and other non-text bytes,
pass `encoding:"base64"`. Results return `content_base64`; decode each chunk separately and
continue at `next_offset` (byte offsets, limit defaults to 8192 and is capped at 32768). Omit
`encoding` for the UTF-8-validated text read.

Relative `path` values on route fulfill resolve inside that artifact directory and may not escape
it.

## screencast

`capture_frames` records a burst and returns ONE composed filmstrip image (up to a 4x6 grid, each
cell labelled +NNNms) plus per-frame artifact paths and the percentage of pixels that changed against
the previous frame, so animations and transient UI are readable even without looking at pixels. It
takes `duration_ms` (defaults to 1000, capped at 10000) with either `frame_count` (2-24, defaults to
8) or `interval_ms`, and scopes to an element with `locator` or to the whole document with
`full_page`. Out-of-range values are hard errors.

`screencast_start` and `screencast_stop` bracket a manual session that auto-stops at 30000ms or 60
frames and reports that cap as a warning; `screencast_stop` composes a filmstrip unless
`compose=false`. The filmstrip is always attached, even when attach_screenshot is false.

## assertions

`expect` retries with a 5000ms default and supports state, text/value, attribute/class/CSS/id/
property, role/accessibility, count, URL/title, and ARIA snapshot matchers. Assertion failures report
expected and last received values; set `soft=true` to record a failure and continue the batch.

Set `not=true` to invert any matcher: the step retries until the matcher stops matching and a timeout
reports the still-matching value.

`to_have_text` and `to_contain_text` also accept an array of expectations across every match, exact
and same-length for to_have_text, an ordered subset for to_contain_text. An array always means this
list form, even with one or two items, and its items may mix strings and regexes; a regex is always
an object `{source, flags}`. `to_have_values` compares every selected option of a `<select
multiple>`, or the value of each match in order. `to_have_js_property` reads the property in the
page's own JavaScript world without a user gesture, so properties set by page scripts are visible; a
getter that returns a Promise is compared as that object, never awaited, and a page exception
fails the assertion. `to_have_attribute` without
`expected` asserts presence only, `to_have_css` takes an optional `pseudo` of before or after,
`to_be_checked` takes `checked` or `indeterminate` (never both), and `to_be_in_viewport` takes an
optional `ratio` between 0 and 1.

`expect_poll` evaluates `expression` and retries until the value satisfies `matcher` (equals,
contains, gt, lt, matches_regex) against `expected`, reporting attempts and elapsed like expect; it
also honours `soft`.

## readouts

Never fake these with eval or expect.

`bounding_box` returns viewport CSS-pixel x/y/width/height or null when the element is not visible.
`count` returns the match count without strictness. `input_value` returns the live value property of
an input, textarea, or select and fails on any other element. `all_texts` returns the text of every
match with `mode` inner_text or text_content plus an optional `limit` (default 50, maximum 500; the
maximum is fixed and the browser setting `capture.default_all_texts` changes only the default).
`extract_links` (optional `locator` scope) starts from the same 50/500, and the browser setting
`capture.max_extract_links` sets its maximum. `all_texts` and `extract_links` report
`total`, `returned`, `truncated`, `limit` (the one applied) and `max_limit`; raise `limit` or narrow
the locator when `truncated` is true. `get_html` inlines at most 5000 characters of outerHTML and
then reports `truncated`, `max_chars` and `total_chars`.
`element_state` returns visible, enabled, editable, checked, and stable in one read.

`styles` returns computed `property: value` lines, the first 50 followed by a `... (N more)` marker.
`property_filter` is a case-sensitive substring test against each whole `property: value` line, so
`color` also matches `background-color` and any value containing `color`; pass the exact property
name plus a colon, such as `"color:"`, to narrow it.

Other inspection: get_text, get_html, get_attribute, extract_links, extract_table, dom_snapshot,
accessibility_snapshot, styles, tab_log.

`accessibility_snapshot` takes `mode` (ai or default, defaulting to ai), `refs` (mint refs; defaults
to true in ai mode), `boxes`, `locator` to scope to a subtree, `depth` to limit nesting (deeper
children collapse into a truncated-count marker), and `max_chars`.

Instrumentation: `start_coverage` and `stop_coverage` opt into precise JavaScript and CSS usage
tracking and return bounded per-URL summaries plus a full JSON artifact.

## handlers

`add_locator_handler` and `remove_locator_handler` register recurring interstitial dismissal.
Locator handlers use `{type:"click"}` or `{type:"steps",steps:[...]}`; handler steps are ordinary
browser steps minus the ones that manage session-wide plumbing (route, unroute, list_routes, reset,
http_request, add_init_script, remove_init_script, cdp_send, and the clock_* family).

`times` bounds how often a handler fires and `no_wait_after` skips waiting for it to become hidden.

`dismiss_overlays` is the one-shot version. It only clicks known cookie/consent/close buttons, so a
legitimate modal (possibly holding your target) is never deleted; the default handler that runs
before pointer actions behaves the same way. Pass `aggressive: true` to also delete large fixed
overlays with a z-index above 1000 — an explicit, destructive opt-in that never runs automatically.
Other advanced steps: eval, highlight_element, highlight
(locator/ref plus optional `style` and `label`), hide_highlight, annotate (locator/ref plus `text`),
and fixed-delay wait_seconds.

`eval` runs `expression` as a script (statements are fine; the completion value is the result). A
returned Promise is awaited, a returned function is invoked (and its Promise awaited), and objects,
arrays, Maps, Sets and DOM nodes are serialized into `data.value` instead of collapsing to null. A
thrown exception fails the step with the JS error message. Runaway scripts of the eval itself are
terminated after optional `timeout_ms` (default and maximum 28000, because one browser command is
cut at 30s), and a returned Promise, or the Promise of a returned function, still pending a second
after that fails the step as a timeout (the Promise may still settle later); either way the page
stays usable. A page busy with its own script that never answers is not terminated: the step ends
as `effect_unknown` because the eval may still run once the page is free, so do not retry it blindly.
`wait_for_function`, `expect_poll` and `expect` end the same way when the page was busy at their
deadline. An `effect_unknown` step always stops the batch, even with `continue_on_error` or on a
`soft` assertion.

Handlers and overlay auto-dismiss do NOT guard `mouse_*` coordinate actions.

## cdp

`cdp_send` is the raw Chrome DevTools Protocol escape hatch for the long tail that has no dedicated
step: send `method` plus optional `params`, with `target` "page" (default, the active tab) or
"browser".

Prefer a dedicated step whenever one exists, because those carry actionability, redaction, and reset
bookkeeping that raw CDP does not. State set through cdp_send is invisible to list_routes and reset,
so undo it yourself; Emulation and Network mutations come back with a warning saying exactly that.

`Browser.close` is refused, and so is `Target.closeTarget` aimed at the tab this session drives.
Results return inline as JSON under 8KB and as an artifact path beyond it, cookie and storage values
are redacted, and CDP errors surface verbatim on one bounded line.

## authenticators

`add_virtual_authenticator` enables passkey testing and mints the authenticator id it returns, so
never send it an id. `remove_virtual_authenticator`, `list_credentials`, `add_credential`,
`clear_credentials`, and `set_user_verified` address that returned id. Credential ids, private keys,
user handles, blobs, and user names are redacted from reports.

## reset

`reset` is the escape hatch for sticky plumbing: one call drops every network route, HAR replay,
WebSocket route, locator handler, init script, virtual authenticator, and the fake clock, turns
offline off, drops network and CPU throttling, and clears media, viewport, device, geolocation, and
permission overrides, reporting what it cleared with counts. The viewport, DPR, and user agent
return to their launch settings; the dock can again apply its pane viewport.

It leaves cookies, storage, open tabs, and the current page untouched, and it does not touch window
bounds.

In the shared project browser, while another chat has tabs or registrations there, `reset` only
clears what the calling chat owns: the routes, HAR replay, WebSocket routes, init scripts and
locator handlers this chat registered, and the fake clock, CPU throttling, device emulation and
virtual authenticators of this chat's tabs (never of a tab another chat used last, nor of a tab the
user took over). Settings every tab shares (viewport, media, locale, timezone, user agent,
geolocation, offline, network throttling, extra headers, permissions, HTTP credentials, the
service-worker block) stay as they are and are listed in the step's warning, as are registrations
other chats made. When no other chat has state there, `reset` clears everything as above.

Steps that change shared settings, register routes, scripts or handlers, record HAR
(`start_har_recording`, `stop_har_recording`: the recorder sees every tab except tabs the user
took over, and any chat can stop it) or reach routed sockets (`send_web_socket_message`,
`close_web_socket`) carry a `shared_runtime_warning` saying they reach other chats' tabs; restore
shared settings explicitly when done.

## sessions

The omitted/default `request.session` is `shared_default`; legacy commands preserve that path.
Named sessions are explicit, isolated owned browser processes with exact chat and trusted-project
ownership. Create with a standalone `{"steps":[{"action":"create_session","name":"checkout"}]}`.
The result returns an opaque `session_id`. Every ordinary named request must carry both
`"session":"checkout"` and `"expected_session_id":"<returned UUID>"`; names alone never resolve,
missing sessions never implicitly create, and stale UUIDs fail even after name reuse.
`list_sessions` lists only this owner. Close with standalone
`{"steps":[{"action":"close_session","name":"checkout","expected_session_id":"<UUID>"}]}`.
Lifecycle actions cannot mix with page steps or a named request selector, and never launch the
default browser. Named sessions never automatically reconnect or replace their runtime. Closing
invalidates execution first; incomplete process/tab cleanup returns `ok:false` with a truthful
receipt, retaining quota/profile when cleanup cannot be verified. Explicitly close sessions when done.

## discovery

`search_snapshot` takes `pattern`, optional `regex`/`case_sensitive`, `subtree` (a live ref),
`max_results` (1–200, default 50), `include_frames` and `max_frame_depth` (0–8, default 2).
It captures a live snapshot then searches its actual minted refs; results include role, name,
ancestor refs and frame identity. The search covers up to 32768 nodes, well past the 4096-node
snapshot output cap, and reports `searched_nodes` and `total_nodes`. `total_nodes` counts only
nodes the capture knew about; frames that were not captured are not counted in it. `complete` is
false and `incomplete` lists the reasons when nodes or frames were left out: capture limits,
`max_frame_depth`, the 32-frame limit, out-of-process frames, failed frame captures, or frames
inside a scoped `subtree`. `truncated` is true when `max_results` cut the list or `complete` is
false, so narrow with `subtree`. No arbitrary DOM-text-to-ref conversion occurs. Refs found past
the 4096-node snapshot cap are replaced when a newer snapshot is taken, such as the page snapshot
at the end of a batch that changed the page; using one then fails as stale, so search again.
`accessibility_snapshot` accepts the same frame inclusion/depth options. Included child frames
have separate YAML/nodes and provenance; warnings describe partial/unsupported frame coverage.
Snapshot output is bounded, but the renderer DOM traversal itself is not a hard-bounded walk.

`network_requests` inspects the current tab's retained 200-request window, with `limit` (1–200,
default 50), optional `url_contains`, `method`, and `status`. It returns opaque request IDs;
`network_request` takes `request_id` for masked details. IDs are monitor/runtime/tab scoped and
stale or foreign IDs fail closed. `include_body:true` requests a redacted JSON response only:
identity encoding, declared bounded length, completed nonredirect response, maximum 64 KiB.
Unsupported, pending, encoded, oversized or unknown-length bodies fail explicitly; this is not
an unrestricted binary/text body API. Known header credentials and JSON secret fields are masked;
this is best-effort redaction, not detection of every semantic secret. Redirect chains whose
ExtraInfo events cannot be attributed to an exact hop expose
`header_attribution:"redirect_extra_info_unverified"`, retain only known base headers, and refuse
body retrieval rather than return potentially misattributed data.

## troubleshooting

**Strict help preflight:** documentation-only batches are still parsed and bounded before the help fast path. Unknown request/action fields, wrong types, and more than 64 steps are rejected without launching or touching a browser session.

**Opt-in profiling:** start an isolated worker with `REFACT_BROWSER_PROFILE=1` to attach a scalar-only `browser_profile` diagnostic envelope. It includes bounded fixed-label stages and transport counters, never page content or command arguments. Records are process-wide, so serialize requests in the benchmark worker; concurrent requests are not individually attributable. Inclusive CDP command time overlaps stages and must not be added to them. Ordinary workers do not drain or serialize profiling records.


Stale refs: refs come from the most recent snapshot. If a batch changed the page, use the refs from
that batch's `page.snapshot`, not from an older one. Re-read with `accessibility_snapshot` when in
doubt.

Strict-mode failure: a non-selecting action found several matches. Add `nth`, `first`/`last`, or a
`filter` to disambiguate; `count` and `all_texts` are non-strict and safe for probing.

Flaky waits: replace `wait_seconds` with `wait_for_selector`, `wait_for_load_state`,
`wait_for_response`, or `wait_for_function`.

`networkidle` never arrives on apps that poll or hold sockets open; its timeout error lists the
requests still in flight. Chromium may leave a fetch pending in its network events if the page
neither consumes nor cancels its response body. Wait for the specific response, text, selector
or predicate when full network quiescence is not needed.

`tab_log` returns the session console buffer (most recent 50 entries); `page.console` carries
error/warning counts and `console` the entries captured by the batch itself.

A coordinate click did nothing: overlays are not auto-dismissed for `mouse_*`. Dismiss the overlay
first, or use a locator action.

Routes not firing: page-level routes may not observe requests served by a service worker; set
batch-level `block_service_workers`. Check `list_routes` for evaluation order and
`times_remaining`.

Sticky state leaking between scenarios: call `reset`.
