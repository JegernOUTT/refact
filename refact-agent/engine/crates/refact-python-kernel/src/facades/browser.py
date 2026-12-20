# Refact browser facade: a Python library over the existing `chrome` controller.
#
# Executed once per bootstrap in the shared REPL namespace after common.py (kernel contract):
# only private `_RfBrowser*` classes and `_rf_browser_*` functions are defined here, nothing
# runs at import time, and host bindings (`chrome`, the QA tools, `_refact_desktop`) are looked
# up inside methods. The kernel binds the public name: `browser = _rf_root_browser`.
#
# @help browser
# Drive pages from Python over the existing Chrome controller; `chrome(request=...)` stays available.
# Build locators, events and conditions locally (no I/O); only `await`ed methods talk to the browser.
#   page = await browser.open("http://localhost:5173/orders", name="Orders")
#   await page.fill({"Status": "Overdue"})
#   r = await page.button("Apply").click(until=page.text("Filters applied").appears())
#   rows = await page.table("Orders").rows(key="Order")
# A Page is bound to one tab (and session); it never follows whichever tab is active later.
# Values are plain Python data; actions return receipts (id, effect, case, value, steps).
# Errors: LookupError (missing/ambiguous target), TimeoutError, ValueError, NotImplementedError,
# RuntimeError. `await browser.last()` returns the receipt of the previous operation.
# Topics: browser.locator, browser.events, browser.until, browser.forms, browser.tables,
# browser.frames, browser.capture, browser.network, browser.session, browser.emulation,
# browser.state, browser.qa, browser.advanced, browser.errors.
#
# @help browser.locator
# Locators are immutable recipes resolved at each awaited use (re-resolved after re-render):
#   page.role("button", name="Pay"), .button(name), .link(name), .field(label), .textbox(name),
#   .combo(name), .checkbox(name), .radio(name), .tab(name), .heading(name), .text(value, exact=),
#   .label(v), .placeholder(v), .alt_text(v), .by_title(v), .test_id(v), .css(sel), .xpath(x),
#   .element_id(v), .by_name(v), .ref("e12") (snapshot ref; tied to one document generation),
#   .locator({"by": ...}) raw BrowserLocator, .table(name), .frame(selector).
# Chain from any locator: page.test_id("cart").button("Remove"). Refine: .nth(i), .first(), .last(),
#   .filter(has=, has_not=, has_text=, has_not_text=, visible=), .and_(other), .or_(other).
# Singular actions are strict: several matches raise LookupError; narrow or use .nth(0).
# Reads: text_content(), value(), attr(name), html(), bounds(), count(), exists(), all_texts(),
#   state(), styles(), links(). Conditions: visible(), hidden(), appears(), disappears(),
#   attached(), detached(), enabled(), disabled(), checked(v), equals(x), in_(*xs),
#   contains(x), has_count(n, op=), changes(). See help("browser.Locator").
#
# @help browser.events
# Event and media descriptors are plain dicts ({"domain":"browser","target":..,"kind":..,"options":..})
# usable in until=, page.wait, page.watch and feeds.subscribe:
#   page.response(pattern, status=, method=, resource_type=, phase=), page.request(pattern, method=),
#   page.request_failed(pattern), page.console(level=, contains=), page.exception(contains=),
#   page.download(state=), page.popup(), page.dialog(type=), page.navigation(pattern=),
#   page.closed(), page.resource(kind=, loaded=), page.ws.frame(pattern, direction=, contains=).
# Media (any page or locator): q.image(every=, width=), q.clip(before=, after=, fps=),
#   q.filmstrip(before=, after=, frames=), q.video(segment=, fps=), q.pixels_changed(ratio=, fps=).
# Patterns: "**/api/**" glob, exact URL, or {"source": regex, "flags": "i"}. status: 503, "5xx", [..].
#
# @help browser.until
# Fused actions: resolve -> check when= -> dispatch once -> wait for until= -> receipt.
#   r = await page.button("Save").click(until=page.response("**/api/save", method="POST"), timeout=10)
#   r.value.status
#   r = await btn.click(until={"done": ok.appears(), "error": page.role("alert").appears()})
#   r.case  # "done" | "error"
# A single until= uses native Chrome waits armed with the action (network/download waits arm at
# batch start, DOM waits poll after dispatch). A named dict is a race armed before dispatch through
# run-scoped feeds; the first branch wins, declared order breaks ties. when= False returns
# case="skipped" without dispatch. No until= means effect="delivered" (dispatch only).
# appears()/disappears() need a transition: hidden/absent (resp. visible) when armed.
# timeout= is seconds and bounds target readiness and the wait. TimeoutError keeps the receipt.
#
# @help browser.errors
# LookupError: target missing, ambiguous (strict mode) or unknown tab/session.
# TimeoutError: a deadline passed; the action may still have taken effect (see browser.last()).
# ValueError: invalid arguments. NotImplementedError: unsupported combination (e.g. a race without
# feeds). RuntimeError: controller or transport failure, lost browser state.
# The receipt is recorded before the exception: `r = await browser.last()`; r.effect is one of
# not_dispatched, delivered, partial, effect_unknown, skipped; r.error holds the message.
# A chrome call the host fails (denied, cancelled, transport lost) records one too, with
# r.evidence.host_error; only a denial or rejected arguments are not_dispatched. No retries.
# After state loss (r.evidence.state_lost) call `await browser.acknowledge()` and recreate pages.

import re as _rf_browser_re
import time as _rf_browser_time
import base64 as _rf_browser_base64

_RF_BROWSER_SHARED = "shared_default"
_RF_BROWSER_RECEIPTS_KEPT = 64
_RF_BROWSER_RACE_DEFAULT_S = 30.0
# Receipts of this session's browser operations (newest last) and the last lost generation.
_RF_BROWSER_STATE = {"seq": 0, "last": None, "receipts": {}, "order": [], "generation": None}
_RF_BROWSER_PAGE_EVENTS = (
    "response", "request", "request_failed", "console", "exception", "download",
    "popup", "dialog", "navigation", "closed", "resource", "websocket",
)
_RF_BROWSER_LEVEL_KINDS = (
    "visible", "hidden", "attached", "detached", "enabled", "disabled", "checked",
    "count", "equals", "contains", "in",
)
_RF_BROWSER_VALUE_KINDS = ("enabled", "disabled", "checked", "equals", "contains", "in")
_RF_BROWSER_TRANSITIONS = ("appears", "disappears", "changes")
_RF_BROWSER_MEDIA = ("image", "clip", "filmstrip", "video", "pixels_changed")
_RF_BROWSER_WATCH_NAMES = (
    "response", "request", "request_failed", "console", "exception", "download",
    "popup", "dialog", "navigation", "closed", "resource", "websocket",
)


def _rf_browser_copy(value):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            out[key] = _rf_browser_copy(item)
        return out
    if isinstance(value, (list, tuple)):
        return [_rf_browser_copy(item) for item in value]
    return value


def _rf_browser_clean(**fields):
    out = {}
    for key, value in fields.items():
        if value is not None:
            out[key] = value
    return out


def _rf_browser_ms(seconds, name="timeout"):
    if seconds is None:
        return None
    if isinstance(seconds, bool) or not isinstance(seconds, (int, float)):
        raise TypeError(name + " must be a number of seconds")
    if seconds < 0:
        raise ValueError(name + " must be >= 0 seconds")
    return int(round(seconds * 1000))


def _rf_browser_now():
    return _rf_browser_time.time()


def _rf_browser_str(value, name):
    if not isinstance(value, str) or value == "":
        raise TypeError(name + " must be a non-empty string")
    return value


def _rf_browser_regex(value):
    """Regex dict {"source", "flags"} or None."""
    if isinstance(value, dict) and isinstance(value.get("source"), str):
        flags = value.get("flags") or ""
        if not isinstance(flags, str):
            raise TypeError("regex flags must be a string")
        return {"source": value["source"], "flags": flags}
    return None


def _rf_browser_pattern(pattern, name="pattern"):
    """UrlPattern wire value: glob/exact string or {"source", "flags"} regex."""
    if isinstance(pattern, str):
        if pattern == "":
            raise ValueError(name + " must not be empty")
        return pattern
    regex = _rf_browser_regex(pattern)
    if regex is not None:
        return regex
    raise TypeError(name + ' must be a URL glob string or {"source": regex, "flags": ""}')


_RF_BROWSER_RE_SPECIAL = "\\^$.*+?()[]{}|/-"


def _rf_browser_re_escape(text):
    out = []
    for ch in str(text):
        if ch in _RF_BROWSER_RE_SPECIAL:
            out.append("\\" + ch)
        else:
            out.append(ch)
    return "".join(out)


def _rf_browser_xpath_literal(text):
    text = str(text)
    if "'" not in text:
        return "'" + text + "'"
    if '"' not in text:
        return '"' + text + '"'
    parts = text.split("'")
    pieces = []
    for index, part in enumerate(parts):
        if index > 0:
            pieces.append('"' + "'" + '"')
        if part != "":
            pieces.append("'" + part + "'")
    return "concat(" + ", ".join(pieces) + ")"


def _rf_browser_error_kind(text):
    low = (text or "").lower()
    if "strict mode violation" in low or ("resolved to" in low and "elements" in low):
        return "LookupError"
    if "timed out" in low or "timeout" in low:
        return "TimeoutError"
    if (
        "not found" in low
        or "no element" in low
        or "resolution failed" in low
        or "no tab found" in low
        or "uuid mismatch" in low
        or "not ready" in low and "session" in low
    ):
        return "LookupError"
    if "argument `request` is invalid" in low or "is invalid" in low or "invalid " in low:
        return "ValueError"
    if "not supported" in low or "unsupported" in low:
        return "NotImplementedError"
    if "permission" in low and "denied" in low:
        return "PermissionError"
    return "RuntimeError"


def _rf_browser_raise(kind, message):
    if kind == "LookupError":
        raise LookupError(message)
    if kind == "TimeoutError":
        raise TimeoutError(message)
    if kind == "ValueError":
        raise ValueError(message)
    if kind == "TypeError":
        raise TypeError(message)
    if kind == "NotImplementedError":
        raise NotImplementedError(message)
    if kind == "PermissionError":
        raise PermissionError(message)
    raise RuntimeError(message)


def _rf_browser_chord(chord):
    """'Control+Shift+K' -> ('K', ['Control', 'Shift'])."""
    chord = _rf_browser_str(chord, "key")
    if chord == "+":
        return "+", []
    parts = chord.split("+")
    if parts[-1] == "":
        parts = parts[:-2] + ["+"]
    key = parts[-1]
    modifiers = []
    for part in parts[:-1]:
        name = part.strip()
        low = name.lower()
        if low in ("ctrl", "control"):
            name = "Control"
        elif low in ("cmd", "command", "meta", "super"):
            name = "Meta"
        elif low in ("alt", "option"):
            name = "Alt"
        elif low == "shift":
            name = "Shift"
        modifiers.append(name)
    return key, modifiers


def _rf_browser_nest(parent, child):
    """Chain `child` under the innermost locator of `parent` (BrowserLocator `locator` field)."""
    if parent is None:
        return _rf_browser_copy(child)
    root = _rf_browser_copy(parent)
    node = root
    while isinstance(node.get("locator"), dict):
        node = node["locator"]
    node["locator"] = _rf_browser_copy(child)
    return root


def _rf_browser_refine(loc, **fields):
    """Copy of `loc` with fields set on its innermost locator."""
    root = _rf_browser_copy(loc)
    node = root
    while isinstance(node.get("locator"), dict):
        node = node["locator"]
    for key, value in fields.items():
        if value is None:
            node.pop(key, None)
        else:
            node[key] = _rf_browser_copy(value)
    return root


def _rf_browser_refine_key(loc, key, value):
    root = _rf_browser_copy(loc)
    node = root
    while isinstance(node.get("locator"), dict):
        node = node["locator"]
    node[key] = _rf_browser_copy(value)
    return root


def _rf_browser_innermost(loc):
    node = loc
    while isinstance(node.get("locator"), dict):
        node = node["locator"]
    return node


def _rf_browser_text_matcher(value, name):
    if isinstance(value, str):
        return value
    regex = _rf_browser_regex(value)
    if regex is not None:
        return regex
    raise TypeError(name + ' must be a string or {"source": regex, "flags": ""}')


def _rf_browser_strategy(by, value, exact=None, **extra):
    loc = {"by": by}
    if isinstance(value, str):
        loc["value"] = value
    else:
        regex = _rf_browser_regex(value)
        if regex is None:
            raise TypeError(by + " locator value must be a string or a regex dict")
        if by not in ("text", "label", "placeholder", "alt_text", "title", "test_id"):
            raise TypeError(by + " locators do not take a regex")
        loc["value"] = regex["source"]
        loc["regex"] = regex
    if exact is not None:
        loc["exact"] = bool(exact)
    for key, item in extra.items():
        if item is not None:
            loc[key] = item
    return loc


def _rf_browser_role(role, name=None, exact=None, description=None, checked=None,
                     pressed=None, selected=None, expanded=None, disabled=None, level=None,
                     include_hidden=None):
    loc = {"by": "role", "role": _rf_browser_str(role, "role")}
    if name is not None:
        if isinstance(name, str):
            loc["name"] = name
        else:
            regex = _rf_browser_regex(name)
            if regex is None:
                raise TypeError("name must be a string or a regex dict")
            loc["name_regex"] = regex
    if description is not None:
        if isinstance(description, str):
            loc["description"] = description
        else:
            regex = _rf_browser_regex(description)
            if regex is None:
                raise TypeError("description must be a string or a regex dict")
            loc["description_regex"] = regex
    for key, value in (("exact", exact), ("checked", checked), ("pressed", pressed),
                       ("selected", selected), ("expanded", expanded), ("disabled", disabled),
                       ("level", level), ("include_hidden", include_hidden)):
        if value is not None:
            loc[key] = value
    return loc


def _rf_browser_wire_locator(value):
    """Accept a Locator object or a raw BrowserLocator dict."""
    if isinstance(value, _RfBrowserLocator):
        return value.wire()
    if isinstance(value, dict) and isinstance(value.get("by"), str):
        return _rf_browser_copy(value)
    raise TypeError("expected a browser locator")


# ---- table XPath (rows by key, cells by header text) --------------------------------------

def _rf_browser_header_cell(column):
    return ("(ancestor::table[1]//tr)[1]/*[self::th or self::td][normalize-space(.)="
            + _rf_browser_xpath_literal(column) + "]")


def _rf_browser_column_predicate(column):
    header = _rf_browser_header_cell(column)
    return ("[count(preceding-sibling::*[self::td or self::th]) = count(" + header
            + "/preceding-sibling::*[self::td or self::th])][" + header + "]")


def _rf_browser_cell_step(column):
    return "*[self::td or self::th]" + _rf_browser_column_predicate(column)


def _rf_browser_row_predicates(filters):
    preds = ""
    for column, value in filters.items():
        if isinstance(value, bool) or not isinstance(value, (str, int, float)):
            raise TypeError("row keys must be strings or numbers")
        preds += ("[" + _rf_browser_cell_step(column) + "[normalize-space(.)="
                  + _rf_browser_xpath_literal(str(value)) + "]]")
    return preds


def _rf_browser_rows_xpath(filters):
    return ".//tr[td]" + _rf_browser_row_predicates(filters)


# ---- conditions -> native Chrome steps ---------------------------------------------------

def _rf_browser_expected_regex(values, mode):
    escaped = [_rf_browser_re_escape(v) for v in values]
    if mode == "contains":
        return {"source": ".*" + escaped[0] + ".*", "flags": "s"}
    return {"source": "^(?:" + "|".join(escaped) + ")$", "flags": ""}


def _rf_browser_level_matcher(kind, options):
    """(matcher, negate) for a DOM level kind, or None when Chrome has no direct assertion."""
    options = options or {}
    if kind == "visible":
        return {"type": "to_be_visible"}, False
    if kind == "hidden":
        return {"type": "to_be_hidden"}, False
    if kind == "attached":
        return {"type": "to_be_attached"}, False
    if kind == "detached":
        return {"type": "to_be_attached"}, True
    if kind == "enabled":
        return {"type": "to_be_enabled"}, False
    if kind == "disabled":
        return {"type": "to_be_disabled"}, False
    if kind == "checked":
        value = options.get("value", True)
        return {"type": "to_be_checked", "checked": bool(value)}, False
    if kind == "count":
        if options.get("value") is None or options.get("op", "eq") != "eq":
            return None
        return {"type": "to_have_count", "expected": int(options["value"])}, False
    field = options.get("field") or "text"
    if kind == "equals":
        expected = str(options.get("value"))
        if isinstance(options.get("value"), dict):
            expected = _rf_browser_regex(options.get("value"))
    elif kind == "contains":
        expected = str(options.get("value"))
    elif kind == "in":
        expected = _rf_browser_expected_regex([str(v) for v in options.get("values") or []], "in")
    else:
        return None
    if field == "text":
        if kind == "contains":
            return {"type": "to_contain_text", "expected": expected}, False
        return {"type": "to_have_text", "expected": expected}, False
    if kind == "contains":
        expected = _rf_browser_expected_regex([str(options.get("value"))], "contains")
    if field == "value":
        return {"type": "to_have_value", "expected": expected}, False
    if isinstance(field, str) and field.startswith("attr:"):
        return {"type": "to_have_attribute", "name": field[5:], "expected": expected}, False
    return None


def _rf_browser_expect_step(locator, matcher, timeout_ms=None, soft=False, negate=False):
    step = {"action": "expect", "matcher": matcher}
    if locator is not None:
        step["locator"] = locator
    if timeout_ms is not None:
        step["timeout_ms"] = timeout_ms
    if soft:
        step["soft"] = True
    if negate:
        step["not"] = True
    return step


def _rf_browser_desc_locator(desc):
    target = desc.get("target") or {}
    loc = target.get("locator")
    return _rf_browser_copy(loc) if isinstance(loc, dict) else None


def _rf_browser_wait_plan(desc, timeout_ms, with_action=True):
    """Native plan for one descriptor: {"pre": [...], "post": [...], "transition": kind|None}.

    `pre` steps run immediately before the action (baselines), `post` steps after it. Returns
    None when Chrome has no faithful one-shot wait for this descriptor (feeds handle it)."""
    kind = desc.get("kind")
    options = desc.get("options") or {}
    loc = _rf_browser_desc_locator(desc)

    def with_timeout(step):
        if timeout_ms is not None:
            step["timeout_ms"] = timeout_ms
        return step

    if loc is None:
        if kind == "response":
            status = options.get("status")
            exact_status = status is None or (isinstance(status, int)
                                              and not isinstance(status, bool))
            if (not exact_status or options.get("resource_type") is not None
                    or options.get("phase") not in (None, "headers")):
                return None
            step = {"action": "wait_for_response", "pattern": options.get("pattern") or "**"}
            if options.get("method"):
                step["method"] = options["method"]
            if status is not None:
                step["status"] = status
            return {"pre": [], "post": [with_timeout(step)], "transition": None}
        if kind == "request":
            if options.get("resource_type") is not None:
                return None
            step = {"action": "wait_for_request", "pattern": options.get("pattern") or "**"}
            if options.get("method"):
                step["method"] = options["method"]
            return {"pre": [], "post": [with_timeout(step)], "transition": None}
        if kind == "download":
            if options.get("state") not in (None, "completed"):
                return None
            return {"pre": [], "post": [with_timeout({"action": "wait_for_download"})],
                    "transition": None}
        if kind == "popup":
            # Chrome arms a popup wait where it stands and resolves it after the next page
            # step, so it precedes the action; a plain wait() resolves it with an empty pause.
            post = [] if with_action else [{"action": "wait_seconds", "seconds": 0}]
            return {"pre": [with_timeout({"action": "wait_for_popup"})], "post": post,
                    "transition": None, "value": "pre"}
        if kind == "console":
            level = options.get("level")
            contains = options.get("contains")
            if level is not None and (not isinstance(level, str)
                                      or level not in ("log", "warning", "error")):
                return None
            if contains is not None and not isinstance(contains, str):
                return None
            step = {"action": "wait_for_console_message"}
            if level is not None:
                step["level"] = level
            if contains is not None:
                step["contains"] = contains
            return {"pre": [], "post": [with_timeout(step)], "transition": None}
        if kind == "navigation":
            if options.get("pattern") is None:
                if with_action:
                    # wait_for_navigation compares with the URL just before it runs, which an
                    # action has already changed; the feeds observer sees the action's navigation.
                    return None
                return {"pre": [], "post": [with_timeout({"action": "wait_for_navigation"})],
                        "transition": None}
            step = {"action": "wait_for_url", "pattern": options["pattern"]}
            return {"pre": [], "post": [with_timeout(step)], "transition": None}
        if kind == "websocket":
            if options.get("direction") is not None or options.get("contains") is not None:
                return None
            step = {"action": "wait_for_web_socket_frame"}
            if options.get("pattern") is not None:
                step["pattern"] = options["pattern"]
            return {"pre": [], "post": [with_timeout(step)], "transition": None}
        return None
    if kind in ("visible", "hidden", "attached", "detached"):
        step = {"action": "wait_for_selector", "locator": loc, "state": kind}
        return {"pre": [], "post": [with_timeout(step)], "transition": None}
    if kind == "appears":
        pre = _rf_browser_expect_step(loc, {"type": "to_be_hidden"}, 0, soft=True)
        post = with_timeout({"action": "wait_for_selector", "locator": loc, "state": "visible"})
        return {"pre": [pre], "post": [post], "transition": "appears"}
    if kind == "disappears":
        pre = _rf_browser_expect_step(loc, {"type": "to_be_visible"}, 0, soft=True)
        post = with_timeout({"action": "wait_for_selector", "locator": loc, "state": "hidden"})
        return {"pre": [pre], "post": [post], "transition": "disappears"}
    matched = _rf_browser_level_matcher(kind, options)
    if matched is None:
        return None
    matcher, negate = matched
    return {"pre": [], "post": [_rf_browser_expect_step(loc, matcher, timeout_ms, negate=negate)],
            "transition": None}


# ---- one chrome call ---------------------------------------------------------------------

class _RfBrowserRun:
    """Structured result of one `chrome` call (report from `data`, images from the result)."""

    def __init__(self, result, sent):
        result = result if isinstance(result, dict) else {}
        data = result.get("data")
        self.ok = result.get("ok") is True
        self.report = data if isinstance(data, dict) and data.get("tool") == "chrome" else None
        self.text = result.get("text") or result.get("error") or ""
        self.images = []
        for ref in result.get("images") or []:
            if isinstance(ref, dict) and isinstance(ref.get("m_content"), str):
                encoded = ref["m_content"]
                if encoded.startswith("data:") and "," in encoded:
                    encoded = encoded.split(",", 1)[1]
                self.images.append({"mime": ref.get("image") or "image/png", "data": encoded})
        report = self.report or {}
        self.steps = report.get("steps") or []
        self.identity = report.get("identity") or {}
        self.sent = sent or []

    def step(self, index):
        for step in self.steps:
            if step.get("step_index") == index:
                return step
        return {}

    def ran(self, index):
        step = self.step(index)
        return step != {} and not step.get("skipped")

    def passed(self, index):
        return self.step(index).get("ok") is True

    def data(self, index):
        data = self.step(index).get("data")
        return data if isinstance(data, dict) else {}

    def failure(self, indices):
        for index in indices:
            step = self.step(index)
            if step == {}:
                return index, {"step_index": index, "ok": False,
                               "summary": "not reported", "error": "step was not reported"}
            if step.get("ok") is not True:
                return index, step
        return None


def _rf_browser_step_message(op, step):
    message = step.get("summary") or "step failed"
    if step.get("error"):
        message = message + ": " + str(step.get("error"))
    return op + ": " + message


def _rf_browser_compact_steps(run):
    if run is None:
        return []
    out = []
    for step in run.steps:
        item = {"index": step.get("step_index"), "ok": step.get("ok") is True,
                "summary": step.get("summary")}
        for key in ("outcome", "error", "verified", "skipped", "field_kind"):
            if step.get(key) is not None:
                item[key] = step.get(key)
        out.append(item)
    return out


# ---- receipts ----------------------------------------------------------------------------

