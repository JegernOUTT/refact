#!/usr/bin/env python3
"""Deterministic loopback-only Refact service for manual Apple UI smoke tests.

    python3 refact-agent/apple/Tests/Support/fixture.py --port 0   # prints URL, project URL, chat id
    python3 refact-agent/apple/Tests/Support/fixture.py --check    # protocol self-test, exit 0 or 1
    python3 refact-agent/apple/Tests/Support/fixture.py --interactive --port 0          # richer QA data
    python3 refact-agent/apple/Tests/Support/fixture.py --interactive --check           # its self-test

Mirrors a subset of the web event bus v1 (gui/src/services/refact/eventBus/protocol.ts,
client.ts; engine src/event_bus_core/hub.rs, refact-server http/routers/v1/event_bus.rs):
SSE `v1/event-bus` (hello, heartbeat, subscription_ack, topic_error, snapshot/delta/unavailable),
`v1/event-bus/control` (replace/reset, idempotent replay, stale 409) and `v1/event-bus/ack`, plus
`v1/auth/whoami`, `v1/chats`, `v1/chats/<id>/commands` (open_chat, user_message, abort,
set_params, set_params_versioned) and `v1/files/{read,open,browse}`, at `/` and `/p/fixture/`.
Binds 127.0.0.1 only. Never forwards requests or runs anything; every reply is canned text.

`--interactive` (opt-in; defaults and `--check` are unchanged) adds in-memory QA data: the Git, Agents,
Python and shared-workspace panels (`workspace.git`, `agents.status`, `python.workspace`, `v1/workspaces`),
a second reasoning-capable model, editable files saved through a version-guarded `v1/files/write`
(memory only, 409 on a stale mtime or digest), and a separate paused chat with a tool confirmation, a
Python approval and pending questions (`tool_decisions`, `python_approval_decision`, `answer_questions`).
If the optional sibling module `surfaces.py` exists it is installed with `surfaces.install(module)`.
"""
import argparse, base64, hashlib, importlib, importlib.util, json, os, queue, re, sys, threading, time
import urllib.error, urllib.parse, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROJECT, CHAT, MODEL, ROOT = "fixture", "5eed0000-0000-4000-8000-000000000001", "fixture/echo", "/fixture"
INCARNATION, T0 = "f1" * 16, 1735732800  # 2025-01-01T12:00:00Z
CHAT_TOPICS = {"chat.thread", "chat.collaboration", "chat.settings", "chat.submission", "chat.persistence", "chat.skills"}
LOCK = threading.RLock()
S = {"tick": 0, "conns": 0, "chats": 0, "msgs": 0, "delay": 0.08, "member": False, "heartbeat": 15.0,
     "epoch": "fx", "instance": "5eed0000-0000-4000-8000-000000000000", "interactive": False, "surfaces": None}
CONNS, SEQ, CHATS, CREATED, REQUESTS = {}, {}, {}, {}, set()
ZONE = {"name": "default", "send_to": ["cloud"]}
SVG = ('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 330 64" font-family="sans-serif" font-size="12">'
       '<rect x="4" y="16" width="96" height="32" rx="8" fill="#e0f2fe" stroke="#0369a1"/>'
       '<text x="18" y="36">connecting</text><path d="M100 32h18M210 32h18" stroke="#475569"/>'
       '<rect x="118" y="16" width="92" height="32" rx="8" fill="#dcfce7" stroke="#15803d"/>'
       '<text x="134" y="36">connected</text>'
       '<rect x="228" y="16" width="98" height="32" rx="8" fill="#fef3c7" stroke="#b45309"/>'
       '<text x="238" y="36">reconnecting</text></svg>')
FILES = {ROOT + "/README.md": "# Fixture project\n\nLoopback data for Apple UI smoke tests.\n",
         ROOT + "/Sources/Bus.swift": "struct Bus {\n  var revision = 0\n  mutating func ack() { revision += 1 }\n}\n",
         ROOT + "/Sources/tool.py": "def greet(name):\n    return f'hello {name}'\n",
         ROOT + "/docs/states.svg": SVG + "\n"}
LANG = {"md": "markdown", "swift": "swift", "py": "python", "svg": "xml"}
CAPS = {"caps_version": 1, "chat_default_model": MODEL, "chat_light_model": MODEL, "chat_model_2": "",
        "task_planner_agent_model": "", "chat_thinking_model": "", "chat_buddy_model": "",
        "metadata": {"features": []}, "chat_models": {MODEL: {
            "n_ctx": 128000, "name": "echo", "id": MODEL, "type": "chat", "enabled": True, "tokenizer": "fake",
            "supports_tools": True, "supports_multimodality": False, "supports_clicks": False,
            "supports_agent": True, "reasoning_effort_options": None, "supports_thinking_budget": False,
            "default_temperature": None}}}
EXPLAIN = """### How a chat resumes

1. The client opens `GET v1/event-bus` and waits for **hello**.
2. It posts `replace` with `chat.thread`; the ack bumps `subscription_revision`.
3. A fresh **snapshot** arrives, then ordered deltas.

| Frame | Carries |
|---|---|
| `snapshot` | thread, runtime, messages |
| `delta` | one chat event |

```swift
let ack = try await bus.control(replace: keys)
assert(ack.subscriptionRevision > revision)
```

```mermaid
sequenceDiagram
  participant App
  participant Engine
  App->>Engine: GET v1/event-bus
  Engine-->>App: hello
  App->>Engine: POST control (replace)
  Engine-->>App: subscription_ack, snapshot
```"""
CARD = """And a small HTML status card:

```html
<div style="font-family:sans-serif;padding:12px;border:1px solid #94a3b8;border-radius:10px">
  <strong>Event bus</strong> <span style="color:#15803d">&#9679; connected</span>
  <p style="margin:6px 0 0">revision 3 &middot; 12 topics</p>
</div>
```"""


def call(cid, i, name, args):
    return {"id": cid, "index": i, "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}


def say(role, content, **extra):
    return dict(role=role, content=content, **extra)


def tool(cid, text):
    return say("tool", text, tool_call_id=cid, tool_failed=False)


TRANSCRIPT = [
    say("user", "How does the event bus resume a chat? Show me the flow."),
    say("assistant", "Let me look at the bus sources first.", finish_reason="tool_calls", tool_calls=[
        call("call_cat", 0, "cat", {"paths": ROOT + "/Sources/Bus.swift"}),
        call("call_grep", 1, "search_pattern", {"pattern": "subscription_ack", "scope": "workspace"}),
        call("call_tree", 2, "tree", {"path": ROOT})]),
    tool("call_cat", FILES[ROOT + "/Sources/Bus.swift"]),
    tool("call_grep", "Sources/Bus.swift:3: mutating func ack() { revision += 1 }"),
    tool("call_tree", "fixture/\n  README.md\n  Sources/\n    Bus.swift\n    tool.py\n  docs/\n    states.svg"),
    say("assistant", EXPLAIN, finish_reason="stop"),
    say("user", "Draw the connection states as SVG and give me an HTML status card."),
    say("assistant", "Here are the connection states:\n\n```svg\n" + SVG + "\n```\n\n" + CARD, finish_reason="stop"),
    say("user", "Now run the bus tests and show the file you changed."),
    say("assistant", "Running the focused suite.", finish_reason="tool_calls", tool_calls=[
        call("call_test", 0, "shell", {"command": "swift test --filter BusTests", "workdir": ROOT}),
        call("call_show", 1, "cat", {"paths": ROOT + "/Sources/Bus.swift"})]),
    tool("call_test", "Test Suite 'BusTests' passed.\nExecuted 14 tests, with 0 failures in 0.812 seconds."),
    tool("call_show", FILES[ROOT + "/Sources/Bus.swift"]),
    say("assistant", "All **14** bus tests passed. `Bus.ack()` bumps the revision exactly once.",
        finish_reason="stop"),
]


def ts(tick):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(T0 + 60 * tick))


def pscope(**extra):
    return dict(kind="project", project_id=PROJECT, **extra)


def key_id(topic, scope):
    return json.dumps([topic, scope.get("project_id", "")] + [scope.get(k, "") for k in ("chat_id", "resource_id", "variant")])


def ctl(typ, payload):
    return {"v": 1, "topic": "_bus", "type": typ, "payload": payload}


def data(conn, key, typ, seq, payload):
    return {"v": 1, "topic": key["topic"], "scope": key["scope"], "epoch": S["epoch"], "seq": seq,
            "subscription_revision": conn["rev"], "type": typ, "payload": payload}


def add_chat(cid, title, msgs, state="idle"):
    S["tick"] += 1
    for i, m in enumerate(msgs):
        m.setdefault("message_id", "%s-%02d" % (cid[-4:], i))
    CHATS[cid] = {"id": cid, "title": title, "messages": msgs, "state": state, "params": {}, "rev": 1,
                  "created": S["tick"], "updated": S["tick"], "abort": False, "turn": threading.Lock(), "queue": [], "running": False}
    return CHATS[cid]


def seed():
    for n, title in enumerate(("Fix flaky login test", "Draft release notes", "Explain the build cache"), 3):
        add_chat("5eed0000-0000-4000-8000-%012d" % n, title, [say("user", title + "."), say("assistant", "Done.")])
    add_chat("5eed0000-0000-4000-8000-000000000002", "Nightly dependency audit",
             [say("user", "Audit dependencies nightly."), say("assistant", "Which registry should I check?")],
             state="waiting_user_input")
    add_chat(CHAT, "Event bus walkthrough", [dict(m) for m in TRANSCRIPT])


def revision(c):
    return "%s.%016x" % (INCARNATION, c["rev"])


def row(c):
    return {"id": c["id"], "title": c["title"], "created_at": ts(c["created"]), "updated_at": ts(c["updated"]),
            "model": c["params"].get("model", MODEL),
            "message_count": len(c["messages"]), "session_state": c["state"], "total_lines_added": 0,
            "total_lines_removed": 0, "tasks_total": 0, "tasks_done": 0, "tasks_failed": 0}


def activity():
    return {"chats": [{"id": c["id"], "title": c["title"], "updated_at_ms": (T0 + 60 * c["updated"]) * 1000,
                       "session_state": c["state"], "recovery_state": None, "schedule_count": 0,
                       "paused_schedule_count": 0} for c in CHATS.values() if c["state"] != "idle"]}


def history(variant):
    rows = [row(c) for c in sorted(CHATS.values(), key=lambda c: -c["updated"])]
    pages = {None: rows[:3], "page-2": rows[3:]}
    if variant not in pages:
        return None
    more = variant is None and len(rows) > 3
    return {"trajectories": pages[variant],
            "pagination": {"next_cursor": "page-2" if more else None, "has_more": more, "total_count": len(rows)}}


