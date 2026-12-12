import asyncio
import os
from pathlib import Path
import uuid

import aiohttp
import pytest

from event_bus_test_client import post_chat_command, send_command
from owned_chat_sessions import MODEL, chat, owned_engine
from owned_engine import Engine, StubProvider, verified_copy, write_fixture

pytestmark = pytest.mark.asyncio


async def test_subscribe_returns_snapshot(chat):
    snapshot = await chat.snapshot()
    assert snapshot["chat_id"] == chat.id
    assert snapshot["runtime"]["state"] == "idle"
    assert snapshot["thread"]["model"] == MODEL


async def test_send_command_accepted(chat):
    body, request_id = await chat.command("user_message", content="Hello, world!")
    assert body["status"] == "queued"
    ack = await chat.next("ack", lambda e: e["client_request_id"] == request_id)
    assert ack["accepted"] is True
    added = await chat.next("message_added", lambda e: e["message"]["role"] == "user")
    assert added["message"]["content"] == "Hello, world!"


async def test_duplicate_command_detected(chat):
    _, request_id = await chat.command("set_params_versioned", expected=200, patch={"model": MODEL})
    body, _ = await chat.command("set_params_versioned", expected=200, request_id=request_id, patch={"model": MODEL})
    assert body["status"] == "replayed"
    await chat.next("ack", lambda e: e["client_request_id"] == request_id and e.get("result", {}).get("status") == "replayed")


async def test_full_message_flow(chat):
    user = await chat.turn("Local deterministic transport")
    snapshot = await chat.snapshot()
    assert any(m["message_id"] == user["message_id"] for m in snapshot["messages"])
    assert any(m["role"] == "assistant" and m["content"] == "first-turn-receipt-acknowledged" for m in snapshot["messages"])


async def test_abort_command(chat):
    body, _ = await chat.command("abort", expected=200)
    assert body["status"] == "aborted"
    assert (await chat.snapshot())["runtime"]["state"] == "idle"


async def test_draft_send_dispatches_during_unrelated_model_discovery(tmp_path):
    refresh_entered = asyncio.get_running_loop().create_future()
    refresh_release = asyncio.Event()
    dispatched = asyncio.Queue()
    prompt = "Send during unrelated model discovery"
    fresh_prompt = "First Send during unrelated model discovery"
    workspace, config, cache = (tmp_path / name for name in ("workspace", "config", "cache"))

    class RecordingProvider(StubProvider):
        async def completion(self, request):
            payload = await request.json()
            if payload.get("stream"):
                dispatched.put_nowait(payload)
            return await super().completion(request)

    class HeldDiscovery(StubProvider):
        async def models(self, request):
            if not refresh_entered.done():
                refresh_entered.set_result(request.transport)
            await refresh_release.wait()
            return await super().models(request)

    binary = verified_copy(Path(os.environ["REFACT_TEST_BINARY"]),
                           os.environ["REFACT_TEST_BINARY_SHA256"], tmp_path / "refact-lsp")
    provider = RecordingProvider(workspace / "release", workspace / "counter", tool_call=False)
    discovery = HeldDiscovery(workspace / "release", workspace / "counter", tool_call=False)
    engine = None
    try:
        await provider.start()
        await discovery.start()
        write_fixture(workspace, config, cache, provider.port)
        engine = Engine(binary, workspace, cache, config)
        engine.start()
        origin = f"http://127.0.0.1:{engine.port}"
        chat_id = uuid.uuid4().hex
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=15)) as client:
            status, preview = await post_chat_command(client, origin, chat_id, {
                "type": "resolve_draft_settings", "client_request_id": uuid.uuid4().hex,
                "model": MODEL, "mode": "ask",
                "patch": {"max_tokens": 1024, "auto_enrichment_enabled": False,
                          "include_project_info": False},
            })
            assert status == 200, preview
            token = preview["draft_settings_token"]
            provider_dir = config / ".config" / "refact" / "providers.d"
            pending = provider_dir / "held-discovery.yaml.tmp"
            pending.write_text(
                "base_provider: vllm\nenabled: true\nenabled_models: [foreground-smoke]\n"
                f"endpoint: http://127.0.0.1:{discovery.port}\n"
            )
            # File watching and discovery startup are fixture setup, not part of
            # the dispatch window. Require the same request to still be held at
            # both handoffs so a discovery timeout cannot explain dispatch.
            pending.replace(pending.with_suffix(""))
            discovery_transport = await asyncio.wait_for(refresh_entered, timeout=4)
            assert discovery_transport is not None and not discovery_transport.is_closing()
            async with asyncio.timeout(4):
                status, receipt = await post_chat_command(
                    client, origin, chat_id, send_command(prompt, draft_settings_token=token),
                )
                assert status == 202 and receipt["status"] == "queued", (status, receipt)
                wire = await dispatched.get()
                assert not discovery_transport.is_closing(), "discovery closed before draft dispatch"
                async with client.post(origin + "/v1/chats", json={
                    "client_request_id": uuid.uuid4().hex,
                    "title": "Fresh chat during model discovery",
                    "seed": {"model": MODEL, "mode": "ask", "max_tokens": 1024,
                             "auto_enrichment_enabled": False, "include_project_info": False},
                }) as response:
                    created = await response.json()
                    assert response.status == 200, created
                fresh_id = created["chat_id"]
                assert fresh_id != chat_id
                status, receipt = await post_chat_command(
                    client, origin, fresh_id, send_command(fresh_prompt),
                )
                assert status == 202 and receipt["status"] == "queued", (status, receipt)
                fresh_wire = await dispatched.get()
                assert not discovery_transport.is_closing(), "discovery closed before fresh chat dispatch"
            assert wire["model"].split("/")[-1] == "foreground-smoke", wire
            assert wire.get("max_tokens", wire.get("max_completion_tokens")) == 1024, wire
            assert any(row["role"] == "user" and prompt in str(row["content"])
                       for row in wire["messages"]), wire
            assert fresh_wire["model"].split("/")[-1] == "foreground-smoke", fresh_wire
            assert fresh_wire.get("max_tokens", fresh_wire.get("max_completion_tokens")) == 1024, fresh_wire
            users = [str(row["content"]) for row in fresh_wire["messages"] if row["role"] == "user"]
            assert users.count(fresh_prompt) == 1, fresh_wire
            assert all(prompt not in content for content in users if content != fresh_prompt), fresh_wire
            assert not discovery.calls
    except Exception as error:
        log_path = getattr(engine, "log_path", None)
        if log_path is not None:
            logs = Path(__file__).resolve().parents[3] / ".refact/verification/owned-chat-sessions"
            _retain_discovery_log(error, log_path, logs)
        raise
    finally:
        refresh_release.set()
        try:
            if engine is not None:
                engine.stop()
        finally:
            try:
                await discovery.stop()
            finally:
                await provider.stop()


def _retain_discovery_log(error, log_path, logs):
    try:
        logs.mkdir(parents=True, exist_ok=True)
        output = logs / f"draft-discovery-{uuid.uuid4().hex}.engine.log"
        with log_path.open("rb") as log:
            log.seek(max(0, os.fstat(log.fileno()).st_size - 64 * 1024))
            output.write_bytes(log.read(64 * 1024))
    except OSError as log_error:
        error.add_note(f"Could not retain the discovery fixture log: {log_error}")