def _rf_browser_receipt(target, op, effect, case=None, value=None, run=None, started=None,
                        error=None, delivery="native", extra=None):
    state = _RF_BROWSER_STATE
    state["seq"] = state["seq"] + 1
    rid = "browser-" + str(state["seq"])
    report = run.report if run is not None and run.report is not None else {}
    evidence = {
        "tab_id": getattr(target, "tab_id", None),
        "session": target.session,
        "runtime_id": target.runtime_id,
        "url": report.get("url"),
        "title": report.get("title"),
    }
    if report.get("recovery") is not None:
        evidence["recovery"] = report.get("recovery")
        evidence["state_lost"] = (report.get("recovery") or {}).get("state_lost") is True
    if report.get("completion") is not None:
        evidence["completion"] = report.get("completion")
    for key in ("downloads", "dialogs", "new_tabs", "page_errors"):
        if report.get(key):
            evidence[key] = report.get(key)
    if extra:
        for key, item in extra.items():
            evidence[key] = item
    elapsed = None
    if started is not None:
        elapsed = int(round((_rf_browser_now() - started) * 1000))
    receipt = _rf_record({
        "id": rid, "op": op, "effect": effect, "case": case, "value": _rf_browser_copy(value),
        "delivery": delivery, "elapsed_ms": elapsed,
        "status": "ok" if error is None else "failed", "error": error,
        "steps": _rf_browser_compact_steps(run), "evidence": evidence,
    })
    state["last"] = receipt
    state["receipts"][rid] = receipt
    state["order"].append(rid)
    if len(state["order"]) > _RF_BROWSER_RECEIPTS_KEPT:
        old = state["order"].pop(0)
        state["receipts"].pop(old, None)
    return receipt


def _rf_browser_fail(target, op, kind, message, effect, run=None, started=None, case=None,
                     delivery="native"):
    """Record the receipt first, then raise the built-in exception."""
    receipt = _rf_browser_receipt(target, op, effect, case=case, run=run, started=started,
                                  error=message, delivery=delivery)
    _rf_browser_raise(kind, message + " [receipt " + receipt.id + ", effect=" + effect
                      + "; await browser.last()]")


# Errors raised before a call leaves for the browser: a denied call (PermissionError),
# arguments the dispatcher rejects while preparing it (TypeError: schema, ValueError: size) or
# no `chrome` in this run (NameError). Any other failure while awaiting the host, a lost
# transport or a cancelled run included, may follow dispatch, so its effect is unknown.
_RF_BROWSER_PREDISPATCH = ("PermissionError", "TypeError", "ValueError", "NameError")
_RF_BROWSER_RAISED = ("LookupError", "TimeoutError", "ValueError", "TypeError",
                      "NotImplementedError", "PermissionError", "RuntimeError")


def _rf_browser_host_failure(target, op, error, started=None, after=None):
    """Receipt for a host call that raised instead of returning a result, then raise again.

    `after` is the effect earlier calls of the same operation already had (e.g. "delivered"
    before a continuation wait); a call refused before dispatch keeps it. Never replays."""
    kind = type(error).__name__
    if kind in _RF_BROWSER_PREDISPATCH:
        effect = after if after is not None else "not_dispatched"
    else:
        effect = "effect_unknown"
    message = op + ": " + str(error)
    receipt = _rf_browser_receipt(target, op, effect, started=started, error=message,
                                  extra={"host_error": kind})
    if kind not in _RF_BROWSER_RAISED:
        raise error
    _rf_browser_raise(kind, message + " [receipt " + receipt.id + ", effect=" + effect
                      + "; await browser.last()]")


def _rf_browser_since(seq):
    """The newest receipt recorded after receipt number `seq`, or None when there is none: an
    operation that raised before recording its own never reports an earlier one's."""
    if _RF_BROWSER_STATE["seq"] > seq:
        return _RF_BROWSER_STATE["last"]
    return None


def _rf_browser_check_run(target, run, op, started=None):
    """Raise for calls that produced no report or lost the browser state."""
    if run.report is None:
        text = run.text or "chrome returned no structured report"
        if not run.ok:
            _rf_browser_fail(target, op, _rf_browser_error_kind(text), op + ": " + text,
                             "not_dispatched", run=run, started=started)
        _rf_browser_fail(target, op, "RuntimeError",
                         op + ": chrome returned no structured report (is chrome the built-in tool?)",
                         "effect_unknown", run=run, started=started)
    if run.report.get("data_omitted"):
        _rf_browser_fail(target, op, "RuntimeError",
                         op + ": the browser result was too large for structured data; read less at once",
                         "delivered", run=run, started=started)
    recovery = run.report.get("recovery") or {}
    if recovery.get("state_lost") is True:
        _RF_BROWSER_STATE["generation"] = run.report.get("session_generation")
        effect = "effect_unknown" if recovery.get("effect_unknown") else "not_dispatched"
        _rf_browser_fail(target, op, "RuntimeError",
                         op + ": browser state was lost (generation "
                         + str(run.report.get("session_generation"))
                         + "); call await browser.acknowledge() and recreate pages and feeds",
                         effect, run=run, started=started)


def _rf_browser_action_failure(target, run, op, action_indices, started, case=None,
                               delivery="native"):
    failed = run.failure(action_indices)
    if failed is None:
        return
    index, step = failed
    position = action_indices.index(index) if index in action_indices else 0
    if step.get("outcome") == "effect_unknown":
        effect = "effect_unknown"
    elif position > 0:
        effect = "partial"
    else:
        effect = "not_dispatched"
    message = _rf_browser_step_message(op, step)
    _rf_browser_fail(target, op, _rf_browser_error_kind(message), message, effect, run=run,
                     started=started, case=case, delivery=delivery)


async def _rf_browser_soft(target, op, step):
    """A soft assertion reports its outcome in the receipt instead of raising."""
    started = _rf_browser_now()
    run = await target._rf_run([step], op, started=started)
    result = run.step(0)
    error = _rf_browser_expect_error(result)
    if error is not None:
        _rf_browser_fail(target, op, error, _rf_browser_step_message(op, result),
                         "not_dispatched", run=run, started=started)
    passed = result.get("ok") is True
    return _rf_browser_receipt(target, op, "observed", case="passed" if passed else "failed",
                               value=result.get("assertion"), run=run, started=started,
                               error=None if passed else _rf_browser_step_message(op, result))


def _rf_browser_value(kind, data):
    if not isinstance(data, dict):
        return data
    value = _rf_browser_copy(data)
    if kind == "download" or "suggested_filename" in value:
        if value.get("filename") is None:
            name = value.get("suggested_filename")
            if not name and isinstance(value.get("local_path"), str):
                name = value["local_path"].replace("\\", "/").split("/")[-1]
            value["filename"] = name
    return value


# ---- when= / until= / races --------------------------------------------------------------

def _rf_browser_as_condition(value, default_kind="visible"):
    if isinstance(value, _RfBrowserLocator):
        return value._rf_desc(default_kind)
    if _rf_is_source(value):
        return value
    raise TypeError("expected a condition or event descriptor (e.g. q.visible(), page.response(...))")


def _rf_browser_same_target(page, desc):
    target = desc.get("target") or {}
    if desc.get("domain") != "browser":
        return False
    if target.get("session", _RF_BROWSER_SHARED) != page.session:
        return False
    tab = target.get("tab_id")
    return tab is None or tab == page.tab_id


def _rf_browser_page_for(page, desc):
    """The page a descriptor addresses (its own tab/session), defaulting to `page`."""
    target = desc.get("target") or {}
    if _rf_browser_same_target(page, desc) or desc.get("domain") != "browser":
        return page
    return _RfBrowserPage(page._rf_root, target.get("tab_id"),
                          target.get("session") or _RF_BROWSER_SHARED,
                          target.get("expected_session_id"), target.get("runtime_id"))


async def _rf_browser_guard(page, when, op, started):
    """Sample a level condition once; False means skip. Returns (passed, recheck_steps)."""
    desc = _rf_browser_as_condition(when)
    kind = desc.get("kind")
    loc = _rf_browser_desc_locator(desc)
    if desc.get("domain") != "browser" or loc is None or kind not in _RF_BROWSER_LEVEL_KINDS:
        raise ValueError(op + ": when= needs a browser level condition such as q.visible() or "
                         "q.equals(x); transitions and events cannot be sampled")
    matched = _rf_browser_level_matcher(kind, desc.get("options"))
    if matched is None:
        raise NotImplementedError(op + ": when=" + str(kind) + " with these options cannot be sampled")
    matcher, negate = matched
    guard_page = _rf_browser_page_for(page, desc)
    steps = [{"action": "count", "locator": loc},
             _rf_browser_expect_step(loc, matcher, 0, soft=True, negate=negate)]
    run = await guard_page._rf_run(steps, op + ".when", started=started)
    if not run.passed(0):
        _rf_browser_fail(page, op, "LookupError",
                         _rf_browser_step_message(op + " when=", run.step(0)),
                         "not_dispatched", run=run, started=started)
    if run.data(0).get("count") == 0 and kind in _RF_BROWSER_VALUE_KINDS:
        _rf_browser_fail(page, op, "LookupError",
                         op + ": when= target is missing, so its " + str(kind)
                         + " state is unknown (not false)", "not_dispatched", run=run,
                         started=started)
    probe = run.step(1)
    probe_error = _rf_browser_expect_error(probe)
    if probe_error is not None:
        _rf_browser_fail(page, op, probe_error, _rf_browser_step_message(op + " when=", probe),
                         "not_dispatched", run=run, started=started)
    passed = probe.get("ok") is True
    recheck = []
    if passed and guard_page is page:
        recheck = [_rf_browser_expect_step(loc, matcher, 0, negate=negate)]
    return passed, recheck


def _rf_browser_expect_error(step):
    """Error kind when an expect step failed for a reason other than an unmet assertion."""
    if step.get("ok") is True:
        return None
    text = (str(step.get("error") or "") + " " + str(step.get("summary") or "")).lower()
    if "strict mode violation" in text or ("resolved to" in text and "elements" in text):
        return "LookupError"
    if "requires locator" in text or "do not accept locator" in text or "cannot combine" in text:
        return "ValueError"
    if step.get("assertion") is None and step.get("error"):
        return _rf_browser_error_kind(text)
    return None


def _rf_browser_stamp(item):
    """Observation instant of a feeds item (top level first, then its data)."""
    stamp = getattr(item, "observed_at_ms", None)
    data = getattr(item, "data", None)
    if stamp is None and data is not None and hasattr(data, "get"):
        stamp = data.get("observed_at_ms")
    return stamp


async def _rf_browser_tie_break(sub, item):
    """Among items observed at the winner's instant, the declared-earlier branch wins.

    Reads the journal after `item` without blocking and without consuming next()."""
    stamp = _rf_browser_stamp(item)
    if stamp is None or item.seq is None:
        return item
    tied = await sub.read(after=item.seq, limit=32)
    best = item
    for other in (tied.items if tied is not None and tied.items is not None else []):
        if other.source_index is None or _rf_browser_stamp(other) != stamp:
            continue
        if best.source_index is None or other.source_index < best.source_index:
            best = other
    return best


async def _rf_browser_race(page, op, cases, steps, action_indices, timeout, started):
    """Arm run-scoped feeds for named cases, dispatch `steps`, return the first branch."""
    if not _rf_active("feeds"):
        raise NotImplementedError(op + ": until= races and non-native conditions need the feeds "
                                  "namespace, which is not available in this run")
    names = []
    sources = []
    for name, value in cases.items():
        if not isinstance(name, str) or name in ("skipped", "missing", "timeout", "unknown"):
            raise ValueError(op + ": until= branch names must be strings other than "
                             "skipped/missing/timeout/unknown")
        names.append(name)
        sources.append(_rf_browser_copy(_rf_browser_as_condition(value)))
    if len(names) == 0:
        raise ValueError(op + ": until= needs at least one branch")
    try:
        sub = await _rf_root_feeds.subscribe(*sources, scope="run", chat="off", model="off")
    except Exception as error:
        _rf_browser_receipt(page, op, "not_dispatched", started=started, error=str(error),
                            delivery="feeds", extra={"host_error": type(error).__name__})
        raise
    run = None
    try:
        if steps:
            run = await page._rf_run(steps, op, started=started)
            if action_indices and action_indices[0] > 0 and not run.passed(0):
                return _rf_browser_receipt(page, op, "skipped", case="skipped", run=run,
                                           started=started, delivery="feeds")
            _rf_browser_action_failure(page, run, op, action_indices, started, delivery="feeds")
        budget = _RF_BROWSER_RACE_DEFAULT_S if timeout is None else timeout
        remaining = max(0.0, budget - (_rf_browser_now() - started))
        observed_effect = "delivered" if steps else "not_dispatched"
        try:
            item = await sub.next(timeout=remaining)
            if item is None:
                raise RuntimeError(op + ": the observer ended before any until= branch matched")
            item = await _rf_browser_tie_break(sub, item)
        except TimeoutError:
            _rf_browser_fail(page, op, "TimeoutError",
                             op + ": no until= branch (" + ", ".join(names) + ") matched within "
                             + str(budget) + "s", observed_effect,
                             run=run, started=started, delivery="feeds")
        except Exception as error:
            _rf_browser_receipt(page, op, observed_effect, run=run, started=started,
                                error=str(error), delivery="feeds",
                                extra={"host_error": type(error).__name__})
            raise
        index = item.source_index if item.source_index is not None else 0
        case = names[index] if 0 <= index < len(names) else names[0]
        kind = sources[index].get("kind") if 0 <= index < len(sources) else None
        data = item.data.to_dict() if hasattr(item.data, "to_dict") else item.data
        effect = "confirmed" if steps else "observed"
        value = _rf_browser_value(kind, data)
        if kind == "popup":
            value = _rf_browser_popup_value(page, value, True)
        return _rf_browser_receipt(page, op, effect, case=case, value=value, run=run,
                                   started=started, delivery="feeds",
                                   extra={"feed_seq": item.seq})
    finally:
        try:
            await sub.stop()
        except (RuntimeError, PermissionError, TimeoutError, LookupError, ValueError,
                TypeError, NotImplementedError) as cleanup:
            print(op + ": observer cleanup deferred to run end: " + str(cleanup))


def _rf_browser_popup_value(target, value, scoped):
    """Popup value with the identity needed to drive it: tab, opener, session and runtime."""
    out = _rf_browser_copy(value) if isinstance(value, dict) else {}
    if not scoped or out.get("opener_tab_id") is None:
        out["opener_tab_id"] = target.tab_id if scoped else None
    out["session"] = target.session
    out["runtime_id"] = target.runtime_id
    out["opener_scoped"] = scoped
    return out


async def _rf_browser_pin_tab(target, op, started):
    """A Page pinned to the tab a session-level target acts on now (one list_tabs call)."""
    run = await target._rf_run([{"action": "list_tabs"}], op, started=started)
    _rf_browser_action_failure(target, run, op, [0], started)
    tab_id = run.identity.get("tab_id")
    if not tab_id:
        for tab in run.data(0).get("tabs") or []:
            if tab.get("active") is True:
                tab_id = tab.get("id")
    if not tab_id:
        raise LookupError(op + ": this browser has no current tab to watch for popups; open a "
                          "page first")
    return _RfBrowserPage(target._rf_root, tab_id, target.session, target.session_id,
                          run.identity.get("runtime_id") or target.runtime_id)


async def _rf_browser_popup_race(page, op, desc, before, action_steps, timeout, started):
    """Popup through the feed scoped to the opener: the exact tab the action runs on.

    A session-level target is pinned to its current tab first so the feed and the action
    address the same tab; the descriptor is bound to that tab when it names none."""
    target = page
    if page.tab_id is None:
        target = await _rf_browser_pin_tab(page, op, started)
    spec = _rf_browser_copy(desc.get("target") or {})
    if spec.get("tab_id") is None:
        desc = _rf_browser_copy(desc)
        spec["tab_id"] = target.tab_id
        if target.runtime_id and spec.get("runtime_id") is None:
            spec["runtime_id"] = target.runtime_id
        desc["target"] = spec
    steps = before + action_steps
    return await _rf_browser_race(target, op, {"matched": desc}, steps,
                                  list(range(len(before), len(steps))), timeout, started)


async def _rf_browser_continue_wait(page, op, post, timeout, started, after=None):
    """Keep waiting past the controller's per-step wait cap until `timeout` (seconds) passes.

    Returns the last continuation run, or None when no time was left to continue. `after` is
    the effect the operation already had (its action ran in an earlier call)."""
    last = None
    while True:
        remaining = timeout - (_rf_browser_now() - started)
        if remaining <= 0.5:
            return last
        steps = []
        for step in post:
            again = _rf_browser_copy(step)
            again["timeout_ms"] = _rf_browser_ms(remaining)
            steps.append(again)
        last = await page._rf_run(steps, op, started=started, after=after)
        result = last.step(0)
        if result.get("ok") is True:
            return last
        if _rf_browser_error_kind(_rf_browser_step_message(op, result)) != "TimeoutError":
            return last


async def _rf_browser_native(page, op, desc, plan, steps_before, action_steps, timeout,
                             started):
    pre = plan["pre"]
    post = plan["post"]
    steps = steps_before + pre + action_steps + post
    base = len(steps_before)
    action_indices = list(range(base + len(pre), base + len(pre) + len(action_steps)))
    post_index = base + len(pre) + len(action_steps)
    run = await page._rf_run(steps, op, started=started)
    first_run = run
    if base > 0 and not run.passed(0):
        return _rf_browser_receipt(page, op, "skipped", case="skipped", run=run, started=started)
    _rf_browser_action_failure(page, run, op, action_indices, started)
    transition = plan["transition"]
    if transition is not None:
        baseline = run.step(base)
        baseline_error = _rf_browser_expect_error(baseline)
        if baseline_error is not None:
            _rf_browser_fail(page, op, baseline_error,
                             _rf_browser_step_message(op + " until=", baseline),
                             "delivered" if action_steps else "not_dispatched", run=run,
                             started=started)
    effect_after = "delivered" if action_steps else "not_dispatched"
    from_pre = plan.get("value") == "pre"
    value_index = base if from_pre else post_index
    result = run.step(value_index)
    value_run = run
    if result.get("ok") is not True:
        message = _rf_browser_step_message(op + " until=", result)
        if (_rf_browser_error_kind(message) == "TimeoutError" and timeout is not None
                and not from_pre):
            more = await _rf_browser_continue_wait(page, op, post, timeout, started,
                                                   effect_after)
            if more is not None:
                run = more
                result = more.step(0)
                value_run = more
                value_index = 0
                message = _rf_browser_step_message(op + " until=", result)
        if result.get("ok") is not True:
            _rf_browser_fail(page, op, _rf_browser_error_kind(message), message, effect_after,
                             run=run, started=started)
    if transition is not None and first_run.step(base).get("ok") is not True:
        # The target already matched when armed: require the full edge after dispatch.
        loc = _rf_browser_desc_locator(desc)
        first, second = ("hidden", "visible") if transition == "appears" else ("visible", "hidden")
        remaining = None
        if timeout is not None:
            remaining = _rf_browser_ms(max(0.0, timeout - (_rf_browser_now() - started)))
        edge = []
        for state in (first, second):
            step = {"action": "wait_for_selector", "locator": loc, "state": state}
            if remaining is not None:
                step["timeout_ms"] = remaining
            edge.append(step)
        run = await page._rf_run(edge, op, started=started, after=effect_after)
        failed = run.failure([0, 1])
        if failed is not None:
            message = _rf_browser_step_message(
                op + " until=" + transition + " (it already matched when armed)", failed[1])
            _rf_browser_fail(page, op, _rf_browser_error_kind(message), message, effect_after,
                             run=run, started=started)
        return _rf_browser_receipt(page, op, "confirmed" if action_steps else "observed",
                                   case="matched", value=True, run=run, started=started)
    data = value_run.data(value_index)
    kind = desc.get("kind")
    if kind in ("response", "request", "download", "popup", "console", "navigation",
                "websocket"):
        value = _rf_browser_value(kind, data) if data else True
        if kind == "popup":
            # Chrome's native popup wait accepts any new tab the user did not open.
            value = _rf_browser_popup_value(page, data, False)
    else:
        assertion = result.get("assertion") or {}
        value = assertion.get("received", True) if kind in ("equals", "contains", "in",
                                                             "count") else True
    return _rf_browser_receipt(page, op, "confirmed" if action_steps else "observed",
                               case="matched", value=value, run=run, started=started)


async def _rf_browser_act(page, op, action_steps, when=None, until=None, timeout=None,
                          value_from=None):
    """resolve -> when= -> dispatch once -> until= -> receipt (one host call when possible)."""
    started = _rf_browser_now()
    timeout_ms = _rf_browser_ms(timeout)
    recheck = []
    if when is not None:
        passed, recheck = await _rf_browser_guard(page, when, op, started)
        if not passed:
            return _rf_browser_receipt(page, op, "skipped", case="skipped", started=started)
    if until is None:
        steps = recheck + action_steps
        run = await page._rf_run(steps, op, started=started)
        if recheck and not run.passed(0):
            return _rf_browser_receipt(page, op, "skipped", case="skipped", run=run,
                                       started=started)
        indices = list(range(len(recheck), len(steps)))
        _rf_browser_action_failure(page, run, op, indices, started)
        value = value_from(run, len(recheck)) if value_from is not None else None
        effect = "delivered"
        if len(action_steps) > 0 and run.step(indices[-1]).get("verified") is True:
            effect = "confirmed"
        return _rf_browser_receipt(page, op, effect, value=value, run=run, started=started)
    if isinstance(until, dict) and not _rf_is_source(until):
        steps = recheck + action_steps
        return await _rf_browser_race(page, op, until, steps,
                                      list(range(len(recheck), len(steps))), timeout, started)
    desc = _rf_browser_as_condition(until)
    if (desc.get("kind") == "popup" and _rf_active("feeds")
            and _rf_browser_same_target(page, desc)):
        return await _rf_browser_popup_race(page, op, desc, recheck, action_steps, timeout,
                                            started)
    plan = None
    if _rf_browser_same_target(page, desc):
        plan = _rf_browser_wait_plan(desc, timeout_ms)
    if plan is None:
        if (desc.get("kind") == "navigation" and not _rf_active("feeds")
                and _rf_browser_same_target(page, desc)
                and (desc.get("options") or {}).get("pattern") is None):
            raise NotImplementedError(op + ": until=navigation() after an action needs the feeds "
                                      "namespace, which is not available in this run; pass "
                                      "navigation(pattern=...) to wait for the new URL natively")
        steps = recheck + action_steps
        return await _rf_browser_race(page, op, {"matched": desc}, steps,
                                      list(range(len(recheck), len(steps))), timeout, started)
    return await _rf_browser_native(page, op, desc, plan, recheck, action_steps, timeout, started)


async def _rf_browser_wait(page, cond, timeout, op):
    started = _rf_browser_now()
    if isinstance(cond, dict) and not _rf_is_source(cond):
        return await _rf_browser_race(page, op, cond, [], [], timeout, started)
    desc = _rf_browser_as_condition(cond)
    target_page = _rf_browser_page_for(page, desc)
    if desc.get("domain") == "browser" and desc.get("kind") == "popup" and _rf_active("feeds"):
        return await _rf_browser_popup_race(target_page, op, desc, [], [], timeout, started)
    plan = None
    if desc.get("domain") == "browser":
        plan = _rf_browser_wait_plan(desc, _rf_browser_ms(timeout), with_action=False)
    if plan is None:
        return await _rf_browser_race(target_page, op, {"matched": desc}, [], [], timeout,
                                      started)
    return await _rf_browser_native(target_page, op, desc, plan, [], [], timeout, started)


async def _rf_browser_watch(page, events, op):
    if not _rf_active("feeds"):
        raise NotImplementedError(op + ": watch() needs the feeds namespace, which is not "
                                  "available in this run")
    sources = []
    for event in events:
        if isinstance(event, str):
            if event not in _RF_BROWSER_WATCH_NAMES:
                raise ValueError(op + ": unknown event name " + repr(event) + "; use one of "
                                 + ", ".join(_RF_BROWSER_WATCH_NAMES))
            sources.append(page._rf_event(event, {}))
        else:
            sources.append(_rf_browser_as_condition(event))
    if len(sources) == 0:
        raise ValueError(op + ": watch() needs at least one event")
    return await _rf_root_feeds.subscribe(*sources, scope="run", chat="off", model="off")


# ---- targets: shared request plumbing ----------------------------------------------------