def thread_snapshot(c):
    thread = dict({"model_contract_version": 1, "id": c["id"], "title": c["title"], "model": MODEL,
                   "tool_use": "agent", "context_tokens_cap": None, "include_project_info": True,
                   "is_title_generated": True, "auto_approve_editing_tools": False,
                   "auto_approve_dangerous_commands": False}, **c["params"])
    runtime = {"code_mode": None, "recovery": None, "waiting_interruptible": False, "state": c["state"],
               "paused": False, "error": None, "queue_size": 0, "goal_active": False, "goal_turns_used": 0,
               "goal_tokens_used": 0, "goal_no_progress_turns": 0, "is_compressing": False,
               "pause_reasons": [], "queued_items": queue_rows(c)}
    runtime["queue_size"] = len(c["queue"])
    runtime.update(c.get("runtime", {}))  # only --interactive chats carry pauses and approvals
    if "goal" in c:
        runtime.update(goal_active=True, goal_status=c["goal"]["status"])
    pending = [q for q in c.get("questions", []) if q["status"] == "pending"]
    return {"chat_id": c["id"], "type": "snapshot", "thread": thread, "runtime": runtime,
            "messages": list(c["messages"]), "goal": c.get("goal"), "background_agents": [], "pending_questions": pending,
            "settings_revision": revision(c), "engine_instance_id": S["instance"],
            "history": {"start": c.get("history_start", 0), "revision": "fx-h1"}}


def entry(p):
    f = p in FILES
    return {"name": p.rsplit("/", 1)[1], "path": p, "kind": "file" if f else "dir",
            "size": len(FILES[p].encode()) if f else None, "privacy_zone": ZONE}


def listing(path):
    path = path.rstrip("/")
    names = {p[len(path) + 1:].split("/")[0] for p in FILES if p.startswith(path + "/")}
    entries = sorted((entry(path + "/" + n) for n in names), key=lambda e: (e["kind"] != "dir", e["name"]))
    return {"path": path, "entries": entries, "truncated": False} if names else None


def files_query(variant):
    kind, _, enc = variant.partition("-")
    try:
        q = json.loads(base64.urlsafe_b64decode(enc + "=" * (-len(enc) % 4)))
    except ValueError:
        return None
    return (kind, q) if kind in ("tree", "search") and isinstance(q, dict) else None


def files_payload(variant):
    kind, q = files_query(variant) if variant else ("tree", {})
    if kind == "tree":
        return listing(q["path"]) if q.get("path") else {"path": "", "entries": [entry(ROOT)], "truncated": False}
    hits = [entry(p) for p in FILES if str(q.get("q", "")).lower() in p.lower()][:int(q.get("limit") or 50)]
    return {"entries": [dict(e, root=ROOT, relative_path=e["path"][len(ROOT) + 1:]) for e in hits],
            "truncated": False, "index_state": "ready", "complete": True}


STATIC = {
    "engine.identity": lambda: {"kind": "worker", "instance_id": S["instance"], "project_id": PROJECT, "version": "fixture"},
    "worker.health": lambda: {"state": "ready", "instance_id": S["instance"]},
    "workspace.roots": lambda: {"workspace_roots": [ROOT], "project_root": ROOT},
    "catalog.caps": lambda: {"schema_version": 1, "sections": {"caps": CAPS}},
    "chat.activity": activity,
    "notifications": lambda: {"notifications": S.get("alerts", [])},
    "apps.catalog": lambda: {"apps": [], "diagnostics": []},
    "browser.status": lambda: {"project_id": PROJECT, "running": False, "connected": False, "tabs": []},
}


def projection(key):
    t, s = key["topic"], key["scope"]
    c = CHATS.get(s.get("chat_id"))
    if t == "chat.thread":
        return thread_snapshot(c)
    if t == "chat.collaboration":
        return {"revision": c.get("discussion", {}).get("revision", 0), "presence": 0}
    if t == "chat.persistence":
        return {"incarnation": INCARNATION, "live_version": c["rev"], "saved_version": c["rev"],
                "pending_since": None, "status": "saved"}
    if t == "history.list":
        return history(s.get("variant"))
    if t == "workspace.files":
        return files_payload(s.get("variant"))
    if t in PANELS:
        return PANELS[t](s)
    return STATIC[t]() if t in STATIC else None  # every other topic reports `unavailable`


def snapshot(conn, kid, key):
    seq, payload = str(SEQ.get(kid, 0)), projection(key)
    if payload is None:
        return data(conn, key, "unavailable", seq, {"code": "unavailable"})
    if key["topic"] == "chat.thread":
        payload["seq"] = seq
    return data(conn, key, "snapshot", seq, payload)


def publish(topic, scope, typ, payload):
    kid = key_id(topic, scope)
    SEQ[kid] = SEQ.get(kid, 0) + 1
    seq = str(SEQ[kid])
    if topic == "chat.thread":
        payload = dict(payload, seq=seq)  # chat events carry the frame seq, as the engine does
    for conn in CONNS.values():
        if kid in conn["subs"]:
            conn["q"].put(data(conn, conn["subs"][kid], typ, seq, payload))


def emit(c, typ, **fields):
    publish("chat.thread", pscope(chat_id=c["id"]), "delta", dict(chat_id=c["id"], type=typ, **fields))


def set_state(c, state):
    S["tick"] += 1
    c["state"], c["updated"] = state, S["tick"]
    emit(c, "runtime_updated", state=state, code_mode=None, waiting_interruptible=False, goal_active=c.get("goal", {}).get("active", False),
         goal_turns_used=0, goal_tokens_used=0, goal_no_progress_turns=0, is_compressing=False)
    publish("history.list", pscope(), "delta", dict(row(c), type="updated"))
    publish("chat.activity", pscope(), "snapshot", activity())


def check(item):
    if not isinstance(item, dict) or not isinstance(item.get("topic"), str) or not isinstance(item.get("scope"), dict):
        return None, "invalid_control"
    t, s = item["topic"], item["scope"]
    if (S.get("login") in ("engine", "daemon") and t in ("history.list", "chat.activity", "notifications")
            and s.get("resource_id") != "f1" * 16):
        return None, "invalid_scope"
    rule = SCOPE_RULES.get(t, lambda s: (t in CHAT_TOPICS) == ("chat_id" in s))
    if (s.get("kind") != "project" or s.get("project_id") != PROJECT or not rule(s)
            or set(s) - {"kind", "project_id", "chat_id", "resource_id", "variant"}
            or any(not isinstance(v, str) or not v for v in s.values())
            or (t == "workspace.files" and "variant" in s and files_query(s["variant"]) is None)):
        return None, "invalid_scope"
    if "chat_id" in s and s["chat_id"] not in CHATS:
        return None, "not_found"
    return key_id(t, s), None


def control(body):
    with LOCK:
        conn = CONNS.get(body.get("connection_id"))
        if conn is None:
            return 404, {"code": "not_found"}
        rid, replace, reset = body.get("request_id"), body.get("replace"), body.get("reset")
        if (type(rid) is not int or rid < 1 or (replace is None and reset is None)
                or not all(isinstance(x, list) for x in (replace or [], reset or []))):
            return 400, {"code": "invalid_control"}
        if conn["last"] == body:
            return 200, {"request_id": rid, "subscription_revision": conn["rev"]}
        if conn["last"] and conn["last"]["request_id"] >= rid:
            return 409, {"code": "stale_request"}
        wanted, resets = {}, []
        for item, is_reset in [(i, False) for i in replace or []] + [(i, True) for i in reset or []]:
            kid, code = check(item)
            if code:
                if code == "not_found":
                    conn["q"].put(ctl("topic_error", {"topic": item["topic"], "scope": item["scope"],
                                                      "code": code, "request_id": rid}))
                return (404 if code == "not_found" else 400), {"code": code}
            pool = wanted if replace is not None else conn["subs"]
            if (kid in resets or kid not in pool) if is_reset else kid in wanted:
                return 400, {"code": "invalid_control"}
            (resets.append(kid) if is_reset else wanted.__setitem__(kid, item))
        old = conn["subs"]
        if replace is not None:
            conn["subs"] = {kid: {"topic": i["topic"], "scope": i["scope"]} for kid, i in wanted.items()}
        conn["rev"] += 1
        conn["last"] = body
        ack = {"request_id": rid, "subscription_revision": conn["rev"]}
        conn["q"].put(ctl("subscription_ack", ack))
        for kid, key in conn["subs"].items():
            cursor = wanted.get(kid, {}).get("cursor")
            current = (cursor == {"epoch": S["epoch"], "seq": str(SEQ.get(kid, 0))}
                       and key["topic"] not in CHAT_TOPICS and "variant" not in key["scope"])
            if kid in resets or (kid not in old and not current):
                conn["q"].put(snapshot(conn, kid, key))
        return 200, ack


def text_of(content):
    if isinstance(content, str):
        return content
    return "\n".join(p.get("text") or p.get("m_content") or "" for p in content or [] if isinstance(p, dict))


def queue_rows(c):
    return [{k: v for k, v in item.items() if k not in ("raw", "client_message_id")} for item in c["queue"]]


def queue_event(c):
    emit(c, "queue_updated", queued_items=queue_rows(c), queue_size=len(c["queue"]))


def start_reply(c, item):
    c["running"], c["abort"] = True, False
    threading.Thread(target=run_reply, args=(c, item["raw"], item["content"], item.get("client_message_id")), daemon=True).start()


