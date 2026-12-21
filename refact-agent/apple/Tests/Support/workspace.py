#!/usr/bin/env python3
"""Synthetic terminal, worktree, provider quota and compression data for the Apple UI fixture (memory only).

Installed by fixture.py with `workspace.install(module)` after `surfaces.install` and only with --interactive.
Nothing is executed, spawned or fetched: every process, byte of output, checkout and quota below is made up here.

* Terminal (web `services/refact/exec.ts`, native `Terminal/TerminalService.swift`): `exec.list` (chat scope)
  and `exec.process` (chat + resource_id + variant raw|transcript) topics, `POST v1/exec/spawn` and
  `POST v1/exec/<id>/{stdin,resize,kill}`. Typed lines are echoed with a canned "not executed" reply.
* Worktrees: `workspace.worktrees` project topic carrying `WorktreeListResponse` as `list`.
* Provider quota: `provider.quota` project topic carrying `ProviderQuotaListResponse`.
* Compression: `compress(chat_id)` walks `runtime_updated` through checking -> running -> applied.
"""
import re, threading, urllib.parse

F = None
HOOKS = ("PANELS", "SCOPE_RULES", "EXTRA_POST", "EXTRA_PREFIX_POST", "publish", "refresh", "pscope", "emit",
         "LOCK", "CHATS", "ROOT", "T0")
TERMINAL_CHAT = "5eed0000-0000-4000-8000-000000000005"
PROCS, N = {}, {"proc": 0}
MODES = ("raw", "transcript")


def row(p, full=False):
    out = {"process_id": p["id"], "status": p["status"], "command_preview": p["preview"],
           "created_at_ms": p["created"], "tty": True, "service_name": None,
           "exit_code": p["exit"], "ended_at_ms": p["ended"]}
    if full:
        out["command"] = p["command"]
    return out


def chunks(p, mode, start=0):
    out, pos = [], 0
    for i, (stream, text) in enumerate(p["out"]):
        size = len(text.encode())
        seq, end = (pos, pos + size) if mode == "raw" else (i, i + 1)
        pos += size
        if seq >= start:
            out.append({"seq": seq, "stream": stream, "text": text, "offset": end})
    return out


def cursor(p, mode):
    return sum(len(t.encode()) for _, t in p["out"]) if mode == "raw" else len(p["out"])


def list_payload(s):
    cid = s.get("chat_id")
    return {"processes": [row(p) for p in PROCS.values() if p["chat"] == cid]}


def process_payload(s):
    p = PROCS.get(s.get("resource_id"))
    if p is None or p["chat"] != s.get("chat_id"):
        return None  # reported as `unavailable`
    mode = s.get("variant")
    return {"process": row(p, full=True),
            "output": {"mode": mode, "start": 0, "next": cursor(p, mode), "truncated": False,
                       "chunks": chunks(p, mode)}}


def pkey(p, mode):
    return F.pscope(chat_id=p["chat"], resource_id=p["id"], variant=mode)


def append(p, stream, text):
    before = {m: cursor(p, m) for m in MODES}
    p["out"].append((stream, text))
    for m in MODES:
        F.publish("exec.process", pkey(p, m), "delta",
                  {"type": "output", "next": cursor(p, m), "chunks": chunks(p, m, before[m])})


def status(p, value, exit_code=None):
    p["status"], p["exit"] = value, exit_code
    if value not in ("starting", "running"):
        p["ended"] = p["created"] + 5000
    for m in MODES:
        F.publish("exec.process", pkey(p, m), "delta", {"type": "status", "process": row(p, full=True)})
    F.refresh("exec.list")


def new_process(chat, command, lines, state="running", exit_code=None):
    N["proc"] += 1
    pid = "fx-proc-%04d" % N["proc"]
    PROCS[pid] = {"id": pid, "chat": chat, "command": command, "preview": command[:80], "status": state,
                  "created": F.T0 * 1000 + 60000 * N["proc"], "exit": exit_code, "ended": None,
                  "out": list(lines), "line": ""}
    if state not in ("starting", "running"):
        PROCS[pid]["ended"] = PROCS[pid]["created"] + 5000
    return PROCS[pid]