class _RfBrowserTarget:
    """Common request plumbing for a page (tab) or a session (its current tab)."""

    def _rf_bind(self, root, session, session_id, runtime_id, tab_id):
        self._rf_root = root
        self.session = session or _RF_BROWSER_SHARED
        self.session_id = session_id
        self.runtime_id = runtime_id
        self.tab_id = tab_id
        if self.session != _RF_BROWSER_SHARED and not session_id:
            raise ValueError("a named browser session needs its session_id; use await browser.session(name)")

    def _rf_request(self, steps, continue_on_error=False, lean=True):
        request = {"steps": steps}
        if lean:
            request["page_context"] = "none"
            request["network"] = "none"
            request["attach_screenshot"] = False
        if self.session != _RF_BROWSER_SHARED:
            request["session"] = self.session
            request["expected_session_id"] = self.session_id
        if self.tab_id is not None:
            request["target"] = {"type": "id", "id": self.tab_id}
        if continue_on_error:
            request["continue_on_error"] = True
        return request

    def _rf_absorb(self, run):
        identity = run.identity or {}
        if identity.get("session") not in (None, self.session):
            return
        if identity.get("runtime_id"):
            self.runtime_id = identity.get("runtime_id")
        report = run.report or {}
        if self.tab_id is not None and identity.get("tab_id") == self.tab_id:
            if report.get("url") is not None:
                self.url = report.get("url")
            if report.get("title") is not None:
                self.title = report.get("title")

    async def _rf_call(self, request, op, capture=False, started=None, after=None):
        plain = _rf_plain(request)
        try:
            if capture:
                # Images of a capture belong to the returned Capture; Capture.show() displays them.
                result = await chrome(request=plain, _rf_capture=True)
            else:
                result = await chrome(request=plain)
        except Exception as error:
            # No result to read: this call's own receipt replaces the previous operation's in
            # browser.last() before the error propagates.
            _rf_browser_host_failure(self, op, error, started, after)
        run = _RfBrowserRun(result, request.get("steps"))
        self._rf_absorb(run)
        return run

    async def _rf_run(self, steps, op, continue_on_error=False, started=None, capture=False,
                      after=None):
        if len(steps) > 64:
            raise ValueError(op + ": a single browser request holds at most 64 steps")
        run = await self._rf_call(self._rf_request(steps, continue_on_error), op, capture,
                                  started, after)
        _rf_browser_check_run(self, run, op, started)
        return run

    async def _rf_step(self, op, step):
        """Run one step; raise on failure; return its data dict."""
        started = _rf_browser_now()
        run = await self._rf_run([step], op, started=started)
        _rf_browser_action_failure(self, run, op, [0], started)
        return run.data(0)

    async def _rf_do(self, op, step, value_key=None):
        """Run one effectful step and return its receipt."""
        def value_from(run, index):
            data = run.data(index)
            if value_key is None:
                return data if data else None
            return data.get(value_key)
        return await _rf_browser_act(self, op, [step], value_from=value_from)

    # ---- advanced path ------------------------------------------------------------------

    # @help browser.advanced
    # Every Chrome action stays reachable with this page's identity:
    #   data = await page.step("get_cookies", urls=["https://example.test"])  # one step, its data
    #   report = await page.run({"action": "reload"}, {"action": "list_routes"})  # raw report record
    #   await chrome(request={...})  # the unchanged tool for precise existing programs
    # Field names follow help("chrome"); `help` topics: await browser.help("routes").

    # @help browser.Page.step(action, **fields) -> dict
    # Run one Chrome action on this page; raise on failure; return its data (a record).
    async def step(self, action, **fields):
        step = {"action": _rf_browser_str(action, "action")}
        for key, value in fields.items():
            if value is not None:
                step[key] = _rf_plain(value)
        return _rf_record(await self._rf_step(action, step))

    # @help browser.Page.run(*steps, continue_on_error=False) -> record
    # Send raw Chrome steps (<=64) bound to this page; returns the structured report as a record
    # (ok, steps, completion, url, title, identity, ...). Step failures do not raise; inspect them.
    async def run(self, *steps, continue_on_error=False):
        if len(steps) == 1 and isinstance(steps[0], list):
            steps = steps[0]
        plain = []
        for step in steps:
            if not isinstance(step, dict) or not isinstance(step.get("action"), str):
                raise TypeError("run() takes Chrome step dicts like {\"action\": \"reload\"}")
            plain.append(_rf_plain(step))
        run = await self._rf_run(plain, "run", continue_on_error=continue_on_error)
        return _rf_record(run.report)

    # ---- network ----------------------------------------------------------------------

    # @help browser.Page.http(url, *, method=None, headers=None, body=None, json=None, form=None, timeout=None, max_redirects=None, fail_on_status=None, full_headers=None) -> record
    # HTTP request through the page's browser context (cookies apply); returns status, headers, body.
    async def http(self, url, method=None, headers=None, body=None, json=None, form=None,
                   timeout=None, max_redirects=None, fail_on_status=None, full_headers=None):
        step = _rf_browser_clean(action="http_request", url=_rf_browser_str(url, "url"),
                                 method=method, headers=headers, body=body, body_json=json,
                                 form=form, timeout_ms=_rf_browser_ms(timeout),
                                 max_redirects=max_redirects, fail_on_status=fail_on_status,
                                 full_headers=full_headers)
        return _rf_record(await self._rf_step("http", step))

    # ---- emulation -----------------------------------------------------------------------

    # @help browser.emulation
    # Page/context emulation (each returns a receipt): page.viewport(w, h, scale=, mobile=, touch=),
    # .clear_viewport(), .window_bounds(x=, y=, width=, height=), .emulate_media(color_scheme=,
    # reduced_motion=, forced_colors=, contrast=, media=), .locale(tag), .timezone(tz),
    # .user_agent(ua, accept_language=), .geolocation(lat, lon, accuracy=), .offline(True),
    # .network_conditions(preset=, latency_ms=, download_kbps=, upload_kbps=, offline=),
    # .cpu_throttling(rate), .emulate_device(name), .extra_headers({...}); await browser.devices().
    # Resizing alone is not touch emulation; theme emulation may not change app-specific themes.

    # @help browser.Page.viewport(width, height, *, scale=None, mobile=None, touch=None) -> Receipt
    async def viewport(self, width, height, scale=None, mobile=None, touch=None):
        return await self._rf_do("viewport", _rf_browser_clean(
            action="set_viewport", width=width, height=height, device_scale_factor=scale,
            is_mobile=mobile, has_touch=touch))

    # @help browser.Page.clear_viewport() -> Receipt
    async def clear_viewport(self):
        return await self._rf_do("clear_viewport", {"action": "clear_viewport"})

    # @help browser.Page.window_bounds(*, x=None, y=None, width=None, height=None) -> Receipt
    async def window_bounds(self, x=None, y=None, width=None, height=None):
        return await self._rf_do("window_bounds", _rf_browser_clean(
            action="set_window_bounds", x=x, y=y, width=width, height=height))

    # @help browser.Page.emulate_media(*, color_scheme=None, reduced_motion=None, forced_colors=None, contrast=None, media=None) -> Receipt
    async def emulate_media(self, color_scheme=None, reduced_motion=None, forced_colors=None,
                            contrast=None, media=None):
        return await self._rf_do("emulate_media", _rf_browser_clean(
            action="emulate_media", color_scheme=color_scheme, reduced_motion=reduced_motion,
            forced_colors=forced_colors, contrast=contrast, media=media))

    # @help browser.Page.locale(locale) -> Receipt
    async def locale(self, locale):
        return await self._rf_do("locale", {"action": "set_locale",
                                            "locale": _rf_browser_str(locale, "locale")})

    # @help browser.Page.timezone(timezone) -> Receipt
    async def timezone(self, timezone):
        return await self._rf_do("timezone", {"action": "set_timezone",
                                              "timezone": _rf_browser_str(timezone, "timezone")})

    # @help browser.Page.user_agent(user_agent, *, accept_language=None) -> Receipt
    async def user_agent(self, user_agent, accept_language=None):
        return await self._rf_do("user_agent", _rf_browser_clean(
            action="set_user_agent", user_agent=_rf_browser_str(user_agent, "user_agent"),
            accept_language=accept_language))

    # @help browser.Page.geolocation(latitude, longitude, *, accuracy=None) -> Receipt
    async def geolocation(self, latitude, longitude, accuracy=None):
        return await self._rf_do("geolocation", _rf_browser_clean(
            action="set_geolocation", latitude=latitude, longitude=longitude, accuracy=accuracy))

    # @help browser.Page.offline(offline=True) -> Receipt
    async def offline(self, offline=True):
        return await self._rf_do("offline", {"action": "set_offline", "offline": bool(offline)})

    # @help browser.Page.network_conditions(*, preset=None, latency_ms=None, download_kbps=None, upload_kbps=None, offline=None) -> Receipt
    async def network_conditions(self, preset=None, latency_ms=None, download_kbps=None,
                                 upload_kbps=None, offline=None):
        return await self._rf_do("network_conditions", _rf_browser_clean(
            action="set_network_conditions", preset=preset, latency_ms=latency_ms,
            download_kbps=download_kbps, upload_kbps=upload_kbps, offline=offline))

    # @help browser.Page.cpu_throttling(rate) -> Receipt
    async def cpu_throttling(self, rate):
        return await self._rf_do("cpu_throttling", {"action": "set_cpu_throttling", "rate": rate})

    # @help browser.Page.emulate_device(name) -> Receipt
    # Emulate a named device (see await browser.devices()).
    async def emulate_device(self, name):
        return await self._rf_do("emulate_device", {"action": "emulate_device",
                                                    "name": _rf_browser_str(name, "name")})

    # @help browser.Page.extra_headers(headers) -> Receipt
    async def extra_headers(self, headers):
        if not isinstance(headers, dict):
            raise TypeError("headers must be a dict of strings")
        return await self._rf_do("extra_headers", {"action": "set_extra_http_headers",
                                                   "headers": _rf_plain(headers)})

    # ---- state, storage and permissions --------------------------------------------------

    # @help browser.state
    # Context state (shared by the session's tabs; a new tab is not an isolated login):
    #   await page.cookies(urls=None) -> list; .set_cookies([...]); .clear_cookies(name=, domain=, path=)
    #   await page.storage("local"|"session", origin=None) -> data; .set_storage(kind, items)
    #   .clear_storage(kind); await page.storage_state(indexed_db=None, save_as=None) -> state
    #   .set_storage_state(state, indexed_db=None); .grant_permissions([...], origin=, state=)
    #   .clear_permissions(); .http_credentials(username, password)
    # Use await browser.session("qa") for separate cookies and storage.

    # @help browser.Page.cookies(urls=None) -> list
    async def cookies(self, urls=None):
        data = await self._rf_step("cookies", _rf_browser_clean(action="get_cookies", urls=urls))
        return _rf_record(data.get("cookies", data))

    # @help browser.Page.set_cookies(cookies) -> Receipt
    async def set_cookies(self, cookies):
        return await self._rf_do("set_cookies", {"action": "set_cookies",
                                                 "cookies": _rf_plain(cookies)})

    # @help browser.Page.clear_cookies(*, name=None, domain=None, path=None) -> Receipt
    async def clear_cookies(self, name=None, domain=None, path=None):
        return await self._rf_do("clear_cookies", _rf_browser_clean(
            action="clear_cookies", name=name, domain=domain, path=path))

    # @help browser.Page.storage(kind, *, origin=None) -> record
    # kind: "local" or "session"; IndexedDB is part of storage_state(indexed_db=True).
    async def storage(self, kind, origin=None):
        data = await self._rf_step("storage", _rf_browser_clean(action="get_storage", kind=kind,
                                                                origin=origin))
        return _rf_record(data)

    # @help browser.Page.set_storage(kind, items) -> Receipt
    # items: [{"name": ..., "value": ...}] or a dict {name: value} (kept in order).
    async def set_storage(self, kind, items):
        if isinstance(items, dict):
            items = [{"name": key, "value": str(value)} for key, value in items.items()]
        return await self._rf_do("set_storage", {"action": "set_storage", "kind": kind,
                                                 "items": _rf_plain(items)})

    # @help browser.Page.clear_storage(kind) -> Receipt
    async def clear_storage(self, kind):
        return await self._rf_do("clear_storage", {"action": "clear_storage", "kind": kind})

    # @help browser.Page.storage_state(*, indexed_db=None, save_as=None) -> record
    async def storage_state(self, indexed_db=None, save_as=None):
        data = await self._rf_step("storage_state", _rf_browser_clean(
            action="storage_state", indexed_db=indexed_db, save_as=save_as))
        return _rf_record(data)

    # @help browser.Page.set_storage_state(state, *, indexed_db=None) -> Receipt
    async def set_storage_state(self, state, indexed_db=None):
        return await self._rf_do("set_storage_state", _rf_browser_clean(
            action="set_storage_state", state=_rf_plain(state), indexed_db=indexed_db))

    # @help browser.Page.grant_permissions(permissions, *, origin=None, state=None) -> Receipt
    async def grant_permissions(self, permissions, origin=None, state=None):
        if isinstance(permissions, str):
            permissions = [permissions]
        return await self._rf_do("grant_permissions", _rf_browser_clean(
            action="grant_permissions", permissions=list(permissions), origin=origin,
            state=state or "granted"))

    # @help browser.Page.clear_permissions() -> Receipt
    async def clear_permissions(self):
        return await self._rf_do("clear_permissions", {"action": "clear_permissions"})

    # @help browser.Page.http_credentials(username, password) -> Receipt
    async def http_credentials(self, username, password):
        return await self._rf_do("http_credentials", {"action": "set_http_credentials",
                                                      "username": username,
                                                      "password": password})

    # ---- namespaces -------------------------------------------------------------------

    def _rf_ns(self, cls):
        return cls(self)


# ---- namespaces (page.network, page.ws, page.clock, ...) ---------------------------------

class _RfBrowserNamespace:
    def __init__(self, target):
        self._rf_target = target


# @help browser.network
# Network observation, routing and HTTP (page or session):
#   await page.network.requests(limit=50, url_contains=None, method=None, status=None) -> list
#   await page.network.request(request_id, body=False) -> record
#   await page.route(pattern, status=200, json=..., body=..., headers=..., content_type=..., times=None)
#   await page.route(pattern, "abort", reason="failed") / "continue" / "fallback" / {"type": ...}
#   await page.unroute(pattern=None); await page.routes()
#   await page.http(url, method=, headers=, body=, json=, form=) -> record
#   page.ws.route/unroute/send/close/wait_frame and page.ws.frame(...) descriptors
#   page.har.start/stop/route_from, page.coverage.start/stop, page.cdp.send(method, params)
# A watch observes; a route changes traffic. Events: page.response(...), page.request(...).
class _RfBrowserNetwork(_RfBrowserNamespace):
    # @help browser.Page.network.requests(*, limit=None, url_contains=None, method=None, status=None) -> list
    # Recorded requests of this tab (newest window, <=200); each has request_id, url, method, status.
    async def requests(self, limit=None, url_contains=None, method=None, status=None):
        data = await self._rf_target._rf_step("network.requests", _rf_browser_clean(
            action="network_requests", limit=limit, url_contains=url_contains, method=method,
            status=status))
        return _rf_record(data.get("requests") or [])

    # @help browser.Page.network.request(request_id, *, body=False) -> record
    async def request(self, request_id, body=False):
        data = await self._rf_target._rf_step("network.request", _rf_browser_clean(
            action="network_request", request_id=_rf_browser_str(request_id, "request_id"),
            include_body=True if body else None))
        return _rf_record(data)


class _RfBrowserWebSockets(_RfBrowserNamespace):
    # @help browser.Page.ws.route(pattern, *, mode=None, on_page_message=None, on_server_message=None) -> Receipt
    # mode "mock" (default) or "intercept"; actions "forward", "drop", "capture".
    async def route(self, pattern, mode=None, on_page_message=None, on_server_message=None):
        return await self._rf_target._rf_do("ws.route", _rf_browser_clean(
            action="route_web_socket", pattern=_rf_browser_pattern(pattern), mode=mode,
            on_page_message=on_page_message, on_server_message=on_server_message))

    # @help browser.Page.ws.unroute(pattern=None) -> Receipt
    async def unroute(self, pattern=None):
        return await self._rf_target._rf_do("ws.unroute", _rf_browser_clean(
            action="unroute_web_socket",
            pattern=None if pattern is None else _rf_browser_pattern(pattern)))

    # @help browser.Page.ws.send(pattern, text) -> Receipt
    async def send(self, pattern, text):
        return await self._rf_target._rf_do("ws.send", {
            "action": "send_web_socket_message", "pattern": _rf_browser_pattern(pattern),
            "text": str(text)})

    # @help browser.Page.ws.close(pattern, *, code=None, reason=None) -> Receipt
    async def close(self, pattern, code=None, reason=None):
        return await self._rf_target._rf_do("ws.close", _rf_browser_clean(
            action="close_web_socket", pattern=_rf_browser_pattern(pattern), code=code,
            reason=reason))

    # @help browser.Page.ws.wait_frame(pattern=None, *, timeout=None) -> record
    # Wait for the next WebSocket frame on this page (cursor armed at request start).
    async def wait_frame(self, pattern=None, timeout=None):
        data = await self._rf_target._rf_step("ws.wait_frame", _rf_browser_clean(
            action="wait_for_web_socket_frame",
            pattern=None if pattern is None else _rf_browser_pattern(pattern),
            timeout_ms=_rf_browser_ms(timeout)))
        return _rf_record(data)

    # @help browser.Page.ws.frame(pattern=None, *, direction=None, contains=None) -> descriptor
    # WebSocket frame event (kind "websocket") for until=, wait, watch and feeds.
    def frame(self, pattern=None, direction=None, contains=None):
        return self._rf_target._rf_event("websocket", _rf_browser_clean(
            pattern=None if pattern is None else _rf_browser_pattern(pattern),
            direction=direction, contains=contains))


class _RfBrowserHar(_RfBrowserNamespace):
    # @help browser.Page.har.start(path=None, *, mode="full", content="omit", url_filter=None, update=None) -> Receipt
    # Record HAR (mode full|minimal, content omit|embed|attach) until har.stop().
    async def start(self, path=None, mode="full", content="omit", url_filter=None, update=None):
        return await self._rf_target._rf_do("har.start", _rf_browser_clean(
            action="start_har_recording", path=path, mode=mode, content=content,
            url_filter=None if url_filter is None else _rf_browser_pattern(url_filter),
            update=update))

    # @help browser.Page.har.stop() -> Receipt
    async def stop(self):
        return await self._rf_target._rf_do("har.stop", {"action": "stop_har_recording"})

    # @help browser.Page.har.route_from(path, *, not_found="abort", url_filter=None) -> Receipt
    # Serve matching requests from a HAR file; not_found "abort" or "fallback".
    async def route_from(self, path, not_found="abort", url_filter=None):
        return await self._rf_target._rf_do("har.route_from", _rf_browser_clean(
            action="route_from_har", path=_rf_browser_str(path, "path"), not_found=not_found,
            url_filter=None if url_filter is None else _rf_browser_pattern(url_filter)))


class _RfBrowserClock(_RfBrowserNamespace):
    # @help browser.Page.clock.install(time=None) -> Receipt
    # Fake page timers. time: epoch ms or a date string. Feeds use real time, not this clock.
    async def install(self, time=None):
        return await self._rf_target._rf_do("clock.install", _rf_browser_clean(
            action="clock_install", time=time))

    # @help browser.Page.clock.fast_forward(ticks) -> Receipt
    async def fast_forward(self, ticks):
        return await self._rf_target._rf_do("clock.fast_forward", {"action": "clock_fast_forward",
                                                                   "ticks": ticks})

    # @help browser.Page.clock.pause_at(time) -> Receipt
    async def pause_at(self, time):
        return await self._rf_target._rf_do("clock.pause_at", {"action": "clock_pause_at",
                                                               "time": time})

    # @help browser.Page.clock.resume() -> Receipt
    async def resume(self):
        return await self._rf_target._rf_do("clock.resume", {"action": "clock_resume"})

    # @help browser.Page.clock.run_for(ticks) -> Receipt
    async def run_for(self, ticks):
        return await self._rf_target._rf_do("clock.run_for", {"action": "clock_run_for",
                                                              "ticks": ticks})

    # @help browser.Page.clock.set_fixed_time(time) -> Receipt
    async def set_fixed_time(self, time):
        return await self._rf_target._rf_do("clock.set_fixed_time", {
            "action": "clock_set_fixed_time", "time": time})

    # @help browser.Page.clock.set_system_time(time) -> Receipt
    async def set_system_time(self, time):
        return await self._rf_target._rf_do("clock.set_system_time", {
            "action": "clock_set_system_time", "time": time})


class _RfBrowserCoverage(_RfBrowserNamespace):
    # @help browser.Page.coverage.start(*, js=None, css=None, reset_on_navigation=None) -> Receipt
    async def start(self, js=None, css=None, reset_on_navigation=None):
        return await self._rf_target._rf_do("coverage.start", _rf_browser_clean(
            action="start_coverage", js=js, css=css, reset_on_navigation=reset_on_navigation))

    # @help browser.Page.coverage.stop() -> record
    # Stop and return the coverage summary (artifact path, resources, bytes).
    async def stop(self):
        return _rf_record(await self._rf_target._rf_step("coverage.stop",
                                                         {"action": "stop_coverage"}))


class _RfBrowserCdp(_RfBrowserNamespace):
    # @help browser.Page.cdp.send(method, params=None, *, target="page") -> record
    # Raw Chrome DevTools Protocol call (target "page" or "browser"). Emulation writes on legacy
    # device tabs can stop later reattachment; prefer the named emulation methods.
    async def send(self, method, params=None, target=None):
        data = await self._rf_target._rf_step("cdp.send", _rf_browser_clean(
            action="cdp_send", method=_rf_browser_str(method, "method"),
            params=None if params is None else _rf_plain(params), target=target))
        return _rf_record(data)


class _RfBrowserMouse(_RfBrowserNamespace):
    # @help browser.Page.mouse.click(x, y, *, button="left", count=None, delay=None) -> Receipt
    # Raw pointer input in CSS pixels of the viewport (also move, down, up, drag, wheel).
    async def click(self, x, y, button=None, count=None, delay=None):
        return await self._rf_target._rf_do("mouse.click", _rf_browser_clean(
            action="mouse_click_xy", x=x, y=y, button=button, click_count=count, delay=delay))

    # @help browser.Page.mouse.move(x, y, *, steps=None) -> Receipt
    async def move(self, x, y, steps=None):
        return await self._rf_target._rf_do("mouse.move", _rf_browser_clean(
            action="mouse_move", x=x, y=y, steps=steps))

    # @help browser.Page.mouse.down(button="left") -> Receipt
    async def down(self, button=None):
        return await self._rf_target._rf_do("mouse.down", _rf_browser_clean(
            action="mouse_down", button=button))

    # @help browser.Page.mouse.up(button="left") -> Receipt
    async def up(self, button=None):
        return await self._rf_target._rf_do("mouse.up", _rf_browser_clean(
            action="mouse_up", button=button))

    # @help browser.Page.mouse.drag(start_x, start_y, end_x, end_y) -> Receipt
    async def drag(self, start_x, start_y, end_x, end_y):
        return await self._rf_target._rf_do("mouse.drag", {
            "action": "mouse_drag_xy", "start_x": start_x, "start_y": start_y,
            "end_x": end_x, "end_y": end_y})

    # @help browser.Page.mouse.wheel(delta_x=0, delta_y=0) -> Receipt
    async def wheel(self, delta_x=0, delta_y=0):
        return await self._rf_target._rf_do("mouse.wheel", {
            "action": "mouse_wheel", "delta_x": delta_x, "delta_y": delta_y})


class _RfBrowserKeyboard(_RfBrowserNamespace):
    # @help browser.Page.keyboard.press(chord) -> Receipt
    # Press a key or chord ("Enter", "Control+A") in the focused element.
    async def press(self, chord):
        key, modifiers = _rf_browser_chord(chord)
        step = {"action": "press_key", "key": key}
        if modifiers:
            step["modifiers"] = modifiers
        return await self._rf_target._rf_do("keyboard.press", step)

    # @help browser.Page.keyboard.type(text) -> Receipt
    # Insert literal text into the focused element (no key events per character).
    async def type(self, text):
        return await self._rf_target._rf_do("keyboard.type", {"action": "insert_text",
                                                              "text": str(text)})


