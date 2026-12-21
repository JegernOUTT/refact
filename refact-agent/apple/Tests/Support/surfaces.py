#!/usr/bin/env python3
"""Interactive Apps and project Browser surfaces for the Apple UI fixture (memory only, loopback only).

Installed by fixture.py with `surfaces.install(module)` after `serve(port)` and only with --interactive.
Mirrors the web wire used by the native clients:

* Apps: `apps.catalog` and `apps.views` topics, `POST v1/apps/commands` (view_register, view_unregister,
  view_presence, state_get, state_set, event_emit, action_request, context_stage, capture_response,
  details, remove), `GET v1/apps/<id>/document|published`, chat pins through `GET v1/trajectories/<chat>`
  and `POST v1/chats/<chat>/app-workspace`. Catalog: an interactive Counter, a Notes app that stages chat
  context, and an unpublished draft. State is scoped per binding or standalone and revision checked.
* Browser: `browser.status` and `browser.frame` topics plus `v1/browser/project/{start,tab,navigate,
  input,resize,viewer/release,clipboard/copy,clipboard/paste}`. Pages are synthetic PNG frames drawn
  here (upper-case bitmap font) for a fake `fixture.test` site; clicks, typing, scrolling, tabs and
  history act on them. Nothing is fetched, no real browser runs and the host clipboard is never touched.
"""
import base64, json, re, struct, threading, urllib.parse, zlib

F = None  # the fixture module, set by install()
HOOKS = ("PANELS", "SCOPE_RULES", "EXTRA_GET", "EXTRA_POST", "EXTRA_PREFIX_GET", "EXTRA_PREFIX_POST",
         "publish", "refresh", "pscope", "LOCK", "CHATS", "PROJECT", "S")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")

# ----------------------------------------------------------------------------------------------- Apps

COUNTER, NOTES, DRAFT = ("a2f10000-0000-4000-8000-00000000000%d" % i for i in (1, 2, 3))
PAGE_CSS = ("body{font-family:-apple-system,system-ui,sans-serif;margin:0;padding:16px}"
            "button{font:inherit;padding:6px 12px;margin:4px 4px 4px 0;border-radius:8px}"
            "#count{font-size:56px;font-weight:700;margin:8px 0}.muted{opacity:.7;font-size:13px}"
            "ul{padding-left:18px;font-size:13px}textarea{width:100%;min-height:120px;font:inherit}")
COUNTER_HTML = """<!doctype html><html><head><style>""" + PAGE_CSS + """</style></head><body class="refact-app-content">
<h1>Counter</h1><div id="count" aria-live="polite">0</div>
<div><button id="dec" aria-label="Decrement">&minus;1</button><button id="inc" aria-label="Increment">+1</button>
<button id="reset">Reset</button></div>
<div><button id="double">Double on host</button><button id="pulse">Send pulse</button></div>
<p class="muted" id="meta">revision 0</p><h2>Activity</h2><ul id="log"></ul>
<script>
var app = window.refactApp, count = 0, rev = 0;
function show(state, revision) {
  count = state && typeof state.count === "number" ? state.count : 0;
  if (typeof revision === "number") rev = revision;
  document.getElementById("count").textContent = String(count);
  document.getElementById("meta").textContent = "revision " + rev + (app ? "" : " (no SDK)");
}
function log(text) {
  var li = document.createElement("li"); li.textContent = text;
  var list = document.getElementById("log"); list.insertBefore(li, list.firstChild);
  while (list.children.length > 8) list.removeChild(list.lastChild);
}
function save(next) {
  app.setState({count: next}).then(function (r) { show(app.state, r && r.revision); app.emit("counter.changed", {count: next}); })
     .catch(function (e) { log("Save failed: " + e.message); app.getState().then(function (s) { show(s); }); });
}
document.getElementById("inc").onclick = function () { save(count + 1); };
document.getElementById("dec").onclick = function () { save(count - 1); };
document.getElementById("reset").onclick = function () { save(0); };
document.getElementById("double").onclick = function () {
  app.requestAction("double", {}).then(function (r) { log("Host doubled to " + r.result.count); })
     .catch(function (e) { log("Action failed: " + e.message); });
};
document.getElementById("pulse").onclick = function () {
  app.requestAction("pulse", {}).catch(function (e) { log("Pulse failed: " + e.message); });
};
if (app) {
  app.on("state", function (e) { show(e.state, e.revision); log("State revision " + e.revision); });
  app.on("data:event", function (p) { log("Event " + p.channel + ": " + JSON.stringify(p.data)); });
  app.on("data:pulse", function (p) { log("Pulse #" + p.data.n); });
  app.ready().then(function (r) { show(r.state, r.revision); log(r.binding_id ? "Pinned to chat" : "Standalone view"); });
}
</script></body></html>"""
NOTES_HTML = """<!doctype html><html><head><style>""" + PAGE_CSS + """</style></head><body class="refact-app-content">
<h1>Notes</h1><label for="text">Note</label><textarea id="text" placeholder="Write a note"></textarea>
<div><button id="save">Save note</button><button id="stage">Stage as chat context</button></div>
<p class="muted" id="status">Not saved yet</p>
<script>
var app = window.refactApp, box = document.getElementById("text"), statusEl = document.getElementById("status");
function show(state, revision) { box.value = state && typeof state.text === "string" ? state.text : ""; statusEl.textContent = "Saved revision " + revision; }
document.getElementById("save").onclick = function () {
  app.setState({text: box.value}).then(function (r) { statusEl.textContent = "Saved revision " + r.revision; })
     .catch(function (e) { statusEl.textContent = "Save failed: " + e.message; });
};
document.getElementById("stage").onclick = function () {
  var sel = box.value.substring(box.selectionStart, box.selectionEnd) || box.value;
  if (!sel) { statusEl.textContent = "Nothing to stage"; return; }
  app.stageContext(sel, "Fixture note").then(function () { statusEl.textContent = "Staged for the next message"; })
     .catch(function (e) { statusEl.textContent = "Stage failed: " + e.message; });
};
if (app) {
  app.on("state", function (e) { show(e.state, e.revision); });
  app.ready().then(function (r) { show(r.state, r.revision); });
}
</script></body></html>"""
DRAFT_HTML = "<!doctype html><html><body><h1>Release dashboard (draft)</h1></body></html>"