def run_reply(c, content, text, message_id=None):
    with c["turn"]:
        with LOCK:
            S["msgs"] += 1
            user = say("user", content, message_id="fx-%04d" % S["msgs"])
            if message_id:
                user["client_message_id"] = message_id
            c["messages"].append(user)
            emit(c, "message_added", message=user, index=len(c["messages"]) - 1)
            if c["title"] == "New chat":
                c["title"] = " ".join(text.split())[:40]
                emit(c, "thread_updated", title=c["title"])
            set_state(c, "generating")
            S["msgs"] += 1
            mid, n = "fx-%04d" % S["msgs"], len(c["messages"])
            emit(c, "stream_started", message_id=mid)
        clip = " ".join(text.split())[:80]
        p = c["params"]
        setup = ("- Settings: model `%s`, reasoning %s.\n" % (
            p.get("model", MODEL), p.get("reasoning_effort") or (
                "on" if p.get("boost_reasoning") else "off"))) if S["interactive"] else ""
        words = ("**Fixture reply** to \u201c%s\u201d.\n\n- No model was called and nothing ran.\n%s"
                 "- This is message %d in the chat.\n\n```text\n%s\n```" % (clip, setup, n + 1, clip)).split(" ")
        slow = S["interactive"] and text.lower().startswith("slow stream")
        if slow:
            words = ("**Stream started** with a partial answer.\n\n" +
                     "".join("- Checkpoint %d has been received.\n" % i for i in range(1, 130)) +
                     "\nStream complete.").split(" ")
        out = ""
        for i in range(0, len(words), 5):
            time.sleep(0.65 if slow else S["delay"])
            with LOCK:
                if c["abort"]:
                    break
                piece = " ".join(words[i:i + 5]) + (" " if i + 5 < len(words) else "")
                out += piece
                emit(c, "stream_delta", message_id=mid, ops=[{"op": "append_content", "text": piece}])
        with LOCK:
            reason = "abort" if c["abort"] else "stop"
            emit(c, "stream_finished", message_id=mid, finish_reason=reason)
            if out:
                c["messages"].append(say("assistant", out, message_id=mid, finish_reason=reason))
                emit(c, "message_added", message=c["messages"][-1], index=len(c["messages"]) - 1)
            else:
                emit(c, "message_removed", message_id=mid)
            if text == "Alert smoke" and S["interactive"]:
                for event in [dict(type="task_done", chat_id=c["id"], tool_call_id=mid, summary="Synthetic report"),
                              dict(type="ask_questions", chat_id=DECIDE, tool_call_id="call_ask",
                                   questions=CHATS[DECIDE]["questions"][0]["questions"], asked_at_ms=(T0 + 600) * 1000)]:
                    S.setdefault("alerts", []).append(event)
                    publish("notifications", pscope(), "delta", event)
                    publish("notifications", pscope(), "delta", event)
            set_state(c, "idle")
            c["running"] = False
            if c["queue"]:
                item = c["queue"].pop(0)
                queue_event(c)
                start_reply(c, item)


def apply(c, rid, patch):
    c["params"].update(patch)
    c["title"] = patch.get("title", c["title"])
    c["rev"] += 1
    emit(c, "thread_updated", settings_revision=revision(c), **patch)
    emit(c, "ack", client_request_id=rid, accepted=True, result={"applied": True})


def command(cid, body):
    t, rid = body.get("type"), body.get("client_request_id")
    with LOCK:
        c = CHATS.get(cid)
        if c is None:
            return 404, {"detail": "fixture: chat not found"}
        if not isinstance(rid, str) or not rid:
            return 400, {"detail": "client_request_id is required"}
        if t == "open_chat":
            return 200, {"status": "existing", "client_request_id": rid, "settings_revision": revision(c),
                         "incarnation": INCARNATION}
        if t == "user_message":
            if rid in REQUESTS:
                return 200, {"status": "duplicate", "client_request_id": rid}
            text = text_of(body.get("content"))
            if not text.strip():
                return 400, {"detail": "message content is empty"}
            if S["interactive"] and text == "Uncertain delivery":
                if "trial" not in c:
                    c["trial"] = (rid, body.get("client_message_id"))
                    return 409, {"code": "outcome_unknown"}
                if not body.get("client_message_id") or c["trial"] != (rid, body.get("client_message_id")):
                    return 400, {"detail": "Changed retry identity"}
                del c["trial"]
            REQUESTS.add(rid)
            item = dict(client_request_id=rid, command_type="user_message", priority=body.get("priority") is True,
                        preview=text[:120], content=text, raw=body["content"])
            if body.get("client_message_id"):
                item["client_message_id"] = body["client_message_id"]
            if c["running"]:
                c["queue"].append(item)
                c["queue"].sort(key=lambda row: not row["priority"])
                queue_event(c)
            else:
                start_reply(c, item)
            return 202, {"status": "queued", "client_request_id": rid}
        if t in ("set_goal", "update_goal") and S["interactive"]:
            if t == "set_goal":
                if "goal" in c or not body.get("content"):
                    return 409, {"detail": "Goal refused"}
                c["goal"] = dict(content=body["content"], version=1, active=True, status="active", progress={}, budget={})
            elif "goal" not in c:
                return 409, {"detail": "Missing goal"}
            elif body.get("note"):
                c["goal"]["content"] += "\n" + body["note"]
            if "plan" in body:
                plan = c["goal"].setdefault("plan", dict(content="", version=1))
                plan["content"] += body["plan"].get("content") or "\n" + body["plan"]["note"]
            emit(c, "runtime_updated", state=c["state"], goal_projection={"goal": c["goal"]}, goal_active=True)
            return 202, {"status": "accepted"}
        if t == "goal_control" and "goal" in c:
            state = {"pause": "paused", "resume": "active", "stop": "stopped"}.get(body.get("action"))
            if not state:
                return 400, {"detail": "unknown goal control"}
            c["goal"]["status"] = state
            emit(c, "runtime_updated", state=c["state"], goal_status=state, goal_active=True)
            return 202, {"status": "accepted", "client_request_id": rid}
        if t == "abort":
            c["abort"] = True
            emit(c, "ack", client_request_id=rid, accepted=True, result={"aborted": True})
            return 202, {"status": "accepted"}
        if t == "set_params" and isinstance(body.get("patch"), dict):
            patch = body["patch"]
            if S["interactive"] and "worktree_id" in patch:
                rows = PANELS["workspace.worktrees"]({})["list"]["worktrees"]
                valid = [r["meta"] for r in rows if not r["meta"]["stale"] and r["meta"]["kind"] == "chat"]
                match = next((row for row in valid if row["id"] == patch["worktree_id"]), None)
                if not match:
                    return 409, {"detail": "unavailable checkout"}
                patch = {"worktree": match}
            apply(c, rid, patch)
            if set(patch) <= {"auto_approve_dangerous_commands", "auto_approve_editing_tools"}:
                return 200, {"status": "applied", "settings_revision": revision(c)}
            return 202, {"status": "accepted"}
        m = body.get("mutation")
        if t == "set_params_versioned" and isinstance(m, dict) and isinstance(m.get("patch"), dict):
            if m.get("expected_revision") != revision(c):
                return 409, {"status": "settings_conflict", "current_revision": revision(c)}
            if "mode" in m["patch"]:
                return 400, {"detail": "Unsupported field"}
            apply(c, rid, m["patch"])
            done = {"mutation_id": m.get("mutation_id"), "status": "applied", "result_revision": revision(c),
                    "current_revision": revision(c)}
            return 200, {"status": "applied", "client_request_id": rid, "settings": done}
        if t in DECISIONS:
            for k, v in (("decided", set()), ("runtime", {}), ("questions", [])):
                c.setdefault(k, v)
            return DECISIONS[t](c, rid, body)
    return 400, {"detail": "fixture: unsupported command %r" % (t,)}


def create(body):
    rid = body.get("client_request_id")
    if not isinstance(rid, str) or not rid:
        return 400, {"detail": "client_request_id is required"}
    with LOCK:
        if rid not in CREATED:
            S["chats"] += 1
            c = add_chat("00000000-0000-4000-8000-%012x" % (0x100 + S["chats"]), body.get("title") or "New chat", [])
            CREATED[rid] = c["id"]
            publish("history.list", pscope(), "delta", dict(row(c), type="created"))
        c = CHATS[CREATED[rid]]
        return 200, {"status": "created", "chat_id": c["id"], "settings_revision": revision(c), "client_request_id": rid}


# --- Opt-in `--interactive` QA data. Everything stays in memory: nothing is written to disk, nothing runs. ---
# Extension points (also used by the optional sibling `surfaces.py`): STATIC[topic]() and PANELS[topic](scope)
# return payloads, SCOPE_RULES[topic](scope) accepts extra scope keys, EXTRA_GET/EXTRA_POST[route] and
# EXTRA_PREFIX_GET/EXTRA_PREFIX_POST [(prefix, fn)] answer fn(handler, url_or_body) -> (status, body[, ctype]).
PANELS, SCOPE_RULES, DECISIONS, EXTRA_GET, EXTRA_POST, MTIME = {}, {}, {}, {}, {}, {}
EXTRA_PREFIX_GET, EXTRA_PREFIX_POST = [], []
REASONER = "fixture/reasoner"
DECIDE, CHILD, CHILD2 = ("5eed0000-0000-4000-8000-0000000000%02d" % n for n in (10, 11, 12))
DECISION_VALUES = {"allow_once", "allow_for_run", "allow_for_chat", "deny", "stop"}
GIT = {"staged": [("Sources/Bus.swift", "modified")], "unstaged": [("docs/states.svg", "modified")],
       "untracked": [("notes/plan.md", "untracked")]}
AGENTS = [{"child_chat_id": CHILD, "parent_chat_id": CHAT, "title": "Audit the lockfile", "status": "running",
           "progress": "Checked 41 of 63 packages; no advisories so far."},
          {"child_chat_id": CHILD2, "parent_chat_id": CHAT, "title": "Summarize CI flakes", "status": "completed",
           "progress": "3 flaky tests found, all in BusTests reconnect cases."},
          {"child_chat_id": "", "parent_chat_id": CHAT, "title": "Draft migration notes", "status": "queued",
           "progress": None}]
RUNS = {CHAT: [{"run_id": "run-3", "description": "Plot reconnect latency per attempt", "status": "background",
                "code_preview": "plot(latency)"},
               {"run_id": "run-2", "description": "Parse bus frames from the log", "status": "failed",
                "code_preview": "frames = parse(log)"},
               {"run_id": "run-1", "description": None, "status": "completed",
                "code_preview": "print(len(frames), 'frames')"}]}
ARTIFACTS = {CHAT: [{"rel_path": "latency.svg"}, {"rel_path": "frames.csv"}]}


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def git_panel(scope):
    rows = lambda pairs: [{"relative_path": r, "status": s.upper()} for r, s in pairs]
    unstaged = dict(GIT["unstaged"])
    unstaged.update((p[len(ROOT) + 1:], "modified") for p in MTIME)  # files saved in this session
    return {"roots": [{"root": ROOT, "branch": "main", "ahead": 1, "behind": 0, "staged": rows(GIT["staged"]),
                       "unstaged": rows(sorted(unstaged.items())), "untracked": rows(GIT["untracked"]),
                       "conflicted": []}]}


def agents_panel(scope):
    chat = scope.get("chat_id")
    return [dict(a) for a in AGENTS if chat is None or a["parent_chat_id"] == chat]


def python_panel(scope):
    chat = scope["chat_id"]
    return {"chat_id": chat, "runs": [dict(r) for r in RUNS.get(chat, [])],
            "artifacts": [dict(a) for a in ARTIFACTS.get(chat, [])]}