class _RfBrowserScreencast(_RfBrowserNamespace):
    # @help browser.Page.screencast.start(*, quality=None, max_width=None, max_height=None) -> Receipt
    # Short tool screencast (<=30 s, <=60 frames); stop() returns a filmstrip or counts, not a video.
    async def start(self, quality=None, max_width=None, max_height=None):
        return await self._rf_target._rf_do("screencast.start", _rf_browser_clean(
            action="screencast_start", quality=quality, max_width=max_width,
            max_height=max_height))

    # @help browser.Page.screencast.stop(*, compose=None) -> record
    # Returns the stop summary; with compose=True a filmstrip Capture is in .capture.
    async def stop(self, compose=None):
        target = self._rf_target
        run = await target._rf_run([_rf_browser_clean(action="screencast_stop", compose=compose)],
                                   "screencast.stop", capture=True)
        _rf_browser_action_failure(target, run, "screencast.stop", [0], None)
        out = _rf_browser_copy(run.data(0))
        captures = _rf_browser_captures(target, run, 0, "screencast")
        out["capture"] = captures[0] if captures else None
        return _rf_record(out)


class _RfBrowserAuthenticator(_RfBrowserNamespace):
    # @help browser.Session.authenticator.add(*, protocol=None, transport=None, resident_key=None, user_verification=None, user_verified=None) -> str
    # Add a virtual WebAuthn authenticator; returns its id for the other methods.
    async def add(self, protocol=None, transport=None, resident_key=None,
                  user_verification=None, user_verified=None):
        data = await self._rf_target._rf_step("authenticator.add", _rf_browser_clean(
            action="add_virtual_authenticator", protocol=protocol, transport=transport,
            has_resident_key=resident_key, has_user_verification=user_verification,
            is_user_verified=user_verified))
        return data.get("id") or data.get("authenticator_id")

    # @help browser.Session.authenticator.remove(id) -> Receipt
    async def remove(self, id):
        return await self._rf_target._rf_do("authenticator.remove", {
            "action": "remove_virtual_authenticator", "id": id})

    # @help browser.Session.authenticator.credentials(id) -> list
    async def credentials(self, id):
        data = await self._rf_target._rf_step("authenticator.credentials", {
            "action": "list_credentials", "id": id})
        return _rf_record(data.get("credentials", data))

    # @help browser.Session.authenticator.add_credential(id, credential) -> Receipt
    async def add_credential(self, id, credential):
        return await self._rf_target._rf_do("authenticator.add_credential", {
            "action": "add_credential", "id": id, "credential": _rf_plain(credential)})

    # @help browser.Session.authenticator.clear(id) -> Receipt
    async def clear(self, id):
        return await self._rf_target._rf_do("authenticator.clear", {
            "action": "clear_credentials", "id": id})

    # @help browser.Session.authenticator.set_user_verified(id, verified) -> Receipt
    async def set_user_verified(self, id, verified):
        return await self._rf_target._rf_do("authenticator.set_user_verified", {
            "action": "set_user_verified", "id": id, "verified": bool(verified)})


def _rf_browser_attach_namespaces(target):
    target.network = _RfBrowserNetwork(target)
    target.ws = _RfBrowserWebSockets(target)
    target.har = _RfBrowserHar(target)
    target.clock = _RfBrowserClock(target)
    target.coverage = _RfBrowserCoverage(target)
    target.cdp = _RfBrowserCdp(target)
    target.authenticator = _RfBrowserAuthenticator(target)


# ---- descriptors --------------------------------------------------------------------------

def _rf_browser_event(target, kind, options, locator=None):
    """Plain feeds/until descriptor for this target (and an optional BrowserLocator)."""
    spec = {}
    if getattr(target, "tab_id", None) is not None:
        spec["tab_id"] = target.tab_id
    spec["session"] = target.session
    if target.session != _RF_BROWSER_SHARED and target.session_id:
        spec["expected_session_id"] = target.session_id
    if target.runtime_id:
        spec["runtime_id"] = target.runtime_id
    if locator is not None:
        spec["locator"] = _rf_browser_copy(locator)
    return _rf_source("browser", target=spec, kind=kind, options=_rf_browser_copy(options or {}))


def _rf_browser_media_options(kind, every=None, width=None, quality=None, format=None,
                              before=None, after=None, fps=None, frames=None, segment=None,
                              ratio=None):
    def positive(name, value):
        if value is None:
            return None
        if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
            raise ValueError(kind + ": " + name + " must be a positive number")
        return value

    def nonnegative(name, value):
        if value is None:
            return None
        if isinstance(value, bool) or not isinstance(value, (int, float)) or value < 0:
            raise ValueError(kind + ": " + name + " must be >= 0 seconds")
        return value

    if ratio is not None and (isinstance(ratio, bool) or not isinstance(ratio, (int, float))
                              or not (0 < ratio <= 1)):
        raise ValueError(kind + ": ratio must satisfy 0 < ratio <= 1")
    options = _rf_browser_clean(every=positive("every", every), width=positive("width", width),
                                quality=positive("quality", quality), format=format,
                                before=nonnegative("before", before),
                                after=nonnegative("after", after), fps=positive("fps", fps),
                                frames=positive("frames", frames),
                                segment=positive("segment", segment), ratio=ratio)
    if kind == "clip" and (options.get("before") or 0) + (options.get("after") or 0) <= 0:
        raise ValueError("clip: before + after must be > 0 seconds")
    return options


# ---- locator builders shared by pages, frames and locators ------------------------------

class _RfBrowserScope:
    """Builders (no I/O). Subclasses implement _rf_make(child, kind, label)."""

    # @help browser.Page.role(role, name=None, *, exact=None, checked=None, pressed=None, selected=None, expanded=None, disabled=None, level=None, include_hidden=None, description=None) -> Locator
    # ARIA role + accessible name (string or {"source": regex}); on pages, frames and locators.
    def role(self, role, name=None, exact=None, description=None, checked=None, pressed=None,
             selected=None, expanded=None, disabled=None, level=None, include_hidden=None):
        loc = _rf_browser_role(role, name, exact, description, checked, pressed, selected,
                               expanded, disabled, level, include_hidden)
        kind = "element"
        if role in ("checkbox", "radio", "switch", "menuitemcheckbox", "menuitemradio"):
            kind = "checkbox"
        elif role in ("combobox", "listbox"):
            kind = "combo"
        elif role in ("textbox", "searchbox", "spinbutton"):
            kind = "field"
        return self._rf_make(loc, kind, role + ("" if name is None else " " + repr(name)))

    # @help browser.Page.button(name=None, *, exact=None) -> Locator
    # role("button", name). Also link, textbox, combo, checkbox, radio, tab, heading.
    def button(self, name=None, exact=None, **options):
        return self.role("button", name, exact=exact, **options)

    # @help browser.Page.link(name=None, *, exact=None) -> Locator
    # role("link", name).
    def link(self, name=None, exact=None, **options):
        return self.role("link", name, exact=exact, **options)

    # @help browser.Page.textbox(name=None, *, exact=None) -> Locator
    # role("textbox", name); set()/fill() write text.
    def textbox(self, name=None, exact=None, **options):
        return self.role("textbox", name, exact=exact, **options)

    # @help browser.Page.combo(name=None, *, exact=None) -> Locator
    # role("combobox", name); set(option) selects.
    def combo(self, name=None, exact=None, **options):
        return self.role("combobox", name, exact=exact, **options)

    # @help browser.Page.checkbox(name=None, *, exact=None) -> Locator
    # role("checkbox", name); set(True/False) is a desired state.
    def checkbox(self, name=None, exact=None, **options):
        return self.role("checkbox", name, exact=exact, **options)

    # @help browser.Page.radio(name=None, *, exact=None) -> Locator
    # role("radio", name).
    def radio(self, name=None, exact=None, **options):
        return self.role("radio", name, exact=exact, **options)

    # @help browser.Page.tab(name=None, *, exact=None) -> Locator
    # role("tab", name) (a page tab widget, not a browser tab).
    def tab(self, name=None, exact=None, **options):
        return self.role("tab", name, exact=exact, **options)

    # @help browser.Page.heading(name=None, *, level=None, exact=None) -> Locator
    # role("heading", name, level=).
    def heading(self, name=None, level=None, exact=None, **options):
        return self.role("heading", name, exact=exact, level=level, **options)

    # @help browser.Page.field(label, *, exact=None) -> Locator
    # A form control by its label (input, textarea, select, checkbox); used by fill/read for strings.
    def field(self, label, exact=None):
        """A form control by its label (input, textarea, select, checkbox...)."""
        return self._rf_make(_rf_browser_strategy("label", label, exact), "field",
                             "field " + repr(label))

    # @help browser.Page.text(value, *, exact=False) -> Locator
    # Element by visible text (case-insensitive substring unless exact=True; regex dict allowed).
    def text(self, value, exact=False):
        loc = _rf_browser_strategy("text", value)
        if exact:
            loc["exact"] = True
        return self._rf_make(loc, "text", "text " + repr(value))

    # @help browser.Page.label(value, *, exact=None) -> Locator
    # Element associated with a label (getByLabel).
    def label(self, value, exact=None):
        return self._rf_make(_rf_browser_strategy("label", value, exact), "field",
                             "label " + repr(value))

    # @help browser.Page.placeholder(value, *, exact=None) -> Locator
    def placeholder(self, value, exact=None):
        return self._rf_make(_rf_browser_strategy("placeholder", value, exact), "field",
                             "placeholder " + repr(value))

    # @help browser.Page.alt_text(value, *, exact=None) -> Locator
    def alt_text(self, value, exact=None):
        return self._rf_make(_rf_browser_strategy("alt_text", value, exact), "element",
                             "alt " + repr(value))

    # @help browser.Page.by_title(value, *, exact=None) -> Locator
    # Element by its title attribute (page.title is the page title).
    def by_title(self, value, exact=None):
        return self._rf_make(_rf_browser_strategy("title", value, exact), "element",
                             "title " + repr(value))

    # @help browser.Page.test_id(value, *, attribute=None, exact=None) -> Locator
    # data-testid (or attribute=) match.
    def test_id(self, value, attribute=None, exact=None):
        loc = _rf_browser_strategy("test_id", value, exact, attribute=attribute)
        return self._rf_make(loc, "element", "test_id " + repr(value))

    # @help browser.Page.css(selector) -> Locator
    def css(self, selector):
        return self._rf_make({"by": "css", "value": _rf_browser_str(selector, "selector")},
                             "element", "css " + repr(selector))

    # @help browser.Page.xpath(expression) -> Locator
    # Relative to the parent locator when chained.
    def xpath(self, expression):
        return self._rf_make({"by": "xpath", "value": _rf_browser_str(expression, "xpath")},
                             "element", "xpath " + repr(expression))

    # @help browser.Page.element_id(value) -> Locator
    # Element by id attribute.
    def element_id(self, value):
        return self._rf_make({"by": "id", "value": _rf_browser_str(value, "id")}, "element",
                             "#" + str(value))

    # @help browser.Page.by_name(value) -> Locator
    # Form control by name attribute.
    def by_name(self, value):
        return self._rf_make({"by": "name", "value": _rf_browser_str(value, "name")}, "field",
                             "name=" + str(value))

    # @help browser.Page.autocomplete(value) -> Locator
    # Form control by autocomplete token.
    def autocomplete(self, value):
        return self._rf_make({"by": "autocomplete", "value": _rf_browser_str(value, "value")},
                             "field", "autocomplete=" + str(value))

    # @help browser.Page.ref(value) -> Locator
    # Snapshot ref ("e12") from page.snapshot(); valid for that document generation only.
    def ref(self, value):
        """A snapshot ref such as "e12": valid only for the snapshot's document generation."""
        return self._rf_make({"by": "ref", "value": _rf_browser_str(value, "ref")}, "element",
                             "ref " + str(value))

    # @help browser.Page.locator(spec=None, *, kind="element", **fields) -> Locator
    # Raw BrowserLocator dict, e.g. page.locator({"by": "css", "value": "main"}).
    def locator(self, spec=None, kind="element", **fields):
        """Raw BrowserLocator: page.locator({"by": "css", "value": "main"}) or by=..."""
        loc = _rf_browser_copy(spec) if isinstance(spec, dict) else {}
        for key, value in fields.items():
            if value is not None:
                loc[key] = _rf_plain(value)
        if not isinstance(loc.get("by"), str):
            raise TypeError('locator() needs a BrowserLocator dict with "by"')
        return self._rf_make(loc, kind, "locator " + str(loc.get("by")))

    # @help browser.Page.table(name=None, *, css=None, test_id=None, exact=None) -> Table
    # An HTML table (role table or grid by accessible name); see browser.tables.
    def table(self, name=None, css=None, test_id=None, exact=None):
        """An HTML table (role table or grid) by accessible name, CSS or test id."""
        if css is not None:
            loc = {"by": "css", "value": css}
        elif test_id is not None:
            loc = {"by": "test_id", "value": test_id}
        elif name is not None:
            loc = _rf_browser_role("table", name, exact)
            loc["or"] = _rf_browser_role("grid", name, exact)
        else:
            loc = {"by": "css", "value": "table"}
        made = self._rf_make(loc, "table", "table " + repr(name or css or test_id or ""))
        return _RfBrowserTable(made.page, made.spec, made.frames, made.description)

    # @help browser.Page.frame(selector) -> FrameScope
    # Builders inside an iframe (CSS selector or locator of the <iframe>); see browser.frames.
    def frame(self, selector):
        """Scope for an iframe: a CSS selector or a locator for the <iframe> element."""
        if isinstance(selector, str):
            owner = {"by": "css", "value": selector}
        else:
            owner = _rf_browser_wire_locator(selector)
            owner.pop("frames", None)
        made = self._rf_make(owner, "element", "frame")
        return _RfBrowserFrameScope(made.page, made.frames + [made.spec])


# ---- sessions ------------------------------------------------------------------------------

def _rf_browser_tab_page(root, session_target, tab):
    page = _RfBrowserPage(root, tab.get("id"), session_target.session, session_target.session_id,
                          session_target.runtime_id)
    page.url = tab.get("url")
    page.title = tab.get("title")
    page.name = tab.get("name")
    page.active = tab.get("active") is True
    page.user_only = tab.get("agent_access") == "user_only"
    return page


# @help browser.session
# Sessions own cookies/storage. The shared default is the chat's browser (tabs share cookies).
#   qa = await browser.session("qa")                  # create a named, isolated session
#   qa = await browser.session("qa", existing=True)   # reattach; resolves its UUID once
#   page = await qa.open(url); await qa.tabs(); await qa.current(); await qa.close()
#   await browser.sessions() -> list of {name, session_id, runtime_id, state}
# Named requests always carry the session UUID; a closed or replaced session raises LookupError.
class _RfBrowserSession(_RfBrowserTarget):
    def __init__(self, root, name=_RF_BROWSER_SHARED, session_id=None, runtime_id=None):
        self._rf_bind(root, name, session_id, runtime_id, None)
        self.name = name
        _rf_browser_attach_namespaces(self)

    def _rf_event(self, kind, options, locator=None):
        return _rf_browser_event(self, kind, options, locator)

    async def _rf_open(self, url, name, device, op):
        started = _rf_browser_now()
        step = _rf_browser_clean(action="open_tab", url=url, name=name, device=device)
        run = await self._rf_run([step], op, started=started)
        _rf_browser_action_failure(self, run, op, [0], started)
        tab_id = run.data(0).get("tab_id") or run.identity.get("tab_id")
        if not tab_id:
            _rf_browser_fail(self, op, "RuntimeError", op + ": chrome did not report the new tab id",
                             "effect_unknown", run=run, started=started)
        page = _RfBrowserPage(self._rf_root, tab_id, self.session, self.session_id,
                              run.identity.get("runtime_id") or self.runtime_id)
        page.name = name
        report = run.report or {}
        if run.identity.get("tab_id") in (None, tab_id):
            page.url = report.get("url") or url
            page.title = report.get("title")
        _rf_browser_receipt(page, op, "confirmed", value={"tab_id": tab_id, "url": page.url},
                            run=run, started=started)
        return page

    # @help browser.Session.open(url, *, name=None, device=None) -> Page
    async def open(self, url, name=None, device=None):
        return await self._rf_open(_rf_browser_str(url, "url"), name, device, "open")

    # @help browser.Session.new_tab(*, name=None, device=None) -> Page
    async def new_tab(self, name=None, device=None):
        return await self._rf_open(None, name, device, "new_tab")

    # @help browser.Session.tabs() -> list[Page]
    async def tabs(self):
        data = await self._rf_step("tabs", {"action": "list_tabs"})
        return [_rf_browser_tab_page(self._rf_root, self, tab) for tab in data.get("tabs") or []]

    # @help browser.Session.current() -> Page
    # Pin the session's current eligible tab now (it will not follow later tab switches).
    async def current(self):
        started = _rf_browser_now()
        run = await self._rf_run([{"action": "list_tabs"}], "current", started=started)
        _rf_browser_action_failure(self, run, "current", [0], started)
        tab_id = run.identity.get("tab_id") or (run.report or {}).get("tab_id")
        tabs = run.data(0).get("tabs") or []
        if not tab_id:
            for tab in tabs:
                if tab.get("active") is True:
                    tab_id = tab.get("id")
        if not tab_id:
            raise LookupError("current: this browser has no eligible tab; use await browser.open(url)")
        for tab in tabs:
            if tab.get("id") == tab_id:
                return _rf_browser_tab_page(self._rf_root, self, tab)
        return _RfBrowserPage(self._rf_root, tab_id, self.session, self.session_id,
                              self.runtime_id)

    # @help browser.Session.page(tab_id) -> Page
    # Bind a known tab id (from tabs(), a popup value or new_tabs) without any I/O.
    def page(self, tab_id):
        return _RfBrowserPage(self._rf_root, _rf_browser_str(tab_id, "tab_id"), self.session,
                              self.session_id, self.runtime_id)

    # @help browser.Session.reset() -> Receipt
    # Reset this browser's tabs, routes, emulation and state (see help("chrome") "reset").
    async def reset(self):
        return await self._rf_do("reset", {"action": "reset"})

    # @help browser.Session.close() -> record
    # Close a named session (process, profile); returns the cleanup receipt.
    async def close(self):
        if self.session == _RF_BROWSER_SHARED:
            raise ValueError("the shared default session cannot be closed; close its pages instead")
        started = _rf_browser_now()
        request = {"steps": [{"action": "close_session", "name": self.session,
                              "expected_session_id": self.session_id}]}
        run = await self._rf_call(request, "session.close")
        _rf_browser_check_run(self, run, "session.close", started)
        _rf_browser_action_failure(self, run, "session.close", [0], started)
        data = run.data(0)
        _rf_browser_receipt(self, "session.close", "confirmed", value=data, run=run,
                            started=started)
        return _rf_record(data)


# ---- root ----------------------------------------------------------------------------------

class _RfBrowserRoot:
    """The `browser` namespace: this chat's shared browser plus named sessions."""

    def _rf_default(self):
        return _RfBrowserSession(self)

    # @help browser.open(url, *, name=None, device=None, session=None) -> Page
    # Open a new tab and navigate. A new tab is not an isolated login (cookies are shared).
    async def open(self, url, name=None, device=None, session=None):
        target = session if session is not None else self._rf_default()
        return await target.open(url, name=name, device=device)

    # @help browser.new_tab(*, name=None, device=None, session=None) -> Page
    # Create a real tab before navigation so viewport, routes or feeds can be armed first.
    async def new_tab(self, name=None, device=None, session=None):
        target = session if session is not None else self._rf_default()
        return await target.new_tab(name=name, device=device)

    # @help browser.current(*, session=None) -> Page
    # Pin the current eligible tab once; the Page keeps that tab even if the user switches tabs.
    async def current(self, session=None):
        target = session if session is not None else self._rf_default()
        return await target.current()

    # @help browser.tabs(*, session=None) -> list[Page]
    # Pages with url, title, name, active and user_only (user-only tabs refuse agent actions).
    async def tabs(self, session=None):
        target = session if session is not None else self._rf_default()
        return await target.tabs()

    # @help browser.page(tab_id, *, session=None) -> Page
    # Bind a known tab id without I/O (e.g. a popup: browser.page(r.value.tab_id)).
    def page(self, tab_id, session=None):
        target = session if session is not None else self._rf_default()
        return target.page(tab_id)

    # @help browser.session(name, *, existing=False) -> Session
    # Create an isolated named session, or reattach an existing one with existing=True.
    async def session(self, name, existing=False):
        name = _rf_browser_str(name, "name")
        if name == _RF_BROWSER_SHARED:
            return self._rf_default()
        started = _rf_browser_now()
        probe = self._rf_default()
        if existing:
            for info in await self.sessions():
                if info.name == name:
                    return _RfBrowserSession(self, name, info.session_id, info.runtime_id)
            raise LookupError("session: no named browser session " + repr(name)
                              + " in this chat; create it with await browser.session(name)")
        run = await probe._rf_call({"steps": [{"action": "create_session", "name": name}]},
                                   "session")
        _rf_browser_check_run(probe, run, "session", started)
        _rf_browser_action_failure(probe, run, "session", [0], started)
        data = run.data(0)
        session_id = data.get("session_id") or run.identity.get("session_id")
        if not session_id:
            raise RuntimeError("session: chrome did not report the new session UUID")
        return _RfBrowserSession(self, name, session_id,
                                 data.get("runtime_id") or run.identity.get("runtime_id"))

    # @help browser.sessions() -> list
    # Named sessions of this chat: name, session_id, runtime_id, state.
    async def sessions(self):
        probe = self._rf_default()
        started = _rf_browser_now()
        run = await probe._rf_call({"steps": [{"action": "list_sessions"}]}, "sessions")
        _rf_browser_check_run(probe, run, "sessions", started)
        _rf_browser_action_failure(probe, run, "sessions", [0], started)
        return _rf_record(run.data(0).get("sessions") or [])

    # @help browser.wait(condition_or_cases, *, timeout=None) -> Receipt
    # Wait on the page the condition names (see browser.Page.wait).
    async def wait(self, condition, timeout=None):
        page = None
        probe = condition
        if isinstance(condition, dict) and not _rf_is_source(condition):
            for value in condition.values():
                probe = value
                break
        desc = _rf_browser_as_condition(probe)
        target = desc.get("target") or {}
        page = _RfBrowserPage(self, target.get("tab_id"), target.get("session") or _RF_BROWSER_SHARED,
                              target.get("expected_session_id"), target.get("runtime_id"))
        return await page.wait(condition, timeout=timeout)

    # @help browser.last() -> Receipt | None
    # Receipt of the previous browser operation (recorded before any exception).
    async def last(self):
        return _RF_BROWSER_STATE["last"]

    # @help browser.receipt(id) -> Receipt
    # A recent receipt by id ("browser-12"); the newest 64 are kept.
    async def receipt(self, id):
        receipt = _RF_BROWSER_STATE["receipts"].get(id)
        if receipt is None:
            raise LookupError("receipt: unknown or expired receipt id " + repr(id))
        return receipt

    # @help browser.acknowledge(generation=None, *, session=None) -> Receipt
    # Accept a replaced browser after state loss (never replays). Recreate pages and feeds after.
    async def acknowledge(self, generation=None, session=None):
        target = session if session is not None else self._rf_default()
        generation = generation or _RF_BROWSER_STATE["generation"]
        if not generation:
            raise ValueError("acknowledge: no lost browser generation is known; pass generation=")
        started = _rf_browser_now()
        request = target._rf_request([{"action": "list_tabs"}])
        request["acknowledge_session_generation"] = generation
        run = await target._rf_call(request, "acknowledge")
        _rf_browser_check_run(target, run, "acknowledge", started)
        _RF_BROWSER_STATE["generation"] = None
        return _rf_browser_receipt(target, "acknowledge", "confirmed", run=run, started=started)

    # @help browser.devices(filter=None) -> list
    # Device names accepted by page.emulate_device(name) / open(..., device=).
    async def devices(self, filter=None):
        data = await self._rf_default()._rf_step("devices", _rf_browser_clean(action="list_devices",
                                                                               filter=filter))
        return _rf_record(data.get("devices", data))

    # @help browser.help(topic=None) -> str
    # Chrome controller help text (no browser is started), e.g. await browser.help("routes").
    async def help(self, topic=None):
        step = _rf_browser_clean(action="help", topic=topic)
        result = await chrome(request={"steps": [step]})
        if not isinstance(result, dict) or result.get("ok") is not True:
            text = result.get("text") if isinstance(result, dict) else str(result)
            _rf_browser_raise(_rf_browser_error_kind(text), "help: " + str(text))
        return result.get("text") or ""