def seed_terminal():
    new_process(TERMINAL_CHAT, "swift test --filter BusTests", [
        ("combined", "Building for debugging...\r\n"),
        ("combined", "Test Suite 'BusTests' passed (12 tests, 0 failures)\r\n")], state="exited", exit_code=0)


def chat_of(handler, body):
    q = urllib.parse.parse_qs(handler.route()[1].query).get("chat_id", [None])[0]
    return body.get("chat_id") or q


def spawn(handler, body):
    with F.LOCK:
        cid = body.get("chat_id")
        if cid not in F.CHATS:
            return 404, {"detail": "fixture: no such chat"}
        if body.get("pty") is not True:
            return 422, {"detail": "fixture: only interactive terminals are synthesized"}
        p = new_process(cid, "zsh -i", [("combined", "fixture shell (nothing is executed)\r\n$ ")])
        F.refresh("exec.list")
        return 200, {"process_id": p["id"], "status": p["status"], "command_preview": p["preview"]}


def stdin(p, chars):
    for ch in chars:
        if ch == "\x03":
            append(p, "combined", "^C\r\n$ ")
            p["line"] = ""
        elif ch in "\r\n":
            line, p["line"] = p["line"].strip(), ""
            reply = "fixture: '%s' was not executed\r\n" % line if line else ""
            if line == "exit":
                append(p, "combined", "\r\nlogout\r\n")
                status(p, "exited", 0)
                return
            append(p, "combined", "\r\n" + reply + "$ ")
        elif ch == "\x7f":
            if p["line"]:
                p["line"] = p["line"][:-1]
                append(p, "combined", "\b \b")
        else:
            p["line"] += ch
            append(p, "combined", ch)


def exec_action(handler, body):
    """`v1/exec/<id>/{stdin,resize,kill}`; returns None for routes it does not own."""
    m = re.fullmatch(r"v1/exec/([^/]+)/(stdin|resize|kill)", handler.route()[0] or "")
    if not m:
        return None
    pid, action = urllib.parse.unquote(m.group(1)), m.group(2)
    with F.LOCK:
        p = PROCS.get(pid)
        if p is None or p["chat"] != chat_of(handler, body):
            return 404, {"detail": "fixture: no such process in this chat"}
        if action == "resize":
            rows, cols = body.get("rows"), body.get("cols")
            if not all(isinstance(v, int) and 1 <= v <= 1000 for v in (rows, cols)):
                return 422, {"detail": "fixture: invalid terminal size"}
            p["size"] = (rows, cols)
            return 200, {"ok": True}
        if p["status"] not in ("starting", "running"):
            return 409, {"detail": "fixture: the process has already ended"}
        if action == "kill":
            append(p, "combined", "\r\n[killed]\r\n")
            status(p, "killed")
            return 200, {"ok": True}
        chars = body.get("chars")
        if not isinstance(chars, str):
            return 422, {"detail": "fixture: chars must be a string"}
        stdin(p, chars)
        return 200, {"ok": True}


# ------------------------------------------------------------------------------------------ Worktrees

def worktrees_payload(s):
    root = F.ROOT
    def meta(i, kind, branch, base, **flags):
        return {"meta": dict({"id": "fx-wt-%d" % i, "kind": kind, "root": root + "-worktrees/" + branch.replace("/", "-"),
                              "source_workspace_root": root, "branch": branch, "base_branch": base,
                              "stale": False, "deleted": False}, **flags)}
    return {"list": {"source_workspace_root": root, "source_current_branch": "main", "worktrees": [
        meta(1, "chat", "fixture/release-notes", "main"),
        meta(2, "chat", "fixture/old-spike", "main", stale=True),
        meta(3, "task_agent", "task/lockfile-audit", "main")]}}