def manifest(app_id, name, description, icon, actions):
    return {"schema_version": 1, "app_id": app_id, "name": name, "description": description, "icon": icon,
            "entrypoint": "index.html", "sources": [], "permissions": [],
            "actions": [{"action_id": a, "title": t} for a, t in actions]}


APPS, STATE, VIEWS, JOURNAL, SOURCES, WORKSPACES, CONTEXTS = {}, {}, {}, [], {}, {}, []
N = {"view": 0, "journal": 0, "pulse": 0, "context": 0}


def seed_apps():
    for app_id, slug, name, desc, icon, html, active, actions, state in (
            (COUNTER, "counter", "Counter", "Interactive counter with host actions, events and live pulses.",
             "lucide:timer", COUNTER_HTML, "counter-r1", [("double", "Double on host"), ("pulse", "Send pulse")],
             {"count": 3}),
            (NOTES, "notes", "Notes", "Scratch notes saved per chat; stage a note as chat context.",
             "lucide:notebook", NOTES_HTML, "notes-r1", [], {"text": "Fixture note: nothing leaves this machine."}),
            (DRAFT, "release-dashboard", "Release dashboard", "Unpublished draft; it cannot be opened yet.",
             "lucide:bar-chart", DRAFT_HTML, None, [], {})):
        APPS[app_id] = {"slug": slug, "manifest": manifest(app_id, name, desc, icon, actions), "html": html,
                        "revision": (active or "draft") + "-d", "active": active, "initial": state}


def catalog():
    return {"apps": [{"slug": a["slug"], "manifest": a["manifest"], "revision": a["revision"],
                      "active_revision": a["active"]} for a in APPS.values()], "diagnostics": []}


def scope_key(app_id, binding_id):
    return (app_id, "binding", binding_id) if binding_id else (app_id, "standalone", "")


def state_of(app_id, binding_id):
    key = scope_key(app_id, binding_id)
    if key not in STATE:
        STATE[key] = {"revision": 0, "value": json.loads(json.dumps(APPS[app_id]["initial"]))}
    return STATE[key]


def scope_json(binding_id):
    return {"type": "binding", "binding_id": binding_id} if binding_id else {"type": "standalone"}


def decode_view(variant):
    kind, _, enc = (variant or "").partition("-")
    try:
        sel = json.loads(base64.urlsafe_b64decode(enc + "=" * (-len(enc) % 4)))
    except ValueError:
        return None
    if kind != "view" or not isinstance(sel, dict) or not all(
            isinstance(sel.get(k), str) and UUID.fullmatch(sel[k]) for k in ("view_id", "app_id")):
        return None
    if "binding_id" in sel and not (isinstance(sel["binding_id"], str) and UUID.fullmatch(sel["binding_id"])):
        return None
    return sel


def views_rule(s):
    return "resource_id" not in s and ("variant" not in s or decode_view(s["variant"]) is not None)


def views_payload(s):
    sel = decode_view(s.get("variant")) if "variant" in s else None
    chat = s.get("chat_id")
    rows = [{"view_id": vid, "app_id": v["app_id"], "generation": v["generation"], "revision": v["revision"]}
            for vid, v in VIEWS.items()
            if (v["view_id"] == sel["view_id"] if sel else v.get("chat_id") == chat)]
    events = [e for e in JOURNAL if not sel or e["data"].get("app_id") in (None, sel["app_id"])]
    sources = [x for x in SOURCES.values() if not sel or x["app_id"] == sel["app_id"]]
    return {"views": rows, "events": events[-32:], "sources": sources}


def journal(kind, data):
    N["journal"] += 1
    JOURNAL.append({"generation": "fx-journal", "seq": N["journal"], "kind": kind, "data": data})
    del JOURNAL[:-64]


def changed(catalog_too=False):
    if catalog_too:
        F.publish("apps.catalog", F.pscope(), "snapshot", catalog())
    F.refresh("apps.views")


def err(status, text, **extra):
    return status, dict({"error": text, "detail": text}, **extra)


def view_for(body):
    v = VIEWS.get(body.get("view_id"))
    if v is None or body.get("view_token") != v["token"]:
        return None
    return v