def workspaces(handler, url):
    if not handler.headers.get("x-refact-workspace-caller"):
        return 403, {"detail": "fixture: x-refact-workspace-caller is required"}
    anchor = "chat:" + CHAT
    leaf = lambda node, *ids: {"kind": "leaf", "id": node, "tabIds": list(ids), "activeTabId": ids[0]}
    split = {"kind": "split", "id": "n1", "dir": "row", "sizes": [0.6, 0.4], "children": [
        leaf("n2", anchor, "chat:" + CHILD), leaf("n3", "file:" + ROOT + "/README.md")]}
    board = {"tabs": [anchor, "chat:" + DECIDE], "activeTabId": anchor,
             "groups": {anchor: {"root": split, "focusedLeafId": "n2"}}}
    return 200, {"workspaces": [{"id": "ws-review", "name": "Release review", "revision": 1, "layout": board},
                                {"id": "ws-empty", "name": "Scratch", "revision": 1,
                                 "layout": {"tabs": [], "activeTabId": None, "groups": {}}}]}


def refresh(*topics):
    """Re-publish a snapshot to every subscribed key of these topics."""
    with LOCK:
        keys = {kid: key for conn in CONNS.values() for kid, key in conn["subs"].items() if key["topic"] in topics}
        for key in keys.values():
            payload = projection(key)
            if payload is not None:
                publish(key["topic"], key["scope"], "snapshot", payload)


def write_file(handler, body):
    path, content, em, ed = (body.get(k) for k in ("path", "content", "expected_mtime_ms", "expected_digest"))
    if not isinstance(path, str) or not isinstance(content, str):
        return 400, {"detail": "fixture: path and content are required"}
    if (em is None and ed is None) or isinstance(em, bool) or not isinstance(em, (int, float, type(None))):
        return 400, {"detail": "fixture: expected_mtime_ms or expected_digest is required"}
    with LOCK:
        if path not in FILES:
            return 404, {"detail": "fixture: no such file"}
        if len(content.encode()) > 1024 * 1024:
            return 413, {"detail": "fixture: content exceeds the 1 MiB edit limit"}
        if "fixtureConflict" in content:
            return 409, {"code": "conflict", "detail": "Synthetic version change"}
        if "fixtureRetry" in content and not S.get("retry_write"):
            S["retry_write"] = True
            return 503, {"detail": "Synthetic temporary error"}
        mtime, current = MTIME.get(path, T0 * 1000), digest(FILES[path])
        if (em is not None and em != mtime) or (ed is not None and ed != current):
            return 409, {"code": "conflict", "detail": "fixture: the file changed since it was read",
                         "mtime_ms": mtime, "digest": current}
        FILES[path], MTIME[path] = content, mtime + 1000
        refresh("workspace.files", "workspace.git")
        return 200, {"path": path, "size": len(content.encode()), "mtime_ms": MTIME[path], "digest": digest(content)}


def settle(c, rid, result):
    """Ack a decision; when nothing is left pending the chat resumes, says so and goes idle."""
    emit(c, "ack", client_request_id=rid, accepted=True, result=result)
    rt = c["runtime"]
    if rt.get("pause_reasons") or rt.get("python_approvals") or any(q["status"] == "pending" for q in c["questions"]):
        return
    c["runtime"] = {}
    note(c, say("assistant", "Thanks, every decision is in. The fixture recorded them; nothing ran.",
                finish_reason="stop"))
    set_state(c, "idle")


def note(c, message):
    S["msgs"] += 1
    message.setdefault("message_id", "fx-%04d" % S["msgs"])
    c["messages"].append(message)
    emit(c, "message_added", message=message, index=len(c["messages"]) - 1)


def duplicate(rid):
    return 200, {"status": "duplicate", "client_request_id": rid}


def tool_decisions(c, rid, body):
    pauses = {r["tool_call_id"]: r for r in c["runtime"].get("pause_reasons", [])}
    items = body.get("decisions")
    if (not isinstance(items, list) or not items or not all(
            isinstance(d, dict) and isinstance(d.get("accepted"), bool) for d in items)):
        return 400, {"detail": "fixture: decisions must list tool_call_id and accepted"}
    if rid in c["decided"]:
        return duplicate(rid)
    if any(d.get("tool_call_id") not in pauses for d in items):
        return 409, {"detail": "fixture: no pending confirmation for that tool call"}
    c["decided"].add(rid)
    for d in items:
        cmd = pauses.pop(d["tool_call_id"])["command"]
        note(c, tool(d["tool_call_id"], ("Approved `%s`; the fixture did not run it." if d["accepted"]
                                         else "The user denied `%s`.") % cmd))
    c["runtime"]["pause_reasons"] = list(pauses.values())
    if not pauses:
        c["runtime"]["paused"] = False
        emit(c, "pause_cleared")
    settle(c, rid, {"decisions": len(items)})
    return 202, {"status": "accepted", "client_request_id": rid}


def python_decision(c, rid, body):
    approvals = c["runtime"].get("python_approvals", [])
    req = next((a for a in approvals if a["request_id"] == body.get("request_id")), None)
    if body.get("decision") not in DECISION_VALUES:
        return 400, {"detail": "fixture: unknown decision"}
    if rid in c["decided"]:
        return duplicate(rid)
    if req is None:
        return 409, {"detail": "fixture: no pending approval with that request_id"}
    c["decided"].add(rid)
    c["runtime"]["python_approvals"] = [a for a in approvals if a is not req]
    emit(c, "python_approval_resolved", request_id=req["request_id"], decision=body["decision"])
    settle(c, rid, {"decision": body["decision"]})
    return 202, {"status": "accepted", "client_request_id": rid}


def answer_questions(c, rid, body):
    qset = next((q for q in c["questions"] if q["tool_call_id"] == body.get("tool_call_id")), None)
    answers = body.get("answers")
    if not isinstance(answers, list) or not answers:
        return 400, {"detail": "fixture: answers are required"}
    if rid in c["decided"]:
        return duplicate(rid)
    if qset is None or qset["status"] != "pending" or body.get("asked_at_ms") != qset["asked_at_ms"]:
        return 409, {"detail": "fixture: those questions are no longer pending"}
    c["decided"].add(rid)
    qset["status"] = "answered"
    note(c, tool(qset["tool_call_id"], "Answers: " + json.dumps(answers, sort_keys=True)))
    publish("chat.thread", pscope(chat_id=c["id"]), "delta", thread_snapshot(c))  # drops the answered set
    settle(c, rid, {"answered": len(answers)})
    return 202, {"status": "accepted", "client_request_id": rid}


def submit_response(c, rid, body):
    response = body.get("response")
    if not isinstance(response, dict) or body.get("priority") is not True:
        return 400, {"detail": "missing priority response"}
    answers = response.get("answers")
    if answers != [{"id": "notify", "answer": False, "disposition": "answered", "explanation": ""}]:
        return 400, {"detail": "test requires an explicit No"}
    return answer_questions(c, rid, dict(body, answers=answers))


PAGE_REQUEST = threading.Event()
PAGE_RELEASE = threading.Event()


def rich_history_entry(i):
    group, slot = divmod(i, 16)
    calls = [call(f"run-{group}-{n}", n, "cat" if n % 2 else "shell",
                  {"paths": [f"/fixture/Build{n}.swift"]} if n % 2 else {"command": f"test build {n}"}) for n in range(9)]
    if slot == 0:
        item = say("user", f"Compare **revision {group}** and explain the results.")
    elif slot == 1:
        item = say("assistant", "", finish_reason="tool_calls", tool_calls=calls)
    elif slot <= 10:
        item = tool(calls[slot - 2]["id"], f"Batch {group} · synthetic output\n" + "Test passed.\n" * 36)
    else:
        if slot == 11:
            source = "\n".join(f"let result{j} = compare({group}, {j}, with: previous)" for j in range(112))
            text = f"### Build {group}\n\n" + ("The **checks passed** for `Build.swift`. Keep the previous report.\n\n" * 40)
            text += f"```swift\n{source}\n```\n\nEnd of listing {group}."
        elif slot in (12, 14):
            return say("user", f"Show the {'timeline' if slot == 12 else 'previews'} for {group}.", message_id=f"rich-{i}")
        elif slot == 13:
            text = f"### Timeline {group}\n\n" + EXPLAIN
        else:
            text = f"### Results {group}\n\n{CARD}\n\n```svg\n{SVG}\n```\n\nBatch {group} complete."
        item = say("assistant", text, finish_reason="stop")
    return dict(item, message_id=f"rich-{i}")


def history_entry(i):
    if i < 2048 and i % 4 == 1:
        return say("assistant", f"Report {i}\n\n" + ("The **checks passed** for `Build.swift`. " * (2 + i % 11)),
                   message_id=f"history-{i}", finish_reason="stop")
    return say("user", f"Line {i}.", message_id=f"history-{i}")