# ---------------------------------------------------------------------------------------------- Quota

def iso(offset_s):
    import time
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(F.T0 + offset_s))


def quota_payload(s):
    return {"quotas": [
        {"provider_name": "fixture", "source": "fixture headers", "available": True, "stale": False,
         "reason": None, "error": None, "observed_at": iso(0), "stale_after": "2999-01-01T00:00:00Z",
         "windows": [{"id": "5h", "label": "5-hour window", "used_percent": 42.0, "reset_after_seconds": 3600,
                      "window_seconds": 18000},
                     {"id": "weekly", "label": "weekly", "used": 120, "limit": 400, "unit": "requests",
                      "status": "active", "reset_at": "2999-01-01T00:00:00Z"}],
         "facts": [{"id": "plan", "label": "plan", "value": "Fixture Pro"},
                   {"id": "overage", "label": "overage allowed", "value": False}]},
        {"provider_name": "other", "source": "", "available": False, "stale": False, "reason": "unsupported",
         "error": None, "windows": [], "facts": []}]}


# ---------------------------------------------------------------------------------------- Compression

def compress(cid, delay=0.6):
    """Walk a chat through the native compression phases with `runtime_updated` deltas (no LLM call)."""
    def step(phase, busy):
        with F.LOCK:
            c = F.CHATS.get(cid)
            if c is not None:
                F.emit(c, "runtime_updated", state=c["state"], code_mode=None, waiting_interruptible=False,
                       goal_active=False, goal_turns_used=0, goal_tokens_used=0, goal_no_progress_turns=0,
                       is_compressing=busy, compression_phase=phase, compression_reason="fixture: context 91% full")
    def run():
        for i, (phase, busy) in enumerate((("checking", True), ("running", True), ("applied", False))):
            threading.Timer(delay * i, step, (phase, busy)).start()
    run()


def compress_post(handler, body):
    cid = TERMINAL_CHAT
    with F.LOCK:
        chat = F.CHATS[cid]
        if handler.route()[0].endswith("/preview"):
            return 200, dict(eligible=True, source_messages=len(chat["messages"]), approximate_source_tokens=4096,
                             resolved_model=F.MODEL, trajectory_version=chat["rev"])
        if body.get("options") != {"expected_trajectory_version": chat["rev"]}:
            return 409, {"detail": "chat changed since preview"}
        chat["rev"] += 1
        compress(cid)
        return 200, dict(applied=True, stats=dict(before_approx_tokens=4096, after_approx_tokens=640))


# -------------------------------------------------------------------------------------------- Install

def chained(prefixes, prefix, fn):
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
        raise RuntimeError("fixture.py lacks workspace hooks: " + ", ".join(missing))
    F = f
    with f.LOCK:
        PROCS.clear()
        N["proc"] = 0
        seed_terminal()
        f.PANELS.update({"exec.list": list_payload, "exec.process": process_payload,
                         "workspace.worktrees": worktrees_payload, "provider.quota": quota_payload})
        f.SCOPE_RULES.update({
            "exec.list": lambda s: "chat_id" in s and not set(s) & {"resource_id", "variant"},
            "exec.process": lambda s: "chat_id" in s and "resource_id" in s and s.get("variant") in MODES,
            "workspace.worktrees": lambda s: not set(s) & {"chat_id", "resource_id", "variant"},
            "provider.quota": lambda s: not set(s) & {"chat_id", "resource_id", "variant"}})
        f.EXTRA_POST["v1/exec/spawn"] = spawn
        for action in ("preview", "apply"):
            f.EXTRA_POST[f"v1/chats/{TERMINAL_CHAT}/trajectory/llm-compress/{action}"] = compress_post
        f.EXTRA_PREFIX_POST.append(("v1/exec/", chained(f.EXTRA_PREFIX_POST, "v1/exec/", exec_action)))
    return {"processes": len(PROCS), "worktrees": 3, "quotas": 2}