def apps_command(handler, body):
    action = body.get("action")
    with F.LOCK:
        if action == "details":
            a = APPS.get(body.get("app_id"))
            if a is None:
                return err(404, "fixture: no such app")
            chats = [{"chat_id": c, "title": F.CHATS[c]["title"]} for c, ws in WORKSPACES.items()
                     if c in F.CHATS and any(b["app_id"] == body["app_id"] for b in ws["bindings"])]
            return 200, {"app": {"manifest": a["manifest"], "revision": a["revision"], "active_revision": a["active"],
                                 "files": ["index.html", "manifest.json"]},
                         "connectors": [], "chats": chats, "coverage": {"complete": True, "truncated": False}}
        if action == "remove":
            a = APPS.get(body.get("app_id"))
            if a is None:
                return err(404, "fixture: no such app")
            if body.get("expected_revision") != a["revision"]:
                return err(409, "fixture: the app changed; refresh the catalog", current_revision=a["revision"])
            del APPS[body["app_id"]]
            changed(catalog_too=True)
            return 200, {"removed": True, "app_id": body["app_id"]}
        if action == "view_register":
            vid, app_id, binding = body.get("view_id"), body.get("app_id"), body.get("binding_id")
            a = APPS.get(app_id)
            if not (isinstance(vid, str) and UUID.fullmatch(vid)) or a is None:
                return err(404, "fixture: no such app")
            if a["active"] is None:
                return err(409, "fixture: publish this app before opening it")
            if binding is not None:
                ws = WORKSPACES.get(body.get("chat_id"))
                if not ws or not any(b["binding_id"] == binding and b["app_id"] == app_id for b in ws["bindings"]):
                    return err(404, "fixture: binding not found in this chat")
            N["view"] += 1
            VIEWS[vid] = {"view_id": vid, "app_id": app_id, "binding_id": binding, "chat_id": body.get("chat_id"),
                          "token": "fx-view-token-%04d" % N["view"], "generation": "fx-gen-%04d" % N["view"],
                          "revision": a["active"], "presence": {}}
            changed()
            v = VIEWS[vid]
            return 200, {"view_id": vid, "view_token": v["token"], "generation": v["generation"], "revision": v["revision"]}
        v = view_for(body)
        if v is None:
            return err(403, "fixture: unknown app view or token")
        if action == "view_unregister":
            del VIEWS[v["view_id"]]
            changed()
            return 200, {"ok": True}
        if action == "view_presence":
            v["presence"] = {k: bool(body.get(k)) for k in ("ready", "visible", "focused")}
            return 200, {"ok": True}
        if action in ("state_get", "state_set"):
            if body.get("app_id") != v["app_id"] or body.get("scope") != scope_json(v["binding_id"]):
                return err(403, "fixture: state scope does not match this view")
            st = state_of(v["app_id"], v["binding_id"])
            if action == "state_set":
                if body.get("expected_revision") != st["revision"] or "value" not in body:
                    return err(409, "fixture: state revision conflict", current_revision=st["revision"])
                st["revision"] += 1
                st["value"] = body["value"]
                journal("state_changed", {"app_id": v["app_id"], "scope": scope_json(v["binding_id"]),
                                          "revision": st["revision"], "view_id": v["view_id"]})
                changed()
            return 200, {"revision": st["revision"], "value": st["value"]}
        if action == "event_emit":
            data = {"app_id": v["app_id"], "channel": body.get("channel"), "data": body.get("data"),
                    "view_id": v["view_id"]}
            if v["binding_id"]:
                data["binding_id"] = v["binding_id"]
            journal("app_event", data)
            changed()
            return 200, {"ok": True, "seq": N["journal"]}
        if action == "action_request":
            act, rid = body.get("action_id"), body.get("request_id")
            if v["app_id"] != COUNTER or act not in ("double", "pulse"):
                return err(400, "fixture: unknown action %r" % (act,))
            if act == "double":
                st = state_of(v["app_id"], v["binding_id"])
                count = st["value"].get("count", 0) if isinstance(st["value"], dict) else 0
                st["value"], st["revision"] = {"count": count * 2}, st["revision"] + 1
                journal("state_changed", {"app_id": v["app_id"], "scope": scope_json(v["binding_id"]),
                                          "revision": st["revision"]})
                result = {"count": count * 2}
            else:
                N["pulse"] += 1
                SOURCES["pulse"] = {"app_id": COUNTER, "source_id": "pulse", "channel": "pulse",
                                    "generation": "fx-pulse", "seq": N["pulse"], "data": {"n": N["pulse"]}}
                result = {"n": N["pulse"]}
            changed()
            return 200, {"request_id": rid, "status": "completed", "result": result}
        if action == "context_stage":
            if not v["binding_id"] or not v["chat_id"]:
                return err(400, "fixture: pin this app to a chat before staging context")
            text = body.get("text")
            if not isinstance(text, str) or not text or len(text) > 8192:
                return err(400, "fixture: invalid context text")
            N["context"] += 1
            ctx = {"context_id": "a2f1c000-0000-4000-8000-%012d" % N["context"], "label": body.get("label") or "Notes",
                   "text": text, "captured_at": "2025-01-01T12:00:00Z", "app_id": v["app_id"],
                   "binding_id": v["binding_id"], "revision": v["revision"]}
            CONTEXTS.append(ctx)
            return 200, ctx
        if action == "capture_response":
            return 200, {"ok": True}
    return err(400, "fixture: unsupported app action %r" % (action,))


