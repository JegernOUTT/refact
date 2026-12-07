"""Live ownership regression; run with an explicitly verified Linux worker:

REFACT_TEST_BINARY=/absolute/path/to/refact-lsp REFACT_TEST_BINARY_SHA256=<sha256> \
    python -m pytest -q refact-agent/engine/tests/test_planner_board_ownership.py

Requires Python 3.11+, git, aiohttp, and pytest-asyncio. No running daemon or credentials needed.
"""

import asyncio
from contextlib import asynccontextmanager
import json
import os
from pathlib import Path
import subprocess

import aiohttp
from aiohttp import web
import pytest

from event_bus_test_client import post_chat_command, worker_bus
from owned_chat_sessions import Chat
from owned_engine import Engine, HTTP, MODEL, StubProvider, verified_copy, write_fixture


class PlannerProvider(StubProvider):
    """Emit one requested call through the provider's native or Python surface."""

    native_tools = {"set_goal", "get_goal", "update_goal", "validate_goal", "agent_finish"}

    @classmethod
    def tool_request(cls, name, args):
        if name in cls.native_tools:
            return name, args
        assert name.isidentifier(), name
        return "python", {"code": (
            "import json\n"
            "try:\n"
            f"    result = await {name}(**json.loads({json.dumps(args)!r}))\n"
            "    reply = {'content': result['text'], 'tool_failed': not result['ok']}\n"
            "except PermissionError as error:\n"
            "    reply = {'content': str(error), 'tool_failed': True}\n"
            "reply"
        )}

    def __init__(self, workspace: Path):
        super().__init__(workspace / "release", workspace / "invoked", tool_call=False)
        self.turn = None

    async def completion(self, request):
        payload = await request.json()
        call_id, prompt, name, args = self.turn or (None, "", None, None)
        requested = prompt and any(
            prompt == message["content"] for message in payload["messages"]
            if message["role"] == "user"
        )
        advertised = {tool["function"]["name"] for tool in payload.get("tools", [])}
        if requested:
            wire_name, wire_args = self.tool_request(name, args)
            assert wire_name in advertised, (name, advertised)
            self.turn = None
            self.calls.append(call_id)
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": call_id, "type": "function",
                "function": {"name": wire_name, "arguments": json.dumps(wire_args)},
            }]}
            finish = "tool_calls"
        else:
            message = {"role": "assistant", "content": "Ownership test turn finished."}
            finish = "stop"

        response = {"id": "planner-ownership", "model": MODEL, "created": 1}
        if not payload.get("stream"):
            return web.json_response({**response, "object": "chat.completion", "choices": [
                {"index": 0, "message": message, "finish_reason": finish},
            ]})
        for index, call in enumerate(message.get("tool_calls", [])):
            call["index"] = index
        chunk = {**response, "object": "chat.completion.chunk"}
        chunks = [{**chunk, "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
                  for delta, reason in [(message, None), ({}, finish)]]
        return web.Response(content_type="text/event-stream", text=(
            "".join(f"data: {json.dumps(item)}\n\n" for item in chunks) + "data: [DONE]\n\n"
        ))


def init_git(workspace: Path, home: Path) -> str:
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "XDG_CONFIG_HOME": str(home),
           "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}

    def git(*args):
        return subprocess.run(["git", *args], cwd=workspace, env=env, check=True,
                              capture_output=True, text=True, timeout=10).stdout.strip()

    git("init", "--template=")
    (workspace / "README.md").write_text("Disposable planner ownership test\n")
    git("add", "README.md")
    git("-c", "user.name=Ownership Test", "-c", "user.email=test@example.invalid",
        "commit", "-m", "Initialize dummy project")
    return git("rev-parse", "HEAD")


@asynccontextmanager
async def running_engine(binary, workspace, config, cache, phase):
    engine = Engine(binary, workspace, cache, config)
    engine.base_url = f"http://127.0.0.1:{engine.port}"
    try:
        engine.start()
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=30),
                                         read_bufsize=4 * 1024 * 1024) as session:
            http = HTTP(session, engine.port)
            await http.ready()
            await http.request("POST", "/lsp-initialize", {"project_roots": [workspace.as_uri()]})
            yield engine, http
    finally:
        engine.stop()
        if hasattr(engine, "log_path") and engine.log_path.exists():
            engine.log_path.rename(engine.log_path.with_name(f"engine-{phase}.log"))