class _RfBrowserRootCdp:
    def __init__(self, root):
        self._rf_root = root

    # @help browser.cdp.send(method, params=None, *, session=None) -> record
    # Browser-level DevTools call (target "browser"); page-level calls use page.cdp.send.
    async def send(self, method, params=None, session=None):
        target = session if session is not None else _RfBrowserSession(self._rf_root)
        return await target.cdp.send(method, params, target="browser")


def _rf_browser_root():
    root = _RfBrowserRoot()
    root.cdp = _RfBrowserRootCdp(root)
    return root


# ---- pages ---------------------------------------------------------------------------------

# @help browser.Page
# A Page is one tab (plus session identity): tab_id, url, title, name (last known values).
# Navigation: goto, back, forward, reload, close, activate. Builders: see browser.locator.
# Reads: info, content, snapshot, read(**slots), text_content. Forms: fill(mapping), press, type.
# Waits: wait(cond, timeout=), wait_for_load, wait_for_url, wait_for_network_idle, sleep, poll.
# Events: response, request, console, exception, download, popup, dialog, navigation, closed,
# resource, ws.frame. Media: image, clip, filmstrip, video, pixels_changed. watch(*events).
# Capture: capture, frames, pdf, screencast. Network: network, route, unroute, routes, http, ws,
# har, coverage, cdp, clock. Scripting: eval, set_content, add_script_tag, add_style_tag,
# add_init_script, remove_init_script. Dialogs: handle_dialog, dismiss_overlays,
# add_locator_handler, remove_locator_handler, cancel_download. QA: probe, contrast, diff, mark.
class _RfBrowserPage(_RfBrowserTarget, _RfBrowserScope):
    def __init__(self, root, tab_id, session=_RF_BROWSER_SHARED, session_id=None,
                 runtime_id=None):
        self._rf_bind(root, session, session_id, runtime_id, tab_id)
        self.url = None
        self.title = None
        self.name = None
        _rf_browser_attach_namespaces(self)
        self.mouse = _RfBrowserMouse(self)
        self.keyboard = _RfBrowserKeyboard(self)
        self.screencast = _RfBrowserScreencast(self)

    def _rf_make(self, child, kind, label):
        return _RfBrowserLocator(self, child, [], kind, label)

    def _rf_event(self, kind, options, locator=None):
        return _rf_browser_event(self, kind, options, locator)

    # ---- navigation ---------------------------------------------------------------------

    # @help browser.Page.goto(url, *, timeout=None, when=None, until=None) -> Receipt
    # Navigate this tab; until= can wait for a response, URL or element after navigation.
    async def goto(self, url, timeout=None, when=None, until=None):
        step = _rf_browser_clean(action="navigate", url=_rf_browser_str(url, "url"),
                                 timeout_ms=_rf_browser_ms(timeout))
        return await _rf_browser_act(self, "goto", [step], when=when, until=until,
                                     timeout=timeout, value_from=_rf_browser_nav_value)

    # @help browser.Page.back(*, until=None, timeout=None) -> Receipt
    async def back(self, until=None, timeout=None):
        return await _rf_browser_act(self, "back", [{"action": "go_back"}], until=until,
                                     timeout=timeout, value_from=_rf_browser_nav_value)

    # @help browser.Page.forward(*, until=None, timeout=None) -> Receipt
    async def forward(self, until=None, timeout=None):
        return await _rf_browser_act(self, "forward", [{"action": "go_forward"}], until=until,
                                     timeout=timeout, value_from=_rf_browser_nav_value)

    # @help browser.Page.reload(*, until=None, timeout=None) -> Receipt
    async def reload(self, until=None, timeout=None):
        return await _rf_browser_act(self, "reload", [{"action": "reload"}], until=until,
                                     timeout=timeout, value_from=_rf_browser_nav_value)

    # @help browser.Page.close() -> Receipt
    # Close this tab; the Page cannot be used afterwards.
    async def close(self):
        return await self._rf_do("close", {"action": "close_tab",
                                           "tab": {"type": "id", "id": self.tab_id}})

    # @help browser.Page.activate() -> Receipt
    # Make this the browser's selected tab (keyboard focus and tab selection are separate).
    async def activate(self):
        return await self._rf_do("activate", {"action": "switch_tab",
                                              "tab": {"type": "id", "id": self.tab_id}})

    # ---- reads -----------------------------------------------------------------------

    # @help browser.Page.info() -> record
    # Refresh and return {tab_id, url, title, name, active} for this tab.
    async def info(self):
        data = await self._rf_step("info", {"action": "list_tabs"})
        for tab in data.get("tabs") or []:
            if tab.get("id") == self.tab_id:
                self.url = tab.get("url")
                self.title = tab.get("title")
                self.name = tab.get("name") or self.name
                return _rf_record({"tab_id": self.tab_id, "url": self.url, "title": self.title,
                                   "name": self.name, "active": tab.get("active") is True})
        raise LookupError("info: tab " + str(self.tab_id) + " is closed or not accessible")

    # @help browser.Page.content() -> str
    # The page HTML (bounded by the controller).
    async def content(self):
        data = await self._rf_step("content", {"action": "page_content"})
        return data.get("html") if data.get("html") is not None else data.get("content")

    # @help browser.Page.text_content() -> str
    # Visible text of the document body.
    async def text_content(self):
        data = await self._rf_step("text_content", {"action": "get_text",
                                                    "locator": {"by": "css", "value": "body"}})
        return data.get("text")

    # @help browser.Page.snapshot(*, depth=None, max_chars=None, boxes=None, include_frames=None, locator=None) -> record
    # Accessibility snapshot (yaml, refs, truncation, frames) of a fixed document revision.
    # Refs ("e12") belong to this snapshot's generation; build durable locators instead.
    async def snapshot(self, depth=None, max_chars=None, boxes=None, include_frames=None,
                       locator=None, mode=None):
        step = _rf_browser_clean(action="accessibility_snapshot", depth=depth,
                                 max_chars=max_chars, boxes=boxes, include_frames=include_frames,
                                 mode=mode,
                                 locator=None if locator is None else _rf_browser_wire_locator(locator))
        return _rf_record(await self._rf_step("snapshot", step))

    # @help browser.Page.search(pattern, *, regex=False, case_sensitive=False, max_results=None, include_frames=False) -> record
    # Search the accessibility snapshot without returning the whole tree.
    async def search(self, pattern, regex=False, case_sensitive=False, max_results=None,
                     include_frames=False, subtree=None):
        step = _rf_browser_clean(action="search_snapshot", pattern=_rf_browser_str(pattern, "pattern"),
                                 regex=True if regex else None,
                                 case_sensitive=True if case_sensitive else None,
                                 max_results=max_results,
                                 include_frames=True if include_frames else None,
                                 subtree=subtree)
        return _rf_record(await self._rf_step("search", step))

    # @help browser.Page.dom(selector, *, max_chars=None) -> record
    # Compact DOM snapshot of a CSS subtree.
    async def dom(self, selector, max_chars=None):
        return _rf_record(await self._rf_step("dom", _rf_browser_clean(
            action="dom_snapshot", selector=_rf_browser_str(selector, "selector"),
            max_chars=max_chars)))

    # @help browser.Page.links(*, limit=None) -> list
    async def links(self, limit=None):
        data = await self._rf_step("links", _rf_browser_clean(action="extract_links", limit=limit))
        return _rf_record(data.get("links") or [])

    # @help browser.Page.read(**slots) -> dict
    # Read several named values in one request: page.read(total=page.test_id("total"),
    # email="Email"). Strings name fields by label. Fields give values, checkboxes booleans,
    # other elements text. Separate reads of one request are not an atomic DOM snapshot.
    async def read(self, **slots):
        return await _rf_browser_read(self, None, slots)

    # @help browser.Page.fill(mapping, *, timeout=None) -> Receipt
    # Fill fields in order: keys are labels or locators; True/False sets checkboxes, strings fill
    # text or pick select options. Never submits. receipt.value lists per-field outcomes.
    async def fill(self, mapping, timeout=None):
        return await _rf_browser_fill(self, None, mapping, timeout)

    # @help browser.Page.press(chord, *, until=None, timeout=None) -> Receipt
    # Press a key/chord in the focused element ("Enter", "Control+A").
    async def press(self, chord, until=None, timeout=None):
        key, modifiers = _rf_browser_chord(chord)
        step = {"action": "press_key", "key": key}
        if modifiers:
            step["modifiers"] = modifiers
        return await _rf_browser_act(self, "press", [step], until=until, timeout=timeout)

    # @help browser.Page.type(text) -> Receipt
    # Insert text into the focused element.
    async def type(self, text):
        return await self._rf_do("type", {"action": "insert_text", "text": str(text)})

    # ---- waits -----------------------------------------------------------------------

    # @help browser.Page.wait(condition_or_cases, *, timeout=None) -> Receipt
    # Wait for one condition/event (native Chrome wait) or the first of named cases (feeds race).
    # A Locator means visible(). receipt.case is "matched" or the winning name; receipt.value
    # holds the observation (response, download, popup tab, received text...).
    async def wait(self, condition, timeout=None):
        return await _rf_browser_wait(self, condition, timeout, "wait")

    # @help browser.Page.wait_for_load(state="load", *, timeout=None) -> Receipt
    # state: "load", "domcontentloaded" or "networkidle".
    async def wait_for_load(self, state="load", timeout=None):
        return await self._rf_do("wait_for_load", _rf_browser_clean(
            action="wait_for_load_state", state=state, timeout_ms=_rf_browser_ms(timeout)))

    # @help browser.Page.wait_for_url(pattern, *, timeout=None) -> Receipt
    async def wait_for_url(self, pattern, timeout=None):
        return await self._rf_do("wait_for_url", _rf_browser_clean(
            action="wait_for_url", pattern=_rf_browser_pattern(pattern),
            timeout_ms=_rf_browser_ms(timeout)))

    # @help browser.Page.wait_for_network_idle(*, timeout=None) -> Receipt
    async def wait_for_network_idle(self, timeout=None):
        return await self._rf_do("wait_for_network_idle", _rf_browser_clean(
            action="wait_for_network_idle", timeout_ms=_rf_browser_ms(timeout)))

    # @help browser.Page.wait_for_function(expression, *, timeout=None, polling=None) -> Receipt
    # Wait until a JavaScript expression is truthy.
    async def wait_for_function(self, expression, timeout=None, polling=None):
        return await self._rf_do("wait_for_function", _rf_browser_clean(
            action="wait_for_function", expression=_rf_browser_str(expression, "expression"),
            timeout_ms=_rf_browser_ms(timeout), polling_ms=_rf_browser_ms(polling, "polling")))

    # @help browser.Page.poll(expression, expected, *, matcher="equals", timeout=None, soft=None) -> Receipt
    # Poll a JavaScript expression until it matches (equals, contains, gt, lt, matches_regex).
    async def poll(self, expression, expected, matcher="equals", timeout=None, soft=None):
        step = _rf_browser_clean(
            action="expect_poll", expression=_rf_browser_str(expression, "expression"),
            expected=_rf_plain(expected), matcher=matcher, timeout_ms=_rf_browser_ms(timeout),
            soft=soft)
        if soft:
            return await _rf_browser_soft(self, "poll", step)
        return await self._rf_do("poll", step)

    # @help browser.Page.expect(matcher, *, timeout=None, soft=False) -> Receipt
    # Page assertion: matcher {"type": "to_have_url"|"to_have_title", "expected": ...}.
    async def expect(self, matcher, timeout=None, soft=False):
        step = _rf_browser_expect_step(None, _rf_plain(matcher), _rf_browser_ms(timeout),
                                       soft=soft)
        if soft:
            return await _rf_browser_soft(self, "expect", step)
        return await self._rf_do("expect", step)

    # @help browser.Page.sleep(seconds) -> Receipt
    # Fixed delay inside the browser request (prefer conditions).
    async def sleep(self, seconds):
        return await self._rf_do("sleep", {"action": "wait_seconds", "seconds": seconds})

    # @help browser.Page.watch(*events) -> feeds Subscription
    # Run-scoped, pull-only stream armed now: s = await page.watch(page.download(), "popup");
    # item = await s.next(timeout=20); await s.close(). Strings name page events.
    async def watch(self, *events):
        return await _rf_browser_watch(self, events, "watch")

    # ---- events (descriptors; no I/O) -------------------------------------------------

    # @help browser.Page.response(pattern="**", *, status=None, method=None, resource_type=None, phase=None) -> descriptor
    # Response event. status: 503, "5xx" or a list; phase "headers" (default) or "finished".
    def response(self, pattern="**", status=None, method=None, resource_type=None, phase=None):
        return self._rf_event("response", _rf_browser_clean(
            pattern=_rf_browser_pattern(pattern), status=status, method=method,
            resource_type=resource_type, phase=phase))

    # @help browser.Page.request(pattern="**", *, method=None, resource_type=None) -> descriptor
    def request(self, pattern="**", method=None, resource_type=None):
        return self._rf_event("request", _rf_browser_clean(
            pattern=_rf_browser_pattern(pattern), method=method, resource_type=resource_type))

    # @help browser.Page.request_failed(pattern="**", *, method=None, resource_type=None) -> descriptor
    # Transport failure (a 503 is a response, not a failed request).
    def request_failed(self, pattern="**", method=None, resource_type=None):
        return self._rf_event("request_failed", _rf_browser_clean(
            pattern=_rf_browser_pattern(pattern), method=method, resource_type=resource_type))

    # @help browser.Page.console(*, level=None, contains=None) -> descriptor
    # level: "error", "warning", "log", "info", "debug" or a list; contains: substring or regex.
    def console(self, level=None, contains=None):
        if contains is not None and not isinstance(contains, str):
            contains = _rf_browser_text_matcher(contains, "contains")
        return self._rf_event("console", _rf_browser_clean(level=level, contains=contains))

    # @help browser.Page.exception(*, contains=None) -> descriptor
    # Uncaught page error.
    def exception(self, contains=None):
        if contains is not None and not isinstance(contains, str):
            contains = _rf_browser_text_matcher(contains, "contains")
        return self._rf_event("exception", _rf_browser_clean(contains=contains))

    # @help browser.Page.download(*, state=None) -> descriptor
    # state: "completed" (default), "started", "canceled" or "any". value.filename is set.
    def download(self, state=None):
        return self._rf_event("download", _rf_browser_clean(state=state))

    # @help browser.Page.popup() -> descriptor
    # A tab opened by this page. With feeds the wait is scoped to this tab as opener; without
    # feeds Chrome's native wait accepts any new tab the user did not open (value.opener_scoped
    # says which). value: tab_id, url, opener_tab_id, session, runtime_id; bind the popup with
    # browser.page(value.tab_id), or session.page(value.tab_id) in a named session.
    def popup(self):
        return self._rf_event("popup", {})

    # @help browser.Page.dialog(*, type=None) -> descriptor
    # Native JavaScript dialog (alert, confirm, prompt, beforeunload), not a DOM modal.
    def dialog(self, type=None):
        return self._rf_event("dialog", _rf_browser_clean(type=type))

    # @help browser.Page.navigation(pattern=None) -> descriptor
    # Main-frame navigation; pattern is a substring, glob or regex of the URL.
    def navigation(self, pattern=None):
        return self._rf_event("navigation", _rf_browser_clean(
            pattern=None if pattern is None else _rf_browser_pattern(pattern)))

    # @help browser.Page.closed() -> descriptor
    def closed(self):
        return self._rf_event("closed", {})

    # @help browser.Page.resource(*, kind=None, loaded=None) -> descriptor
    # Loaded page resource metadata (image, video, script...), not a screen recording.
    def resource(self, kind=None, loaded=None):
        return self._rf_event("resource", _rf_browser_clean(kind=kind, loaded=loaded))

    # @help browser.Page.image(*, every=None, width=None, quality=None, format=None) -> descriptor
    # Still of the page: in include=[...] one per item; with every= a periodic source.
    def image(self, every=None, width=None, quality=None, format=None):
        return self._rf_event("image", _rf_browser_media_options(
            "image", every=every, width=width, quality=quality, format=format))

    # @help browser.Page.clip(*, before=3, after=2, fps=None, width=None) -> descriptor
    # Event-centered clip for include=[...] (needs the host encoder; see feeds.capabilities()).
    def clip(self, before=3, after=2, fps=None, width=None):
        return self._rf_event("clip", _rf_browser_media_options(
            "clip", before=before, after=after, fps=fps, width=width))

    # @help browser.Page.filmstrip(*, before=None, after=None, frames=None, width=None) -> descriptor
    def filmstrip(self, before=None, after=None, frames=None, width=None):
        return self._rf_event("filmstrip", _rf_browser_media_options(
            "filmstrip", before=before, after=after, frames=frames, width=width))

    # @help browser.Page.video(*, segment=10, fps=None, width=None) -> descriptor
    # Sequence of independently playable segments (needs the host encoder).
    def video(self, segment=10, fps=None, width=None):
        return self._rf_event("video", _rf_browser_media_options(
            "video", segment=segment, fps=fps, width=width))

    # @help browser.Page.pixels_changed(*, ratio=0.02, fps=None) -> descriptor
    def pixels_changed(self, ratio=0.02, fps=None):
        return self._rf_event("pixels_changed", _rf_browser_media_options(
            "pixels_changed", ratio=ratio, fps=fps))

    # ---- capture -----------------------------------------------------------------------

    # @help browser.capture
    # Captures return Capture objects (mime, data base64, width, height, artifact path):
    #   shot = await page.capture(full_page=False); await shot.show()
    #   await page.test_id("chart").capture(); await q.capture_states(["default", "hover"])
    #   strip = await page.frames(count=6, interval=0.5)  # filmstrip of real frames, not video
    #   pdf = await page.pdf(); await page.screencast.start(); await page.screencast.stop()
    #   shot.ask(question), shot.locate(description), shot.ocr() use vision when the desktop
    #   namespace is available; shot.point(x, y).click() maps image pixels to the page.
    # A still, a page resource, an event clip and a video are different values.

    # @help browser.Page.capture(*, full_page=False, clip=None, type=None, quality=None, scale=None, mask=None, animations=None, caret=None, omit_background=None, style=None) -> Capture
    async def capture(self, full_page=False, clip=None, type=None, quality=None, scale=None,
                      mask=None, mask_color=None, animations=None, caret=None,
                      omit_background=None, style=None):
        step = _rf_browser_shot_step("screenshot", None, full_page, clip, type, quality, scale,
                                     mask, mask_color, animations, caret, omit_background, style)
        steps = [] if full_page else [_rf_browser_viewport_probe()]
        return await _rf_browser_capture(self, "capture", steps + [step], len(steps),
                                         None if full_page else 0)

    # @help browser.Page.frames(*, count=None, interval=None, duration=None, full_page=None, locator=None) -> Capture
    # Burst of real frames composed into one filmstrip image (2-24 frames, <=10 s).
    async def frames(self, count=None, interval=None, duration=None, full_page=None,
                     locator=None):
        step = _rf_browser_clean(action="capture_frames", frame_count=count,
                                 interval_ms=_rf_browser_ms(interval, "interval"),
                                 duration_ms=_rf_browser_ms(duration, "duration"),
                                 full_page=full_page,
                                 locator=None if locator is None else _rf_browser_wire_locator(locator))
        return await _rf_browser_capture(self, "frames", [step], 0, None)

    # @help browser.Page.pdf(*, format=None, landscape=None, print_background=None, scale=None, margins=None, page_ranges=None, width=None, height=None) -> record
    # Print to PDF; returns the artifact record (path, bytes).
    async def pdf(self, format=None, landscape=None, print_background=None, scale=None,
                  margins=None, page_ranges=None, width=None, height=None, outline=None,
                  tagged=None, prefer_css_page_size=None):
        step = _rf_browser_clean(action="pdf", format=format, landscape=landscape,
                                 print_background=print_background, scale=scale,
                                 margins=margins, page_ranges=page_ranges, width=width,
                                 height=height, outline=outline, tagged=tagged,
                                 prefer_css_page_size=prefer_css_page_size)
        data = await self._rf_step("pdf", step)
        return _rf_record(data.get("artifact") or data)

    # @help browser.Page.gallery(locators, *, labels=None, compose=None) -> list[Capture]
    # Screenshots of several elements in one request (composed or separate).
    async def gallery(self, locators, labels=None, compose=None):
        wires = [_rf_browser_wire_locator(item) for item in locators]
        step = _rf_browser_clean(action="screenshot_elements", locators=wires, labels=labels,
                                 compose=compose)
        started = _rf_browser_now()
        run = await self._rf_run([step], "gallery", started=started, capture=True)
        _rf_browser_action_failure(self, run, "gallery", [0], started)
        return _rf_browser_captures(self, run, 0, "gallery")

    # @help browser.Page.hide_highlight() -> Receipt
    async def hide_highlight(self):
        return await self._rf_do("hide_highlight", {"action": "hide_highlight"})

    # ---- scripting -----------------------------------------------------------------

    # @help browser.Page.eval(expression, *, timeout=None) -> value
    # Evaluate JavaScript in the page and return its JSON value (False/0/None preserved).
    async def eval(self, expression, timeout=None):
        data = await self._rf_step("eval", _rf_browser_clean(
            action="eval", expression=_rf_browser_str(expression, "expression"),
            timeout_ms=_rf_browser_ms(timeout)))
        if data.get("truncated"):
            raise RuntimeError("eval: " + str(data.get("note") or "the result was truncated")
                               + "; return a smaller value")
        return _rf_record(data.get("value"))

    # @help browser.Page.set_content(html, *, wait_until=None) -> Receipt
    async def set_content(self, html, wait_until=None):
        return await self._rf_do("set_content", _rf_browser_clean(
            action="set_content", html=str(html), wait_until=wait_until))

    # @help browser.Page.add_script_tag(*, url=None, content=None, type=None) -> Receipt
    async def add_script_tag(self, url=None, content=None, type=None):
        return await self._rf_do("add_script_tag", _rf_browser_clean(
            action="add_script_tag", url=url, content=content, script_type=type))

    # @help browser.Page.add_style_tag(*, url=None, content=None) -> Receipt
    async def add_style_tag(self, url=None, content=None):
        return await self._rf_do("add_style_tag", _rf_browser_clean(
            action="add_style_tag", url=url, content=content))

    # @help browser.Page.add_init_script(content) -> str
    # Script run before page scripts on every navigation; returns its id.
    async def add_init_script(self, content):
        data = await self._rf_step("add_init_script", {"action": "add_init_script",
                                                       "content": str(content)})
        return data.get("id") or data.get("identifier")

    # @help browser.Page.remove_init_script(id) -> Receipt
    async def remove_init_script(self, id):
        return await self._rf_do("remove_init_script", {"action": "remove_init_script", "id": id})

    # ---- routes, dialogs, downloads, handlers --------------------------------------------

    # @help browser.Page.route(pattern, handler=None, *, times=None, status=None, json=None, body=None, headers=None, content_type=None, path=None, reason=None) -> Receipt
    # Intercept matching requests: fulfill (status/json/body/headers/path), "abort" (reason=),
    # "continue", "fallback", or a raw handler dict {"type": ...}. Changes traffic.
    async def route(self, pattern, handler=None, times=None, status=None, json=None, body=None,
                    headers=None, content_type=None, path=None, reason=None, body_base64=None):
        if isinstance(handler, dict):
            spec = _rf_plain(handler)
        elif handler in ("abort", "continue", "fallback"):
            spec = {"type": handler}
            if handler == "abort":
                spec["reason"] = reason or "failed"
        elif handler is None or handler == "fulfill":
            spec = _rf_browser_clean(type="fulfill", status=status, json=_rf_plain(json),
                                     body=body, headers=headers, content_type=content_type,
                                     path=path, body_base64=body_base64)
        else:
            raise ValueError('route handler must be a dict, "fulfill", "abort", "continue" or "fallback"')
        return await self._rf_do("route", _rf_browser_clean(
            action="route", pattern=_rf_browser_pattern(pattern), handler=spec, times=times))

    # @help browser.Page.unroute(pattern=None) -> Receipt
    async def unroute(self, pattern=None):
        return await self._rf_do("unroute", _rf_browser_clean(
            action="unroute", pattern=None if pattern is None else _rf_browser_pattern(pattern)))

    # @help browser.Page.routes() -> list
    async def routes(self):
        data = await self._rf_step("routes", {"action": "list_routes"})
        return _rf_record(data.get("routes") or [])

    # @help browser.Page.handle_dialog(accept=True, *, prompt_text=None) -> Receipt
    # Decide the next native dialog (alert/confirm/prompt).
    async def handle_dialog(self, accept=True, prompt_text=None):
        return await self._rf_do("handle_dialog", _rf_browser_clean(
            action="handle_dialog", accept=bool(accept), prompt_text=prompt_text))

    # @help browser.Page.dismiss_overlays(*, aggressive=False) -> Receipt
    async def dismiss_overlays(self, aggressive=False):
        return await self._rf_do("dismiss_overlays", _rf_browser_clean(
            action="dismiss_overlays", aggressive=True if aggressive else None))

    # @help browser.Page.cancel_download(id=None) -> Receipt
    async def cancel_download(self, id=None):
        return await self._rf_do("cancel_download", _rf_browser_clean(action="cancel_download",
                                                                      id=id))

    # @help browser.Page.wait_for_download(*, save_as=None, timeout=None) -> record
    # Wait for a completed download (value has filename, local_path, state).
    async def wait_for_download(self, save_as=None, timeout=None):
        data = await self._rf_step("wait_for_download", _rf_browser_clean(
            action="wait_for_download", save_as=save_as, timeout_ms=_rf_browser_ms(timeout)))
        return _rf_record(_rf_browser_value("download", data))

    # @help browser.Page.add_locator_handler(name, locator, handler="click", *, times=None, no_wait_after=False) -> Receipt
    # Automatically handle an interrupting element (e.g. a cookie banner) before actions.
    # handler: "click" or a list of raw Chrome steps.
    async def add_locator_handler(self, name, locator, handler="click", times=None,
                                  no_wait_after=False):
        if handler == "click":
            spec = {"type": "click"}
        elif isinstance(handler, list):
            spec = {"type": "steps", "steps": _rf_plain(handler)}
        else:
            raise ValueError('handler must be "click" or a list of Chrome steps')
        return await self._rf_do("add_locator_handler", _rf_browser_clean(
            action="add_locator_handler", name=_rf_browser_str(name, "name"),
            locator=_rf_browser_wire_locator(locator), handler=spec, times=times,
            no_wait_after=True if no_wait_after else None))

    # @help browser.Page.remove_locator_handler(name) -> Receipt
    async def remove_locator_handler(self, name):
        return await self._rf_do("remove_locator_handler", {"action": "remove_locator_handler",
                                                            "name": name})

    # @help browser.Page.file_chooser(paths) -> Receipt
    # Answer the next OS file chooser opened by the page with these files.
    async def file_chooser(self, paths):
        if isinstance(paths, str):
            paths = [paths]
        return await self._rf_do("file_chooser", {"action": "expect_file_chooser",
                                                  "paths": list(paths)})

    # @help browser.Page.log() -> record
    # This tab's activity log (tab_log).
    async def log(self):
        return _rf_record(await self._rf_step("log", {"action": "tab_log"}))

    # @help browser.Page.read_artifact(id, *, offset=None, limit=None, encoding=None) -> record
    # Read a retained artifact (e.g. a full_report id); encoding="base64" for bytes.
    async def read_artifact(self, id, offset=None, limit=None, encoding=None):
        return _rf_record(await self._rf_step("read_artifact", _rf_browser_clean(
            action="read_artifact", id=id, offset=offset, limit=limit, encoding=encoding)))

    # ---- QA tools with explicit page identity ---------------------------------------

    # @help browser.qa
    # Visual QA on this exact page (never the active tab): await page.probe(targets, viewports,
    # properties=, states=, themes=), page.contrast(level=), page.diff(baseline, masks=,
    # threshold=, update_baseline=, viewport=), page.mark(selector=). Each returns a record with
    # data, text and captures. Zero measured cells is not a pass; a missing baseline is not a match.

    def _rf_identity_args(self):
        args = {"tab_id": self.tab_id, "session": self.session}
        if self.session != _RF_BROWSER_SHARED and self.session_id:
            args["expected_session_id"] = self.session_id
        if self.runtime_id:
            args["runtime_id"] = self.runtime_id
        return args

    async def _rf_qa(self, tool, args):
        if tool not in tools():
            raise NotImplementedError(tool + " is not available in this Python run")
        call = _rf_browser_clean(**args)
        for key, value in self._rf_identity_args().items():
            call[key] = value
        call = _rf_plain(call)
        if tool == "ui_probe":
            result = await ui_probe(**call)
        elif tool == "contrast_audit":
            result = await contrast_audit(**call)
        elif tool == "visual_diff":
            result = await visual_diff(**call)
        else:
            result = await mark_elements(**call)
        if not isinstance(result, dict) or result.get("ok") is not True:
            text = result.get("error") or result.get("text") if isinstance(result, dict) else str(result)
            _rf_browser_raise(_rf_browser_error_kind(text), tool + ": " + str(text))
        captures = []
        for ref in result.get("images") or []:
            if isinstance(ref, dict) and isinstance(ref.get("m_content"), str):
                captures.append(_RfBrowserCapture(self, ref.get("image") or "image/png",
                                                  ref["m_content"], None, None, {}, None))
        return _rf_record({"data": result.get("data"), "text": result.get("text"),
                           "captures": captures})

    # @help browser.Page.probe(targets, viewports, *, properties=None, states=None, themes=None) -> record
    async def probe(self, targets, viewports, properties=None, states=None, themes=None):
        return await self._rf_qa("ui_probe", {
            "targets": targets, "viewports": viewports, "properties": properties,
            "states": states, "themes": themes})

    # @help browser.Page.contrast(*, level=None, token_files=None) -> record
    async def contrast(self, level=None, token_files=None):
        return await self._rf_qa("contrast_audit", {"level": level, "token_files": token_files})

    # @help browser.Page.diff(baseline, *, masks=None, threshold=None, update_baseline=None, viewport=None) -> record
    async def diff(self, baseline, masks=None, threshold=None, update_baseline=None,
                   viewport=None):
        return await self._rf_qa("visual_diff", {
            "baseline": baseline, "masks": masks, "threshold": threshold,
            "update_baseline": update_baseline, "viewport": viewport})

    # @help browser.Page.mark(*, selector=None) -> record
    async def mark(self, selector=None):
        return await self._rf_qa("mark_elements", {"selector": selector})