def apps_get(handler, url):
    m = re.fullmatch(r"v1/apps/([^/]+)/(document|published)", handler.route()[0] or "")
    if not m:
        return err(404, "fixture: no such route")
    app_id, kind = urllib.parse.unquote(m.group(1)), m.group(2)
    q = {k: v[0] for k, v in urllib.parse.parse_qs(url.query).items()}
    with F.LOCK:
        a = APPS.get(app_id)
        if a is None or a["active"] is None or q.get("revision") != a["active"]:
            return err(404, "fixture: this app revision is not published")
        if kind == "published":
            return 200, {"app_id": app_id, "revision": a["active"], "html": a["html"]}
        st = state_of(app_id, q.get("binding_id"))
        return 200, {"app_id": app_id, "revision": a["active"], "html": a["html"], "sources": [],
                     "manifest": a["manifest"], "state": {"revision": st["revision"], "value": st["value"]}}


def trajectory_get(handler, url):
    chat = urllib.parse.unquote((handler.route()[0] or "")[len("v1/trajectories/"):])
    with F.LOCK:
        if chat not in F.CHATS:
            return 404, {"detail": "fixture: no such trajectory"}
        return 200, {"id": chat, "title": F.CHATS[chat]["title"], "app_workspace": WORKSPACES.get(chat)}


def workspace_valid(ws):
    if not isinstance(ws, dict) or ws.get("schema_version") != 1 or not isinstance(ws.get("bindings"), list):
        return False
    ids = [b.get("binding_id") for b in ws["bindings"] if isinstance(b, dict)]
    return (len(ids) == len(ws["bindings"]) <= 32 and len(set(ids)) == len(ids)
            and all(isinstance(i, str) and UUID.fullmatch(i.lower()) for i in ids)
            and all(b.get("app_id") in APPS for b in ws["bindings"]) and isinstance(ws.get("layout"), dict))


def app_workspace_post(handler, body):
    m = re.fullmatch(r"v1/chats/([^/]+)/app-workspace", handler.route()[0] or "")
    if not m:
        return None
    chat = urllib.parse.unquote(m.group(1))
    with F.LOCK:
        if chat not in F.CHATS:
            return 404, {"detail": "fixture: chat not found"}
        current = WORKSPACES.get(chat)
        rev = current["revision"] if current else 0
        if body.get("type") != "set_app_workspace" or not workspace_valid(body.get("workspace")):
            return 400, {"detail": "fixture: invalid app workspace"}
        if body.get("expected_revision") != rev:
            return 409, {"detail": "fixture: app workspace changed", "current_revision": rev}
        WORKSPACES[chat] = dict(body["workspace"], revision=rev + 1)
        F.CHATS[chat]["params"]["app_workspace"] = WORKSPACES[chat]
        F.emit(F.CHATS[chat], "thread_updated", app_workspace=WORKSPACES[chat])
        return 200, {"app_workspace": WORKSPACES[chat]}


# -------------------------------------------------------------------------------------------- Browser

GLYPHS = {  # 5x7 rows, bit 4 is the left column
    "A": "0E11111F111111", "B": "1E11111E11111E", "C": "0E11101010110E", "D": "1E11111111111E",
    "E": "1F10101E10101F", "F": "1F10101E101010", "G": "0E11101711110F", "H": "1111111F111111",
    "I": "0E04040404040E", "J": "0702020202120C", "K": "11121418141211", "L": "1010101010101F",
    "M": "111B1515111111", "N": "11111915131111", "O": "0E11111111110E", "P": "1E11111E101010",
    "Q": "0E11111115120D", "R": "1E11111E141211", "S": "0F10100E01011E", "T": "1F040404040404",
    "U": "1111111111110E", "V": "11111111110A04", "W": "1111111515150A",
    "X": "11110A040A1111", "Y": "11110A04040404", "Z": "1F01020408101F", "0": "0E11131519110E",
    "1": "040C040404040E", "2": "0E11010204081F", "3": "1F02040201110E",
    "4": "02060A121F0202", "5": "1F101E0101110E", "6": "0608101E11110E", "7": "1F010204080808",
    "8": "0E11110E11110E", "9": "0E11110F01020C", " ": "00000000000000", ".": "00000000000C0C",
    ",": "000000000C0408", ":": "000C0C000C0C00", ";": "000C0C000C0408", "!": "04040404040004",
    "?": "0E110102040004", "-": "0000001F000000", "+": "0004041F040400", "=": "00001F001F0000",
    "/": "00010204081000", "\\": "00100804020100", "(": "02040808080402", ")": "08040202020408",
    "'": "04040800000000", '"': "0A0A0000000000", "#": "0A0A1F0A1F0A0A", "%": "18190204081303",
    "&": "0C12140815120D", "*": "0004150E150400", "<": "02040810080402",
    ">": "08040201020408", "_": "0000000000001F", "@": "0E11010D15150E", "[": "0E08080808080E",
    "]": "0E02020202020E", "|": "04040404040404", "\u2026": "00000000001500"}
UNKNOWN = "1F11111111111F"
WHITE, INK, MUTED, ACCENT, PANEL, LINE, GOOD = (b"\xff\xff\xff", b"\x1f\x29\x37", b"\x6b\x72\x80",
                                                b"\x25\x63\xeb", b"\xf1\xf5\xf9", b"\xcb\xd5\xe1", b"\x15\x80\x3d")