async def open_bound_chat(engine, http, chat_id, task_id, mode, role, *, chat_type=Chat):
    chat = chat_type(engine, http.session, chat_id)
    snapshot = await chat.snapshot()
    assert snapshot["chat_id"] == chat_id
    thread = snapshot["thread"]
    assert thread["mode"] == mode, thread
    task_meta = thread["task_meta"]
    assert (task_meta["task_id"], task_meta["role"]) == (task_id, role), task_meta
    if role == "planner" and thread["model"] != MODEL:
        await chat.command("set_params_versioned", expected=200, patch={"model": MODEL})
    return chat


async def native_call(chat, provider, label, name, *, accept=None, **args):
    return await planner_call(chat, provider, label, name, accept=accept, args=args)


async def planner_call(chat, provider, label, name, *, accept, args, terminal="idle"):
    call_id = f"call-{label}"
    prompt = f"Ownership regression: {label}"
    provider.turn = (call_id, prompt, name, args)
    wrapped = name not in provider.native_tools
    async with chat.subscribe():
        await chat.next("snapshot")
        await chat.command("user_message", content=prompt)
        if accept is not None and wrapped:
            ask = (await chat.next("python_approval_requested", lambda e: (
                e["request"]["tool_call_id"] == call_id
            )))["request"]
            assert ask["tool_name"] == name and ask["needs_person"], ask
            status, reply = await post_chat_command(chat.session, chat.engine.base_url, chat.id, {
                "type": "python_approval_decision", "client_request_id": f"approve-{call_id}",
                "request_id": ask["request_id"], "decision": "allow_once" if accept else "deny",
            })
            assert status == 200 and reply["status"] == "ok", (status, reply)
        elif accept is not None:
            await chat.next("pause_required", lambda e: any(
                reason["tool_call_id"] == call_id for reason in e["reasons"]
            ))
            await chat.command("tool_decision", tool_call_id=call_id, accepted=accept)
        event = await chat.next("message_added", lambda e: (
            e["message"]["role"] in {"tool", "diff"} and e["message"].get("tool_call_id") == call_id
        ))
        await chat.next("runtime_updated", lambda e: e["state"] == terminal)
    assert provider.calls[-1:] == [call_id], provider.calls
    result = event["message"]
    if not wrapped:
        return result
    assert result["role"] == "tool" and result.get("tool_failed") is False, result
    python = result["python"]
    assert python["status"] == "completed" and not python.get("result_truncated"), python
    (call,) = python["calls"]
    assert call["tool"] == name, call
    raw_result = python["result_preview"]
    assert len(raw_result.encode()) == python["result_bytes"], python
    nested = json.loads(raw_result)
    assert nested["tool_failed"] == (call["status"] != "ok"), (nested, call)
    if accept is False:
        assert call["approval"] == "denied", call
    return nested


def assert_owner(board, chat_id, epoch):
    assert board_owner(board) == (chat_id, epoch)


def board_owner(board):
    return board.get("owner_chat_id"), board.get("owner_epoch")


def card_title(board):
    (card,) = board["cards"]
    assert card["id"] == "T-1", card
    return card["title"]


@asynccontextmanager
async def task_board(http, task_id, *, connect=worker_bus):
    async with connect(http.session, http.base.removesuffix("/v1"), timeout=300) as bus:
        async with asyncio.timeout(20):
            await bus.subscribe(("tasks.list", None))
            while True:
                snapshot = await bus.snapshot("tasks.list")
                if any(task["id"] == task_id for task in snapshot["tasks"]):
                    break
                # tasks.list carries deltas after its initial snapshot.
                await asyncio.sleep(0.05)
                await bus.reset(("tasks.list", None))
            await bus.subscribe(("task.board", None, task_id), ("task.detail", None, task_id))
        yield bus


async def next_board(bus, task_id, *, at_least=0):
    async with asyncio.timeout(20):
        while True:
            board = await bus.snapshot("task.board", resource_id=task_id)
            if board["rev"] >= at_least:
                return board


async def board_checkpoint(http, bus, task_id):
    # A worker reset alone can replay cached state. Touch only the metadata
    # timestamp and wait for task.detail, published after the board is read.
    meta = await http.request("PATCH", f"/tasks/{task_id}/meta", {})
    async with asyncio.timeout(20):
        while True:
            detail = await bus.snapshot("task.detail", resource_id=task_id)
            if detail["meta"]["updated_at"] == meta["updated_at"]:
                break
        await bus.reset(("task.board", None, task_id))
        return await bus.snapshot("task.board", resource_id=task_id)


async def update_card(chat, provider, label, title, *, accepted):
    result = await native_call(chat, provider, label, "board_update", card_id="T-1", title=title)
    if accepted:
        assert not result.get("tool_failed") and result["content"] == "Updated card T-1", result
    else:
        assert result["tool_failed"] is True, result
        assert "task board mutation requires the owning planner chat" in result["content"], result


