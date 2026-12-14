"""Run against a verified Linux `refact` CLI (it launches its own `refact worker`):

REFACT_TEST_DAEMON_BINARY=/absolute/path/to/refact REFACT_TEST_DAEMON_BINARY_SHA256=<sha256> \
    python -m pytest -q refact-agent/engine/tests/test_planner_board_owner_recovery.py

Requires Python 3.11+, git, aiohttp and pytest-asyncio. No live daemon or credentials.
"""

import asyncio
from contextlib import aclosing, asynccontextmanager
from functools import partial
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
from types import SimpleNamespace
from xml.etree import ElementTree

import aiohttp
import pytest

from event_bus_test_client import AsyncBus, MAX_RECORD_BYTES, open_chat
from owned_chat_sessions import Chat
from owned_engine import HTTP, owns_listener, until, verified_copy, write_fixture
from test_planner_board_ownership import (
    PlannerProvider, assert_owner, board_checkpoint, init_git, native_call, next_board,
    open_bound_chat, task_board, update_card,
)


class WorkerBarrier(PlannerProvider):
    def __init__(self, workspace):
        super().__init__(workspace)
        self.worker_seen = asyncio.Queue()
        self.release = asyncio.Event()

    async def completion(self, request):
        payload = await request.json()
        # Planners also advertise agent_finish. Only the worker gets the card dispatch.
        for message in payload["messages"]:
            content = message.get("content")
            if message["role"] != "user" or not isinstance(content, str) or not content.startswith("<event "):
                continue
            event = ElementTree.fromstring(content)
            if event.get("source") != "tool.task_spawn_agent":
                continue
            assert any(t["function"]["name"] == "agent_finish" for t in payload["tools"])
            self.worker_seen.put_nowait(json.loads(event.findtext("payload")))
            await asyncio.wait_for(self.release.wait(), 90)
            break
        return await super().completion(request)


async def request(session, method, url, *, body=None, expected=200):
    async with session.request(method, url, json=body, allow_redirects=False) as response:
        # Do not print bodies: the preview returns a single-use confirmation.
        assert response.status == expected, (method, url, response.status, expected)
        return await response.json()


@asynccontextmanager
async def project_bus(session, origin, *, timeout=30):
    async with asyncio.timeout(timeout):
        async with session.get(origin + "/v1/event-bus", allow_redirects=False,
                               read_bufsize=MAX_RECORD_BYTES + 16) as response:
            assert response.status == 200 and response.content_type == "text/event-stream"
            bus = AsyncBus(session, origin, response)
            bus.feed(await bus.raw())
            assert bus.identity["kind"] == "daemon"
            assert bus.identity["project_id"] == origin.rsplit("/", 1)[-1]
            yield bus


class DaemonChat(Chat):
    @asynccontextmanager
    async def subscribe(self):
        assert self.bus is None, "chat already subscribed"
        await open_chat(self.session, self.engine.base_url, self.id)
        async with project_bus(self.session, self.engine.base_url, timeout=300) as bus:
            await bus.subscribe(("chat.thread", self.id))
            async with aclosing(bus.chat_events(self.id)) as feed:
                self.bus, self.feed = bus, feed
                try:
                    yield self
                finally:
                    self.bus = self.feed = None


open_daemon_chat = partial(open_bound_chat, chat_type=DaemonChat)