HOME = "https://fixture.test/"
BROWSER = {"running": False, "runtime": None, "starts": 0, "tabs": {}, "order": [], "active": None, "tabs_made": 0,
           "rev": 0, "map": 0, "frames": {}}


def jsround(x):
    return int(x + 0.5) if x >= 0 else -int(-x + 0.5)


def png(width, height, ops, scale):
    rows = [bytearray(WHITE * width) for _ in range(height)]

    def fill(x, y, w, h, color):
        x0, y0 = max(0, jsround(x * scale)), max(0, jsround(y * scale))
        x1, y1 = min(width, jsround((x + w) * scale)), min(height, jsround((y + h) * scale))
        if x1 > x0:
            run = color * (x1 - x0)
            for r in range(y0, y1):
                rows[r][x0 * 3:x1 * 3] = run

    for op in ops:
        if op[0] == "rect":
            fill(*op[1:])
        elif op[0] == "text":
            _, x, y, size, text, color = op
            for i, ch in enumerate(text.upper()):
                bits = GLYPHS.get(ch, UNKNOWN)
                for r in range(7):
                    v = int(bits[2 * r:2 * r + 2], 16)
                    for c in range(5):
                        if v & (16 >> c):
                            fill(x + (i * 6 + c) * size, y + r * size, size, size, color)
    raw = b"".join(b"\x00" + bytes(r) for r in rows)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xffffffff)

    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 1)) + chunk(b"IEND", b""))


def page(tab):
    """Title, draw ops and hit regions (CSS px, page coordinates) for the tab's current URL."""
    url, st, vw = tab["history"][tab["pos"]], tab["page"], tab["viewport"]["width"]
    ops, hits = [], []

    def text(x, y, s, size=2, color=INK):
        ops.append(("text", x, y, size, s, color))

    def button(x, y, label, action, color=ACCENT):
        w = len(label) * 12 + 24
        ops.append(("rect", x, y, w, 34, color))
        text(x + 12, y + 10, label, 2, WHITE)
        hits.append((x, y, w, 34, action))
        return x + w + 10

    def link(x, y, label, href):
        text(x, y, label, 2, ACCENT)
        ops.append(("rect", x, y + 16, len(label) * 12, 2, ACCENT))
        hits.append((x, y - 4, len(label) * 12, 24, ("go", href)))

    parsed = urllib.parse.urlsplit(url[len("view-source:"):] if url.startswith("view-source:") else url)
    if url == "about:blank":
        return "", [], []
    if url.startswith("view-source:"):
        text(24, 90, "View source is not available in the fixture.")
        link(24, 130, "Home", HOME)
        return "view-source", ops, hits
    if parsed.hostname != "fixture.test":
        text(24, 90, "Offline fixture page", 3)
        text(24, 130, (url[:60] + "\u2026") if len(url) > 61 else url, 2, MUTED)
        text(24, 160, "This fixture never contacts real sites.")
        link(24, 200, "Go to fixture home", HOME)
        return parsed.hostname or url, ops, hits
    path = parsed.path or "/"
    if path == "/counter":
        text(24, 84, "Counter", 3)
        text(24, 130, str(st["count"]), 8)
        x = button(24, 210, "-1", ("count", -1))
        x = button(x, 210, "+1", ("count", 1))
        button(x, 210, "Reset", ("count", 0), MUTED)
        link(24, 270, "Back to home", HOME)
        return "Counter - fixture", ops, hits
    if path == "/form":
        text(24, 84, "Sign-up form", 3)
        text(24, 130, "Name")
        focused = st["focus"] == "name"
        ops.append(("rect", 24, 152, 320, 40, ACCENT if focused else LINE))
        ops.append(("rect", 26, 154, 316, 36, WHITE))
        text(34, 166, (st["name"][-24:] + ("_" if focused else "")) or "Click to type", 2, INK if st["name"] or focused else MUTED)
        hits.append((24, 152, 320, 40, ("focus", "name")))
        ops.append(("rect", 24, 212, 22, 22, ACCENT if st["subscribe"] else LINE))
        if st["subscribe"]:
            text(28, 216, "X", 2, WHITE)
        text(56, 216, "Subscribe to updates")
        hits.append((24, 208, 300, 30, ("toggle", "subscribe")))
        button(24, 254, "Submit", ("submit", None))
        if st["submitted"]:
            text(24, 310, st["submitted"], 2, GOOD)
        link(24, 350, "Back to home", HOME)
        return "Form - fixture", ops, hits
    if path == "/long":
        text(24, 84, "Long page - scroll me", 3)
        link(24, 124, "Back to home", HOME)
        for i in range(1, 61):
            text(24, 150 + i * 30, "Row %02d of 60" % i, 2, INK if i % 2 else MUTED)
        return "Long page - fixture", ops, hits
    text(24, 84, "Fixture home", 3)
    text(24, 130, "A local, synthetic site for the native browser pane.", 2, MUTED)
    link(24, 170, "Counter page", HOME + "counter")
    link(24, 210, "Form page", HOME + "form")
    link(24, 250, "Long page", HOME + "long")
    link(24, 290, "An outside address", "https://example.com/")
    text(24, 340, "Clicks: %d  Keys: %d" % (st["clicks"], st["keys"]), 2, MUTED)
    return "Fixture home", ops, hits