def seed_interactive():
    add_chat(CHAT[:-2] + "23", "Read a long request", [
        say("user", "Check this line. " * 27 + "End of request.")])["updated"] = 0
    add_chat(CHAT[:-2] + "24", "Attached report", [
        say("user", [{"m_type": "attachment", "m_content": json.dumps({"name": "report.md"})}])])["updated"] = 0
    add_chat(CHAT[:-2] + "25", "Read a long paste", [
        say("user", "\n".join(f"Entry {i}" for i in range(1, 121)))])["updated"] = 0
    transcript = []
    for i in range(1, 73):
        command_id = f"read-{i}"
        source = "\n".join(f"let entry{j} = lookup({i}, {j})" for j in range(12))
        transcript.extend([
            say("user", f"Compare **build {i}** and check the simulator results."),
            say("assistant", "", finish_reason="tool_calls",
                tool_calls=[call(command_id, 0, "cat", {"paths": [f"/fixture/Build{i}.swift"]})]),
            tool(command_id, source),
            say("assistant", f"### Report {i}\n\nThe **checks passed** for `Build{i}.swift`. The next step is to compare the two logs.\n\n"
                f"- Compare the previous snapshot.\n- Keep the new report.\n\n```swift\n{source}\n```\n\nEnd of report {i}."),
        ])
    add_chat(CHAT[:-2] + "30", "Live build history", [dict(m) for m in transcript])["updated"] = 0
    add_chat(CHAT[:-2] + "29", "Build history", transcript)["updated"] = 0
    dense = []
    for i in range(1, 25):
        source = "\n".join(f"let item{j} = load({i}, {j}, options: [.first, .last])" for j in range(96))
        dense.append(say("assistant", f"### Summary {i}\n\n```swift\n{source}\n```\n\nEnd of listing {i}."))
    add_chat(CHAT[:-2] + "31", "Long code listings", dense)["updated"] = 0

    add_chat(CHAT[:-2] + "26", "Build report", [say("assistant", """| Job | Result |
| --- | --- |
| Mac | Passed |
| Phone | Passed |
| Tests | Passed |
| Watch | Needs review |
| Signing | Not requested |""")])["updated"] = 0
    command = dict(call("details", 0, "shell", {"command": "swift test --filter BusTests", "workdir": ROOT}),
                   started_at_ms=T0 * 1000, completed_at_ms=T0 * 1000 + 311)
    add_chat(CHAT[:-2] + "27", "Command output", [
        say("assistant", "", finish_reason="tool_calls", tool_calls=[command]),
        tool("details", "Executed 14 tests, with 0 failures.\n" + "\n".join(f"Check {i} passed" for i in range(1, 61)))
    ])["updated"] = 0
    CAPS["chat_models"][MODEL]["supports_multimodality"] = True
    add_chat(CHAT[:-2] + "21", "Connection", [say("assistant", "```mermaid\n" + EXPLAIN.split("```mermaid\n")[1])])
    add_chat(CHAT[:-2] + "22", "Build summary", [say("assistant", """Tests by platform

```svg
<svg viewBox="0 0 170 82" xmlns="http://www.w3.org/2000/svg" font-size="13" fill="currentColor">
<text x="0" y="16">Mac</text><rect x="50" y="4" width="87" height="14" rx="4" fill="#56bcfa"/><text x="145" y="16">14</text>
<text x="0" y="44">Phone</text><rect x="50" y="32" width="62" height="14" rx="4" fill="#64d2b4"/><text x="145" y="44">10</text>
<text x="0" y="72">Watch</text><rect x="50" y="60" width="37" height="14" rx="4" fill="#ffb457"/><text x="145" y="72">6</text>
</svg>
```""")])
    source = '```swift\nstruct Build {\n    let passed = true\n    let count = 14\n    let message = "All scripts completed successfully without rebuilding the application"\n    // Only publish successful runs\n}\n```'
    add_chat(CHAT[:-2] + "20", "Build results", [say("user", "Show me the build result."),
        say("assistant", "The build passed. Here’s the result type:\n\n" + source + "\n\n```svg\n" + SVG +
            "\n```\n\n```html\n<p>Latest check: <strong>14 tests passed</strong></p>\n```\n\nAll checks are complete.")])
    timed = dict(call("timed", 0, "python", {"description": "Inspect all of the simulator settings and trace their effects", "code": "print(1)"}),
                 started_at_ms=T0 * 1000, completed_at_ms=T0 * 1000 + 197)
    deferred = add_chat(CHAT[:-2] + "32", "Deferred script", [
        say("assistant", "", finish_reason="tool_calls", tool_calls=[timed]),
        dict(tool("timed", None), deferred_output=True, message_id="compact-script")])
    deferred.update(updated=0, attempts=0)
    watch_html = """```html
<h2>Trail plan</h2>
<progress aria-label="Route" value="3" max="4"></progress>
<label><input type="checkbox">Pack water</label>
<label>Distance<input type="range" min="1" max="10" value="4"></label>
<details><summary>Notes</summary><p>Leave before noon.</p></details>
<svg aria-label="Elevation" viewBox="0 0 150 40" xmlns="http://www.w3.org/2000/svg"><rect width="84" height="32" fill="#64d2b4"/></svg>
<script>document.title='not part of local controls'</script>
```"""
    add_chat(CHAT[:-2] + "38", "Trail preview", [say("assistant", watch_html)])["updated"] = 0
    add_chat(CHAT[:-2] + "39", "Literal HTML", [say("user", watch_html)])["updated"] = 0
    rich_chat = add_chat(CHAT[:-2] + "37", "Rich history", [history_entry(i) for i in range(2048, 2080)])
    rich_chat.update(updated=0, history_start=2048)
    long_chat = add_chat(CHAT[:-2] + "36", "Continuous history", [history_entry(i) for i in range(2048, 2080)])
    long_chat.update(updated=0, history_start=2048)
    paged = add_chat(CHAT[:-2] + "33", "History pages", [
        say("user", f"Retained entry {i}.") for i in range(1, 401)])
    paged.update(updated=0, history_start=32)
    slow_page = add_chat(CHAT[:-2] + "35", "Delayed history", [
        say("user", f"Delayed entry {i}.") for i in range(1, 401)])
    slow_page.update(updated=0, history_start=32)
    add_chat(CHAT[:-2] + "34", "Nested report", [say("assistant",
        "- Results\n\n  | Job | Result |\n  | --- | --- |\n  | Watch | Loaded |")])["updated"] = 0
    add_chat(CHAT[:-2] + "19", "Build check", [say("user", "Check the simulator settings."),
        say("assistant", "", finish_reason="tool_calls", tool_calls=[timed]), tool("timed", "1"),
        say("assistant", "The simulator is ready. You can run the tests now.")])
    reader = add_chat(CHAT[:-2] + "18", "Reader", [say("user", "What happened after reconnecting?"),
        say("assistant", "The connection returned while you were away. The chat kept the newest replies and requested the missing history. Scroll back to read the previous message.\n\nThe build passed. You can keep reading here without waiting for the older page.")])
    reader["history_start"] = 1
    add_chat(CHAT[:-2] + "13", "Inspect a patch", [say("user", "What changed?"),
        say("diff", [{"file_name": ROOT + "/Sources/Bus.swift", "file_action": "edit", "line1": 2, "line2": 3,
                     "lines_remove": "  var revision = -1\r\n", "lines_add": "  var revision = 0\r\n"}]),
        say("assistant", "The revision now starts at zero.")])
    review = add_chat(CHAT[:-2] + "14", "Notification preference", [say("user", "Set up alerts.")], "waiting_user_input")
    review["questions"] = [{"status": "pending", "tool_call_id": "call_notify", "asked_at_ms": T0 * 1000,
                            "response_protocol_version": 2, "questions": [
                                {"id": "notify", "type": "yes_no", "text": "Notify the team?"}]}]
    DECISIONS["submit_question_response"] = submit_response
    add_chat(CHAT[:-2] + "15", "Streaming follow-ups", [])
    add_chat(CHAT[:-2] + "17", "Context usage", [say("user", "Explain the cost."),
        say("assistant", "The prompt includes cached input.", usage=dict(prompt_tokens=30000, cache_read_input_tokens=2000))])
    goal = add_chat(CHAT[:-2] + "16", "Review release progress", [say("user", "Review the release.")])
    goal["goal"] = dict(content="Review release readiness", version=1, active=True, status="active",
                        tasks=[dict(id="check", content="Review the test plan", status="completed")],
                        progress=dict(turns_used=3, tokens_used=1500), budget={}, events=[], attempts=[])
    CAPS["chat_models"][REASONER] = dict(
        CAPS["chat_models"][MODEL], name="reasoner", id=REASONER, display_name="Fixture Reasoner",
        reasoning_effort_options=["low", "medium", "high"], supports_thinking_budget=True, n_ctx=200000)
    CAPS["chat_thinking_model"] = REASONER
    compact = add_chat(CHAT[:-2] + "28", "Build observatory · Release verification and simulator diagnostics",
                       [say("assistant", "Ready to compare builds.", usage={"prompt_tokens": 32000})])
    compact.update(updated=0, goal=goal["goal"].copy())
    compact["params"].update(model=REASONER, reasoning_effort="high")
    FILES[ROOT + "/notes/plan.md"] = "# Release plan\n\n- [ ] Tag the build\n- [ ] Publish notes\n"
    PANELS.update({"workspace.git": git_panel, "agents.status": agents_panel, "python.workspace": python_panel})
    SCOPE_RULES.update({"agents.status": lambda s: True, "python.workspace": lambda s: "chat_id" in s})
    DECISIONS.update({"tool_decisions": tool_decisions, "python_approval_decision": python_decision,
                      "answer_questions": answer_questions})
    EXTRA_GET["v1/workspaces"] = workspaces
    EXTRA_POST["v1/files/write"] = write_file
    add_chat(CHILD2, "Subagent: Summarize CI flakes", [say("user", "Summarize CI flakes."),
                                                         say("assistant", "Three flaky reconnect tests.")])
    add_chat(CHILD, "Subagent: Audit the lockfile", [say("user", "Audit the lockfile."),
                                                       say("assistant", "Checking packages\u2026")], state="generating")
    asked = (T0 + 600) * 1000
    c = add_chat(DECIDE, "Approve cleanup and answer setup questions", [
        say("user", "Clean the build folder, write the checklist, then ask me what you need."),
        say("assistant", "I need your go-ahead for these steps.", finish_reason="tool_calls", tool_calls=[
            call("call_rm", 0, "shell", {"command": "rm -rf build", "workdir": ROOT}),
            call("call_py", 1, "python", {"code": "write_file('CHECKLIST.md', checklist)"}),
            call("call_ask", 2, "ask_questions", {"count": 4})])], state="paused")
    c["decided"] = set()
    c["runtime"] = {"paused": True, "pause_reasons": [
        {"type": "confirmation", "tool_call_id": "call_rm", "tool_name": "shell", "command": "rm -rf build",
         "rule": "rm *"}],
        "python_approvals": [{"request_id": "pyreq-1", "tool_call_id": "call_py", "run_id": "run-9",
                              "call_id": "call-1", "tool_name": "write_file",
                              "args_preview": '{"path": "CHECKLIST.md"}', "rule": "editing tools need approval",
                              "command": None, "editing_tool": True, "created_at_ms": asked}]}
    c["questions"] = [{"status": "pending", "tool_call_id": "call_ask", "asked_at_ms": asked,
                       "response_protocol_version": 1, "questions": [
                           {"id": "channel", "type": "single_select", "text": "Which release channel?",
                            "options": ["beta", "stable"]},
                           {"id": "notify", "type": "yes_no", "text": "Notify the team when it ships?"},
                           {"id": "areas", "type": "multi_select", "text": "Which areas need sign-off?",
                            "options": ["iOS", "macOS", "Engine"]},
                           {"id": "note", "type": "free_text", "text": "Anything else for the checklist?"}]}]


def install_surfaces():
    """Install the optional sibling `surfaces.py` (Apps/Browser data); its own errors propagate."""
    here = os.path.dirname(os.path.abspath(__file__))
    if here not in sys.path:
        sys.path.insert(0, here)
    if importlib.util.find_spec("surfaces") is None:
        S["surfaces"] = "absent"
        return
    importlib.import_module("surfaces").install(sys.modules[__name__])
    importlib.import_module("workspace").install(sys.modules[__name__])
    S["surfaces"] = "installed"