@asynccontextmanager
async def daemon(cli, workspace, home, cache, root):
    state = root / "daemon"
    state.mkdir(mode=0o700)
    password = secrets.token_urlsafe(32)
    config = state / "daemon.yaml"
    config.write_text(json.dumps({"port": 0, "bind": "127.0.0.1", "mdns": {"enabled": False},
                                 "scheduler": {"enabled": False}, "auth": {"enabled": True,
                                 "username": "fixture", "password": password}}))
    config.chmod(0o600)
    temp = root / "tmp"
    temp.mkdir()
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "XDG_CONFIG_HOME": str(home),
           "TMPDIR": str(temp), "XDG_CACHE_HOME": str(cache), "REFACT_CACHE_DIR": str(cache),
           "REFACT_CONFIG_DIR": str(home), "REFACT_DAEMON_DIR": str(state), "REFACT_DISABLE_SCHEDULER": "1",
           "HTTP_PROXY": "http://127.0.0.1:9", "HTTPS_PROXY": "http://127.0.0.1:9",
           "ALL_PROXY": "http://127.0.0.1:9", "NO_PROXY": "localhost,127.0.0.1",
           "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    env.update({k.lower(): v for k, v in env.items() if k.endswith("PROXY")})
    with (root / "daemon.log").open("wb") as log:
        proc = subprocess.Popen([str(cli), "daemon", "--foreground"], env=env, cwd=workspace,
                                stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        async def ready():
            assert proc.poll() is None, "owned daemon exited before readiness"
            info = state / "daemon.json"
            if not info.exists():
                return None
            data = json.loads(info.read_text())
            assert data["pid"] == proc.pid and data["bind"] == "127.0.0.1"
            return data["port"] if owns_listener(proc.pid, data["port"]) else None

        try:
            port = await until("owned daemon readiness", ready, 30)
            base = f"http://127.0.0.1:{port}"
            async with aiohttp.ClientSession(auth=aiohttp.BasicAuth("fixture", password),
                    timeout=aiohttp.ClientTimeout(total=40), read_bufsize=4 * 1024 * 1024) as session:
                try:
                    yield base, session
                finally:
                    await request(session, "POST", base + "/daemon/v1/shutdown", body={"reason": "test"})
                    await asyncio.to_thread(proc.wait, timeout=20)
                    assert proc.returncode == 0
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=10)


async def open_worker(base, session, workspace, cli):
    opened = await request(session, "POST", base + "/daemon/v1/projects/open", body={
        "root": str(workspace), "client_kind": "e2e", "settings": {"ast": False, "vecdb": False,
        "ast_max_files": 0, "vecdb_max_files": 0}})
    worker = opened["worker"]
    assert worker["state"] == "ready" and owns_listener(worker["pid"], worker["http_port"])
    assert (Path("/proc") / str(worker["pid"]) / "exe").samefile(cli)
    project = opened["project_id"]
    http = HTTP(session, worker["http_port"])
    http.base = f"{base}/p/{project}/v1"
    engine = SimpleNamespace(base_url=http.base[:-3])
    await http.request("POST", "/lsp-initialize", {"project_roots": [workspace.as_uri()]})
    return project, worker, engine, http