def new_page_state():
    return {"count": 0, "name": "", "subscribe": False, "submitted": "", "focus": None, "scroll": 0, "clicks": 0, "keys": 0}


def make_tab(url, opened_by=None):
    BROWSER["tabs_made"] += 1
    tid = "fx-tab-%d" % BROWSER["tabs_made"]
    BROWSER["tabs"][tid] = {"id": tid, "history": [url], "pos": 0, "page": new_page_state(), "zoom": 1.0,
                            "viewport": {"width": 1280, "height": 800, "device_scale_factor": 1.0},
                            "owner": None, "owner_epoch": 0, "rev": 0, "map": 0, "input_rev": 0,
                            "opened_by": opened_by, "used": 0}
    BROWSER["order"].append(tid)
    bump(BROWSER["tabs"][tid], geometry=True)
    return tid


def bump(tab, geometry=False):
    BROWSER["rev"] += 1
    tab["rev"] = BROWSER["rev"]
    tab["used"] = BROWSER["rev"]
    if geometry:
        BROWSER["map"] += 1
        tab["map"] = BROWSER["map"]


def health(tab):
    return {"state": "ready", "reason": None, "pending_events": 0, "oldest_pending_ms": None,
            "revision": tab["input_rev"], "connection_epoch": BROWSER["starts"], "last_error": None}


def status(new_tab=None):
    tabs = []
    for tid in BROWSER["order"] if BROWSER["running"] else []:
        t = BROWSER["tabs"][tid]
        title = page(t)[0]
        tabs.append({"tab_id": tid, "url": t["history"][t["pos"]], "title": title, "active": tid == BROWSER["active"],
                     "name": None, "opened_by_chat": t["opened_by"], "last_chat": t["opened_by"],
                     "last_used_ms": (1735732800 + t["used"]) * 1000, "input": health(t), "zoom": t["zoom"]})
    out = {"project_id": F.PROJECT, "running": BROWSER["running"], "runtime_id": BROWSER["runtime"],
           "connected": BROWSER["running"], "busy": False,
           "active_tab": BROWSER["active"] if BROWSER["running"] else None, "tabs": tabs}
    if new_tab:
        out["new_tab_id"] = new_tab
    return out


def frame(tid):
    t = BROWSER["tabs"].get(tid) if BROWSER["running"] else None
    if t is None:
        return None
    vp = dict(t["viewport"])
    key = (t["rev"], t["map"], vp["width"], vp["height"], vp["device_scale_factor"], t["owner"], t["owner_epoch"])
    cached = BROWSER["frames"].get(tid)
    if cached and cached[0] == key:
        return cached[1]
    title, ops, _ = page(t)
    scale = min(vp["device_scale_factor"], 2.0)
    width, height = max(1, jsround(vp["width"] * scale)), max(1, jsround(vp["height"] * scale))
    scroll = t["page"]["scroll"]  # page content scrolls under a fixed banner
    shifted = [op[:2] + (op[2] - scroll,) + op[3:] for op in ops] + [
        ("rect", 0, 0, vp["width"], 56, PANEL), ("rect", 0, 56, vp["width"], 1, LINE),
        ("text", 20, 20, 2, "fixture.test - synthetic page, nothing loaded", MUTED)]
    payload = {"runtime_id": BROWSER["runtime"], "tab_id": tid, "url": t["history"][t["pos"]], "title": title,
               "mime": "image/png", "data": base64.b64encode(png(width, height, shifted, scale)).decode(),
               "width": width, "height": height, "viewport": vp, "spatial_input": True,
               "spatial_revision": "fx-sr-%d" % t["rev"], "mapping_id": "fx-map-%d" % t["map"],
               "owner_viewer_id": t["owner"], "owner_epoch": t["owner_epoch"]}
    BROWSER["frames"][tid] = (key, payload)
    return payload


def push(tid=None, closed=None):
    F.publish("browser.status", F.pscope(), "snapshot", status())
    for t in ([tid] if tid else []):
        payload = frame(t)
        if payload:
            F.publish("browser.frame", F.pscope(resource_id=t), "snapshot", payload)
    if closed:
        F.publish("browser.frame", F.pscope(resource_id=closed), "unavailable", {"code": "not_found"})


def fence(body):
    if not BROWSER["running"] or body.get("runtime_id") != BROWSER["runtime"]:
        return None, (409, {"code": "stale_runtime", "detail": "fixture: the browser runtime changed"})
    t = BROWSER["tabs"].get(body.get("tab_id"))
    if t is None:
        return None, (410, {"code": "tab_gone", "detail": "fixture: this tab is closed"})
    return t, None


def browser_start(handler, body):
    with F.LOCK:
        if not BROWSER["running"]:
            BROWSER["starts"] += 1
            BROWSER["running"], BROWSER["runtime"] = True, "fx-runtime-%d" % BROWSER["starts"]
            BROWSER["tabs"].clear()
            BROWSER["order"].clear()
            BROWSER["frames"].clear()
            BROWSER["active"] = make_tab(HOME)
            make_tab(HOME + "form", opened_by=F.CHAT)
        push(BROWSER["active"])
        return 200, status()