def discussion(cid, command=None):
    with LOCK:
        if cid not in CHATS:
            return 404, {"error": "Unknown chat"}
        c = CHATS[cid]
        me = dict(id="f1" * 16 if S["member"] else "local-owner", name="Tester", kind="user")
        state = c.setdefault("discussion", dict(chat_id=cid, revision=0, me=me, threads=[], reactions=[],
            members=[], agents=[], decisions=[], questions=[], assignments=[], presence=[], runs=[]))
        if command is None:
            return 200, state
        mid, rid = command.get("message_id"), command.get("request_id")
        if not rid or not any(m["message_id"] == mid for m in c["messages"]):
            return 400, {"error": "Expected an existing message and request ID"}
        if rid in c.setdefault("discussion_requests", set()):
            return 200, state
        if command["type"] == "reply" and command.get("body"):
            thread = next((t for t in state["threads"] if t["message_id"] == mid), None)
            if thread is None:
                thread = dict(id="thread-" + mid, message_id=mid, following=True, unread=0, replies=[])
                state["threads"].append(thread)
            thread["replies"].append(dict(id=rid, author=me, body=command["body"], created_at_ms=T0 * 1000))
        elif command["type"] == "react" and command.get("emoji"):
            item = dict(message_id=mid, emoji=command["emoji"], actor=me)
            if command.get("add") and item not in state["reactions"]:
                state["reactions"].append(item)
            elif not command.get("add") and item in state["reactions"]:
                state["reactions"].remove(item)
        else:
            return 400, {"error": "Unsupported fixture command"}
        c["discussion_requests"].add(rid)
        state["revision"] += 1
        publish("chat.collaboration", pscope(chat_id=cid), "delta", dict(revision=state["revision"], presence=0))
        return 200, state


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def reply(self, status, body=None, ctype="application/json"):
        raw = b"" if body is None else body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        for name, value in (("Content-Type", ctype), ("Content-Length", str(len(raw))), ("Cache-Control", "no-store")):
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(raw)

    def route(self):
        url = urllib.parse.urlsplit(self.path)
        parts = url.path.split("/", 3)
        if url.path.startswith("/p/"):
            return (parts[3] if len(parts) == 4 and parts[2] == PROJECT else None), url
        return url.path[1:], url

    def file(self, path):
        text = FILES.get(path)
        if text is None:
            return self.reply(404, {"detail": "fixture: no such file"})
        info = {"path": path, "content": text, "language": LANG.get(path.rsplit(".", 1)[-1]),
                "size": len(text.encode()), "truncated": False, "line_start": None, "line_end": None,
                "mtime_ms": T0 * 1000, "can_edit": False}
        if S["interactive"]:
            with LOCK:
                info.update(content=FILES[path], size=len(FILES[path].encode()), mtime_ms=MTIME.get(path, T0 * 1000),
                            digest=digest(FILES[path]), can_edit=True)
        self.reply(200, info)

    def extra(self, routes, prefixes, rest, arg):
        fn = routes.get(rest) or next((f for p, f in prefixes if (rest or "").startswith(p)), None)
        if fn is None:
            return False
        out = fn(self, arg)
        if out is not None:  # a hook that wrote its own response returns None
            self.reply(*out)
        return True

    def signed_in(self):
        if S.get("login") in ("basic", "dual"):
            return self.headers.get("Authorization") == "Basic " + base64.b64encode(b"refact:synthetic").decode()
        return "refact_session=" + "ab" * 32 in self.headers.get("Cookie", "")

    def login(self):
        if (self.headers.get("Origin") != "http://" + self.headers["Host"]
                or self.headers.get_content_type() != "application/x-www-form-urlencoded"):
            return self.reply(403)
        fields = urllib.parse.parse_qs(self.rfile.read(int(self.headers["Content-Length"])).decode())
        success = fields == {"username": ["fixture-user"], "password": ["synthetic+&="]}
        self.send_response(303)
        mount = self.path.split("v1/auth/login")[0]
        if success:
            self.send_header("Set-Cookie", "refact_session=" + "ab" * 32 + "; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600")
        self.send_header("Location", mount if success else mount + "#/sign-in?error=invalid")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        rest, url = self.route()
        if S.get("login") == "basic" and not self.signed_in():
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="Refact"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if rest == "daemon/v1/auth/whoami" and S.get("login") == "daemon":
            rest = "v1/auth/whoami"
        if S.get("login") and not self.signed_in():
            if rest == "v1/auth/whoami":
                return self.reply(200, {"mode": "on", "caller": {"kind": "unauthenticated"}})
            return self.reply(401, {"error": "Login required"})
        if S.get("login") == "engine" and (rest or "").startswith("daemon/"):
            return self.reply(403, {"error": "Engine has no daemon"})
        if S["interactive"] and rest == "v1/chats/" + CHAT[:-2] + "32/messages/compact-script":
            with LOCK:
                chat = CHATS[CHAT[:-2] + "32"]
                chat["attempts"] += 1
                first = chat["attempts"] == 1
            if first:
                return self.reply(503, {"detail": "Detail not ready"})
            return self.reply(200, dict(tool("timed", "Restored script output"), message_id="compact-script"))
        if S["interactive"] and rest == "v1/test/history-request":
            return self.reply(200, {"requested": PAGE_REQUEST.is_set()})
        if S["interactive"] and rest in ("v1/chats/" + CHAT[:-2] + suffix + "/history" for suffix in ("36", "37")):
            query = urllib.parse.parse_qs(url.query)
            before = query.get("before", [""])[0]
            if not before.isdecimal() or not 0 < int(before) <= 2048 or query.get("revision") != ["fx-h1"]:
                return self.reply(409, {"detail": "Unexpected history position"})
            before = int(before)
            if before == 2048:
                PAGE_REQUEST.set()
                if not PAGE_RELEASE.wait(50):
                    return self.reply(408, {"detail": "Test did not release page"})
            entry = rich_history_entry if rest.endswith("37/history") else history_entry
            start = max(0, before - 96)
            return self.reply(200, {"revision": "fx-h1", "start": start,
                                    "messages": [entry(i) for i in range(start, before)]})
        if S["interactive"] and rest in ("v1/chats/" + CHAT[:-2] + suffix + "/history" for suffix in ("33", "35")):
            if rest.endswith("35/history"):
                time.sleep(5)
            if urllib.parse.parse_qs(url.query) != {"before": ["32"], "revision": ["fx-h1"]}:
                return self.reply(409, {"detail": "Unexpected cursor"})
            return self.reply(200, {"revision": "fx-h1", "start": 0, "messages": [
                say("user", f"Archived entry {i}.", message_id=f"archived-{i}") for i in range(32)]})
        if S["interactive"] and rest == "v1/chats/" + CHAT[:-2] + "18/history":
            return self.reply(401, {"detail": "Earlier page unavailable"})
        collab = re.fullmatch(r"v1/chats/([^/]+)/collaboration", rest or "")
        if collab:
            return self.reply(*discussion(collab.group(1)))
        if rest == "v1/auth/whoami":
            account = {"id": "f1" * 16, "username": "fixture-user", "role": "user"}
            who = ({"mode": "on", "caller": {"kind": "account", "account": account}} if S["member"]
                   else {"mode": "off", "caller": {"kind": "owner", "account": None}})
            if S.get("login") == "dual":
                who = dict(mode="on", projectId=PROJECT, caller=dict(kind="owner",
                    account=dict(id="ab" * 16, username="host", role="admin")))
            if S.get("login") in ("engine", "basic"):
                who["projectId"] = PROJECT
            if S["interactive"]:
                who["workspaceSyncAllowed"] = True
            return self.reply(200, dict(who, projectId=PROJECT) if self.path.startswith("/p/") else who)
        if rest == "v1/ping":
            return self.reply(200, b"pong", "text/plain")
        if rest == "v1/event-bus":
            return self.stream()
        if rest == "v1/files/read":
            return self.file(urllib.parse.parse_qs(url.query).get("path", [""])[0])
        if self.extra(EXTRA_GET, EXTRA_PREFIX_GET, rest, url):
            return
        self.reply(404, {"detail": "fixture: no such route"})

    def do_PATCH(self):
        path, _ = self.route()
        match = re.fullmatch(r"v1/chats/([^/]+)/queue/([^/]+)", path or "")
        if not S["interactive"] or not match:
            return self.reply(404, {"detail": "unknown queue"})
        cid, rid = map(urllib.parse.unquote, match.groups())
        if self.command == "PATCH":
            try:
                priority = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)))["priority"]
                if not isinstance(priority, bool):
                    raise ValueError
            except (ValueError, KeyError, TypeError):
                return self.reply(400, {"detail": "priority must be boolean"})
        with LOCK:
            c = CHATS.get(cid)
            item = c and next((i for i in c["queue"] if i["client_request_id"] == rid), None)
            if not item:
                return self.reply(404, {"detail": "not queued"})
            if self.command == "DELETE":
                c["queue"].remove(item)
            else:
                item["priority"] = priority
                c["queue"].sort(key=lambda row: not row["priority"])
            queue_event(c)
        if self.command == "DELETE" and item["content"] == "Recover my edit":
            return self.reply(503, {"detail": "Lost removal receipt"})
        self.reply(200, {"status": "cancelled"} if self.command == "DELETE" else {"success": True, "client_request_id": rid})

    do_DELETE = do_PATCH

    def do_POST(self):
        rest, _ = self.route()
        if S.get("login"):
            if rest == "v1/auth/login":
                return self.login()
            if not self.signed_in():
                return self.reply(401)
        try:
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        except ValueError:
            body = None
        if not isinstance(body, dict):
            return self.reply(400, {"code": "invalid_control"})
        if S["interactive"] and rest == "v1/test/history-gate":
            if body == {"release": True}:
                PAGE_RELEASE.set()
            elif body == {"release": False}:
                PAGE_REQUEST.clear()
                PAGE_RELEASE.clear()
            else:
                return self.reply(400)
            return self.reply(200, {})
        if rest == "v1/event-bus/control":
            if (self.headers.get("Content-Type") or "").split(";")[0].strip().lower() != "application/json":
                return self.reply(415, {"code": "invalid_control"})
            return self.reply(*control(body))
        collab = re.fullmatch(r"v1/chats/([^/]+)/collaboration", rest or "")
        if collab:
            return self.reply(*discussion(collab.group(1), body))
        if rest == "v1/event-bus/ack":
            return self.reply(204)
        if rest == "v1/chats":
            return self.reply(*create(body))
        m = re.fullmatch(r"v1/chats/([^/]+)/commands", rest or "")
        if m:
            return self.reply(*command(urllib.parse.unquote(m.group(1)), body))
        if rest == "v1/files/open":
            return self.file(body.get("path", ""))
        if rest == "v1/files/browse":
            tree = listing(body.get("path") or ROOT)
            return self.reply(200, tree) if tree else self.reply(404, {"detail": "fixture: no such directory"})
        if self.extra(EXTRA_POST, EXTRA_PREFIX_POST, rest, body):
            return
        self.reply(404, {"detail": "fixture: no such route"})

    def stream(self):
        with LOCK:
            S["conns"] += 1
            conn = {"id": "fx-conn-%04d" % S["conns"], "q": queue.Queue(), "subs": {}, "rev": 0, "last": None}
            identity = {"kind": "worker", "instance_id": S["instance"], "project_id": PROJECT}
            conn["q"].put(ctl("hello", {"connection_id": conn["id"], "identity": identity,
                                        "heartbeat_interval_ms": 15000, "heartbeat_deadline_ms": 45000}))
            CONNS[conn["id"]] = conn
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "private, no-store, no-transform")
        self.end_headers()
        try:
            while True:
                try:
                    item = conn["q"].get(timeout=S["heartbeat"])
                except queue.Empty:
                    item = ctl("heartbeat", {})
                self.wfile.write(b"data: " + json.dumps(item, separators=(",", ":")).encode() + b"\n\n")
                self.wfile.flush()
        except OSError:
            pass
        finally:
            with LOCK:
                CONNS.pop(conn["id"], None)