@pytest.mark.asyncio
async def test_planner_board_ownership_survives_cold_restart(tmp_path):
    source = Path(os.environ["REFACT_TEST_BINARY"]).resolve(strict=True)
    workspace, config, cache = (tmp_path / name for name in ("workspace", "config", "cache"))
    provider = PlannerProvider(workspace)
    binary = verified_copy(source, os.environ["REFACT_TEST_BINARY_SHA256"], tmp_path / "refact-lsp")
    try:
        await provider.start()
        write_fixture(workspace, config, cache, provider.port, model_context=262144)
        (workspace / ".refact/integrations.d/cmdline_smoke.yaml").unlink()
        (workspace / "barrier_tool.py").unlink()
        head = init_git(workspace, config)

        async with running_engine(binary, workspace, config, cache, "before") as (first, http):
            task = await http.request("POST", "/tasks", {"name": "Cold ownership regression"})
            assert task["base_commit"] == head, task
            task_id = task["id"]
            create_chat = f"/tasks/{task_id}/planner-chats"
            a = (await http.request("POST", create_chat, {"mode": "task_planner"}))["chat_id"]
            async with task_board(http, task_id) as board:
                initial = await next_board(board, task_id, at_least=1)
                epoch = initial["owner_epoch"]
                assert epoch > 0
                assert_owner(initial, a, epoch)

                planner_a = await open_bound_chat(first, http, a, task_id, "task_planner", "planner")
                result = await native_call(planner_a, provider, "seed-card", "board_create",
                                           card_id="T-1", title="Original title")
                assert not result.get("tool_failed"), result
                seeded = await next_board(board, task_id, at_least=initial["rev"] + 1)
                assert card_title(seeded) == "Original title"

                linked = (await http.request("POST", create_chat, {"mode": "agent"}))["chat_id"]
                after_link = await board_checkpoint(http, board, task_id)
                b = (await http.request("POST", create_chat, {"mode": "task_planner"}))["chat_id"]
                assert len({a, b, linked}) == 3
                before_restart = await board_checkpoint(http, board, task_id)
                assert before_restart["cards"] == seeded["cards"]

        assert first.process.poll() == 0, "first engine did not stop cleanly"
        async with running_engine(binary, workspace, config, cache, "after") as (second, http):
            assert second.process.pid != first.process.pid
            async with task_board(http, task_id) as board:
                restored = await next_board(board, task_id)
                observed = {
                    "linked chat created": board_owner(after_link),
                    "+Planner B created": board_owner(before_restart),
                    "cold restart": board_owner(restored),
                }
                assert observed == dict.fromkeys(observed, (a, epoch))
                assert restored == before_restart
                planner_a = await open_bound_chat(second, http, a, task_id, "task_planner", "planner")
                planner_b = await open_bound_chat(second, http, b, task_id, "task_planner", "planner")
                await open_bound_chat(second, http, linked, task_id, "agent", "linked")
                assert await board_checkpoint(http, board, task_id) == before_restart

                await update_card(planner_a, provider, "a-after-restart", "Written by A", accepted=True)
                written_a = await next_board(board, task_id, at_least=before_restart["rev"] + 1)
                assert_owner(written_a, a, epoch)
                assert written_a["rev"] == before_restart["rev"] + 1
                assert card_title(written_a) == "Written by A"
                await update_card(planner_b, provider, "b-before-handoff", "Rejected B write", accepted=False)
                assert await board_checkpoint(http, board, task_id) == written_a

                result = await native_call(planner_a, provider, "transfer-to-b", "task_board_authority",
                                           accept=True, action="transfer_owner", target_chat_id=b)
                assert not result.get("tool_failed"), result
                receipt = json.loads(result["content"])
                assert receipt["action"] == "transfer_owner" and receipt["changed"] is True, receipt
                assert (receipt["task_id"], receipt["target_chat_id"], receipt["owner_chat_id"]) == (task_id, b, b)
                transferred = await next_board(board, task_id, at_least=written_a["rev"] + 1)
                assert_owner(transferred, b, epoch + 1)
                assert transferred["rev"] == receipt["rev"] == written_a["rev"] + 1
                assert transferred["cards"] == written_a["cards"]

                await update_card(planner_a, provider, "a-after-handoff", "Rejected A write", accepted=False)
                assert await board_checkpoint(http, board, task_id) == transferred
                await update_card(planner_b, provider, "b-after-handoff", "Written by B", accepted=True)
                written_b = await next_board(board, task_id, at_least=transferred["rev"] + 1)
                assert_owner(written_b, b, epoch + 1)
                assert written_b["rev"] == transferred["rev"] + 1
                assert card_title(written_b) == "Written by B"
    finally:
        await provider.stop()
        binary.unlink()
