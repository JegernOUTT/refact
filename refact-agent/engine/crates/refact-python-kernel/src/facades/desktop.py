# Refact `desktop` facade: Computer Use for the chat whose user started it.
#
# Locators, conditions and feed descriptors are local data and do no I/O. Every awaited method
# sends one `_refact_desktop(op=..., args=...)` request; the engine resolves the locator at that
# moment and performs the whole operation (lookup, `when` guard, input, `until` wait). Results are
# plain values, receipt records, frames or snapshots. Engine errors carry a builtin class prefix
# and are re-raised as that builtin.

# @help desktop
# Computer Use for this chat, started by the user (no attach, grant or per-window step).
# Build locators locally, await operations, branch in Python:
#   w = desktop.window("Studio"); await w.button("Apply").click(until=w.text("Saved").appears())
# Addresses: window(app, title=, ...), active(), app(name), screen(), display(i), point(x, y).
# Queries: find/button/field/text/tab/combo/checkbox/radio/group/dialog/table/row/where/cell/...
# Reads return data; actions return receipts (.effect, .case, .id); conditions are dicts.
# Errors: LookupError, TimeoutError, ValueError, NotImplementedError, PermissionError, RuntimeError.
# Topics: desktop.locator, desktop.conditions, desktop.receipts, desktop.table, desktop.frame,
#   desktop.snapshot, desktop.mouse, desktop.keyboard, desktop.clipboard, desktop.errors.

# @help desktop.errors
# LookupError: target missing, ambiguous or stale (message lists candidates). TimeoutError: the
# requested observation did not hold by the deadline (an action may still have taken effect).
# ValueError: bad arguments. NotImplementedError: the driver cannot do it on this platform.
# PermissionError: Computer Use is off for this chat or the OS refused. RuntimeError: driver
# failure. After an action error, `await desktop.last()` holds its receipt.

# @help desktop.receipts
# Actions return a record: id, op, effect ('delivered' input sent, 'confirmed' until= observed,
# 'unchanged' already in the desired state, 'skipped' when= was false), case (None, 'matched',
# an until= name, 'skipped'), route, delivery, elapsed_ms, value, steps, evidence, warning.
# Failed actions record effect 'not_dispatched', 'effect_unknown' or 'partial' before raising.
# Records read like dicts (r["value"], r.get(), r.keys(), r.items()); r.to_dict() copies one into
# a plain dict, which the dict constructor cannot do for a record.

_RF_DESKTOP_ERRORS = [
    ("LookupError", LookupError),
    ("TimeoutError", TimeoutError),
    ("ValueError", ValueError),
    ("NotImplementedError", NotImplementedError),
    ("PermissionError", PermissionError),
    ("TypeError", TypeError),
    ("RuntimeError", RuntimeError),
]

_RF_DESKTOP_DELIVERY = ["auto", "background", "foreground"]
_RF_DESKTOP_RESERVED_CASES = ["skipped", "missing", "timeout", "unknown", "matched"]


def _rf_desktop_error(exc):
    text = str(exc)
    best = None
    for item in _RF_DESKTOP_ERRORS:
        marker = item[0] + ": "
        pos = text.find(marker)
        while pos >= 0:
            if pos == 0 or text[pos - 1] in " :([":
                if best is None or pos < best[0]:
                    best = (pos, item[1], text[pos + len(marker):])
                break
            pos = text.find(marker, pos + 1)
    if best is None:
        return None
    return best[1](best[2])


async def _rf_desktop_call(op, args=None):
    try:
        return await _refact_desktop(op=op, args=_rf_plain(args or {}))
    except Exception as exc:
        mapped = _rf_desktop_error(exc)
        if mapped is None:
            raise
        raise mapped


def _rf_desktop_wrap(data):
    if isinstance(data, dict):
        return _rf_record(data)
    return data


def _rf_desktop_cond(value):
    if isinstance(value, _RfDesktopLocator):
        return value.visible()
    if isinstance(value, dict) and "kind" in value:
        return value
    if isinstance(value, _RfRecord) and "kind" in value:
        return _rf_plain(value)
    raise TypeError(
        "expected a condition such as q.visible() or q.equals(x), got " + type(value).__name__
        + "; combine conditions with desktop.any_of/all_of/not_, not Python and/or"
    )


def _rf_desktop_until(until):
    if until is None:
        return None
    if isinstance(until, _RfDesktopLocator):
        return until.visible()
    if isinstance(until, dict) and "kind" in until and "domain" in until:
        return until
    if isinstance(until, dict):
        cases = {}
        for name in until:
            if not isinstance(name, str) or not name:
                raise ValueError("until= case names must be non-empty strings")
            if name in _RF_DESKTOP_RESERVED_CASES:
                raise ValueError("until= case name '" + name + "' is reserved")
            cases[name] = _rf_desktop_cond(until[name])
        if not cases:
            raise ValueError("until= needs at least one case")
        return cases
    raise TypeError("until= expects a condition or a dict of named conditions")


def _rf_desktop_opts(args, when=None, until=None, timeout=None, delivery=None):
    if when is not None:
        args["when"] = _rf_desktop_cond(when)
    normalized = _rf_desktop_until(until)
    if normalized is not None:
        args["until"] = normalized
    if timeout is not None:
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or timeout < 0:
            raise ValueError("timeout must be a non-negative number of seconds")
        args["timeout"] = timeout
    if delivery is not None:
        if delivery not in _RF_DESKTOP_DELIVERY:
            raise ValueError("delivery must be 'auto', 'background' or 'foreground'")
        args["delivery"] = delivery
    return args


def _rf_desktop_step(kind, role, name, id, contains, regex, value):
    step = {"kind": kind}
    if role is not None:
        step["role"] = str(role)
    if name is not None:
        step["name"] = str(name)
    if id is not None:
        step["id"] = str(id)
    if contains is not None:
        step["contains"] = str(contains)
    if regex is not None:
        step["regex"] = str(regex)
    if value is not None:
        step["value"] = value
    return step


def _rf_desktop_describe(step):
    kind = step.get("kind")
    role = step.get("role")
    head = role if kind == "find" and role else kind
    parts = []
    for key in ["name", "id", "contains", "regex", "value", "column"]:
        if key in step:
            parts.append(key + "=" + repr(step[key]))
    for key in ["key", "fields"]:
        if key in step:
            for col in step[key]:
                parts.append(str(col) + "=" + repr(step[key][col]))
    text = str(head) + "(" + ", ".join(parts) + ")"
    if "nth" in step:
        text = text + ".nth(" + str(step["nth"]) + ")"
    return text


def _rf_desktop_scope_label(scope):
    kind = scope.get("kind")
    if kind == "window":
        parts = []
        for key in ["app", "title", "contains", "regex", "id", "pid", "index"]:
            if scope.get(key) is not None:
                parts.append(key + "=" + repr(scope[key]))
        return "window(" + ", ".join(parts) + ")"
    if kind == "pinned":
        return "pinned(" + repr(scope.get("app") or "") + ", id=" + str(scope.get("id")) + ")"
    if kind == "app":
        return "app(" + repr(scope.get("name")) + ")"
    if kind == "display":
        return "display(" + str(scope.get("index", 0)) + ")"
    if kind == "windows":
        return "windows(" + repr(scope.get("app")) + ")"
    return str(kind) + "()"