def _rf_browser_nav_value(run, index):
    data = run.data(index)
    report = run.report or {}
    value = {"url": report.get("url"), "title": report.get("title")}
    status = data.get("status")
    if status is None:
        status = (report.get("page") or {}).get("status")
    if status is not None:
        value["status"] = status
    return value


# ---- locators ------------------------------------------------------------------------------

class _RfBrowserLocator(_RfBrowserScope):
    """Immutable recipe: page + BrowserLocator (+ iframe chain). No I/O until awaited."""

    def __init__(self, page, locator, frames=None, kind="element", label=None, scope=None):
        self.page = page
        self.spec = locator
        self.frames = list(frames or [])
        self.kind = kind
        self.description = label
        self._rf_scope = scope

    def _rf_make(self, child, kind, label):
        scope = None
        if self._rf_scope is not None:
            scope = dict(self._rf_scope)
            scope["suffix"] = list(self._rf_scope.get("suffix") or []) + [_rf_browser_copy(child)]
        return _RfBrowserLocator(self.page, _rf_browser_nest(self.spec, child), self.frames,
                                 kind, (self.description or "") + " > " + label, scope)

    def _rf_with(self, locator, label_suffix=""):
        return _RfBrowserLocator(self.page, locator, self.frames, self.kind,
                                 (self.description or "") + label_suffix, self._rf_scope)

    # @help browser.Locator.wire() -> dict
    # The BrowserLocator dict (with frames) sent to Chrome and feeds; usable in chrome(request=...).
    def wire(self):
        """The BrowserLocator dict (with frames) Chrome and feeds receive."""
        loc = _rf_browser_copy(self.spec)
        if self.frames:
            loc["frames"] = _rf_browser_copy(self.frames)
        return loc

    def _rf_desc(self, kind, options=None):
        return _rf_browser_event(self.page, kind, options or {}, self.wire())

    def _rf_field(self, field):
        if field is not None:
            if field not in ("text", "value") and not (isinstance(field, str)
                                                         and field.startswith("attr:")):
                raise ValueError('field must be "text", "value" or "attr:NAME"')
            return field
        return "value" if self.kind in ("field", "combo") else "text"

    # ---- refinement ------------------------------------------------------------------

    # @help browser.Locator.nth(index) -> Locator
    # Choose the index-th match (0-based; -1 = last). Use when order really matters.
    def nth(self, index):
        return self._rf_with(_rf_browser_refine(self.spec, nth=int(index)),
                             "[" + str(index) + "]")

    # @help browser.Locator.first() -> Locator
    def first(self):
        return self._rf_with(_rf_browser_refine(self.spec, first=True), "[first]")

    # @help browser.Locator.last() -> Locator
    def last(self):
        return self._rf_with(_rf_browser_refine(self.spec, last=True), "[last]")

    # @help browser.Locator.filter(*, has=None, has_not=None, has_text=None, has_not_text=None, visible=None) -> Locator
    def filter(self, has=None, has_not=None, has_text=None, has_not_text=None, visible=None):
        spec = {}
        if has is not None:
            spec["has"] = _rf_browser_wire_locator(has)
            spec["has"].pop("frames", None)
        if has_not is not None:
            spec["has_not"] = _rf_browser_wire_locator(has_not)
            spec["has_not"].pop("frames", None)
        if has_text is not None:
            spec["has_text"] = _rf_browser_text_matcher(has_text, "has_text")
        if has_not_text is not None:
            spec["has_not_text"] = _rf_browser_text_matcher(has_not_text, "has_not_text")
        if visible is not None:
            spec["visible"] = bool(visible)
        return self._rf_with(_rf_browser_refine(self.spec, filter=spec), "[filter]")

    # @help browser.Locator.and_(other) -> Locator
    # Matches of both locators. or_(other): matches of either, in document order.
    def and_(self, other):
        wire = _rf_browser_wire_locator(other)
        wire.pop("frames", None)
        return self._rf_with(_rf_browser_refine_key(self.spec, "and", wire), " & other")

    # @help browser.Locator.or_(other) -> Locator
    # Matches of either locator, in document order.
    def or_(self, other):
        wire = _rf_browser_wire_locator(other)
        wire.pop("frames", None)
        return self._rf_with(_rf_browser_refine_key(self.spec, "or", wire), " | other")

    # ---- reads -----------------------------------------------------------------------

    async def _rf_read(self, op, action, **fields):
        step = {"action": action, "locator": self.wire()}
        for key, value in fields.items():
            if value is not None:
                step[key] = value
        return await self.page._rf_step(op, step)

    # @help browser.Locator.text_content() -> str
    async def text_content(self):
        return (await self._rf_read("text_content", "get_text")).get("text")

    # @help browser.Locator.all_texts(*, mode=None, limit=None) -> list[str]
    # Texts of every match (mode "inner_text" or "text_content"); raises if truncated.
    async def all_texts(self, mode=None, limit=None):
        data = await self._rf_read("all_texts", "all_texts", mode=mode, limit=limit)
        if data.get("truncated"):
            raise RuntimeError("all_texts: " + str(data.get("returned")) + " of "
                               + str(data.get("total")) + " texts returned; raise limit=")
        return list(data.get("texts") or [])

    # @help browser.Locator.value() -> str | None
    # Current value of an input, textarea or select.
    async def value(self):
        return (await self._rf_read("value", "input_value")).get("value")

    # @help browser.Locator.attr(name) -> str | None
    async def attr(self, name):
        return (await self._rf_read("attr", "get_attribute",
                                    attribute=_rf_browser_str(name, "name"))).get("value")

    # @help browser.Locator.html() -> str
    async def html(self):
        data = await self._rf_read("html", "get_html")
        if data.get("truncated"):
            raise RuntimeError("html: element HTML exceeds " + str(data.get("max_chars"))
                               + " characters; read a smaller element")
        return data.get("html")

    # @help browser.Locator.bounds() -> record | None
    # Viewport box {x, y, width, height} in CSS pixels, or None when not visible.
    async def bounds(self):
        box = (await self._rf_read("bounds", "bounding_box")).get("bounding_box")
        return None if box is None else _rf_record(box)

    # @help browser.Locator.count() -> int
    async def count(self):
        return int((await self._rf_read("count", "count")).get("count") or 0)

    # @help browser.Locator.exists() -> bool
    async def exists(self):
        return (await self.count()) > 0

    # @help browser.Locator.state() -> record
    # {visible, enabled, editable, checked ("checked"/"unchecked"/"mixed"/None), stable}.
    async def state(self):
        return _rf_record((await self._rf_read("state", "element_state")).get("state") or {})

    # @help browser.Locator.is_visible() -> bool
    # False when no element matches; is_enabled()/is_checked() read the single match.
    async def is_visible(self):
        page = self.page
        run = await page._rf_run([{"action": "count", "locator": self.wire()},
                                  _rf_browser_expect_step(self.wire(), {"type": "to_be_visible"},
                                                          0, soft=True)], "is_visible")
        if not run.passed(0):
            _rf_browser_raise("LookupError", _rf_browser_step_message("is_visible", run.step(0)))
        if run.data(0).get("count") == 0:
            return False
        error = _rf_browser_expect_error(run.step(1))
        if error is not None:
            _rf_browser_raise(error, _rf_browser_step_message("is_visible", run.step(1)))
        return run.passed(1)

    # @help browser.Locator.is_enabled() -> bool
    async def is_enabled(self):
        return (await self.state()).enabled is True

    # @help browser.Locator.is_checked() -> bool
    async def is_checked(self):
        return (await self.state()).checked == "checked"

    # @help browser.Locator.styles(property_filter=None) -> record
    async def styles(self, property_filter=None):
        return _rf_record(await self._rf_read("styles", "styles", property_filter=property_filter))

    # @help browser.Locator.links(*, limit=None) -> list
    async def links(self, limit=None):
        data = await self._rf_read("links", "extract_links", limit=limit)
        return _rf_record(data.get("links") or [])

    # @help browser.Locator.read(**slots) -> dict
    # Named reads; string slots name fields by label inside this locator.
    async def read(self, **slots):
        return await _rf_browser_read(self.page, self, slots)

    # ---- actions ---------------------------------------------------------------------

    async def _rf_act(self, op, steps, when=None, until=None, timeout=None, value_from=None):
        return await _rf_browser_act(self.page, op, steps, when=when, until=until,
                                     timeout=timeout, value_from=value_from)

    # @help browser.Locator.click(*, when=None, until=None, timeout=None, if_exists=False) -> Receipt
    # One activation of a strict, actionable match. if_exists=True skips a missing target.
    async def click(self, when=None, until=None, timeout=None, if_exists=False):
        if if_exists:
            step = {"action": "click_if_exists", "locator": self.wire()}
        else:
            step = _rf_browser_clean(action="click", locator=self.wire(),
                                     timeout_ms=_rf_browser_ms(timeout))
        return await self._rf_act("click", [step], when, until, timeout)

    # @help browser.Locator.dblclick(*, until=None, timeout=None) -> Receipt
    # Double click at the element center (scrolls it into view first).
    async def dblclick(self, until=None, timeout=None):
        page = self.page
        run = await page._rf_run([{"action": "scroll_to", "locator": self.wire()},
                                  {"action": "bounding_box", "locator": self.wire()}], "dblclick")
        _rf_browser_action_failure(page, run, "dblclick", [0, 1], None)
        box = run.data(1).get("bounding_box")
        if not box:
            raise LookupError("dblclick: " + str(self.description) + " is not visible")
        step = {"action": "mouse_click_xy", "x": box["x"] + box["width"] / 2,
                "y": box["y"] + box["height"] / 2, "click_count": 2}
        return await self._rf_act("dblclick", [step], None, until, timeout)

    # @help browser.Locator.tap(*, until=None, timeout=None) -> Receipt
    async def tap(self, until=None, timeout=None):
        return await self._rf_act("tap", [{"action": "tap", "locator": self.wire()}], None,
                                  until, timeout)

    # @help browser.Locator.hover(*, until=None, timeout=None) -> Receipt
    # Moves the pointer (highlight() does not).
    async def hover(self, until=None, timeout=None):
        step = _rf_browser_clean(action="hover", locator=self.wire(),
                                 timeout_ms=_rf_browser_ms(timeout))
        return await self._rf_act("hover", [step], None, until, timeout)

    # @help browser.Locator.focus() -> Receipt
    async def focus(self):
        return await self._rf_act("focus", [{"action": "focus", "locator": self.wire()}])

    # @help browser.Locator.blur() -> Receipt
    async def blur(self):
        return await self._rf_act("blur", [{"action": "blur", "locator": self.wire()}])

    # @help browser.Locator.scroll_into_view() -> Receipt
    async def scroll_into_view(self):
        return await self._rf_act("scroll_into_view",
                                  [{"action": "scroll_to", "locator": self.wire()}])

    # @help browser.Locator.press(chord, *, when=None, until=None, timeout=None) -> Receipt
    # Focus this element, then press a key or chord ("Enter", "Control+A").
    async def press(self, chord, when=None, until=None, timeout=None):
        key, modifiers = _rf_browser_chord(chord)
        step = {"action": "press_key", "key": key}
        if modifiers:
            step["modifiers"] = modifiers
        return await self._rf_act("press", [{"action": "focus", "locator": self.wire()}, step],
                                  when, until, timeout)

    # @help browser.Locator.type(text, *, delay=None, until=None, timeout=None) -> Receipt
    # Type key by key (press_sequentially); set() replaces values, insert() inserts text.
    async def type(self, text, delay=None, until=None, timeout=None):
        step = _rf_browser_clean(action="press_sequentially", locator=self.wire(),
                                 text=str(text), delay_ms=_rf_browser_ms(delay, "delay"))
        return await self._rf_act("type", [step], None, until, timeout)

    # @help browser.Locator.insert(text) -> Receipt
    async def insert(self, text):
        return await self._rf_act("insert", [{"action": "insert_text", "locator": self.wire(),
                                              "text": str(text)}])

    # @help browser.Locator.fill(value, *, when=None, until=None, timeout=None, clear_first=None, verify=None) -> Receipt
    # Replace text in this field (verified readback). With a dict, fill a form inside this
    # locator in order, like page.fill(mapping).
    async def fill(self, value, when=None, until=None, timeout=None, clear_first=None,
                   verify=None):
        if isinstance(value, dict):
            return await _rf_browser_fill(self.page, self, value, timeout)
        step = _rf_browser_clean(action="fill", locator=self.wire(), text=str(value),
                                 clear_first=clear_first, verify=verify)
        return await self._rf_act("fill", [step], when, until, timeout)

    # @help browser.Locator.clear() -> Receipt
    async def clear(self):
        return await self._rf_act("clear", [{"action": "clear", "locator": self.wire()}])

    # @help browser.Locator.select(option, *, when=None, until=None, timeout=None) -> Receipt
    # Choose an option (value or label) of a <select>.
    async def select(self, option, when=None, until=None, timeout=None):
        step = {"action": "select_option", "locator": self.wire(), "value": str(option)}
        return await self._rf_act("select", [step], when, until, timeout)

    # @help browser.Locator.check(*, when=None, until=None, timeout=None) -> Receipt
    async def check(self, when=None, until=None, timeout=None):
        return await self._rf_act("check", [{"action": "check", "locator": self.wire()}],
                                  when, until, timeout)

    # @help browser.Locator.uncheck(*, when=None, until=None, timeout=None) -> Receipt
    async def uncheck(self, when=None, until=None, timeout=None):
        return await self._rf_act("uncheck", [{"action": "uncheck", "locator": self.wire()}],
                                  when, until, timeout)

    # @help browser.Locator.set(value, *, when=None, until=None, timeout=None) -> Receipt
    # Desired state: True/False for checkboxes, an option for selects, text otherwise.
    # Already correct -> effect "unchanged" (no input); written and read back -> "confirmed".
    async def set(self, value, when=None, until=None, timeout=None):
        return await _rf_browser_set(self, value, when, until, timeout)

    # @help browser.Locator.upload(paths, *, until=None, timeout=None) -> Receipt
    # Set files on an <input type=file>. For an OS chooser use page.file_chooser(paths).
    async def upload(self, paths, until=None, timeout=None):
        if isinstance(paths, str):
            paths = [paths]
        step = {"action": "set_input_files", "locator": self.wire(), "paths": list(paths)}
        return await self._rf_act("upload", [step], None, until, timeout)

    # @help browser.Locator.drop_files(paths) -> Receipt
    async def drop_files(self, paths):
        if isinstance(paths, str):
            paths = [paths]
        return await self._rf_act("drop_files", [{"action": "drop_files", "target": self.wire(),
                                                  "paths": list(paths)}])

    # @help browser.Locator.drag_to(target, *, until=None, timeout=None) -> Receipt
    async def drag_to(self, target, until=None, timeout=None):
        step = {"action": "drag_and_drop", "source": self.wire(),
                "target": _rf_browser_wire_locator(target)}
        return await self._rf_act("drag_to", [step], None, until, timeout)

    # @help browser.Locator.dispatch(event_type, init=None) -> Receipt
    async def dispatch(self, event_type, init=None):
        return await self._rf_act("dispatch", [_rf_browser_clean(
            action="dispatch_event", locator=self.wire(),
            event_type=_rf_browser_str(event_type, "event_type"),
            event_init=None if init is None else _rf_plain(init))])

    # @help browser.Locator.highlight(*, label=None, style=None) -> Receipt
    # Show the user where this is ("show me"); no input is sent.
    async def highlight(self, label=None, style=None):
        return await self._rf_act("highlight", [_rf_browser_clean(
            action="highlight", locator=self.wire(), label=label, style=style)])

    # @help browser.Locator.annotate(text) -> Receipt
    async def annotate(self, text):
        return await self._rf_act("annotate", [{"action": "annotate", "locator": self.wire(),
                                                "text": str(text)}])

    # @help browser.Locator.capture(*, type=None, quality=None, scale=None, mask=None, animations=None, caret=None, omit_background=None, style=None) -> Capture
    async def capture(self, type=None, quality=None, scale=None, mask=None, mask_color=None,
                      animations=None, caret=None, omit_background=None, style=None):
        step = _rf_browser_shot_step("screenshot_element", self.wire(), None, None, type,
                                     quality, scale, mask, mask_color, animations, caret,
                                     omit_background, style)
        probe = {"action": "bounding_box", "locator": self.wire()}
        return await _rf_browser_capture(self.page, "capture", [probe, step], 1, 0,
                                         element=True)

    # @help browser.Locator.capture_states(states=None, *, labels=None) -> list[Capture]
    # Screenshots of the element in states such as "default", "hover", "focus", "active".
    async def capture_states(self, states=None, labels=None):
        step = _rf_browser_clean(action="capture_element_states", locator=self.wire(),
                                 states=states, labels=labels)
        page = self.page
        started = _rf_browser_now()
        run = await page._rf_run([step], "capture_states", started=started, capture=True)
        _rf_browser_action_failure(page, run, "capture_states", [0], started)
        return _rf_browser_captures(page, run, 0, "states")

    # @help browser.Locator.wait(state="visible", *, timeout=None) -> Receipt
    # Wait for "visible", "hidden", "attached" or "detached".
    async def wait(self, state="visible", timeout=None):
        if state not in ("visible", "hidden", "attached", "detached"):
            raise ValueError('state must be "visible", "hidden", "attached" or "detached"')
        return await _rf_browser_wait(self.page, self._rf_desc(state), timeout, "wait")

    # @help browser.Locator.wait_stable(*, timeout=None) -> Receipt
    async def wait_stable(self, timeout=None):
        return await self.page._rf_do("wait_stable", _rf_browser_clean(
            action="wait_for_element_stable", locator=self.wire(),
            timeout_ms=_rf_browser_ms(timeout)))

    # @help browser.Locator.expect(matcher, *, timeout=None, soft=False, negate=False) -> Receipt
    # Raw Chrome assertion, e.g. q.expect({"type": "to_have_css", "name": "color", "expected": "rgb(0, 0, 0)"}).
    async def expect(self, matcher, timeout=None, soft=False, negate=False):
        step = _rf_browser_expect_step(self.wire(), _rf_plain(matcher), _rf_browser_ms(timeout),
                                       soft=soft, negate=negate)
        if soft:
            return await _rf_browser_soft(self.page, "expect", step)
        return await self.page._rf_do("expect", step)

    # ---- conditions (descriptors; no I/O) -------------------------------------------

    def _rf_cond(self, kind, poll=None, **options):
        options = _rf_browser_clean(**options)
        if poll is not None:
            if isinstance(poll, bool) or not isinstance(poll, (int, float)) or poll < 0.05:
                raise ValueError("poll must be >= 0.05 seconds")
            options["poll"] = poll
        return self._rf_desc(kind, options)

    # @help browser.Locator.visible() -> condition
    # Level: any match visible now. hidden(): none visible. attached()/detached(): in the DOM.
    def visible(self, poll=None):
        return self._rf_cond("visible", poll)

    # @help browser.Locator.hidden() -> condition
    # Level: no match is visible (absent counts as hidden).
    def hidden(self, poll=None):
        return self._rf_cond("hidden", poll)

    # @help browser.Locator.attached() -> condition
    # Level: at least one match is in the DOM.
    def attached(self, poll=None):
        return self._rf_cond("attached", poll)

    # @help browser.Locator.detached() -> condition
    # Level: no match is in the DOM.
    def detached(self, poll=None):
        return self._rf_cond("detached", poll)

    # @help browser.Locator.appears() -> condition
    # Transition: hidden/absent when armed, visible afterwards. disappears() is the reverse.
    def appears(self, poll=None):
        return self._rf_cond("appears", poll)

    # @help browser.Locator.disappears() -> condition
    # Transition: visible when armed, hidden afterwards.
    def disappears(self, poll=None):
        return self._rf_cond("disappears", poll)

    # @help browser.Locator.enabled(value=True) -> condition
    def enabled(self, value=True, poll=None):
        return self._rf_cond("enabled" if value else "disabled", poll)

    # @help browser.Locator.disabled() -> condition
    def disabled(self, poll=None):
        return self._rf_cond("disabled", poll)

    # @help browser.Locator.checked(value=True) -> condition
    def checked(self, value=True, poll=None):
        return self._rf_cond("checked", poll, value=bool(value))

    # @help browser.Locator.equals(value, *, field=None) -> condition
    # The first match's text (value for fields) equals value; field "text", "value", "attr:NAME".
    # For checkboxes equals(True/False) means checked().
    def equals(self, value, field=None, poll=None):
        if isinstance(value, bool) and self.kind == "checkbox":
            return self.checked(value, poll)
        if not isinstance(value, (str, int, float)) or isinstance(value, bool):
            regex = _rf_browser_regex(value)
            if regex is None:
                raise TypeError("equals() takes a string, a number or a regex dict")
            value = regex
        return self._rf_cond("equals", poll, value=value, field=self._rf_field(field))

    # @help browser.Locator.in_(*values, field=None) -> condition
    def in_(self, *values, field=None, poll=None):
        if len(values) == 1 and isinstance(values[0], (list, tuple)):
            values = values[0]
        if len(values) == 0:
            raise ValueError("in_() needs at least one value")
        return self._rf_cond("in", poll, values=[str(v) for v in values],
                             field=self._rf_field(field))

    # @help browser.Locator.contains(value, *, field=None) -> condition
    def contains(self, value, field=None, poll=None):
        return self._rf_cond("contains", poll, value=str(value), field=self._rf_field(field))

    # @help browser.Locator.has_count(value=None, *, op="eq") -> condition
    # Match count compared with value (op eq, gt, ge, lt, le); no value samples the count.
    def has_count(self, value=None, op=None, poll=None):
        if op is not None and op not in ("eq", "gt", "ge", "lt", "le"):
            raise ValueError('op must be one of "eq", "gt", "ge", "lt", "le"')
        return self._rf_cond("count", poll, value=value, op=op)

    # @help browser.Locator.changes(*, field=None) -> condition
    # Transition: the observed text/value differs from its value when armed.
    def changes(self, field=None, poll=None):
        return self._rf_cond("changes", poll, field=self._rf_field(field))

    # ---- media descriptors ------------------------------------------------------------

    # @help browser.Locator.image(*, every=None, width=None, quality=None, format=None) -> descriptor
    # Crop of this element (include=[...] still or periodic with every=); also clip, filmstrip,
    # video and pixels_changed like the page versions.
    def image(self, every=None, width=None, quality=None, format=None):
        return self._rf_desc("image", _rf_browser_media_options(
            "image", every=every, width=width, quality=quality, format=format))

    # @help browser.Locator.clip(*, before=3, after=2, fps=None, width=None) -> descriptor
    def clip(self, before=3, after=2, fps=None, width=None):
        return self._rf_desc("clip", _rf_browser_media_options(
            "clip", before=before, after=after, fps=fps, width=width))

    # @help browser.Locator.filmstrip(*, before=None, after=None, frames=None, width=None) -> descriptor
    def filmstrip(self, before=None, after=None, frames=None, width=None):
        return self._rf_desc("filmstrip", _rf_browser_media_options(
            "filmstrip", before=before, after=after, frames=frames, width=width))

    # @help browser.Locator.video(*, segment=10, fps=None, width=None) -> descriptor
    def video(self, segment=10, fps=None, width=None):
        return self._rf_desc("video", _rf_browser_media_options(
            "video", segment=segment, fps=fps, width=width))

    # @help browser.Locator.pixels_changed(*, ratio=0.02, fps=None) -> descriptor
    # Change-driven crop source: at least `ratio` of the pixels changed.
    def pixels_changed(self, ratio=0.02, fps=None):
        return self._rf_desc("pixels_changed", _rf_browser_media_options(
            "pixels_changed", ratio=ratio, fps=fps))

    # ---- table helpers available on row scopes ---------------------------------------

    # @help browser.Locator.cell(column) -> Locator
    # The cell under header `column` in this row (rows from table.row(...) / table.where(...)).
    def cell(self, column):
        if self.kind not in ("row", "rows"):
            raise TypeError("cell() is available on table rows: table.row(...) or table.where(...)")
        return self._rf_make({"by": "xpath", "value": _rf_browser_cell_step(column)}, "cell",
                             "cell " + repr(column))

    # @help browser.Locator.click_each(*, key, until=None, when=None, timeout=None, all_pages=False, next=None) -> list[dict]
    # One click per row of a where(...) scope: keys are collected first, each row is re-found by
    # key and re-checked against the scope, and until=/when= conditions from the scope bind to
    # that same key. Each item: {key: value, "case", "effect", "id", "error"}; cases include
    # skipped (left the scope), missing, timeout, unknown and the until= branch names. id is
    # the row's own receipt, None when its click raised before recording one.
    async def click_each(self, key, until=None, when=None, timeout=None, all_pages=False,
                         next=None):
        return await _rf_browser_click_each(self, key, until, when, timeout, all_pages, next)