@pytest.mark.asyncio
async def test_deleted_owner_recovery_and_worker_custody(tmp_path):
    source = Path(os.environ["REFACT_TEST_DAEMON_BINARY"]).resolve(strict=True)
    cli = verified_copy(source, os.environ["REFACT_TEST_DAEMON_BINARY_SHA256"], tmp_path / "refact")
    workspace, home, cache = (tmp_path / name for name in ("workspace", "home", "cache"))
    provider = WorkerBarrier(workspace)
    try:
        await provider.start()
        write_fixture(workspace, home, cache, provider.port, model_context=262144)
        (workspace / "barrier_tool.py").unlink()
        (workspace / ".refact/integrations.d/cmdline_smoke.yaml").unlink()
        head = init_git(workspace, home)
        async with daemon(cli, workspace, home, cache, tmp_path) as (base, session):
            project, first, engine, http = await open_worker(base, session, workspace, cli)
            task = await http.request("POST", "/tasks", {"name": "Disposable owner recovery"})
            assert task["base_commit"] == head
            tid = task["id"]
            chats = f"/tasks/{tid}/planner-chats"
            recovery = http.base + f"/tasks/{tid}/board/owner-recovery"
            preview = recovery + "/preview"
            stop = base + f"/daemon/v1/projects/{project}/stop"
            a = (await http.request("POST", chats, {"mode": "task_planner"}))["chat_id"]
            async with task_board(http, tid, connect=project_bus) as board:
                initial = await next_board(board, tid, at_least=1)
                epoch = initial["owner_epoch"]
                assert_owner(initial, a, epoch)
                for suffix in ["", "?force=true"]:
                    rejected = await request(session, "DELETE", http.base + chats + f"/{a}" + suffix, expected=409)
                    assert rejected["code"] == "board_owner_delete_blocked"
                b = (await http.request("POST", chats, {"mode": "task_planner"}))["chat_id"]
                linked = (await http.request("POST", chats, {"mode": "agent"}))["chat_id"]
                ident = {"expected_owner_chat_id": a, "expected_owner_epoch": epoch, "target_chat_id": b}
                assert (await request(session, "GET", recovery))["owner_state"] == "available"
                assert (await request(session, "POST", preview, body=ident, expected=409))["code"] == "owner_not_recoverable"
                assert await board_checkpoint(http, board, tid) == initial

                planner = await open_daemon_chat(engine, http, a, tid, "task_planner", "planner")
                for label, tool, args in [
                    ("create", "board_create", {"card_id": "T-1", "title": "Held worker"}),
                    ("spawn", "spawn_agent", {"card_id": "T-1"}),
                ]:
                    result = await native_call(planner, provider, label, tool, **args)
                    assert not result.get("tool_failed"), result["content"]
                dispatch = await asyncio.wait_for(provider.worker_seen.get(), 20)
                card, = (await next_board(board, tid, at_least=initial["rev"] + 2))["cards"]
                agent_id = card["agent_chat_id"]
                assert card["column"] == "doing" and agent_id
                assert (dispatch["task_id"], dispatch["planner_chat_id"]) == (tid, a)
                assert dispatch["card_id"] == card["id"] == "T-1"
                assert dispatch["agent_chat_id"] == agent_id

            await request(session, "POST", stop, body={})
            assert not owns_listener(first["pid"], first["http_port"])
            # Model historical damage only while the verified, disposable project worker is stopped.
            path = workspace / ".refact" / "tasks" / tid / "trajectories" / "planner" / f"{a}.json"
            assert path.resolve(strict=True).is_relative_to(workspace)
            path.unlink()

            same, second, engine, http = await open_worker(base, session, workspace, cli)
            assert same == project and first["pid"] != second["pid"]
            agent = await open_daemon_chat(engine, http, agent_id, tid, "task_agent", "agents")
            assert (await agent.snapshot())["thread"]["task_meta"]["planner_chat_id"] == a
            async with task_board(http, tid, connect=project_bus) as board:
                snapshot = await next_board(board, tid)
                assert_owner(snapshot, a, epoch)
                assert (await request(session, "GET", recovery)) == {"owner_chat_id": a, "owner_epoch": epoch, "owner_state": "missing"}
                async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10)) as guest:
                    await request(guest, "POST", preview, body=ident, expected=401)
                assert (await request(session, "POST", preview, body={**ident, "target_chat_id": linked}, expected=400))["code"] == "invalid_target"
                assert (await request(session, "POST", recovery, body={**ident, "confirmation_token": "not-issued"}, expected=403))["code"] == "confirmation_required"
                saved = await request(session, "POST", preview, body=ident)
                stale = await request(session, "POST", preview, body=ident)
                for key, value in ident.items():
                    assert saved[key] == stale[key] == value
                assert await board_checkpoint(http, board, tid) == snapshot
                recovered = await request(session, "POST", recovery, body=saved)
                assert_owner(recovered, b, epoch + 1)
                assert await next_board(board, tid, at_least=recovered["rev"]) == recovered
                assert recovered["cards"] == snapshot["cards"]
                assert recovered["rev"] == snapshot["rev"] + 1
                assert recovered["owner_custody"][-1]["from"] == a
                assert recovered["owner_custody"][-1]["to"] == b
                assert (await request(session, "POST", recovery, body=stale, expected=409))["code"] == "owner_changed"
                assert (await request(session, "POST", recovery, body=saved, expected=403))["code"] == "confirmation_required"
                assert (await agent.snapshot())["thread"]["task_meta"]["planner_chat_id"] == b

            await request(session, "POST", stop, body={})
            same, third, engine, http = await open_worker(base, session, workspace, cli)
            assert same == project and second["pid"] != third["pid"]
            async with task_board(http, tid, connect=project_bus) as board:
                restored = await next_board(board, tid)
                assert_owner(restored, b, epoch + 1)
                assert restored["cards"][0]["agent_chat_id"] == agent_id
                agent = await open_daemon_chat(engine, http, agent_id, tid, "task_agent", "agents")
                assert (await agent.snapshot())["thread"]["task_meta"]["planner_chat_id"] == b
                new = await open_daemon_chat(engine, http, b, tid, "task_planner", "planner")
                await update_card(new, provider, "owner-write", "Recovery verified", accepted=True)
                assert (await next_board(board, tid, at_least=restored["rev"] + 1))["cards"][0]["title"] == "Recovery verified"
    finally:
        provider.release.set()
        await provider.stop()
        cli.unlink()