def serve(port):
    seed()
    if S["interactive"]:
        seed_interactive()
    httpd = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    httpd.daemon_threads = True
    port = httpd.server_address[1]
    S["epoch"], S["instance"] = "fx%d" % port, "5eed0000-0000-4000-8000-%012d" % port  # v4 UUID
    return httpd, port


def selftest():
    """Exercise the bus the way the web client does, including late subscriptions."""
    S["delay"] = 0
    httpd, port = serve(0)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    base, frames, seen, acked, last, pos = "http://127.0.0.1:%d/p/%s/" % (port, PROJECT), queue.Queue(), [], [0], {}, [0]

    def http(path, body=None, root=base):
        req = urllib.request.Request(root + path, None if body is None else json.dumps(body).encode(),
                                     {"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.status, json.loads(r.read() or b"null")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"null")

    def reader():
        with urllib.request.urlopen(base + "v1/event-bus", timeout=60) as r:
            assert r.headers["Content-Type"] == "text/event-stream"
            for line in r:
                if line.startswith(b"data: "):
                    frames.put(json.loads(line[6:]))

    def validate(f):  # the parseBusFrame key/shape rules plus ack-before-data and per-key seq order
        if f["topic"] == "_bus":
            assert set(f) == {"v", "topic", "type", "payload"} and f["v"] == 1, f
            if f["type"] == "subscription_ack":
                acked[0] = f["payload"]["subscription_revision"]
            return
        assert set(f) == {"v", "topic", "scope", "epoch", "seq", "subscription_revision", "type", "payload"}, f
        assert f["v"] == 1 and f["epoch"] and re.fullmatch(r"0|[1-9][0-9]*", f["seq"]), f
        assert 1 <= f["subscription_revision"] <= acked[0], "data before its subscription_ack: %r" % f
        kid, seq = key_id(f["topic"], f["scope"]), int(f["seq"])
        assert seq > last.get(kid, -1) or (f["type"] != "delta" and seq == last[kid]), "seq order %r" % f
        last[kid] = seq
        if f["topic"] == "chat.thread":
            assert f["payload"]["seq"] == f["seq"] and f["payload"]["chat_id"] == f["scope"]["chat_id"], f

    def pump(quiet):
        out = []
        while True:
            try:
                f = frames.get(timeout=quiet)
            except queue.Empty:
                return out
            validate(f)
            seen.append(f)
            out.append(f)

    def drain(quiet=0.4):  # everything that arrives until the stream is quiet; marks it consumed
        out = pump(quiet)
        pos[0] = len(seen)
        return out

    def until(pred, what):  # the next unconsumed frame matching pred; earlier ones are consumed
        for _ in range(200):
            while pos[0] < len(seen):
                pos[0] += 1
                if pred(seen[pos[0] - 1]):
                    return seen[pos[0] - 1]
            pump(0.05)
        raise AssertionError("timed out waiting for " + what)

    thread = lambda chat: {"topic": "chat.thread", "scope": pscope(chat_id=chat)}
    try:
        assert http("v1/auth/whoami", root="http://127.0.0.1:%d/" % port)[1] == {
            "mode": "off", "caller": {"kind": "owner", "account": None}}
        assert http("v1/auth/whoami")[1]["projectId"] == PROJECT
        threading.Thread(target=reader, daemon=True).start()
        hello = until(lambda f: True, "hello")
        assert hello["type"] == "hello", hello
        cid, P = hello["payload"]["connection_id"], pscope()
        keys = [{"topic": t, "scope": P} for t in ("engine.identity", "catalog.caps", "history.list")]
        ctl1 = lambda rid, **kw: http("v1/event-bus/control", dict(connection_id=cid, request_id=rid, **kw))
        assert ctl1(1, replace=keys) == (200, {"request_id": 1, "subscription_revision": 1})
        got = drain()
        assert got[0]["type"] == "subscription_ack" and sorted(f["topic"] for f in got[1:]) == sorted(k["topic"] for k in keys)
        status, made = http("v1/chats", {"client_request_id": "create-1"})
        assert status == 200 and made["status"] == "created" and http("v1/chats", {"client_request_id": "create-1"})[1] == made
        new = made["chat_id"]
        until(lambda f: f["type"] == "delta" and f["payload"].get("id") == new, "history created delta")
        tree = "tree-" + base64.urlsafe_b64encode(json.dumps({"path": ROOT + "/Sources"}).encode()).decode().rstrip("=")
        late = keys + [thread(CHAT), thread(new), {"topic": "chat.activity", "scope": P},
                       {"topic": "workspace.files", "scope": P}, {"topic": "workspace.files", "scope": pscope(variant=tree)},
                       {"topic": "history.list", "scope": pscope(variant="page-2")}, {"topic": "tasks.list", "scope": P}]
        assert ctl1(2, replace=late) == (200, {"request_id": 2, "subscription_revision": 2})
        got = [f for f in drain() if f["topic"] != "_bus"]
        assert sorted((f["topic"], f["type"]) for f in got) == sorted(
            [("chat.thread", "snapshot")] * 2 + [("chat.activity", "snapshot"), ("workspace.files", "snapshot"),
             ("workspace.files", "snapshot"), ("history.list", "snapshot"), ("tasks.list", "unavailable")]), got
        roots = next(f["payload"] for f in got if f["topic"] == "workspace.files" and "variant" not in f["scope"])
        assert roots["entries"] == [entry(ROOT)] and roots["entries"][0]["kind"] == "dir"
        snap = next(f["payload"] for f in got if f["topic"] == "chat.thread" and f["scope"]["chat_id"] == CHAT)
        uuid4 = r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}"
        assert re.fullmatch(uuid4, snap["engine_instance_id"]) and hello["payload"]["identity"]["instance_id"] == snap["engine_instance_id"]
        body = json.dumps(snap["messages"])
        assert all(s in body for s in ("```mermaid", "```svg", "```html", "```swift", '"role": "tool"')), "transcript"
        assert [e["name"] for e in next(f for f in got if f["scope"].get("variant") == tree)["payload"]["entries"]] == ["Bus.swift", "tool.py"]
        assert ctl1(2, replace=late)[0] == 200 and drain() == [] and ctl1(1, replace=keys)[0] == 409
        assert ctl1(3, replace=late + [thread("00000000-0000-4000-8000-00000000dead")])[0] == 404
        assert drain()[0]["payload"]["code"] == "not_found"
        cmd = "v1/chats/%s/commands" % CHAT
        opened = http(cmd, {"type": "open_chat", "client_request_id": "open-1"})[1]
        assert opened["status"] == "existing" and opened["settings_revision"].startswith(opened["incarnation"] + ".")
        send = {"type": "user_message", "content": "Hello fixture", "client_request_id": "msg-1", "priority": False}
        assert http(cmd, send) == (202, {"status": "queued", "client_request_id": "msg-1"})
        assert http(cmd, send) == (200, {"status": "duplicate", "client_request_id": "msg-1"})
        mark = len(seen)
        idle = lambda f: f["topic"] == "chat.thread" and f["payload"]["type"] == "runtime_updated" and f["payload"]["state"] == "idle"
        until(idle, "idle after reply")
        kinds = [f["payload"]["type"] for f in seen[mark:] if f["topic"] == "chat.thread"]
        assert kinds[:3] == ["message_added", "runtime_updated", "stream_started"] and "stream_delta" in kinds, kinds
        assert kinds[-3:] == ["stream_finished", "message_added", "runtime_updated"], kinds
        S["delay"] = 0.2
        http(cmd, dict(send, client_request_id="msg-2"))
        until(lambda f: f["topic"] == "chat.thread" and f["payload"]["type"] == "stream_started", "second stream")
        assert http(cmd, {"type": "abort", "client_request_id": "abort-1"})[0] == 202
        until(lambda f: f["topic"] == "chat.thread" and f["payload"].get("finish_reason") == "abort", "abort")
        until(idle, "idle after abort")
        assert ctl1(4, reset=[thread(CHAT)]) == (200, {"request_id": 4, "subscription_revision": 3})
        fresh = until(lambda f: f["topic"] == "chat.thread" and f["type"] == "snapshot", "reset snapshot")
        assert fresh["payload"]["runtime"]["state"] == "idle" and len(fresh["payload"]["messages"]) >= len(snap["messages"]) + 3
        assert http("v1/files/read?path=" + ROOT + "/README.md")[1]["content"].startswith("# Fixture")
    except AssertionError as error:
        print("self-test FAILED:", error)
        return 1
    finally:
        httpd.shutdown()
    print("self-test passed: %d frames on port %d" % (len(seen) + 1, port))
    return 0


def selftest_interactive():
    """Exercise the --interactive additions: panels, models, guarded saves and the decisions chat."""
    S["delay"], S["interactive"] = 0, True
    httpd, port = serve(0)
    install_surfaces()
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    base, frames, seen, last, acked = "http://127.0.0.1:%d/p/%s/" % (port, PROJECT), queue.Queue(), [], {}, [0]

    def http(path, body=None, headers=None):
        req = urllib.request.Request(base + path, None if body is None else json.dumps(body).encode(),
                                     dict({"Content-Type": "application/json"}, **(headers or {})))
        try:
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.status, json.loads(r.read() or b"null")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"null")

    def reader():
        with urllib.request.urlopen(base + "v1/event-bus", timeout=60) as r:
            for line in r:
                if line.startswith(b"data: "):
                    frames.put(json.loads(line[6:]))

    def until(pred, what):  # next frame matching pred, validating order and the ack-before-data rule
        deadline = time.time() + 5
        while time.time() < deadline:
            try:
                f = frames.get(timeout=0.1)
            except queue.Empty:
                continue
            seen.append(f)
            if f["topic"] == "_bus":
                if f["type"] == "subscription_ack":
                    acked[0] = f["payload"]["subscription_revision"]
            else:
                assert 1 <= f["subscription_revision"] <= acked[0], "data before ack %r" % f
                kid, seq = key_id(f["topic"], f["scope"]), int(f["seq"])
                assert seq > last.get(kid, -1) or (f["type"] != "delta" and seq == last[kid]), "seq order %r" % f
                last[kid] = seq
            if pred(f):
                return f
        raise AssertionError("timed out waiting for " + what)

    P, thread = pscope(), lambda chat: {"topic": "chat.thread", "scope": pscope(chat_id=chat)}
    snap = lambda topic, **scope: lambda f: f["topic"] == topic and f["type"] == "snapshot" and all(
        f["scope"].get(k) == v for k, v in scope.items()) and (scope or "chat_id" not in f["scope"])
    ev = lambda chat, typ: lambda f: f["topic"] == "chat.thread" and f["scope"]["chat_id"] == chat and f[
        "payload"]["type"] == typ
    try:
        assert http("v1/auth/whoami")[1]["workspaceSyncAllowed"] is True
        assert http("v1/workspaces")[0] == 403
        status, ws = http("v1/workspaces", headers={"x-refact-workspace-caller": "off:owner"})
        assert status == 200 and [w["name"] for w in ws["workspaces"]] == ["Release review", "Scratch"], ws
        tabs = json.dumps(ws["workspaces"][0]["layout"])
        assert all(("chat:" + i) in tabs and i in CHATS for i in (CHAT, CHILD, DECIDE)), tabs
        threading.Thread(target=reader, daemon=True).start()
        cid = until(lambda f: f["type"] == "hello", "hello")["payload"]["connection_id"]
        ctl1 = lambda rid, **kw: http("v1/event-bus/control", dict(connection_id=cid, request_id=rid, **kw))
        assert ctl1(1, replace=[{"topic": "python.workspace", "scope": P}])[0] == 400  # chat_id is required
        keys = [{"topic": t, "scope": P} for t in ("workspace.git", "agents.status", "catalog.caps")]
        keys += [{"topic": "agents.status", "scope": pscope(chat_id=CHAT)},
                 {"topic": "agents.status", "scope": pscope(chat_id=DECIDE)},
                 {"topic": "python.workspace", "scope": pscope(chat_id=CHAT)}, thread(DECIDE), thread(CHAT)]
        assert ctl1(2, replace=keys) == (200, {"request_id": 2, "subscription_revision": 1})
        got = {}
        while len(got) < len(keys):
            f = until(lambda f: f["type"] == "snapshot", "initial snapshots")
            got[(f["topic"], f["scope"].get("chat_id"))] = f["payload"]
        git = got[("workspace.git", None)]
        assert git["roots"][0]["branch"] == "main" and git["roots"][0]["staged"][0]["relative_path"] == "Sources/Bus.swift"
        assert len(got[("agents.status", None)]) == 3 and got[("agents.status", DECIDE)] == []
        mine = got[("agents.status", CHAT)]
        assert [a["status"] for a in mine] == ["running", "completed", "queued"] and mine[0]["child_chat_id"] in CHATS
        caps = got[("catalog.caps", None)]["sections"]["caps"]["chat_models"]
        assert sorted(caps) == [MODEL, REASONER] and caps[REASONER]["reasoning_effort_options"] == ["low", "medium", "high"]
        py = got[("python.workspace", CHAT)]
        assert py["chat_id"] == CHAT and len(py["runs"]) == 3 and py["artifacts"][0]["rel_path"] == "latency.svg"
        d = got[("chat.thread", DECIDE)]
        assert d["runtime"]["paused"] and d["runtime"]["pause_reasons"][0]["tool_call_id"] == "call_rm"
        assert d["runtime"]["python_approvals"][0]["request_id"] == "pyreq-1"
        assert [q["type"] for q in d["pending_questions"][0]["questions"]] == ["single_select", "yes_no", "multi_select", "free_text"]
        main = got[("chat.thread", CHAT)]
        assert main["thread"]["title"] == "Event bus walkthrough" and main["pending_questions"] == []
        assert main["runtime"]["pause_reasons"] == [] and "python_approvals" not in main["runtime"]

        readme = ROOT + "/README.md"
        f0 = http("v1/files/read?path=" + readme)[1]
        assert f0["can_edit"] is True and f0["digest"] == digest(f0["content"]) and f0["mtime_ms"] == T0 * 1000
        edit = {"path": readme, "content": "# Edited in memory\n"}
        assert http("v1/files/write", edit)[0] == 400  # unguarded saves are refused
        assert http("v1/files/write", dict(edit, expected_mtime_ms=1))[0] == 409
        assert http("v1/files/write", dict(edit, expected_digest="0" * 64))[0] == 409
        status, saved = http("v1/files/write", dict(edit, expected_mtime_ms=f0["mtime_ms"], expected_digest=f0["digest"]))
        assert status == 200 and saved["mtime_ms"] == T0 * 1000 + 1000 and saved["size"] == len(edit["content"]), saved
        assert http("v1/files/write", dict(edit, expected_mtime_ms=f0["mtime_ms"]))[0] == 409  # stale draft
        f1 = http("v1/files/open", {"path": readme})[1]
        assert f1["content"] == edit["content"] and f1["mtime_ms"] == saved["mtime_ms"]
        git = until(snap("workspace.git"), "git after save")["payload"]["roots"][0]
        assert {"relative_path": "README.md", "status": "MODIFIED"} in git["unstaged"], git
        assert http("v1/files/write", dict(edit, path=ROOT + "/missing.md", expected_mtime_ms=0))[0] == 404

        cmd = "v1/chats/%s/commands" % DECIDE
        td = lambda rid, call, ok: {"type": "tool_decisions", "client_request_id": rid,
                                    "decisions": [{"tool_call_id": call, "accepted": ok}]}
        assert http(cmd, td("td-0", "call_nope", True))[0] == 409
        assert http(cmd, td("td-1", "call_rm", True)) == (202, {"status": "accepted", "client_request_id": "td-1"})
        assert http(cmd, td("td-1", "call_rm", True))[1]["status"] == "duplicate"
        assert "Approved" in until(ev(DECIDE, "message_added"), "tool result")["payload"]["message"]["content"]
        until(ev(DECIDE, "pause_cleared"), "pause cleared")
        assert until(ev(DECIDE, "ack"), "td ack")["payload"]["client_request_id"] == "td-1"
        pyd = {"type": "python_approval_decision", "client_request_id": "py-1", "request_id": "pyreq-1"}
        assert http(cmd, dict(pyd, decision="maybe"))[0] == 400
        assert http(cmd, dict(pyd, decision="deny"))[0] == 202
        assert until(ev(DECIDE, "python_approval_resolved"), "approval resolved")["payload"]["decision"] == "deny"
        aq = {"type": "answer_questions", "client_request_id": "aq-1", "priority": True, "tool_call_id": "call_ask",
              "answers": [{"id": "channel", "answer": "beta"}], "asked_at_ms": 1}
        assert http(cmd, aq)[0] == 409
        assert http(cmd, dict(aq, asked_at_ms=d["pending_questions"][0]["asked_at_ms"]))[0] == 202
        resnap = until(ev(DECIDE, "snapshot"), "snapshot after answers")["payload"]
        assert resnap["pending_questions"] == [] and resnap["runtime"]["python_approvals"] == []
        idle = until(ev(DECIDE, "runtime_updated"), "decisions chat idle")["payload"]
        assert idle["state"] == "idle" and CHATS[DECIDE]["runtime"] == {}
        assert http(cmd, dict(aq, client_request_id="aq-2", asked_at_ms=d["pending_questions"][0]["asked_at_ms"]))[0] == 409

        main_cmd = "v1/chats/%s/commands" % CHAT
        mut = {"type": "set_params_versioned", "client_request_id": "set-1", "mutation": {
            "expected_revision": main["settings_revision"], "mutation_id": "m-1",
            "patch": {"model": REASONER, "boost_reasoning": True, "reasoning_effort": "high"}}}
        status, receipt = http(main_cmd, mut)
        assert status == 200 and receipt["settings"]["result_revision"] == receipt["settings"]["current_revision"]
        upd = until(ev(CHAT, "thread_updated"), "settings applied")["payload"]
        assert upd["model"] == REASONER and upd["reasoning_effort"] == "high"
        assert http(main_cmd, dict(mut, client_request_id="set-2"))[0] == 409  # stale expected_revision
        http(main_cmd, {"type": "user_message", "content": "Which model?", "client_request_id": "msg-i1"})
        reply = until(lambda f: ev(CHAT, "message_added")(f) and f["payload"]["message"]["role"] == "assistant",
                      "reply")["payload"]["message"]["content"]
        assert "`fixture/reasoner`, reasoning high" in reply, reply
    except AssertionError as error:
        print("interactive self-test FAILED:", error)
        return 1
    finally:
        httpd.shutdown()
    print("interactive self-test passed: %d frames on port %d (surfaces %s)" % (len(seen), port, S["surfaces"]))
    return 0