# ---- tables --------------------------------------------------------------------------------

# @help browser.tables
# Tables are read as data and addressed by keys, never by remembered indexes:
#   orders = page.table("Orders")                 # role table/grid by name, or css=/test_id=
#   rows = await orders.rows(key="Order", columns=["Order", "State"])  # list of dicts
#   row = orders.row(Order="42"); await row.button("Open").click()
#   await row.cell("State").text_content(); row.cell("State").equals("Paid")
#   failed = orders.where(State="Failed")          # row scope (no I/O)
#   out = await failed.button("Retry").click_each(key="ID", until={"queued": failed.cell("State").equals("Queued")})
#   await orders.upsert([{"Order": "42", "Qty": "3"}], key="Order")  # editable cells, read back
#   orders.rows_changed(key="Order", columns=[...])  # feeds source of keyed row diffs
# Keys compare whitespace-normalized cell text under the first row's headers (colspan is not
# modelled). rows(all_pages=True) needs next=<pager locator> unless the table is complete.
class _RfBrowserTable(_RfBrowserLocator):
    def __init__(self, page, locator, frames=None, label=None):
        _RfBrowserLocator.__init__(self, page, locator, frames, "table", label)

    async def _rf_extract(self, limit=None):
        data = await self.page._rf_step("rows", _rf_browser_clean(
            action="extract_table", locator=self.wire(), limit=limit))
        if data.get("error") or not isinstance(data.get("rows"), list):
            raise LookupError("rows: " + str(data.get("error") or "no table rows were reported"))
        raw = data["rows"]
        if len(raw) == 0:
            return [], [], data
        header = []
        seen = {}
        for index, cell in enumerate(raw[0]):
            name = str(cell).strip() or ("col" + str(index + 1))
            if name in seen:
                seen[name] = seen[name] + 1
                name = name + "_" + str(seen[name])
            else:
                seen[name] = 1
            header.append(name)
        rows = []
        for cells in raw[1:]:
            item = {}
            for index, name in enumerate(header):
                item[name] = cells[index] if index < len(cells) else None
            rows.append(item)
        return header, rows, data

    # @help browser.Table.rows(*, columns=None, key=None, all_pages=False, next=None, max_pages=None, limit=None) -> list[dict]
    # Rows as dicts keyed by header text. key= checks uniqueness (duplicates raise LookupError).
    # all_pages=True clicks next= until it is missing/disabled and raises if completeness cannot
    # be established (truncated read, pager that does not advance, conflicting records).
    async def rows(self, columns=None, key=None, all_pages=False, next=None, max_pages=None,
                   limit=None):
        if max_pages is not None and (type(max_pages) is not int or max_pages < 1):
            raise ValueError("rows: max_pages must be a positive integer")
        if all_pages and next is not None and key is None:
            raise ValueError("rows(all_pages=True, next=...) needs key= to detect repeated pages")
        collected = []
        index = {}
        pages = 0
        while True:
            header, rows, data = await self._rf_extract(limit)
            total = data.get("total_rows")
            truncated = isinstance(total, int) and total > len(rows) + 1
            if key is not None and len(rows) > 0 and key not in header:
                raise LookupError("rows: no column " + repr(key) + " (columns: "
                                  + ", ".join(header) + ")")
            if columns is not None:
                for column in columns:
                    if len(rows) > 0 and column not in header:
                        raise LookupError("rows: no column " + repr(column) + " (columns: "
                                          + ", ".join(header) + ")")
            fresh = 0
            page_keys = {}
            for row in rows:
                if key is not None:
                    value = row.get(key)
                    if value in page_keys:
                        raise LookupError("rows: duplicate key " + repr(value))
                    page_keys[value] = True
                    if value in index:
                        if index[value] != row:
                            raise LookupError("rows: key " + repr(value)
                                              + " has conflicting records")
                        if not all_pages:
                            raise LookupError("rows: duplicate key " + repr(value))
                        continue
                    index[value] = row
                fresh = fresh + 1
                collected.append(row)
            pages = pages + 1
            if not all_pages:
                break
            if next is None:
                if truncated:
                    raise RuntimeError("rows: the table read was truncated at " + str(len(rows))
                                       + " of " + str(total - 1) + " rows; completeness cannot "
                                       "be established (pass next=<pager> or limit=)")
                break
            if truncated:
                raise RuntimeError("rows: a page read was truncated; raise limit= to read whole pages")
            if pages > 1 and fresh == 0:
                raise RuntimeError("rows: the pager did not advance (no new keys on page "
                                   + str(pages) + ")")
            pager = _rf_browser_as_locator(self.page, next)
            run = await self.page._rf_run(
                [{"action": "count", "locator": pager.wire()},
                 _rf_browser_expect_step(pager.wire(), {"type": "to_be_enabled"}, 0, soft=True)],
                "rows.next")
            if run.data(0).get("count") == 0 or not run.passed(1):
                break
            if max_pages is not None and pages >= max_pages:
                raise RuntimeError("rows: stopped after max_pages=" + str(max_pages)
                                   + " without reaching the last page")
            first_key = rows[0].get(key) if len(rows) > 0 else None
            until = None
            if first_key is not None:
                until = self.row(**{key: first_key}).detached()
            await pager.click(until=until)
        if columns is not None:
            return [{column: row.get(column) for column in columns} for row in collected]
        return collected

    # @help browser.Table.row(**key) -> Locator
    # The row whose cells under the given headers equal the values, e.g. row(Order="42").
    def row(self, **key):
        if len(key) == 0:
            raise ValueError("row() needs at least one column=value pair")
        return self._rf_rows(key, "row")

    # @help browser.Table.where(**fields) -> Locator
    # Row scope of all rows matching the values; use with click_each or as a locator.
    def where(self, **fields):
        if len(fields) == 0:
            raise ValueError("where() needs at least one column=value pair")
        return self._rf_rows(fields, "rows")

    def _rf_rows(self, filters, kind):
        xpath = _rf_browser_rows_xpath(filters)
        scope = {"table": _rf_browser_copy(self.spec), "filters": dict(filters),
                 "row_xpath": xpath, "suffix": []}
        label = (self.description or "table") + " row " + repr(filters)
        return _RfBrowserLocator(self.page, _rf_browser_nest(self.spec,
                                                             {"by": "xpath", "value": xpath}),
                                 self.frames, kind, label, scope)

    # @help browser.Table.rows_changed(*, key, columns=None) -> descriptor
    # Feeds source of keyed additions/changes/missing rows (not screenshots).
    def rows_changed(self, key, columns=None, poll=None):
        return self._rf_cond("rows_changed", poll, key=_rf_browser_str(key, "key"),
                             columns=None if columns is None else list(columns))

    # @help browser.Table.upsert(records, *, key, insert=False) -> Receipt
    # Write editable cells (input/select/textarea/contenteditable/checkbox) of rows by key. Each
    # key must match one row (by cell text) and each written cell hold exactly one control;
    # every write is read back. Duplicate keys raise before any I/O. Missing keys are reported
    # (value.missing, items[].reason) unless insert=True, which writes a missing key into the
    # table's trailing empty editable row (no text, empty key control) and reads every cell
    # back; it never clicks "add" buttons and refuses tables whose existing keys are editable.
    # Failures raise after a receipt (browser.last()) whose value lists the completed prefix
    # (items, changed, inserted...), failed {key, column, written, error} and remaining keys;
    # effect is partial when anything was written.
    async def upsert(self, records, key, insert=False):
        return await _rf_browser_upsert(self, records, key, insert)


def _rf_browser_as_locator(page, value):
    if isinstance(value, _RfBrowserLocator):
        return value
    if isinstance(value, str):
        return page.button(value)
    raise TypeError("expected a locator (or a button name)")


def _rf_browser_rebase(value, old_xpath, new_xpath):
    """Copy of a descriptor/locator with the scope row XPath replaced by a keyed one."""
    if isinstance(value, dict):
        out = {}
        for k, item in value.items():
            out[k] = _rf_browser_rebase(item, old_xpath, new_xpath)
        if out.get("by") == "xpath" and out.get("value") == old_xpath:
            out["value"] = new_xpath
        return out
    if isinstance(value, list):
        return [_rf_browser_rebase(item, old_xpath, new_xpath) for item in value]
    return value


async def _rf_browser_click_each(target, key, until, when, timeout, all_pages, next):
    scope = target._rf_scope
    if scope is None or target.kind == "row":
        raise TypeError("click_each() needs a locator inside a table.where(...) scope")
    page = target.page
    table = _RfBrowserTable(page, scope["table"], target.frames, "table")
    filters = scope["filters"]
    old_xpath = scope["row_xpath"]
    results = []
    done = {}
    seen_keys = {}
    while True:
        header, rows, data = await table._rf_extract()
        if data.get("total_rows", 0) > len(rows) + 1:
            _rf_browser_fail(page, "click_each", "RuntimeError", "click_each: the table read was truncated",
                             "partial" if results else "not_dispatched")
        if all_pages and next is not None:
            previous = len(seen_keys)
            for row in rows:
                seen_keys[row.get(key)] = True
            if previous > 0 and len(seen_keys) == previous:
                _rf_browser_fail(page, "click_each", "RuntimeError", "click_each: the pager did not advance",
                                 "partial" if results else "not_dispatched")
        if len(rows) > 0 and key not in header:
            raise LookupError("click_each: no column " + repr(key))
        keys = []
        for row in rows:
            matches = True
            for column, value in filters.items():
                cell = row.get(column)
                if cell is None or " ".join(str(cell).split()) != " ".join(str(value).split()):
                    matches = False
            if not matches:
                continue
            value = row.get(key)
            if value in keys:
                raise LookupError("click_each: duplicate key " + repr(value)
                                  + " in the scope; keys must identify rows")
            if value not in done:
                keys.append(value)
        for value in keys:
            done[value] = True
            keyed = dict(filters)
            keyed[key] = value
            member_xpath = _rf_browser_rows_xpath(keyed)
            bound_xpath = _rf_browser_rows_xpath({key: value})
            probe = await page._rf_run([
                {"action": "count",
                 "locator": _rf_browser_nest(table.wire(), {"by": "xpath", "value": bound_xpath})},
                {"action": "count",
                 "locator": _rf_browser_nest(table.wire(), {"by": "xpath", "value": member_xpath})},
            ], "click_each.check")
            item = {key: value, "case": None, "effect": None, "id": None, "error": None}
            if probe.data(0).get("count") == 0:
                item["case"] = "missing"
                item["effect"] = "not_dispatched"
                results.append(item)
                continue
            if probe.data(1).get("count") == 0:
                item["case"] = "skipped"
                item["effect"] = "skipped"
                results.append(item)
                continue
            action = _RfBrowserLocator(page, _rf_browser_rebase(target.spec, old_xpath,
                                                                bound_xpath),
                                       target.frames, target.kind, target.description)
            bound_until = None if until is None else _rf_browser_rebase(until, old_xpath,
                                                                         bound_xpath)
            bound_when = None if when is None else _rf_browser_rebase(when, old_xpath,
                                                                       bound_xpath)
            # Only a receipt this row's click recorded describes it, never an earlier row's.
            since = _RF_BROWSER_STATE["seq"]
            try:
                receipt = await action.click(when=bound_when, until=bound_until, timeout=timeout)
                item["case"] = receipt.case if receipt.case is not None else (
                    "skipped" if receipt.effect == "skipped" else "delivered")
                item["effect"] = receipt.effect
                item["id"] = receipt.id
            except TimeoutError as error:
                failed = _rf_browser_since(since)
                item["case"] = "timeout"
                item["effect"] = failed.effect if failed is not None else "effect_unknown"
                item["id"] = failed.id if failed is not None else None
                item["error"] = str(error)
            except LookupError as error:
                failed = _rf_browser_since(since)
                item["case"] = "missing"
                item["effect"] = failed.effect if failed is not None else "not_dispatched"
                item["id"] = failed.id if failed is not None else None
                item["error"] = str(error)
            except RuntimeError as error:
                failed = _rf_browser_since(since)
                item["case"] = "unknown"
                item["effect"] = failed.effect if failed is not None else "effect_unknown"
                item["id"] = failed.id if failed is not None else None
                item["error"] = str(error)
            results.append(item)
        if not all_pages or next is None:
            break
        pager = _rf_browser_as_locator(page, next)
        run = await page._rf_run(
            [{"action": "count", "locator": pager.wire()},
             _rf_browser_expect_step(pager.wire(), {"type": "to_be_enabled"}, 0, soft=True)],
            "click_each.next")
        if run.data(0).get("count") == 0 or not run.passed(1):
            break
        if not rows:
            _rf_browser_fail(page, "click_each", "RuntimeError", "click_each: empty page with an active pager",
                             "partial" if results else "not_dispatched", run=run)
        first = rows[0].get(key) if len(rows) > 0 else None
        until_page = None if first is None else table.row(**{key: first}).detached()
        await pager.click(until=until_page)
    return results


_RF_BROWSER_CONTROL_CSS = ("input:not([type=hidden]), select, textarea, [contenteditable=true], "
                           "[contenteditable='']")


def _rf_browser_upsert_records(records, key):
    """Validated record list; duplicate or empty keys raise before any I/O."""
    if isinstance(records, dict):
        records = [records]
    if not isinstance(records, (list, tuple)) or len(records) == 0:
        raise ValueError("upsert: records must be a dict or a non-empty list of dicts")
    seen = {}
    for record in records:
        if not isinstance(record, dict) or key not in record:
            raise ValueError("upsert: every record must be a dict with the key " + repr(key))
        value = record[key]
        if isinstance(value, bool) or not isinstance(value, (str, int, float)):
            raise TypeError("upsert: key values must be strings or numbers, not "
                            + type(value).__name__)
        norm = " ".join(str(value).split())
        if norm == "":
            raise ValueError("upsert: the key " + repr(key) + " must not be empty")
        if norm in seen:
            raise ValueError("upsert: duplicate key " + repr(value) + " in records; each key "
                             "may appear once")
        seen[norm] = True
        if len(record) > 30:
            raise ValueError("upsert: at most 29 columns besides the key per record")
        for column in record:
            if not isinstance(column, str) or column == "":
                raise TypeError("upsert: column names must be non-empty strings")
            if record[column] is None:
                raise TypeError("upsert: " + repr(column) + " of key " + repr(value)
                                + " is None; pass an explicit value")
    return list(records)


def _rf_browser_upsert_controls(row, columns):
    """[(column, cell, control)] locators of `columns` inside `row`."""
    out = []
    for column in columns:
        cell = row.cell(column)
        control = cell.locator({"by": "css", "value": _RF_BROWSER_CONTROL_CSS}, kind="field")
        out.append((column, cell, control))
    return out


def _rf_browser_upsert_probe(controls):
    steps = []
    for entry in controls:
        steps.append({"action": "count", "locator": entry[1].wire()})
        steps.append({"action": "count", "locator": entry[2].wire()})
    return steps


def _rf_browser_upsert_check(run, base, controls, what):
    """First structural problem of the probed cells as (kind, message), or None."""
    for offset, entry in enumerate(controls):
        column = entry[0]
        at = base + 2 * offset
        if not run.passed(at) or not run.passed(at + 1):
            failed = run.step(at) if not run.passed(at) else run.step(at + 1)
            return "RuntimeError", ("upsert: could not probe " + repr(column) + " of " + what
                                    + ": " + _rf_browser_step_message("upsert", failed))
        cells = int(run.data(at).get("count") or 0)
        found = int(run.data(at + 1).get("count") or 0)
        if cells == 0:
            return "LookupError", "upsert: no column " + repr(column) + " in " + what
        if cells != 1:
            return "LookupError", ("upsert: column " + repr(column) + " matches " + str(cells)
                                   + " cells in " + what + "; headers must be unique")
        if found == 0:
            return "NotImplementedError", ("upsert: cell " + repr(column) + " of " + what
                                           + " has no editable control; this table is not "
                                           "writable here")
        if found != 1:
            return "LookupError", ("upsert: cell " + repr(column) + " of " + what + " has "
                                   + str(found) + " editable controls; upsert writes exactly "
                                   "one control per cell (address it directly with set())")
    return None


def _rf_browser_upsert_fail(page, progress, kind, message, inner=None, error=None):
    """Record the upsert receipt (completed prefix + the failed item), then raise."""
    wrote = False
    for item in progress["items"]:
        if item.get("written"):
            wrote = True
    effect = "partial" if wrote else "not_dispatched"
    if inner is not None:
        if inner.effect == "effect_unknown":
            # The failed write may have landed: unknown, also after a written prefix (which
            # value.items still lists).
            effect = "effect_unknown"
        elif not wrote and inner.effect in ("delivered", "partial"):
            effect = inner.effect
    value = _rf_browser_copy(progress)
    value.pop("_started", None)
    order = value.pop("_order", None) or []
    failed = _rf_browser_copy(progress["items"][-1]) if progress["items"] else {}
    failed["error"] = message
    value["failed"] = failed
    value["remaining"] = order[len(progress["items"]):]
    receipt = _rf_browser_receipt(page, "upsert", effect, case="failed", value=value,
                                  started=progress["_started"], error=message,
                                  extra=None if inner is None else {"failed_receipt": inner.id})
    if error is not None and kind not in _RF_BROWSER_RAISED:
        raise error
    _rf_browser_raise(kind, message + " [receipt " + receipt.id + ", effect=" + effect
                      + "; await browser.last()]")


def _rf_browser_upsert_readback(receipt):
    value = receipt.value
    if isinstance(value, _RfRecord):
        if value.get("value") is not None:
            return value.get("value")
        if value.get("state") is not None:
            return value.get("state").get("checked")
        return value.to_dict()
    return value