def browser_tab(handler, body):
    with F.LOCK:
        if not BROWSER["running"]:
            return 409, {"code": "not_running", "detail": "fixture: start the browser first"}
        if body.get("op") == "new":
            url = body.get("url") or "about:blank"
            if not isinstance(url, str):
                return 422, {"code": "invalid_request", "detail": "fixture: invalid url"}
            tid = make_tab(url)
            BROWSER["active"] = tid
            push(tid)
            return 200, status(new_tab=tid)
        if body.get("op") == "close":
            tid = body.get("tab_id")
            if tid not in BROWSER["tabs"]:
                return 410, {"code": "tab_gone", "detail": "fixture: this tab is closed"}
            del BROWSER["tabs"][tid]
            BROWSER["order"].remove(tid)
            BROWSER["frames"].pop(tid, None)
            if BROWSER["active"] == tid:
                BROWSER["active"] = BROWSER["order"][-1] if BROWSER["order"] else None
            push(closed=tid)
            return 200, status()
        return 422, {"code": "invalid_request", "detail": "fixture: unsupported tab op"}


def go(t, url):
    del t["history"][t["pos"] + 1:]
    t["history"].append(url)
    t["pos"] += 1
    t["page"]["focus"], t["page"]["scroll"] = None, 0
    bump(t, geometry=True)


def browser_navigate(handler, body):
    with F.LOCK:
        t = BROWSER["tabs"].get(body.get("tab_id")) if BROWSER["running"] else None
        if t is None:
            return 410, {"code": "tab_gone", "detail": "fixture: this tab is closed"}
        op, url = body.get("op"), body.get("url")
        if isinstance(url, str) and url and op is None:
            go(t, url)
        elif op in ("back", "forward") and 0 <= t["pos"] + (1 if op == "forward" else -1) < len(t["history"]):
            t["pos"] += 1 if op == "forward" else -1
            t["page"]["focus"], t["page"]["scroll"] = None, 0
            bump(t, geometry=True)
        elif op == "reload":
            bump(t)
        elif op not in ("back", "forward", "stop"):
            return 422, {"code": "invalid_request", "detail": "fixture: unsupported navigation"}
        BROWSER["active"] = t["id"]
        push(t["id"])
        return 200, status()


def browser_resize(handler, body):
    with F.LOCK:
        t, refusal = fence(body)
        if refusal:
            return refusal
        try:
            w, h, dsf = (float(body[k]) for k in ("width", "height", "device_scale_factor"))
            zoom = float(body.get("zoom", 1.0))
        except (KeyError, TypeError, ValueError):
            return 422, {"code": "invalid_request", "detail": "fixture: invalid pane size"}
        viewer = body.get("viewer_id")
        if not isinstance(viewer, str) or not viewer or min(w, h) < 1 or not (0.25 <= zoom <= 5) or dsf <= 0:
            return 422, {"code": "invalid_request", "detail": "fixture: invalid pane size"}
        if t["owner"] not in (None, viewer) and not body.get("claim"):
            return 200, {"applied": False, "reason": "pane_owned_by_another_viewer", "owner_epoch": t["owner_epoch"]}
        if t["owner"] != viewer:
            t["owner"], t["owner_epoch"] = viewer, t["owner_epoch"] + 1
        vp = {"width": jsround(w / zoom), "height": jsround(h / zoom), "device_scale_factor": dsf * zoom}
        if vp != t["viewport"] or zoom != t["zoom"]:
            t["viewport"], t["zoom"] = vp, zoom
        bump(t, geometry=True)
        push(t["id"])
        return 200, {"applied": True, "zoom": zoom, "owner_epoch": t["owner_epoch"]}


def browser_release(handler, body):
    with F.LOCK:
        t = BROWSER["tabs"].get(body.get("tab_id"))
        if t is not None and t["owner"] == body.get("viewer_id") and body.get("runtime_id") == BROWSER["runtime"]:
            t["owner"] = None
        return 200, {"ok": True}


def act(t, action):
    st, kind, arg = t["page"], action[0], action[1]
    if kind == "go":
        go(t, arg)
        return
    if kind == "count":
        st["count"] = st["count"] + arg if arg else 0
    elif kind == "focus":
        st["focus"] = arg
    elif kind == "toggle":
        st[arg] = not st[arg]
    elif kind == "submit":
        st["submitted"] = "Submitted: %s (subscribed: %s)" % (st["name"] or "anonymous", "yes" if st["subscribe"] else "no")
    bump(t)