def main():
    parser = argparse.ArgumentParser(description="Deterministic loopback-only Refact fixture for Apple UI smoke tests.")
    parser.add_argument("--port", type=int, default=0, help="loopback port, 0 picks a free one")
    parser.add_argument("--delay", type=float, default=0.08, help="seconds between streamed reply chunks")
    parser.add_argument("--login", choices=["engine", "daemon", "basic", "dual"], help="require synthetic loopback authentication")
    parser.add_argument("--member", action="store_true", help="whoami reports a signed-in member, not the owner")
    parser.add_argument("--check", action="store_true", help="run the protocol self-test and exit")
    parser.add_argument("--interactive", action="store_true",
                        help="opt-in QA data: panels, two models, editable files, decisions chat, surfaces.py")
    args = parser.parse_args()
    S["login"] = args.login
    S["delay"], S["member"], S["interactive"] = args.delay, args.member or args.login in ("engine", "daemon"), args.interactive
    if args.check:
        raise SystemExit(selftest_interactive() if args.interactive else selftest())
    httpd, port = serve(args.port)
    if args.interactive:
        install_surfaces()
    base = "http://127.0.0.1:%d/" % port
    print("URL      %s\nPROJECT  %sp/%s/\nCHAT     %s\nLAUNCH   -RefactProject %sp/%s/ -RefactChat %s"
          % (base, base, PROJECT, CHAT, base, PROJECT, CHAT), flush=True)
    if args.interactive:
        print("DECIDE   %s\nSURFACES %s" % (DECIDE, S["surfaces"]), flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
