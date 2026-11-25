import asyncio

import json
import os
import uuid

import aiohttp
import pytest

from event_bus_test_client import chat_events, fixture_command

pytestmark = pytest.mark.integration


def _base_url() -> str:
    port = os.environ.get("REFACT_LSP_PORT")
    if not port:
        pytest.skip("REFACT_LSP_PORT is unset; live refact-lsp integration tests skipped")
    return f"http://127.0.0.1:{port}"


async def _collect_until(feed, predicate, *, timeout=30, events=None):
    if events is None:
        events = []
    async with asyncio.timeout(timeout):
        while not predicate(events):
            events.append(await anext(feed))
    return events


def _events_have_stream_cycle(events: list[dict]) -> bool:
    seen = {event.get("type") for event in events}
    return {"stream_started", "stream_finished"}.issubset(seen)


def _tool_result_text(events: list[dict]) -> str:
    chunks: list[str] = []
    for event in events:
        if event.get("type") == "stream_delta":
            for op in event.get("ops", []):
                chunks.append(json.dumps(op))
        if event.get("type") in {"message_added", "message_updated"}:
            chunks.append(json.dumps(event.get("message", {})))
    return "\n".join(chunks)


def _background_updates(events: list[dict]) -> list[dict]:
    return [event for event in events if event.get("type") == "background_agent_updated"]


def _has_background_finished_queue_message(events: list[dict], kind: str) -> bool:
    needle = f"[background {kind} finished]"
    for event in events:
        if event.get("type") == "queue_updated":
            if needle in json.dumps(event):
                return True
        if event.get("type") in {"message_added", "message_updated"}:
            if needle in json.dumps(event.get("message", {})):
                return True
    return False


@pytest.mark.asyncio
async def test_subagent_background_default():
    base_url = _base_url()
    chat_id = f"test-bg-subagent-{uuid.uuid4().hex[:8]}"

    async with aiohttp.ClientSession() as client, chat_events(client, base_url, chat_id, timeout=100) as feed:
        assert (await anext(feed))["type"] == "snapshot"
        await fixture_command(
            client,
            base_url,
            chat_id,
            {"type": "set_params_versioned", "patch": {"mode": "agent"}},
        )
        await fixture_command(
            client,
            base_url,
            chat_id,
            {
                "type": "user_message_versioned",
                "content": "Call subagent(task='inspect README', expected_result='summary') once and continue.",
            },
        )

        events = await _collect_until(
            feed,
            lambda seen: _events_have_stream_cycle(seen)
            and "background_agent_id" in _tool_result_text(seen)
            and bool(_background_updates(seen)),
        )
        assert "background_agent_id" in _tool_result_text(events)
        assert _background_updates(events)

        followup = await _collect_until(
            feed,
            lambda seen: _has_background_finished_queue_message(seen, "subagent"),
            timeout=60.0,
            events=events,
        )
        assert _has_background_finished_queue_message(followup, "subagent")


@pytest.mark.asyncio
async def test_delegate_background_with_target_files():
    base_url = _base_url()
    chat_id = f"test-bg-delegate-{uuid.uuid4().hex[:8]}"
    target_files = ["tests/emergency_frog_situation/frog.py"]

    async with aiohttp.ClientSession() as client, chat_events(client, base_url, chat_id, timeout=100) as feed:
        assert (await anext(feed))["type"] == "snapshot"
        await fixture_command(client, base_url, chat_id, {"type": "set_params_versioned", "patch": {"mode": "agent"}})
        await fixture_command(
            client,
            base_url,
            chat_id,
            {
                "type": "user_message_versioned",
                "content": (
                    "Call delegate(description='touch frog', prompt='inspect only', "
                    "expected_result='report', target_files=['tests/emergency_frog_situation/frog.py']) once."
                ),
            },
        )

        events = await _collect_until(
            feed,
            lambda seen: any(
                update.get("agent", {}).get("targetFiles") == target_files
                or update.get("agent", {}).get("target_files") == target_files
                for update in _background_updates(seen)
            ),
        )
        assert any(
            update.get("agent", {}).get("targetFiles") == target_files
            or update.get("agent", {}).get("target_files") == target_files
            for update in _background_updates(events)
        )


@pytest.mark.asyncio
async def test_concurrent_delegates_overlap_warning():
    base_url = _base_url()
    chat_id = f"test-bg-overlap-{uuid.uuid4().hex[:8]}"

    async with aiohttp.ClientSession() as client, chat_events(client, base_url, chat_id, timeout=100) as feed:
        assert (await anext(feed))["type"] == "snapshot"
        await fixture_command(client, base_url, chat_id, {"type": "set_params_versioned", "patch": {"mode": "agent"}})
        await fixture_command(
            client,
            base_url,
            chat_id,
            {
                "type": "user_message_versioned",
                "content": (
                    "Start two delegate calls in parallel with the same "
                    "target_files=['tests/emergency_frog_situation/frog.py'] and report the warning."
                ),
            },
        )

        events = await _collect_until(
            feed,
            lambda seen: "overlap" in _tool_result_text(seen).lower()
            or any("overlap" in json.dumps(update).lower() for update in _background_updates(seen)),
        )
        assert "overlap" in (json.dumps(events).lower())


@pytest.mark.asyncio
async def test_agent_wait_and_cancel():
    base_url = _base_url()
    chat_id = f"test-bg-cancel-{uuid.uuid4().hex[:8]}"

    async with aiohttp.ClientSession() as client, chat_events(client, base_url, chat_id, timeout=100) as feed:
        assert (await anext(feed))["type"] == "snapshot"
        await fixture_command(client, base_url, chat_id, {"type": "set_params_versioned", "patch": {"mode": "agent"}})
        await fixture_command(
            client,
            base_url,
            chat_id,
            {
                "type": "user_message_versioned",
                "content": (
                    "Start a delegate with target_files=['tests/emergency_frog_situation/frog.py'], "
                    "then call agent_wait(agent_id, timeout_ms=10), then agent_cancel(agent_id)."
                ),
            },
        )

        events = await _collect_until(
            feed,
            lambda seen: "agent_wait" in _tool_result_text(seen)
            and ("cancelled" in _tool_result_text(seen).lower() or "canceled" in _tool_result_text(seen).lower()),
            timeout=60.0,
        )
        text = _tool_result_text(events).lower()
        assert "agent_wait" in text
        assert "cancelled" in text or "canceled" in text