async def _rf_browser_upsert_write(page, progress, item, controls, record, what):
    """set() each column with readback; a failure or a mismatch raises after a receipt."""
    for column, cell, control in controls:
        value = record[column]
        since = _RF_BROWSER_STATE["seq"]
        try:
            receipt = await _rf_browser_set(control, value, None, None, None)
        except Exception as error:
            item["case"] = "failed"
            item["column"] = column
            _rf_browser_upsert_fail(page, progress, type(error).__name__,
                                    "upsert: writing " + repr(column) + " of " + what
                                    + " failed: " + str(error),
                                    _rf_browser_since(since), error)
        expected = value if isinstance(value, bool) else str(value)
        if receipt.effect == "unchanged":
            continue
        item["written"].append(column)
        if receipt.effect != "confirmed" or receipt.value != expected:
            item["case"] = "failed"
            item["column"] = column
            _rf_browser_upsert_fail(page, progress, "RuntimeError",
                                    "upsert: " + repr(column) + " of " + what + " reads back "
                                    + repr(_rf_browser_upsert_readback(receipt))
                                    + " after writing " + repr(value), receipt)


async def _rf_browser_upsert_insert(table, progress, item, record, key):
    """Write a missing key into the table's trailing empty editable row, verified by readback.

    Returns False (item["reason"] says why) when there is no such row; raises when inserting
    would be unsafe or a write or its readback fails."""
    page = table.page
    columns = [key] + [column for column in record if column != key]
    last = "(.//tr[td])[last()]"
    trailing = _RfBrowserLocator(page, _rf_browser_nest(table.spec, {"by": "xpath",
                                                                      "value": last}),
                                 table.frames, "row", "trailing row")
    probe_controls = _rf_browser_upsert_controls(trailing, columns)
    others_key = {"by": "xpath",
                  "value": "(.//tr[td])[position() < last()]/" + _rf_browser_cell_step(key),
                  "locator": {"by": "css", "value": _RF_BROWSER_CONTROL_CSS}}
    steps = [{"action": "count",
              "locator": _rf_browser_nest(table.wire(), {"by": "xpath", "value": ".//tr[td]"})},
             {"action": "count", "locator": _rf_browser_nest(table.wire(), others_key)},
             {"action": "count", "locator": _rf_browser_nest(
                 table.wire(), {"by": "xpath", "value": last + "[normalize-space(.)='']"})}]
    steps = steps + _rf_browser_upsert_probe(probe_controls)
    steps.append({"action": "input_value", "locator": probe_controls[0][2].wire()})
    run = await page._rf_run(steps, "upsert.insert", continue_on_error=True)
    for index in (0, 1, 2):
        if not run.passed(index):
            item["case"] = "failed"
            _rf_browser_upsert_fail(page, progress, "RuntimeError",
                                    "upsert: could not probe the trailing row: "
                                    + _rf_browser_step_message("upsert", run.step(index)))
    total = int(run.data(0).get("count") or 0)
    if total == 0:
        item["reason"] = "the table has no rows to insert into"
        return False
    if int(run.data(1).get("count") or 0) > 0:
        item["case"] = "failed"
        _rf_browser_upsert_fail(page, progress, "NotImplementedError",
                                "upsert(insert=True): the key column " + repr(key)
                                + " holds editable controls in existing rows, so keys cannot "
                                "be matched by text; insertion refused to avoid duplicates")
    if int(run.data(2).get("count") or 0) != 1:
        item["reason"] = "no empty trailing row (the last row has text)"
        return False
    if (run.passed(3) and int(run.data(3).get("count") or 0) == 1 and run.passed(4)
            and int(run.data(4).get("count") or 0) == 0):
        item["reason"] = "the trailing row has no editable " + repr(key) + " control"
        return False
    what = "the trailing row (row " + str(total) + ")"
    problem = _rf_browser_upsert_check(run, 3, probe_controls, what)
    if problem is not None:
        item["case"] = "failed"
        _rf_browser_upsert_fail(page, progress, problem[0], problem[1])
    key_at = 3 + 2 * len(probe_controls)
    if not run.passed(key_at) or (run.data(key_at).get("value") or "") != "":
        item["reason"] = "no empty trailing row (its " + repr(key) + " control is not empty)"
        return False
    # Address the row by position: a grid may append a new empty row once this one is typed in.
    fixed = "(.//tr[td])[" + str(total) + "]"
    row = _RfBrowserLocator(page, _rf_browser_nest(table.spec, {"by": "xpath", "value": fixed}),
                            table.frames, "row", "row " + str(total))
    controls = _rf_browser_upsert_controls(row, columns)
    item["row"] = total
    await _rf_browser_upsert_write(page, progress, item, controls, record, what)
    readback = []
    for column, cell, control in controls:
        action = "element_state" if isinstance(record[column], bool) else "input_value"
        readback.append({"action": action, "locator": control.wire()})
    check = await page._rf_run(readback, "upsert.verify", continue_on_error=True)
    for offset, entry in enumerate(controls):
        column = entry[0]
        expected = record[column]
        observed = None
        if check.passed(offset):
            data = check.data(offset)
            if isinstance(expected, bool):
                observed = (data.get("state") or {}).get("checked") == "checked"
            else:
                observed = data.get("value")
        if observed != (expected if isinstance(expected, bool) else str(expected)):
            item["case"] = "failed"
            item["column"] = column
            _rf_browser_upsert_fail(page, progress, "RuntimeError",
                                    "upsert: inserted " + repr(column) + " of " + what
                                    + " reads back " + repr(observed) + ", expected "
                                    + repr(expected))
    item["case"] = "inserted"
    return True


async def _rf_browser_upsert(table, records, key, insert=False):
    started = _rf_browser_now()
    page = table.page
    key = _rf_browser_str(key, "key")
    if not isinstance(insert, bool):
        raise TypeError("upsert: insert must be True or False")
    records = _rf_browser_upsert_records(records, key)
    progress = {"changed": [], "unchanged": [], "missing": [], "inserted": [], "items": [],
                "_started": started, "_order": [record[key] for record in records]}
    for record in records:
        value = record[key]
        what = "row " + repr(key) + "=" + repr(value)
        item = {key: value, "case": None, "written": []}
        progress["items"].append(item)
        row = table.row(**{key: value})
        controls = _rf_browser_upsert_controls(row, [c for c in record if c != key])
        steps = [{"action": "count", "locator": row.wire()}] + _rf_browser_upsert_probe(controls)
        run = await page._rf_run(steps, "upsert.probe", continue_on_error=True)
        if not run.passed(0):
            item["case"] = "failed"
            _rf_browser_upsert_fail(page, progress, "RuntimeError",
                                    "upsert: could not look up " + what + ": "
                                    + _rf_browser_step_message("upsert", run.step(0)))
        matches = int(run.data(0).get("count") or 0)
        if matches == 0:
            inserted = False
            if insert:
                inserted = await _rf_browser_upsert_insert(table, progress, item, record, key)
            if inserted:
                progress["inserted"].append(value)
                continue
            item["case"] = "missing"
            if item.get("reason") is None:
                item["reason"] = "no row with this key" + ("" if insert else " (insert=False)")
            progress["missing"].append(value)
            continue
        if matches != 1:
            item["case"] = "failed"
            _rf_browser_upsert_fail(page, progress, "LookupError",
                                    "upsert: " + what + " matches " + str(matches)
                                    + " rows; keys must identify one row")
        problem = _rf_browser_upsert_check(run, 1, controls, what)
        if problem is not None:
            item["case"] = "failed"
            _rf_browser_upsert_fail(page, progress, problem[0], problem[1])
        await _rf_browser_upsert_write(page, progress, item, controls, record, what)
        item["case"] = "changed" if item["written"] else "unchanged"
        progress[item["case"]].append(value)
    effect = "confirmed" if (progress["changed"] or progress["inserted"]) else "unchanged"
    if progress["missing"]:
        effect = "partial"
    value = _rf_browser_copy(progress)
    value.pop("_started", None)
    value.pop("_order", None)
    return _rf_browser_receipt(page, "upsert", effect, value=value, started=started)


# ---- forms: set / read / fill --------------------------------------------------------------

async def _rf_browser_set(locator, value, when, until, timeout):
    page = locator.page
    wire = locator.wire()
    started = _rf_browser_now()
    if when is not None:
        passed, _ = await _rf_browser_guard(page, when, "set", started)
        if not passed:
            return _rf_browser_receipt(page, "set", "skipped", case="skipped", started=started)
        when = None
    if isinstance(value, bool):
        state = await locator.state()
        if state.checked is None:
            raise TypeError("set(True/False) needs a checkbox, radio or switch; "
                            + str(locator.description) + " has no checked state")
        if (state.checked == "checked") == value:
            return _rf_browser_receipt(page, "set", "unchanged", value=value, started=started)
        action = {"action": "check" if value else "uncheck", "locator": wire}
        readback = {"action": "element_state", "locator": wire}
        receipt = await _rf_browser_act(page, "set", [action, readback], until=until,
                                        timeout=timeout,
                                        value_from=lambda run, index: run.data(index + 1))
        observed = None
        if receipt.value is not None and receipt.value.get("state") is not None:
            observed = receipt.value.get("state").get("checked") == "checked"
        if until is None and observed == value:
            return _rf_browser_receipt(page, "set", "confirmed", value=value, started=started,
                                       extra={"write": receipt.id})
        return receipt
    if value is None:
        raise TypeError("set(None) is ambiguous; use clear()")
    text = str(value)
    current = None
    try:
        current = await locator.value()
    except LookupError:
        raise
    except RuntimeError:
        current = None
    if current is not None and current == text:
        return _rf_browser_receipt(page, "set", "unchanged", value=text, started=started)
    if locator.kind == "combo":
        steps = [{"action": "select_option", "locator": wire, "value": text},
                 {"action": "input_value", "locator": wire}]
    else:
        steps = [{"action": "fill", "locator": wire, "text": text},
                 {"action": "input_value", "locator": wire}]
    before = _RF_BROWSER_STATE["last"]
    try:
        receipt = await _rf_browser_act(page, "set", steps, until=until, timeout=timeout,
                                        value_from=lambda run, index: run.data(index + 1))
    except RuntimeError:
        failed = _RF_BROWSER_STATE["last"]
        if (locator.kind == "combo" or failed is before or failed is None
                or failed.effect != "not_dispatched" or not failed.steps
                or failed.steps[0].get("field_kind") != "select"):
            raise
        steps = [{"action": "select_option", "locator": wire, "value": text},
                 {"action": "input_value", "locator": wire}]
        receipt = await _rf_browser_act(page, "set", steps, until=until, timeout=timeout,
                                        value_from=lambda run, index: run.data(index + 1))
    if until is None and receipt.value is not None and receipt.value.get("value") == text:
        return _rf_browser_receipt(page, "set", "confirmed", value=text, started=started,
                                   extra={"write": receipt.id})
    return receipt


def _rf_browser_slot(page, scope, name, target):
    if isinstance(target, _RfBrowserLocator):
        if target.page.tab_id != page.tab_id or target.page.session != page.session:
            raise ValueError("read()/fill() targets must belong to the same page")
        return target
    if isinstance(target, str):
        return (scope if scope is not None else page).field(target)
    raise TypeError(str(name) + ": expected a locator or a field label string")


async def _rf_browser_read(page, scope, slots):
    if len(slots) == 0:
        raise ValueError("read() needs at least one name=locator slot")
    if len(slots) > 64:
        raise ValueError("read() takes at most 64 slots per call")
    names = []
    kinds = []
    steps = []
    for name, target in slots.items():
        locator = _rf_browser_slot(page, scope, name, target)
        wire = locator.wire()
        if locator.kind == "checkbox":
            steps.append({"action": "element_state", "locator": wire})
            kinds.append("checked")
        elif locator.kind in ("field", "combo"):
            steps.append({"action": "input_value", "locator": wire})
            kinds.append("value")
        else:
            steps.append({"action": "get_text", "locator": wire})
            kinds.append("text")
        names.append(name)
    run = await page._rf_run(steps, "read", continue_on_error=True)
    out = {}
    retry = []
    errors = []
    for index, name in enumerate(names):
        step = run.step(index)
        if step.get("ok") is not True:
            message = _rf_browser_step_message(name, step)
            if kinds[index] == "value" and _rf_browser_error_kind(message) not in (
                    "LookupError", "TimeoutError"):
                retry.append(index)
            else:
                errors.append(message)
            continue
        data = run.data(index)
        if kinds[index] == "checked":
            state = (data.get("state") or {}).get("checked")
            out[name] = None if state is None else state == "checked"
        elif kinds[index] == "value":
            out[name] = data.get("value")
        else:
            out[name] = data.get("text")
    if retry:
        again = await page._rf_run([{"action": "get_text", "locator": steps[i]["locator"]}
                                    for i in retry], "read", continue_on_error=True)
        for position, index in enumerate(retry):
            step = again.step(position)
            if step.get("ok") is True:
                out[names[index]] = again.data(position).get("text")
            else:
                errors.append(_rf_browser_step_message(names[index], step))
    if errors:
        raise LookupError("read: " + "; ".join(errors))
    return {name: out.get(name) for name in names}


def _rf_browser_fill_step(locator, value):
    wire = locator.wire()
    if isinstance(value, bool):
        return {"action": "check" if value else "uncheck", "locator": wire}, (
            "check" if value else "uncheck")
    if value is None:
        return {"action": "clear", "locator": wire}, "clear"
    if isinstance(value, (list, tuple, dict)):
        raise TypeError("fill() values are strings, numbers, booleans or None")
    if locator.kind == "combo":
        return {"action": "select_option", "locator": wire, "value": str(value)}, "select"
    return {"action": "fill", "locator": wire, "text": str(value)}, "fill"


async def _rf_browser_fill(page, scope, mapping, timeout):
    if not isinstance(mapping, dict) or len(mapping) == 0:
        raise TypeError("fill() takes a non-empty dict {label_or_locator: value}")
    started = _rf_browser_now()
    items = []
    for key, value in mapping.items():
        locator = _rf_browser_slot(page, scope, key, key)
        name = key if isinstance(key, str) else (locator.description or "field")
        items.append((name, locator, value))
    outcomes = []
    position = 0
    while position < len(items):
        batch = []
        steps = []
        for index in range(position, min(len(items), position + 64)):
            name, locator, value = items[index]
            step, how = _rf_browser_fill_step(locator, value)
            batch.append((index, name, locator, value, how))
            steps.append(step)
        run = await page._rf_run(steps, "fill", started=started,
                                 after="partial" if position > 0 else None)
        advanced = position
        retried = False
        for offset, entry in enumerate(batch):
            index, name, locator, value, how = entry
            step = run.step(offset)
            if step.get("ok") is True:
                outcomes.append({"field": name, "action": how, "ok": True,
                                 "verified": step.get("verified")})
                advanced = index + 1
                continue
            message = _rf_browser_step_message("fill " + repr(name), step)
            if how == "fill" and "select_option" in message:
                select = {"action": "select_option", "locator": locator.wire(),
                          "value": str(value)}
                again = await page._rf_run([select], "fill", started=started,
                                           after="partial" if index > 0 else None)
                if again.passed(0):
                    outcomes.append({"field": name, "action": "select", "ok": True,
                                     "verified": again.step(0).get("verified")})
                    advanced = index + 1
                    retried = True
                    break
                message = _rf_browser_step_message("fill " + repr(name), again.step(0))
            outcomes.append({"field": name, "action": how, "ok": False, "error": message})
            receipt = _rf_browser_receipt(page, "fill", "partial" if index > 0 else "not_dispatched",
                                          value=outcomes, run=run, started=started,
                                          error=message)
            _rf_browser_raise(_rf_browser_error_kind(message),
                              message + " [receipt " + receipt.id + ", effect=" + receipt.effect
                              + "; await browser.last()]")
        if advanced == position and not retried:
            raise RuntimeError("fill: no progress at field " + repr(items[position][0]))
        position = advanced
    effect = "confirmed"
    for outcome in outcomes:
        if outcome.get("action") == "fill" and outcome.get("verified") is not True:
            effect = "delivered"
    return _rf_browser_receipt(page, "fill", effect, value=outcomes, started=started)


# ---- captures --------------------------------------------------------------------------------

def _rf_browser_viewport_probe():
    return {"action": "eval",
            "expression": "({width: window.innerWidth, height: window.innerHeight})"}


def _rf_browser_shot_step(action, locator, full_page, clip, type, quality, scale, mask,
                          mask_color, animations, caret, omit_background, style):
    step = _rf_browser_clean(action=action, locator=locator,
                             full_page=True if full_page else None,
                             clip=None if clip is None else _rf_plain(clip), type=type,
                             quality=quality, scale=scale, mask_color=mask_color,
                             animations=animations, caret=caret,
                             omit_background=omit_background, style=style)
    if mask is not None:
        step["mask"] = [_rf_browser_wire_locator(item) for item in mask]
    return step


def _rf_browser_step_image_count(data):
    count = 0
    node = data.get("artifact") if isinstance(data.get("artifact"), dict) else None
    if isinstance(data.get("mime"), str) and str(data.get("mime")).startswith("image/"):
        count = 1
    elif node is not None and str(node.get("mime") or "").startswith("image/"):
        count = 1
    for image in data.get("images") or []:
        if isinstance(image, dict) and str(image.get("mime") or "").startswith("image/"):
            count = count + 1
    return count


def _rf_browser_captures(target, run, index, label):
    """Capture objects for the images step `index` attached to the result."""
    offset = 0
    for step in run.steps:
        position = step.get("step_index")
        if position is None or position >= index:
            break
        offset = offset + _rf_browser_step_image_count(step.get("data") or {})
    data = run.data(index)
    count = _rf_browser_step_image_count(data)
    artifact = data.get("artifact") if isinstance(data.get("artifact"), dict) else data
    out = []
    for image in run.images[offset:offset + count]:
        out.append(_RfBrowserCapture(target, image["mime"], image["data"],
                                     artifact.get("width"), artifact.get("height"),
                                     _rf_browser_copy(artifact), None))
    return out


async def _rf_browser_capture(page, op, steps, shot_index, probe_index, element=False):
    started = _rf_browser_now()
    run = await page._rf_run(steps, op, started=started, capture=True)
    _rf_browser_action_failure(page, run, op, list(range(len(steps))), started)
    captures = _rf_browser_captures(page, run, shot_index, op)
    if len(captures) == 0:
        _rf_browser_fail(page, op, "RuntimeError",
                         op + ": the capture produced no image in the result", "delivered",
                         run=run, started=started)
    capture = captures[0]
    if probe_index is not None:
        probe = run.data(probe_index)
        if element:
            box = probe.get("bounding_box")
            if isinstance(box, dict):
                capture._rf_region = {"x": box.get("x"), "y": box.get("y"),
                                      "width": box.get("width"), "height": box.get("height")}
        else:
            size = probe.get("value")
            if isinstance(size, dict) and size.get("width"):
                capture._rf_region = {"x": 0, "y": 0, "width": size.get("width"),
                                      "height": size.get("height")}
    _rf_browser_receipt(page, op, "delivered", value={"mime": capture.mime,
                                                      "width": capture.width,
                                                      "height": capture.height,
                                                      "path": capture.path},
                        run=run, started=started)
    return capture


# @help browser.Capture
# A captured image: mime, width, height, path/artifact_id (runtime artifact store, expires),
# data (base64). await shot.show() displays it; shot.save(path) writes the bytes.
# shot.point(x, y) maps image pixels to the page for .click()/.hover() (viewport and element
# captures only). Vision helpers (when the desktop namespace is present): await shot.ask(q,
# schema=None, model=None), await shot.locate(description) -> Point | None, await shot.ocr().
class _RfBrowserCapture:
    def __init__(self, page, mime, data, width, height, artifact, region):
        self.mime = mime
        self.width = width
        self.height = height
        self.path = (artifact or {}).get("path")
        self.artifact_id = (artifact or {}).get("id")
        self.data = data
        self._rf_page = page
        self._rf_region = region

    # @help browser.Capture.show() -> None
    async def show(self):
        return await _rf_show(self.mime, self.data)

    # @help browser.Capture.bytes() -> bytes
    def bytes(self):
        return _rf_browser_base64.b64decode(self.data)

    # @help browser.Capture.save(path) -> str
    # Write the image to a file (e.g. under ARTIFACTS_DIR); returns the path.
    def save(self, path):
        handle = open(path, "wb")
        try:
            handle.write(_rf_browser_base64.b64decode(self.data))
        finally:
            handle.close()
        return path

    # @help browser.Capture.point(x, y) -> Point
    # Image pixel (x, y) of this capture as a page point: await shot.point(120, 40).click().
    def point(self, x, y):
        region = self._rf_region
        if region is None or not self.width or not self.height:
            raise NotImplementedError("point(): this capture has no page geometry (use a "
                                      "viewport or element capture)")
        if x < 0 or y < 0 or x >= self.width or y >= self.height:
            raise ValueError("point(): (" + str(x) + ", " + str(y) + ") is outside the "
                             + str(self.width) + "x" + str(self.height) + " image")
        page_x = region["x"] + (x + 0.5) * region["width"] / self.width
        page_y = region["y"] + (y + 0.5) * region["height"] / self.height
        return _RfBrowserPoint(self._rf_page, page_x, page_y)

    def _rf_image(self):
        return {"m_type": self.mime, "m_content": self.data}

    async def _rf_vision(self, op, args):
        if not _rf_active("desktop"):
            raise NotImplementedError("Capture." + op[7:] + "() needs the desktop namespace "
                                      "(vision helpers); it is not available in this run")
        return await _refact_desktop(op=op, args=_rf_plain(args))

    # @help browser.Capture.ask(question, *, schema=None, model=None) -> value
    # Ask a vision model about this exact image (one helper call; no tools, no UI actions).
    async def ask(self, question, schema=None, model=None):
        return _rf_record(await self._rf_vision("vision_ask", {
            "image": self._rf_image(), "question": _rf_browser_str(question, "question"),
            "schema": schema, "model": model}))

    # @help browser.Capture.locate(description, *, model=None) -> Point | None
    # Find something in the image; returns a page Point (or None when not visible).
    async def locate(self, description, model=None):
        found = await self._rf_vision("vision_locate", {
            "image": self._rf_image(), "description": _rf_browser_str(description, "description"),
            "model": model})
        if found is None:
            return None
        if self._rf_region is None:
            return _rf_record(found)
        return self.point(found["x"], found["y"])

    # @help browser.Capture.ocr(*, model=None) -> record
    # {text, lines: [{text, x, y, w, h}]} in image pixels.
    async def ocr(self, model=None):
        return _rf_record(await self._rf_vision("vision_ocr", {"image": self._rf_image(),
                                                               "model": model}))


# @help browser.Point
# A page point from Capture.point/locate: x, y in viewport CSS pixels. await pt.click(),
# pt.hover(); clicks are raw pointer input at that position.
class _RfBrowserPoint:
    def __init__(self, page, x, y):
        self.x = x
        self.y = y
        self._rf_page = page

    # @help browser.Point.click(*, button=None, count=None, until=None, timeout=None) -> Receipt
    async def click(self, button=None, count=None, until=None, timeout=None):
        step = _rf_browser_clean(action="mouse_click_xy", x=self.x, y=self.y, button=button,
                                 click_count=count)
        return await _rf_browser_act(self._rf_page, "point.click", [step], until=until,
                                     timeout=timeout)

    # @help browser.Point.hover() -> Receipt
    async def hover(self):
        return await self._rf_page._rf_do("point.hover", {"action": "mouse_move", "x": self.x,
                                                          "y": self.y})


# ---- iframes -------------------------------------------------------------------------------

# @help browser.frames
# page.frame("iframe[name=shipping]") (or a locator for the <iframe>) scopes builders to that
# frame; nest frames for frames inside frames. Locators keep the owner chain (outermost first):
#   frame = page.frame("iframe[name=shipping]")
#   await frame.field("Postcode").set("2000")
#   await frame.button("Calculate").click(until=frame.text("Estimate ready").appears())
# Frame-scoped conditions use native waits; feeds DOM observers do not accept frames.
class _RfBrowserFrameScope(_RfBrowserScope):
    def __init__(self, page, frames):
        self.page = page
        self.frames = list(frames)

    def _rf_make(self, child, kind, label):
        return _RfBrowserLocator(self.page, child, self.frames, kind, "frame > " + label)

    # @help browser.FrameScope.read(**slots) -> dict
    async def read(self, **slots):
        return await _rf_browser_read(self.page, self, slots)

    # @help browser.FrameScope.fill(mapping, *, timeout=None) -> Receipt
    async def fill(self, mapping, timeout=None):
        return await _rf_browser_fill(self.page, self, mapping, timeout)