# @help desktop.locator
# A locator is an immutable recipe; building it does no I/O and it resolves again at every await
# (pass it around, keep it for the next run). Chain: w.group("Advanced").checkbox("Notes").
# Names match the accessible label exactly (whitespace and ... vs … normalized); use contains=,
# regex= or id= (automation id) otherwise. A single-target operation needs exactly one match:
# narrow the scope, or choose with .nth(i)/.first(); .optional() turns "missing" into None.
class _RfDesktopLocator:
    def __init__(self, scope, path=None, optional=False):
        self._scope = scope
        self._path = path or []
        self._optional = optional

    def _spec(self):
        spec = {"scope": self._scope, "path": self._path}
        if self._optional:
            spec["optional"] = True
        return spec

    def __repr__(self):
        text = "desktop." + _rf_desktop_scope_label(self._scope)
        for step in self._path:
            text = text + "." + _rf_desktop_describe(step)
        if self._optional:
            text = text + ".optional()"
        return "<" + text + ">"

    def _step(self, step):
        return _RfDesktopLocator(self._scope, self._path + [step], self._optional)

    def _role(self, role, name, contains, regex, id, value):
        return self._step(_rf_desktop_step("find", role, name, id, contains, regex, value))

    # @help desktop.find(role=None, name=None, id=None, contains=None, regex=None, value=None) -> Locator
    # Descendant by native role (or a category: button, field, text, tab, combo, checkbox, radio,
    # group, table, row, cell, list, item, link, menu_item, image, slider, dialog), accessible name,
    # automation id, name substring (case-insensitive), name regex, or current value.
    def find(self, role=None, name=None, id=None, contains=None, regex=None, value=None):
        return self._role(role, name, contains, regex, id, value)

    # @help desktop.button(name=None, contains=None, regex=None, id=None) -> Locator
    # Push/toggle/menu buttons. Same signature: field (editable text), text (any visible text:
    # labels, values, static rows), tab, combo, checkbox, radio, group, table, list, item, link,
    # menu_item.
    def button(self, name=None, contains=None, regex=None, id=None):
        return self._role("button", name, contains, regex, id, None)

    # @help desktop.field(name=None, contains=None, regex=None, id=None) -> Locator
    # Editable text field by its accessible label.
    def field(self, name=None, contains=None, regex=None, id=None):
        return self._role("field", name, contains, regex, id, None)

    # @help desktop.text(name=None, contains=None, regex=None, id=None) -> Locator
    # Any element or static row whose label or value is this text (toasts, status, labels).
    def text(self, name=None, contains=None, regex=None, id=None):
        return self._role("text", name, contains, regex, id, None)

    # @help desktop.tab(name=None, contains=None, regex=None, id=None) -> Locator
    # Page tab; select() switches to it.
    def tab(self, name=None, contains=None, regex=None, id=None):
        return self._role("tab", name, contains, regex, id, None)

    # @help desktop.combo(name=None, contains=None, regex=None, id=None) -> Locator
    # Combo box or drop-down; set("PDF") or select("PDF") chooses an option.
    def combo(self, name=None, contains=None, regex=None, id=None):
        return self._role("combo", name, contains, regex, id, None)

    # @help desktop.checkbox(name=None, contains=None, regex=None, id=None) -> Locator
    # Checkbox, switch or toggle button; set(True/False), value() -> bool.
    def checkbox(self, name=None, contains=None, regex=None, id=None):
        return self._role("checkbox", name, contains, regex, id, None)

    # @help desktop.radio(name=None, contains=None, regex=None, id=None) -> Locator
    # Radio button; select() or set(True) chooses it.
    def radio(self, name=None, contains=None, regex=None, id=None):
        return self._role("radio", name, contains, regex, id, None)

    # @help desktop.group(name=None, contains=None, regex=None, id=None) -> Locator
    # Panel, pane, group box or section; chain queries after it to search inside.
    def group(self, name=None, contains=None, regex=None, id=None):
        return self._role("group", name, contains, regex, id, None)

    # @help desktop.table(name=None, contains=None, regex=None, id=None) -> Locator
    # Table, grid, tree or list view. Unnamed, it also finds a tree view that lists column
    # headers and cells without a table object.
    # table = w.table("Runs"). await table.rows(columns=["ID", "State"], key="ID", all_pages=False)
    # -> list of dicts (header names from column headers). row = table.row(ID="42");
    # row.cell("State").equals("Failed"); await row.button("Retry").click(when=...).
    # await table.page(size=50, cursor=None) -> .items, .next, .complete, .coverage.
    # await table.upsert(records, key="ID") updates keyed rows; new keys go into blank rows.
    # await table.append(records) and await table.write_matrix(rows, start="B2") write cells.
    # table.where(State="Failed").button("Retry").click_each(key="ID", until={...}) -> outcomes.
    def table(self, name=None, contains=None, regex=None, id=None):
        return self._role("table", name, contains, regex, id, None)

    # @help desktop.list(name=None, contains=None, regex=None, id=None) -> Locator
    # List box, list view or tree; item(name) addresses one entry.
    def list(self, name=None, contains=None, regex=None, id=None):
        return self._role("list", name, contains, regex, id, None)

    # @help desktop.item(name=None, contains=None, regex=None, id=None) -> Locator
    # List, tree, menu or table entry. click() on a row or cell that can only be activated
    # (double-click semantics) uses the real pointer.
    def item(self, name=None, contains=None, regex=None, id=None):
        return self._role("item", name, contains, regex, id, None)

    # @help desktop.link(name=None, contains=None, regex=None, id=None) -> Locator
    def link(self, name=None, contains=None, regex=None, id=None):
        return self._role("link", name, contains, regex, id, None)

    # @help desktop.menu_item(name=None, contains=None, regex=None, id=None) -> Locator
    # Menu entry of an open menu; menu("File", "Export...") walks a whole path.
    def menu_item(self, name=None, contains=None, regex=None, id=None):
        return self._role("menu_item", name, contains, regex, id, None)

    # @help desktop.dialog(name=None, title=None, contains=None) -> Locator
    # Dialog, sheet or alert inside this window, or another window of the same app whose title
    # matches (separate dialog windows on Linux/Windows). No name: the single open dialog.
    # desktop.dialog(...) looks in the active window and its app.
    def dialog(self, name=None, title=None, contains=None):
        step = {"kind": "dialog"}
        if name is not None or title is not None:
            step["name"] = str(title if name is None else name)
        if contains is not None:
            step["contains"] = str(contains)
        return self._step(step)

    # @help desktop.row(**key) -> Locator
    # Table row whose key columns equal the values: table.row(ID="42"). Header names come from the
    # table's column headers. Queries chained after it search inside that row.
    def row(self, **key):
        if not key:
            raise ValueError("row() needs at least one key column, e.g. row(ID='42')")
        return self._step({"kind": "row", "key": key})

    # @help desktop.where(**fields) -> Locator
    # Row scope of every row whose columns equal the values; used by click_each and counts.
    def where(self, **fields):
        if not fields:
            raise ValueError("where() needs at least one column filter")
        return self._step({"kind": "where", "fields": fields})

    # @help desktop.cell(column) -> Locator
    # The cell of the scoped row under this column header; value() reads its text.
    def cell(self, column):
        return self._step({"kind": "cell", "column": str(column)})

    # @help desktop.nth(index) -> Locator
    # Choose one of several matches deliberately (0-based, document order; -1 is the last).
    # On a window locator it chooses by front-to-back order. first() is nth(0).
    def nth(self, index):
        if isinstance(index, bool) or not isinstance(index, int):
            raise TypeError("nth() expects an integer")
        if not self._path:
            scope = dict(self._scope)
            scope["index"] = index
            return _RfDesktopLocator(scope, [], self._optional)
        last = dict(self._path[-1])
        last["nth"] = index
        return _RfDesktopLocator(self._scope, self._path[:-1] + [last], self._optional)

    def first(self):
        return self.nth(0)

    # @help desktop.optional() -> Locator
    # A missing match reads as None (value/inspect) and actions return case 'missing' instead of
    # raising LookupError. It never picks among duplicates.
    def optional(self):
        return _RfDesktopLocator(self._scope, self._path, True)

    # @help desktop.within(ancestor) -> Locator
    # This query searched inside `ancestor` (same window): w.button("OK").within(w.group("A")).
    def within(self, ancestor):
        if not isinstance(ancestor, _RfDesktopLocator):
            raise TypeError("within() expects a desktop locator")
        if ancestor._scope != self._scope:
            raise ValueError("within() needs both locators in the same window")
        return _RfDesktopLocator(ancestor._scope, ancestor._path + self._path, self._optional)

    # @help desktop.near(anchor, distance=None) -> Locator
    # Among the matches choose the one closest to `anchor` (same window), within `distance` px.
    def near(self, anchor, distance=None):
        if not isinstance(anchor, _RfDesktopLocator):
            raise TypeError("near() expects a desktop locator")
        if anchor._scope != self._scope:
            raise ValueError("near() needs both locators in the same window")
        if not self._path:
            raise ValueError("near() applies to an element query")
        last = dict(self._path[-1])
        near = {"path": anchor._path}
        if distance is not None:
            near["max"] = distance
        last["near"] = near
        return _RfDesktopLocator(self._scope, self._path[:-1] + [last], self._optional)

    # @help desktop.conditions
    # Conditions are plain dicts evaluated by the engine during one await (no I/O to build):
    # q.visible(), q.hidden(), q.enabled(flag=True), q.disabled(), q.selected(flag=True),
    # q.focused(), q.equals(x), q.in_(*xs), q.contains(s), q.matches(regex) are levels;
    # q.appears(), q.disappears(), q.changes() need a transition after the operation starts.
    # Combine with desktop.any_of/all_of/not_ (never Python and/or). Use them in when=, until=,
    # desktop.wait() and as feed sources. A locator passed where a condition is expected means
    # visible(). focused() of a window is whether it is the active window; of an element, its
    # keyboard focus where the driver reports it (NotImplementedError otherwise). equals() and
    # in_() compare numbers by value ("42.0" equals 42) and typographic quotes as plain ones.
    def _cond(self, kind, options=None):
        return {"domain": "desktop", "target": self._spec(), "kind": kind, "options": options or {}}

    def visible(self):
        return self._cond("visible")

    def hidden(self):
        return self._cond("hidden")

    def enabled(self, flag=True):
        return self._cond("enabled", {"value": bool(flag)})

    def disabled(self):
        return self._cond("enabled", {"value": False})

    def selected(self, flag=True):
        return self._cond("selected", {"value": bool(flag)})

    def focused(self):
        return self._cond("focused")

    def equals(self, value):
        return self._cond("equals", {"value": value})

    def in_(self, *values):
        return self._cond("in", {"values": [v for v in values]})

    def contains(self, text):
        return self._cond("contains", {"value": str(text)})

    def matches(self, pattern):
        return self._cond("matches", {"value": str(pattern)})

    def appears(self):
        return self._cond("appears")

    def disappears(self):
        return self._cond("disappears")

    def changes(self):
        return self._cond("changes")

    # @help desktop.opened() -> dict
    # Window/dialog appearance as a condition or feed source (same as appears()); closed() is
    # disappears().
    def opened(self):
        return self._cond("appears")

    def closed(self):
        return self._cond("disappears")

    # @help desktop.image(every=None, width=None, **options) -> dict
    # Feed descriptor for a still of this window/element/screen (with every= a periodic source).
    # Also clip(**options), filmstrip(**options), video(**options), pixels_changed(ratio=0.02, fps=None).
    def image(self, every=None, width=None, **options):
        opts = dict(options)
        if every is not None:
            opts["every"] = every
        if width is not None:
            opts["width"] = width
        return self._cond("image", opts)

    def clip(self, **options):
        return self._cond("clip", dict(options))

    def filmstrip(self, **options):
        return self._cond("filmstrip", dict(options))

    def video(self, **options):
        return self._cond("video", dict(options))

    def pixels_changed(self, ratio=0.02, fps=None, **options):
        opts = dict(options)
        opts["ratio"] = ratio
        if fps is not None:
            opts["fps"] = fps
        return self._cond("pixels_changed", opts)

    # @help async desktop.inspect() -> record
    # What the query resolves to now: found, count, window, element (role, name, value, enabled,
    # selected, bounds, actions), the first alternatives, and tree coverage.
    async def inspect(self):
        return _rf_desktop_wrap(await _rf_desktop_call("inspect", {"target": self._spec()}))

    # @help async desktop.exists(timeout=0) -> bool
    # Sample now (or until timeout seconds) whether the query has at least one match.
    async def exists(self, timeout=0):
        return await _rf_desktop_call("exists", {"target": self._spec(), "timeout": timeout})

    # @help async desktop.count() -> int
    async def count(self):
        return await _rf_desktop_call("count", {"target": self._spec()})

    # @help async desktop.all() -> list
    # All current matches as records (role, name, value, enabled, selected, bounds, nth) with
    # .locator addressing that exact match.
    async def all(self):
        items = await _rf_desktop_call("all", {"target": self._spec()})
        out = []
        for item in items:
            data = dict(item)
            data["locator"] = self.nth(item.get("nth", 0))
            out.append(_rf_record(data))
        return out

    # @help async desktop.value(timeout=None) -> str | bool | None
    # Current value: text of fields/cells/labels, True/False for checkboxes, radios and toggles,
    # the selected option of combos. With .optional(), a missing target reads None.
    async def value(self, timeout=None):
        args = {"target": self._spec()}
        if timeout is not None:
            args["timeout"] = timeout
        return await _rf_desktop_call("value", args)

    # @help async desktop.attributes() -> dict
    async def attributes(self):
        return await _rf_desktop_call("attributes", {"target": self._spec()})

    # @help async desktop.bounds() -> dict
    # {x, y, width, height} in native desktop coordinates.
    async def bounds(self):
        return await _rf_desktop_call("bounds", {"target": self._spec()})

    # @help async desktop.snapshot(since=None, depth=None, limit=None, timeout=None) -> Snapshot
    # view = await w.snapshot() is a frozen tree of this window or subtree: .revision, .kind
    # ('full', 'diff', 'no_change'), .complete, .coverage, .window, .elements (dicts: role, kinds,
    # name, value, enabled, selected, focused, offscreen, bounds, depth, path).
    # view.find_all(role=None, name=None, contains=None, value=None, enabled=None) and
    # view.find(...) run locally; view.locator(element) rebuilds a live locator.
    # after = await w.snapshot(since=view) returns only changes when possible. limit= reads up to
    # that many elements and allows the walk proportionally more time; timeout= sets the walk
    # time in seconds (up to 60). Large trees stop at the time budget: check .complete before
    # concluding that something is absent.
    async def snapshot(self, since=None, depth=None, limit=None, timeout=None):
        args = {"target": self._spec()}
        if since is not None:
            args["since"] = since.revision if isinstance(since, _RfDesktopSnapshot) else since
        if depth is not None:
            args["depth"] = depth
        if limit is not None:
            args["limit"] = limit
        if timeout is not None:
            if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or timeout <= 0:
                raise ValueError("timeout must be a positive number of seconds")
            args["timeout"] = timeout
        return _RfDesktopSnapshot(await _rf_desktop_call("snapshot", args), self)

    # @help async desktop.read(**slots) -> dict
    # Several values from one observation of this window: await w.read(title=w.field("Title"),
    # notes=w.checkbox("Notes")). All slots must be in the same window.
    async def read(self, **slots):
        spec = {}
        for name in slots:
            loc = slots[name]
            if not isinstance(loc, _RfDesktopLocator):
                raise TypeError("read() slot '" + name + "' must be a desktop locator")
            spec[name] = loc._spec()
        return await _rf_desktop_call("read", {"target": self._spec(), "slots": spec})

    # @help async desktop.wait(condition=None, timeout=None) -> record
    # On a locator: wait until it is visible, or until `condition` (or named conditions).
    # On desktop: await desktop.wait(cond or {"name": cond}, timeout=5) -> .case, .elapsed_ms.
    async def wait(self, condition=None, timeout=None):
        cases = self.visible() if condition is None else _rf_desktop_until(condition)
        args = {"cases": cases}
        if timeout is not None:
            args["timeout"] = timeout
        return _rf_desktop_wrap(await _rf_desktop_call("wait", args))

    # @help async desktop.pin() -> Locator
    # Resolve the window now and keep addressing that exact instance (stale-target LookupError
    # once it closes). await desktop.active().pin() before keyboard-driven flows.
    async def pin(self):
        data = await _rf_desktop_call("pin", {"target": self._spec()})
        return _RfDesktopLocator(data["scope"], self._path, self._optional)

    async def windows(self):
        return await _rf_desktop_call("windows", {"target": self._spec()})

    # @help async desktop.capture(marks=False, width=None) -> Frame
    # Screenshot of this window, element, display or screen (topic desktop.frame); marks=True
    # numbers the actionable elements. desktop.capture(width=None) captures the whole desktop.
    # A window capture shows whatever covers the window: focus() it first.
    async def capture(self, marks=False, width=None):
        args = {"target": self._spec(), "marks": bool(marks)}
        if width is not None:
            args["width"] = width
        return _RfDesktopFrame(await _rf_desktop_call("capture", args))

    # @help async desktop.highlight(label=None) -> Frame
    # Show where the target is: a marked preview image is attached to the result. Does not move
    # the pointer (use hover() for that).
    async def highlight(self, label=None):
        frame = _RfDesktopFrame(await _rf_desktop_call("highlight", {"target": self._spec(), "label": label}))
        await frame.show()
        return frame

    async def _act(self, op, extra=None, when=None, until=None, timeout=None, delivery=None):
        args = {"target": self._spec()}
        if extra:
            args.update(extra)
        _rf_desktop_opts(args, when, until, timeout, delivery)
        return _rf_desktop_wrap(await _rf_desktop_call(op, args))

    # @help async desktop.click(button="left", count=1, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Resolve now, check when= (False: effect/case 'skipped', no input), send one activation, then
    # wait for until= (one condition: case 'matched'; dict: first satisfied name, insertion order
    # breaks ties). effect 'delivered' without until=, 'confirmed' with it. TimeoutError if until=
    # never holds; the click may still have worked. Never re-sent automatically. Also works on
    # desktop.point(x, y) and frame.point(x, y). double_click() and right_click() are shortcuts.
    async def click(self, button="left", count=1, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": button, "count": count}, when, until, timeout, delivery)

    async def double_click(self, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": "left", "count": 2}, when, until, timeout, delivery)

    async def right_click(self, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": "right", "count": 1}, when, until, timeout, delivery)

    # @help async desktop.hover(when=None, until=None, timeout=None) -> receipt
    # Move the real pointer over the target.
    async def hover(self, when=None, until=None, timeout=None):
        return await self._act("hover", None, when, until, timeout, None)

    # @help async desktop.drag_to(other, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Drag from this target's centre to another locator or point.
    async def drag_to(self, other, when=None, until=None, timeout=None, delivery="auto"):
        if not isinstance(other, (_RfDesktopLocator, _RfDesktopPoint)):
            raise TypeError("drag_to() expects a locator or point")
        return await self._act("drag", {"to": other._spec()}, when, until, timeout, delivery)

    # @help async desktop.scroll(dy=0, dx=0, by=None, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Scroll over the target: dy>0 down, dy<0 up, dx>0 right (amount in lines; by="page" for pages).
    async def scroll(self, dy=0, dx=0, by=None, when=None, until=None, timeout=None, delivery="auto"):
        extra = {"dy": dy, "dx": dx}
        if by is not None:
            extra["by"] = by
        return await self._act("scroll", extra, when, until, timeout, delivery)

    # @help async desktop.scroll_into_view(timeout=None, delivery="auto") -> receipt
    # Scroll the target's container until the target is inside the window ('unchanged' if it is).
    async def scroll_into_view(self, timeout=None, delivery="auto"):
        return await self._act("scroll_into_view", None, None, None, timeout, delivery)

    # @help async desktop.press(chord, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Key or chord to the target: "Enter", "Ctrl+S", "Cmd+Shift+Z", "Mod+F" (Cmd on macOS, else Ctrl).
    async def press(self, chord, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("press", {"chord": str(chord)}, when, until, timeout, delivery)

    # @help async desktop.type(text, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Keyboard text into the target (or its window's focus). Use set() for a desired field value.
    async def type(self, text, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("type", {"text": str(text)}, when, until, timeout, delivery)

    # @help async desktop.set(value, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Desired state: text for fields, True/False for checkboxes/toggles, an option for combos.
    # 'unchanged' if already so; otherwise writes and reads back ('confirmed'), RuntimeError if the
    # value did not stick.
    async def set(self, value, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("set", {"value": value}, when, until, timeout, delivery)

    # @help async desktop.select(option=None, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Select this tab/item/radio (no option) or choose `option` in this combo/list.
    async def select(self, option=None, when=None, until=None, timeout=None, delivery="auto"):
        extra = {}
        if option is not None:
            extra["option"] = option
        return await self._act("select", extra, when, until, timeout, delivery)

    # @help async desktop.insert(text, when=None, until=None, timeout=None, delivery="auto") -> receipt
    # Insert literal text at the field's caret without replacing its value.
    async def insert(self, text, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("insert", {"text": str(text)}, when, until, timeout, delivery)

    # @help async desktop.clear(when=None, until=None, timeout=None, delivery="auto") -> receipt
    async def clear(self, when=None, until=None, timeout=None, delivery="auto"):
        return await self._act("clear", None, when, until, timeout, delivery)

    # @help async desktop.fill(mapping, until=None, timeout=None, delivery="auto") -> receipt
    # Fill a form in insertion order: await box.fill({"Name": "x", "Format": "PDF", "Notes": True}).
    # Keys are field/combo/checkbox labels; values as for set(). receipt.value lists per-field
    # outcomes; a partially filled form is not rolled back. Never submits.
    async def fill(self, mapping, until=None, timeout=None, delivery="auto"):
        fields = []
        if isinstance(mapping, dict):
            for name in mapping:
                fields.append([str(name), mapping[name]])
        else:
            for pair in mapping:
                fields.append([str(pair[0]), pair[1]])
        return await self._act("fill", {"fields": fields}, None, until, timeout, delivery)

    # @help async desktop.menu(*labels, until=None, timeout=None, delivery="auto") -> receipt
    # Invoke an application menu path on this window: await w.menu("File", "Export...").
    async def menu(self, *labels, until=None, timeout=None, delivery="auto"):
        if not labels:
            raise ValueError("menu() needs a path such as menu('File', 'Export...')")
        return await self._act("menu", {"path": [str(x) for x in labels]}, None, until, timeout, delivery)

    # @help async desktop.focus(until=None, timeout=None, delivery="auto") -> receipt
    # Bring the window to the front and focus it. It always acts in the foreground:
    # delivery="background" raises ValueError.
    async def focus(self, until=None, timeout=None, delivery="auto"):
        return await self._act("focus", None, None, until, timeout, delivery)

    # @help async desktop.set_frame(x=None, y=None, width=None, height=None) -> receipt
    # Move/resize the window in desktop coordinates; move(x, y) and resize(width, height) too.
    async def move(self, x, y):
        return await self._act("set_frame", {"x": x, "y": y})

    async def resize(self, width, height):
        return await self._act("set_frame", {"width": width, "height": height})

    async def set_frame(self, x=None, y=None, width=None, height=None):
        extra = {}
        for pair in [("x", x), ("y", y), ("width", width), ("height", height)]:
            if pair[1] is not None:
                extra[pair[0]] = pair[1]
        return await self._act("set_frame", extra)

    # @help async desktop.close(until=None, timeout=None, delivery="auto") -> receipt
    # Ask the window to close (standard close shortcut to that window, sent in the foreground:
    # delivery="background" raises ValueError). minimize(), maximize(), restore() raise
    # NotImplementedError where the driver has no such operation.
    async def close(self, until=None, timeout=None, delivery="auto"):
        return await self._act("close", None, None, until, timeout, delivery)

    async def minimize(self):
        return await self._act("minimize")

    async def maximize(self):
        return await self._act("maximize")

    async def restore(self):
        return await self._act("restore")

    # @help async desktop.quit(until=None, timeout=None) -> receipt
    # Ordinary app quit request (macOS Cmd+Q); kill() terminates an app launched in this session.
    async def quit(self, until=None, timeout=None):
        return await self._act("quit", None, None, until, timeout, None)

    async def kill(self):
        return await self._act("kill")

    # @help async desktop.copy(timeout=None, delivery="auto") -> receipt
    # Copy the target's selection with the platform shortcut; receipt.value is the clipboard text.
    async def copy(self, timeout=None, delivery="auto"):
        return await self._act("copy", None, None, None, timeout, delivery)

    # @help async desktop.paste(text=None, until=None, timeout=None, delivery="auto") -> receipt
    # Paste into the target; with text, writes it to the system clipboard first (it stays there).
    # await desktop.paste(text) pastes into the focused window.
    async def paste(self, text=None, until=None, timeout=None, delivery="auto"):
        extra = {}
        if text is not None:
            extra["text"] = str(text)
        return await self._act("paste", extra, None, until, timeout, delivery)

    # @help async desktop.rows(columns=None, key=None, all_pages=False) -> list
    # Read table rows; all_pages=True scrolls through the table and raises LookupError when it
    # cannot prove completeness (use page() for partial data). Duplicate keys raise LookupError.
    async def rows(self, columns=None, key=None, all_pages=False):
        args = {"target": self._spec(), "all_pages": bool(all_pages)}
        if columns is not None:
            args["columns"] = [str(c) for c in columns]
        if key is not None:
            args["key"] = key
        return await _rf_desktop_call("rows", args)

    # @help async desktop.page(cursor=None, size=50, columns=None, key=None) -> record
    # One page of rows: .items, .next (None at the end), .complete, .coverage. Pass .next back.
    async def page(self, cursor=None, size=50, columns=None, key=None):
        args = {"target": self._spec(), "size": size}
        if cursor is not None:
            args["cursor"] = cursor
        if columns is not None:
            args["columns"] = [str(c) for c in columns]
        if key is not None:
            args["key"] = key
        return _rf_desktop_wrap(await _rf_desktop_call("page", args))

    # @help async desktop.upsert(records, key, timeout=None, delivery="auto") -> record
    # records: dicts by column header; key: a column name or a list of them. In order, a keyed
    # row gets each differing cell set (the row is found again by key before every write and the
    # cell is read back by column name); a key not in the table is written into the first
    # trailing blank row. Returns .changed, .unchanged, .inserted (key values), .processed,
    # .remaining. Stops at the first failure and raises; await desktop.last() then shows the
    # progress and .failed [{key, error}].
    async def upsert(self, records, key, timeout=None, delivery="auto"):
        args = {"target": self._spec(), "records": records, "key": key}
        _rf_desktop_opts(args, None, None, timeout, delivery)
        return _rf_desktop_wrap(await _rf_desktop_call("upsert", args))

    # @help async desktop.append(records, timeout=None, delivery="auto") -> receipt
    # records: dicts by column header, written into the grid's trailing blank rows that are
    # writable through accessibility, cell by cell with read-back. Receipt .value: processed,
    # remaining, written, unchanged. Raises when there is no blank row, a cell is not writable or
    # the visible grid is incomplete; await desktop.last() then shows how far it got.
    async def append(self, records, timeout=None, delivery="auto"):
        args = {"target": self._spec(), "records": records}
        _rf_desktop_opts(args, None, None, timeout, delivery)
        return _rf_desktop_wrap(await _rf_desktop_call("append", args))

    # @help async desktop.write_matrix(rows, start=None, timeout=None, delivery="auto") -> receipt
    # rows: a rectangular list of lists of scalars. start: zero-based (row, column) or an A1
    # address, relative to the first data row; default (0, 0). Writes cell by cell with
    # read-back. Receipt .value: processed, remaining, written, unchanged. Raises when a
    # destination cell is missing or not writable or the visible grid is incomplete.
    async def write_matrix(self, rows, start=None, timeout=None, delivery="auto"):
        args = {"target": self._spec(), "rows": rows, "start": start}
        _rf_desktop_opts(args, None, None, timeout, delivery)
        return _rf_desktop_wrap(await _rf_desktop_call("write_matrix", args))

    # @help async desktop.click_each(key, until=None, when=None, timeout=None, all_pages=False, button="left", delivery="auto") -> list
    # For a target under table.where(...): enumerate matching keys once, then per key re-find the
    # row, recheck membership, click, and evaluate when=/until= bound to that same row. Returns
    # [{<key>: ..., "case", "effect", "id", "error"}]; cases include skipped, missing, timeout,
    # unknown and your until= names. timeout= applies per row. Stops and raises after a click
    # whose effect is unknown. desktop.last() sums up the run: effect 'delivered', 'partial' (some
    # rows failed), 'not_dispatched', 'skipped' (when= held for no row) or 'unchanged' (no rows).
    async def click_each(self, key, until=None, when=None, timeout=None, all_pages=False, button="left", delivery="auto"):
        args = {"target": self._spec(), "key": key, "all_pages": bool(all_pages), "button": button}
        _rf_desktop_opts(args, when, until, timeout, delivery)
        return await _rf_desktop_call("click_each", args)

    # @help async desktop.watch(*events, **options) -> subscription
    # Run-scoped pull stream from feeds: stream = await w.watch("dialog", w.field("X").changes());
    # item = await stream.next(timeout=5); finally: await stream.close(). Event names: "dialog",
    # "window_opened", "focus", "value", "appears", "disappears", "image"; or any condition dict.
    # "focus" reports each switch of the active window (id, pid, app). await desktop.watch()
    # watches the whole desktop: the window list by default, or "focus", "dialog" and "image".
    async def watch(self, *events, **options):
        if not _rf_active("feeds"):
            raise NotImplementedError("watch() needs feeds, which are not available in this chat")
        sources = [_rf_desktop_event(self, e) for e in events] if events else [self.changes()]
        settings = {"scope": "run", "chat": "off", "model": "off"}
        settings.update(options)
        return await _rf_root_feeds.subscribe(*sources, **settings)


def _rf_desktop_event(loc, event):
    if isinstance(event, dict) and "kind" in event:
        return event
    if isinstance(event, _RfDesktopLocator):
        return event.appears()
    if event in ("dialog", "dialog_opened"):
        return loc.dialog().appears()
    if event in ("window_opened", "windows", "window_closed"):
        app = loc._scope.get("app") or loc._scope.get("name")
        scope = {"kind": "windows"}
        if app:
            scope["app"] = app
        return _RfDesktopLocator(scope).changes()
    if event in ("focus", "focus_changed", "active"):
        return _RfDesktopLocator({"kind": "active"})._cond("changes", {"focus": True})
    if event in ("value", "changes", "changed"):
        return loc.changes()
    if event in ("appears", "opened"):
        return loc.appears()
    if event in ("disappears", "closed"):
        return loc.disappears()
    if event in ("image", "frames"):
        return loc.image()
    raise ValueError("unknown desktop event '" + str(event) + "'")


def _rf_desktop_root_event(event):
    if event in ("dialog", "dialog_opened"):
        return _RfDesktopLocator({"kind": "active"}).dialog().appears()
    if event in ("value", "changes", "changed", "appears", "opened", "disappears", "closed"):
        raise ValueError("desktop.watch('" + str(event) + "') needs a window or element: call "
                         "watch() on its locator, such as desktop.window('App').watch('" + str(event) + "')")
    return _rf_desktop_event(_RfDesktopLocator({"kind": "screen"}), event)


# @help desktop.point(x, y) -> Point
# A point in native desktop coordinates (may be negative on multi-monitor setups). Points from
# frame.point(x, y) are in that frame's pixels. Methods: click(button, count, until, timeout,
# delivery), double_click(), right_click(), hover(), scroll(dy, dx), drag_to(other), highlight().
class _RfDesktopPoint:
    def __init__(self, x, y, frame=None):
        self.x = x
        self.y = y
        self.frame = frame

    def __repr__(self):
        where = "frame" if self.frame is not None else "screen"
        return "<desktop point (" + str(self.x) + ", " + str(self.y) + ") in " + where + ">"

    def _spec(self):
        scope = {"kind": "point", "x": self.x, "y": self.y}
        if self.frame is not None:
            scope["frame"] = self.frame
        return {"scope": scope, "path": []}

    async def _act(self, op, extra=None, until=None, timeout=None, delivery=None):
        args = {"target": self._spec()}
        if extra:
            args.update(extra)
        _rf_desktop_opts(args, None, until, timeout, delivery)
        return _rf_desktop_wrap(await _rf_desktop_call(op, args))

    async def click(self, button="left", count=1, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": button, "count": count}, until, timeout, delivery)

    async def double_click(self, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": "left", "count": 2}, until, timeout, delivery)

    async def right_click(self, until=None, timeout=None, delivery="auto"):
        return await self._act("click", {"button": "right", "count": 1}, until, timeout, delivery)

    async def hover(self, until=None, timeout=None):
        return await self._act("hover", None, until, timeout, None)

    async def scroll(self, dy=0, dx=0, by=None, until=None, timeout=None, delivery="auto"):
        extra = {"dy": dy, "dx": dx}
        if by is not None:
            extra["by"] = by
        return await self._act("scroll", extra, until, timeout, delivery)

    async def drag_to(self, other, until=None, timeout=None, delivery="auto"):
        if not isinstance(other, (_RfDesktopLocator, _RfDesktopPoint)):
            raise TypeError("drag_to() expects a locator or point")
        return await self._act("drag", {"to": other._spec()}, until, timeout, delivery)

    async def highlight(self, label=None):
        frame = _RfDesktopFrame(await _rf_desktop_call("highlight", {"target": self._spec(), "label": label}))
        await frame.show()
        return frame


# @help desktop.frame
# frame = await q.capture(marks=False, width=None): .m_type, .m_content (base64), .width,
# .height, .source, .capture_id. frame.crop(x, y, w, h) -> Frame (local, no I/O);
# frame.point(x, y) -> Point in the frame's pixels that maps back to the source
# (await frame.point(40, 12).click()). A capture admits one click; a later click of the same
# frame goes to the same screen point while its window has not moved and nothing covers it.
# await frame.show() attaches the image to the result; await frame.image() -> {m_type, m_content};
# await frame.ask(question, schema=None, model=None) -> value and await frame.locate(description,
# model=None) -> Point | None ask the configured image-capable model inside the run (shares the
# llm budget; it never acts on the UI); await frame.ocr(model=None) -> .text, .lines.
class _RfDesktopFrame:
    def __init__(self, data, crop=None):
        self._data = data
        self._crop = crop
        self.m_type = data.get("m_type")
        self.m_content = data.get("m_content") if crop is None else None
        self.source = data.get("source")
        self.capture_id = data.get("capture_id")
        self.revision = data.get("revision")
        if crop is None:
            self.width = data.get("width")
            self.height = data.get("height")
            self.origin = {"x": 0, "y": 0}
        else:
            self.width = crop["width"]
            self.height = crop["height"]
            self.origin = {"x": crop["x"], "y": crop["y"]}

    def __repr__(self):
        label = (self.source or {}).get("label") or "screen"
        return "<desktop frame " + str(self.width) + "x" + str(self.height) + " of " + str(label) + ">"

    def _ref(self):
        ref = {}
        for key in ["source", "capture_id", "width", "height", "space", "window", "scale", "offset"]:
            if key in self._data:
                ref[key] = self._data[key]
        return ref

    def point(self, x, y):
        if x < 0 or y < 0 or (self.width is not None and x >= self.width) or (self.height is not None and y >= self.height):
            raise ValueError("point (" + str(x) + ", " + str(y) + ") is outside the " + str(self.width) + "x" + str(self.height) + " frame")
        return _RfDesktopPoint(self.origin["x"] + x, self.origin["y"] + y, self._ref())

    def crop(self, x, y, width, height):
        if width <= 0 or height <= 0:
            raise ValueError("crop width and height must be positive")
        if x < 0 or y < 0 or (self.width is not None and x + width > self.width) or (self.height is not None and y + height > self.height):
            raise ValueError("crop rectangle exceeds the " + str(self.width) + "x" + str(self.height) + " frame")
        return _RfDesktopFrame(self._data, {"x": self.origin["x"] + x, "y": self.origin["y"] + y, "width": width, "height": height})

    async def image(self):
        if self._crop is None:
            return {"m_type": self.m_type, "m_content": self.m_content}
        crop = self._crop
        data = await _rf_desktop_call("crop", {"frame": self._data, "x": crop["x"], "y": crop["y"], "width": crop["width"], "height": crop["height"]})
        self.m_type = data.get("m_type")
        self.m_content = data.get("m_content")
        self._crop = None
        return {"m_type": self.m_type, "m_content": self.m_content}

    async def show(self):
        img = await self.image()
        return await _rf_show(img["m_type"], img["m_content"])

    async def ask(self, question, schema=None, model=None):
        img = await self.image()
        return await _rf_desktop_call("vision_ask", {"image": img, "question": str(question), "schema": schema, "model": model})

    async def locate(self, description, model=None):
        img = await self.image()
        found = await _rf_desktop_call("vision_locate", {"image": img, "description": str(description), "model": model})
        if not found:
            return None
        return self.point(found["x"], found["y"])

    async def ocr(self, model=None):
        img = await self.image()
        return _rf_desktop_wrap(await _rf_desktop_call("vision_ocr", {"image": img, "model": model}))


# A frozen window tree; help('desktop.snapshot') documents it.
class _RfDesktopSnapshot:
    def __init__(self, data, locator):
        self._data = data
        self._locator = locator
        self.revision = data.get("revision")
        self.kind = data.get("kind")
        self.complete = data.get("complete")
        self.coverage = data.get("coverage")
        self.window = data.get("window")
        self.elements = data.get("elements") or []
        self.diff = data.get("diff")

    def __repr__(self):
        return "<desktop snapshot " + str(self.revision) + " kind=" + str(self.kind) + " elements=" + str(len(self.elements)) + " complete=" + str(self.complete) + ">"

    def find_all(self, role=None, name=None, contains=None, value=None, enabled=None):
        out = []
        for el in self.elements:
            if role is not None and role != el.get("role") and role not in (el.get("kinds") or []):
                continue
            if name is not None and el.get("name") != name:
                continue
            if contains is not None:
                hay = (str(el.get("name") or "") + "\n" + str(el.get("value") or "")).lower()
                if str(contains).lower() not in hay:
                    continue
            if value is not None and el.get("value") != value:
                continue
            if enabled is not None and el.get("enabled") != enabled:
                continue
            out.append(_rf_record(el))
        return out

    def find(self, role=None, name=None, contains=None, value=None, enabled=None):
        found = self.find_all(role, name, contains, value, enabled)
        return found[0] if found else None

    def locator(self, element):
        path = element.get("path")
        if not path:
            raise LookupError("this element has no reconstructible identity")
        scope = self._data.get("scope") or self._locator._scope
        return _RfDesktopLocator(scope, _rf_plain(path))


# @help desktop.mouse
# Physical pointer in native desktop coordinates: await desktop.mouse.move(x, y), .down(button,
# x=None, y=None), .up(button, x=None, y=None), .click(x, y, button="left", count=1),
# .drag([(x1, y1), (x2, y2), ...], button="left", duration=None), .scroll(dy=0, dx=0, x=None, y=None).
# up() releases at the held point; pass x and y to release elsewhere. Run end releases held input.
class _RfDesktopMouse:
    async def move(self, x, y):
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_move", {"x": x, "y": y}))

    async def down(self, button="left", x=None, y=None):
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_down", {"button": button, "x": x, "y": y}))

    async def up(self, button="left", x=None, y=None):
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_up", {"button": button, "x": x, "y": y}))

    async def click(self, x, y, button="left", count=1):
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_click", {"x": x, "y": y, "button": button, "count": count}))

    async def drag(self, path, button="left", duration=None):
        points = [[p[0], p[1]] for p in path]
        if len(points) < 2:
            raise ValueError("drag() needs at least two points")
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_drag", {"path": points, "button": button, "duration": duration}))

    async def scroll(self, dy=0, dx=0, x=None, y=None):
        return _rf_desktop_wrap(await _rf_desktop_call("mouse_scroll", {"dy": dy, "dx": dx, "x": x, "y": y}))


# @help desktop.keyboard
# Keyboard input to whatever has focus: await desktop.keyboard.press("Ctrl+L"), .type(text).
# down(key)/up(key) hold and release a key on X11; check desktop.status().missing_ops elsewhere.
class _RfDesktopKeyboard:
    async def press(self, chord):
        return _rf_desktop_wrap(await _rf_desktop_call("keyboard_press", {"chord": str(chord)}))

    async def type(self, text):
        return _rf_desktop_wrap(await _rf_desktop_call("keyboard_type", {"text": str(text)}))

    async def down(self, key):
        return _rf_desktop_wrap(await _rf_desktop_call("keyboard_down", {"key": str(key)}))

    async def up(self, key):
        return _rf_desktop_wrap(await _rf_desktop_call("keyboard_up", {"key": str(key)}))


# @help desktop.clipboard
# The real system clipboard: await desktop.clipboard.read() -> str | None, .write(text) (or
# {"image_path": ...} / {"file_path": ...}), .types() -> list of available types.
class _RfDesktopClipboard:
    async def read(self):
        return await _rf_desktop_call("clipboard_read", {})

    async def write(self, value):
        args = _rf_plain(value) if isinstance(value, (dict, _RfRecord)) else {"text": str(value)}
        return _rf_desktop_wrap(await _rf_desktop_call("clipboard_write", args))

    async def types(self):
        return await _rf_desktop_call("clipboard_types", {})


class _RfDesktopRoot:
    def __init__(self):
        self.mouse = _RfDesktopMouse()
        self.keyboard = _RfDesktopKeyboard()
        self.clipboard = _RfDesktopClipboard()

    def __repr__(self):
        return "<desktop: Computer Use for this chat; await desktop.status(), help('desktop')>"

    # @help desktop.window(app=None, title=None, id=None, pid=None, contains=None, regex=None, index=None) -> Locator
    # Window by APP name (positional, not the title); title= exact title, contains=/regex= on the
    # title, id= native window id, pid=, index= front-to-back choice. Several visible matches raise
    # LookupError listing them. No I/O until awaited.
    def window(self, app=None, title=None, id=None, pid=None, contains=None, regex=None, index=None):
        scope = {"kind": "window"}
        for pair in [("app", app), ("title", title), ("id", id), ("pid", pid), ("contains", contains), ("regex", regex), ("index", index)]:
            if pair[1] is not None:
                scope[pair[0]] = pair[1]
        if len(scope) == 1:
            raise ValueError("window() needs an app name, title=, contains=, regex=, id= or pid=")
        return _RfDesktopLocator(scope)

    # @help desktop.active() -> Locator
    # The focused window, re-resolved on every use; await desktop.active().pin() keeps one instance.
    def active(self):
        return _RfDesktopLocator({"kind": "active"})

    # @help desktop.app(name) -> Locator
    # An application: queries use its frontmost window; await app.windows(), app.quit(), app.kill().
    def app(self, name):
        return _RfDesktopLocator({"kind": "app", "name": str(name)})

    # Root shortcuts: desktop.dialog(...) is desktop.active().dialog(...), and
    # await desktop.watch(...) watches the whole desktop: with no event, "windows" or
    # "window_opened" the window list, "focus" which window is active, "dialog" dialogs of the
    # window active at the start, "image" the screen.
    def dialog(self, name=None, title=None, contains=None):
        return self.active().dialog(name, title, contains)

    async def watch(self, *events, **options):
        if not events:
            events = ("windows",)
        sources = [_rf_desktop_root_event(e) for e in events]
        return await self.screen().watch(*sources, **options)

    # @help desktop.screen() -> Locator
    # The whole virtual desktop (capture, image feeds, points). display(index=0) is the primary
    # display; other indexes raise NotImplementedError until the driver addresses them.
    def screen(self):
        return _RfDesktopLocator({"kind": "screen"})

    def display(self, index=0):
        return _RfDesktopLocator({"kind": "display", "index": index})

    def point(self, x, y):
        return _RfDesktopPoint(x, y)

    # @help desktop.any_of(*conditions) -> dict
    # True when any condition holds; all_of(*conditions) when all hold; not_(condition) negates.
    def any_of(self, *conditions):
        return {"domain": "desktop", "target": {}, "kind": "any_of", "options": {"items": [_rf_desktop_cond(c) for c in conditions]}}

    def all_of(self, *conditions):
        return {"domain": "desktop", "target": {}, "kind": "all_of", "options": {"items": [_rf_desktop_cond(c) for c in conditions]}}

    def not_(self, condition):
        return {"domain": "desktop", "target": {}, "kind": "not", "options": {"item": _rf_desktop_cond(condition)}}

    # @help async desktop.status() -> record
    # enabled (False while Computer Use is off for this chat; no error), available, reason,
    # platform, screen {width, height, scale}, windows (count), active window, cursor,
    # missing_ops (driver operations unavailable on this platform).
    async def status(self):
        return _rf_desktop_wrap(await _rf_desktop_call("status", {}))

    # @help async desktop.apps(all=False) -> list
    # Running and launchable apps, one entry per app: name, pid, pids (all its processes),
    # running, active, bundle_id, kind. Background processes that are not apps and own no window
    # are left out; all=True lists every process the driver reports, one entry each.
    async def apps(self, all=False):
        return await _rf_desktop_call("apps", {"all": True} if all else {})

    # @help async desktop.windows(app=None, title=None) -> list
    # Windows front to back: id, pid, app, title, bounds, on_screen, minimized, active.
    async def windows(self, app=None, title=None):
        args = {}
        if app is not None:
            args["app"] = app
        if title is not None:
            args["title"] = title
        return await _rf_desktop_call("windows", args)

    # @help async desktop.displays() -> list
    async def displays(self):
        return await _rf_desktop_call("displays", {})

    # @help async desktop.cursor() -> record
    # Pointer position {x, y} in desktop coordinates.
    async def cursor(self):
        return _rf_desktop_wrap(await _rf_desktop_call("cursor", {}))

    # @help async desktop.launch(app, args=None, urls=None, wait=True, timeout=None) -> Locator
    # Launch an app by name, bundle id or path. Returns a pinned locator of its first window when
    # one appears within timeout (default 10 s), else an app locator.
    async def launch(self, app, args=None, urls=None, wait=True, timeout=None):
        req = {"app": str(app), "wait": bool(wait)}
        if args is not None:
            req["args"] = [str(a) for a in args]
        if urls is not None:
            req["urls"] = [str(u) for u in urls]
        if timeout is not None:
            req["timeout"] = timeout
        data = await _rf_desktop_call("launch", req)
        if data.get("scope"):
            return _RfDesktopLocator(data["scope"])
        return _RfDesktopLocator({"kind": "app", "name": data.get("name") or str(app)})

    async def capture(self, width=None):
        return await self.screen().capture(width=width)

    async def wait(self, cases, timeout=None):
        args = {"cases": _rf_desktop_until(cases)}
        if timeout is not None:
            args["timeout"] = timeout
        return _rf_desktop_wrap(await _rf_desktop_call("wait", args))

    async def paste(self, text):
        return await self.active().paste(text)

    # @help async desktop.progress(label, done=None, total=None, controls=None) -> dict
    # Publish progress for long loops and read the latest steering values; controls= declares
    # defaults on first use ({"branch": "all"}), later calls return the current values.
    async def progress(self, label, done=None, total=None, controls=None):
        args = {"label": str(label)}
        if done is not None:
            args["done"] = done
        if total is not None:
            args["total"] = total
        if controls is not None:
            args["controls"] = controls
        return await _rf_desktop_call("progress", args)

    # @help async desktop.checkpoint(name, data) -> None
    # Save JSON-compatible progress data; await desktop.resume(name) returns it later (or None).
    async def checkpoint(self, name, data):
        return await _rf_desktop_call("checkpoint", {"name": str(name), "data": data})

    async def resume(self, name):
        return await _rf_desktop_call("resume", {"name": str(name)})

    # @help async desktop.last() -> record | None
    # Receipt of the previous desktop operation in this chat (also after an action raised);
    # await desktop.receipt(id) returns an exact one (LookupError when unknown).
    async def last(self):
        return _rf_desktop_wrap(await _rf_desktop_call("last", {}))

    async def receipt(self, id):
        return _rf_desktop_wrap(await _rf_desktop_call("receipt", {"id": str(id)}))


def _rf_desktop_root():
    return _RfDesktopRoot()