def browser_input(handler, body):
    with F.LOCK:
        t, refusal = fence(body)
        if refusal:
            return refusal
        kind, st = body.get("kind"), t["page"]
        spatial = kind in ("pointer", "wheel") and body.get("events") != [] and not (
            kind == "pointer" and all(e.get("phase") == "up" and e.get("button") == "none" for e in body.get("events") or []))
        if spatial:
            sr, mid = body.get("spatial_revision"), body.get("mapping_id")
            if sr is not None and sr != "fx-sr-%d" % t["rev"]:
                return 409, {"code": "stale_frame", "detail": "fixture: the page changed since that frame"}
            if sr is None and mid != "fx-map-%d" % t["map"]:
                return 409, {"code": "stale_frame", "detail": "fixture: the page layout changed"}
        before = t["rev"]
        if kind == "pointer":
            if not isinstance(body.get("events"), list) or len(body["events"]) > 16:
                return 422, {"code": "invalid_request", "detail": "fixture: invalid pointer batch"}
            for e in body["events"]:
                if e.get("phase") == "up" and e.get("button") == "left":
                    x, y = float(e.get("x", -1)), float(e.get("y", -1)) + st["scroll"]
                    _, _, hits = page(t)
                    hit = next((a for hx, hy, hw, hh, a in hits if hx <= x < hx + hw and hy <= y < hy + hh), None)
                    st["clicks"] += 1
                    if hit:
                        act(t, hit)
                        break
                    if st["focus"]:
                        st["focus"] = None
                    bump(t)
        elif kind == "wheel":
            limit = 2000 if page(t)[0].startswith("Long") else 0
            st["scroll"] = int(max(0, min(limit, st["scroll"] + float(body.get("dy", 0)))))
            bump(t)
        elif kind == "text":
            text = body.get("text")
            if not isinstance(text, str):
                return 422, {"code": "invalid_request", "detail": "fixture: invalid text"}
            if st["focus"] == "name":
                st["name"] = (st["name"] + text)[:200]
                bump(t)
        elif kind == "key":
            key = body.get("key")
            st["keys"] += 1
            if st["focus"] == "name" and key == "Backspace":
                st["name"] = st["name"][:-1]
            elif st["focus"] == "name" and key == "Enter":
                act(t, ("submit", None))
            elif key == "Tab" and page(t)[0].startswith("Form"):
                st["focus"] = None if st["focus"] else "name"
            bump(t)
        else:
            return 422, {"code": "invalid_request", "detail": "fixture: unsupported input kind"}
        t["input_rev"] += 1
        if t["rev"] != before:
            push(t["id"])
        out = {"ok": True, "input_delivery": "sent", "runtime_id": BROWSER["runtime"], "tab_id": t["id"],
               "input": health(t)}
        if kind == "pointer":
            out["dropped_pointer_events"] = 0
        if body.get("report_default_prevented"):
            out["default_prevented"] = False
        return 202, out


def browser_copy(handler, body):
    with F.LOCK:
        t, refusal = fence(body)
        if refusal:
            return refusal
        st = t["page"]
        text = st["name"] if st["focus"] == "name" and st["name"] else None
        if text and body.get("action") == "cut":
            st["name"] = ""
            bump(t)
            push(t["id"])
        return 200, {"text": text, "html": None}


def browser_paste(handler, body):
    with F.LOCK:
        t, refusal = fence(body)
        if refusal:
            return refusal
        text = body.get("text")
        if not isinstance(text, str):
            return 422, {"code": "invalid_request", "detail": "fixture: invalid paste"}
        if t["page"]["focus"] == "name":
            t["page"]["name"] = (t["page"]["name"] + text)[:200]
            bump(t)
            push(t["id"])
        return 200, {"mode": "insert_text"}


# -------------------------------------------------------------------------------------------- Install

def chained(prefixes, prefix, fn):
    """A prefix hook that handles only what `fn` claims and defers everything else to later hooks."""
    def hook(handler, arg):
        out = fn(handler, arg)
        if out is not None:
            return out
        rest = handler.route()[0] or ""
        later = prefixes[prefixes.index((prefix, hook)) + 1:]
        nxt = next((f for p, f in later if rest.startswith(p)), None)
        return nxt(handler, arg) if nxt else (404, {"detail": "fixture: no such route"})
    return hook


def install(f):
    global F
    missing = [h for h in HOOKS if not hasattr(f, h)]
    if missing:
        raise RuntimeError("fixture.py lacks surface hooks: " + ", ".join(missing))
    F = f
    with f.LOCK:
        APPS.clear(), STATE.clear(), VIEWS.clear(), WORKSPACES.clear(), SOURCES.clear()
        del JOURNAL[:], CONTEXTS[:]
        seed_apps()
        f.PANELS.update({"apps.catalog": lambda s: catalog(), "apps.views": views_payload,
                         "browser.status": lambda s: status(), "browser.frame": lambda s: frame(s.get("resource_id"))})
        f.SCOPE_RULES.update({
            "apps.catalog": lambda s: not set(s) & {"chat_id", "resource_id", "variant"},
            "apps.views": views_rule,
            "browser.status": lambda s: not set(s) & {"chat_id", "resource_id", "variant"},
            "browser.frame": lambda s: "resource_id" in s and not set(s) & {"chat_id", "variant"}})
        f.EXTRA_POST.update({"v1/apps/commands": apps_command, "v1/browser/project/start": browser_start,
                             "v1/browser/project/tab": browser_tab, "v1/browser/project/navigate": browser_navigate,
                             "v1/browser/project/input": browser_input, "v1/browser/project/resize": browser_resize,
                             "v1/browser/project/viewer/release": browser_release,
                             "v1/browser/project/clipboard/copy": browser_copy,
                             "v1/browser/project/clipboard/paste": browser_paste})
        f.EXTRA_PREFIX_GET.append(("v1/apps/", apps_get))
        f.EXTRA_PREFIX_GET.append(("v1/trajectories/", trajectory_get))
        f.EXTRA_PREFIX_POST.append(("v1/chats/", chained(f.EXTRA_PREFIX_POST, "v1/chats/", app_workspace_post)))
    return {"apps": [a["manifest"]["name"] for a in APPS.values()], "browser": HOME}
