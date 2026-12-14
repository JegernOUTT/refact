"""Opt-in engine-side Instant Chat latency benchmark (not a pytest lane).

From the repository root, using Python 3.11+ and the owned-engine test dependencies:
  python3 refact-agent/engine/tests/owned_instant_chat_latency.py \\
    --binary /absolute/path/to/refact-lsp --binary-sha256 APPROVED_SHA256 \\
    --warmup 3 --samples 30

Requires the event bus and the plain user_message command.
A local OpenAI-compatible stub streams one deterministic response. This does not
measure upstream provider latency, browser rendering, or internal engine spans.
"""

import argparse
import asyncio
import hashlib
import json
import math
from pathlib import Path
import re
import sys
import tempfile
import time
import uuid

import aiohttp
from event_bus_test_client import open_chat, send_command, worker_bus
from aiohttp import web

from owned_engine import Engine, MODEL, StubProvider, ephemeral_port, verified_copy, write_fixture


CHAT_MODE = "ask"
CHAT_TITLE = "Owned Instant Chat latency"
PROMPT_PREFIX = "Reply to benchmark "
PHASES = {
    "command_to_queued_ack": ("command_send", "queued_ack_sse"),
    "command_to_canonical_user": ("command_send", "canonical_user_sse"),
    "command_to_provider_arrival": ("command_send", "provider_arrival"),
    "command_to_first_assistant_content": ("command_send", "first_assistant_content_sse"),
    "queued_ack_to_canonical_user": ("queued_ack_sse", "canonical_user_sse"),
    "queued_ack_to_provider_arrival": ("queued_ack_sse", "provider_arrival"),
    "queued_ack_to_first_assistant_content": ("queued_ack_sse", "first_assistant_content_sse"),
    "canonical_user_to_provider_arrival": ("canonical_user_sse", "provider_arrival"),
    "provider_arrival_to_first_assistant_content": ("provider_arrival", "first_assistant_content_sse"),
}
OBSERVATIONS = {
    "command_send": "Driver starts issuing the measured HTTP POST, before aiohttp sends it.",
    "queued_ack_sse": "Complete SSE frame with the matching accepted queue ACK; not the POST response.",
    "canonical_user_sse": "Complete SSE message_added frame for the matching canonical user message.",
    "provider_arrival": "Local stub enters its completion HTTP handler, before reading/parsing the body.",
    "first_assistant_content_sse": "Complete SSE stream_delta frame with the first nonempty append_content for the correlated assistant stream.",
}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(part[key] for part in content if isinstance(part, dict)
                         for kind, key in (("type", "text"), ("m_type", "m_content"))
                         if part.get(kind) == "text" and isinstance(part.get(key), str))
    return ""


class LatencyProvider(StubProvider):
    async def completion(self, request):
        arrival = time.monotonic_ns()
        raw = await request.read()
        call = {"arrival": arrival, "raw": raw}
        self.calls.append(call)
        payload = json.loads(raw)
        model = payload.get("model")
        if payload.get("stream") is not True or model not in (MODEL, MODEL.split("/", 1)[1]):
            raise web.HTTPBadRequest(text="expected streaming request for the owned stub model")
        messages = payload.get("messages", [])
        # Tool-availability notices also use the user role, even after the command.
        # Never answer from a previous turn or a prompt embedded in other context.
        matches = []
        for msg in reversed(messages):
            if msg["role"] == "assistant":
                break
            if msg["role"] == "user":
                match = re.fullmatch(re.escape(PROMPT_PREFIX) + r"([0-9a-f]{32})", text_of(msg["content"]))
                if match:
                    matches.append((msg["content"], match[1]))
        if len(matches) != 1:
            raise web.HTTPBadRequest(text="current provider turn must contain exactly one benchmark prompt")
        latest_user, nonce = matches[0]
        text = "ok " + nonce
        call.update(model=model, latest_user=latest_user, message_count=len(messages), output=text)
        response = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
        await response.prepare(request)
        for delta, finish in (({"role": "assistant"}, None), ({"content": text}, None), ({}, "stop")):
            chunk = {"id": "stub-" + nonce, "object": "chat.completion.chunk", "created": 1, "model": model,
                     "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            await response.write(f"data: {json.dumps(chunk)}\n\n".encode())
        await response.write_eof(b"data: [DONE]\n\n")
        return response


async def timestamped_events(bus, chat_id):
    previous = bus.last_record  # initial thread snapshot
    async for event in bus.chat_events(chat_id):
        seen_at = time.monotonic_ns()
        frame = bus.last_record
        require(frame["epoch"] == previous["epoch"] and int(frame["seq"]) == int(previous["seq"]) + 1,
                "chat bus cursor changed during benchmark")
        last_seq = int(previous["payload"]["seq"])
        previous = frame
        if frame["type"] == "snapshot":
            # Replay rollover checkpoints the last delivered chat event. It advances
            # the bus cursor, but must not replace or stand in for a measured event.
            require(event["type"] == "snapshot" and int(event["seq"]) == last_seq,
                    "unexpected chat SSE resnapshot during sample")
            continue
        require(int(event["seq"]) == last_seq + 1, "non-contiguous chat event sequence during sample")
        yield seen_at, event


async def request_json(client, method, url, expected, body=None):
    async with client.request(method, url, json=body, allow_redirects=False) as response:
        text = await response.text()
        require(response.status == expected, f"{method} {url}: expected HTTP {expected}, got {response.status}: {text}")
        return json.loads(text)


async def observe_turn(feed, chat_id, command, stamps):
    request_id = command["client_request_id"]
    user_id = assistant_id = None
    turn_id = None
    content = ""
    stopped = canonical_assistant = idle = turn_completed = False
    async for seen_at, event in feed:
        kind = event["type"]
        require(kind not in ("snapshot", "snapshot_chunk"), "unexpected chat SSE resnapshot during sample")
        require(event.get("chat_id") == chat_id, f"unexpected chat SSE event origin: {event.get('chat_id')}")
        if kind == "ack" and event.get("client_request_id") == request_id:
            result = event.get("result") or {}
            require(event.get("accepted") is True, f"engine rejected {request_id}: {result}")
            queued = result.get("status") == "queued" and result.get("client_request_id") == request_id
            if queued:
                stamps.setdefault("queued_ack_sse", seen_at)
        elif kind == "turn_progress_updated" and "queued_ack_sse" in stamps:
            progress = event["turn_progress"]
            if progress["stage"] == "queued":
                require(turn_id is None, "unexpected additional turn in idle-chat sample")
                turn_id = progress["turn_id"]
            elif progress["turn_id"] == turn_id:
                require(progress["stage"] not in ("failed", "cancelled", "blocked"), f"turn failed: {progress}")
                if progress["stage"] == "completed":
                    turn_completed = True
        elif kind == "message_added":
            message = event["message"]
            if message["role"] == "user":
                require(user_id is None and message.get("client_message_id") == command["client_message_id"]
                        and text_of(message["content"]) == command["content"] and message.get("message_id"),
                        f"unexpected canonical user message for {request_id}: {message}")
                user_id = message["message_id"]
                stamps["canonical_user_sse"] = seen_at
            elif message["role"] == "assistant" and message.get("message_id") == assistant_id:
                require(stopped and text_of(message["content"]) == content,
                        "canonical assistant output did not match its stream")
                canonical_assistant = True
            elif message["role"] == "error":
                raise RuntimeError(f"turn emitted an error: {message['content']}")
        elif kind == "stream_started":
            require(user_id and assistant_id is None and event.get("message_id"), "unexpected assistant stream")
            assistant_id = event["message_id"]
        elif kind == "stream_delta" and event.get("message_id") == assistant_id:
            text = "".join(op["text"] for op in event["ops"] if op["op"] == "append_content")
            if text:
                stamps.setdefault("first_assistant_content_sse", seen_at)
                content += text
        elif kind == "stream_finished" and event.get("message_id") == assistant_id:
            require(event.get("finish_reason") == "stop", f"assistant stream did not finish normally: {event}")
            stopped = True
        elif kind == "runtime_updated":
            require(not event.get("error"), f"runtime error: {event.get('error')}")
            idle = event.get("state") == "idle"
        if idle and stopped and canonical_assistant and (turn_id is None or turn_completed):
            return user_id, assistant_id, content


async def sample(client, commands_url, chat_id, feed, provider, timeout):
    nonce = uuid.uuid4().hex
    command = send_command(PROMPT_PREFIX + nonce, request_id=nonce, client_message_id=nonce)
    stamps = {}
    before = len(provider.calls)

    async def send():
        stamps["command_send"] = time.monotonic_ns()
        receipt = await request_json(client, "POST", commands_url, 202, command)
        require(receipt.get("status") == "queued" and receipt.get("client_request_id") == nonce,
                f"unexpected Send receipt: {receipt}")

    # Read SSE concurrently with the POST: waiting for the HTTP reply would bias
    # ACK/user/content timestamps when the event can arrive first.
    async with asyncio.timeout(timeout), asyncio.TaskGroup() as group:
        observation = group.create_task(observe_turn(feed, chat_id, command, stamps))
        group.create_task(send())
    user_id, assistant_id, output = observation.result()
    require(len(provider.calls) == before + 1, f"expected one provider completion for {nonce}")
    call = provider.calls[before]
    require(command["content"] in text_of(call.get("latest_user")) and output == call.get("output") == "ok " + nonce,
            f"provider input/output did not correlate with command {nonce} and assistant stream {assistant_id}")
    stamps["provider_arrival"] = call["arrival"]
    require(stamps.keys() == OBSERVATIONS.keys(), f"missing observations: {OBSERVATIONS.keys() - stamps.keys()}")
    require(stamps["command_send"] <= min(stamps.values())
            and stamps["provider_arrival"] <= stamps["first_assistant_content_sse"], "inconsistent driver timestamps")
    return {"client_request_id": nonce, "client_message_id": nonce, "prompt": command["content"],
            "canonical_user_message_id": user_id, "assistant_message_id": assistant_id, "assistant_content": output,
            "provider_model": call["model"], "provider_latest_user_content": call["latest_user"],
            "provider_input_sha256": hashlib.sha256(call["raw"]).hexdigest(), "provider_input_bytes": len(call["raw"]),
            "provider_message_count": call["message_count"], "observed_monotonic_ns": stamps,
            "latency_ms": {name: (stamps[end] - stamps[start]) / 1e6 for name, (start, end) in PHASES.items()}}


def safe_port():
    port = ephemeral_port()
    require(port != 8001, "reserved live port selected by OS; refusing to bind")
    return port


async def wait_for_model(bus):
    await bus.subscribe(("catalog.caps", None))
    # The initial catalog snapshot can precede discovery. Stay on this subscription
    # for the ready projection rather than issuing a Send against provisional caps.
    while True:
        frame = await bus.record()
        payload = frame["payload"]
        if frame["type"] == "snapshot":
            caps = payload["sections"]["caps"]
        elif frame["type"] == "delta" and payload.get("section") == "caps":
            caps = payload["value"]
        else:
            continue
        if caps is None:
            continue
        require(caps.get("status") != "unavailable", "catalog.caps is unavailable")
        if MODEL.split("/", 1)[0] in caps.get("metadata", {}).get("pending_model_discovery", []):
            continue
        require(caps["chat_models"].get(MODEL, {}).get("enabled") is True, f"owned model not enabled: {MODEL}")
        return


async def measure(client, base, workspace, provider, args):
    chat_id = "instant-latency-" + uuid.uuid4().hex
    origin = base.removesuffix("/v1")
    commands_url = f"{base}/chats/{chat_id}/commands"
    async with asyncio.timeout(args.timeout):
        await request_json(client, "POST", base + "/lsp-initialize", 200, {"project_roots": [workspace.as_uri()]})
        async with worker_bus(client, origin, timeout=args.timeout) as bus:
            await wait_for_model(bus)
        revision = await open_chat(client, origin, chat_id, seed={"model": MODEL, "mode": CHAT_MODE})
        # Title is metadata, not an ordinary setting, and prevents extra inference.
        configured = await request_json(client, "POST", commands_url, 200, {
            "type": "set_params", "client_request_id": uuid.uuid4().hex, "patch": {"title": CHAT_TITLE},
        })
        require(configured.get("status") == "applied", f"chat setup did not apply: {configured}")

    samples = []
    async with worker_bus(client, origin, timeout=args.timeout * (2 + args.warmup + args.samples)) as bus:
        async with asyncio.timeout(args.timeout):
            await bus.subscribe(("chat.thread", chat_id))
            snapshot = await bus.snapshot("chat.thread")
            require(snapshot["type"] == "snapshot" and snapshot["chat_id"] == chat_id
                    and snapshot["settings_revision"] == revision, "chat did not expose its opened revision")
            thread, runtime = snapshot["thread"], snapshot["runtime"]
            require(thread.get("model") == MODEL and thread.get("mode") == CHAT_MODE
                    and thread.get("title") == CHAT_TITLE and runtime.get("state") == "idle"
                    and runtime.get("queue_size") == 0, "chat did not start idle with expected settings")
        feed = timestamped_events(bus, chat_id)
        try:
            for index in range(args.warmup + args.samples):
                warmup = index < args.warmup
                try:
                    result = await sample(client, commands_url, chat_id, feed, provider, args.timeout)
                except Exception as exc:
                    stage = f"warmup {index + 1}" if warmup else f"sample {index - args.warmup + 1}"
                    raise RuntimeError(f"{stage} failed") from exc
                if not warmup:
                    samples.append({"turn": index + 1, **result})
        finally:
            await feed.aclose()
    require(len(provider.calls) == args.warmup + args.samples, "unexpected additional provider traffic")
    return {"chat_id": chat_id, "opened_settings_revision": revision, "samples": samples}


async def run(args):
    require(__debug__, "run without -O; the owned engine harness uses assertions to verify binary/listener ownership")
    source = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="owned-instant-chat-latency-") as directory:
        root = Path(directory)
        binary = verified_copy(source, args.binary_sha256, root / "refact-lsp")
        workspace, config, cache = (root / name for name in ("workspace", "config", "cache"))
        provider = LatencyProvider(workspace / "release", workspace / "provider-invocations", port=safe_port(), tool_call=False)
        engine = None
        try:
            await provider.start()
            write_fixture(workspace, config, cache, provider.port)
            (workspace / ".refact" / "integrations.d" / "cmdline_smoke.yaml").unlink()
            (workspace / "barrier_tool.py").unlink()
            engine = Engine(binary, workspace, cache, config, port=safe_port())
            engine.start()
            timeout = aiohttp.ClientTimeout(total=None, connect=args.timeout, sock_read=args.timeout)
            async with aiohttp.ClientSession(timeout=timeout, trust_env=False) as client:
                return await measure(client, f"http://127.0.0.1:{engine.port}/v1", workspace, provider, args)
        finally:
            try:
                if engine is not None:
                    engine.stop()
            finally:
                await provider.stop()


def percentile(values, fraction):
    return sorted(values)[math.ceil(fraction * len(values)) - 1]


def positive_int(value):
    parsed = int(value)
    if parsed <= 0:
        raise argparse.ArgumentTypeError("must be a positive integer")
    return parsed


def sha256(value):
    if not re.fullmatch("[0-9a-fA-F]{64}", value):
        raise argparse.ArgumentTypeError("expected an explicit 64-digit SHA-256")
    return value.lower()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, required=True, help="exact owned engine candidate")
    parser.add_argument("--binary-sha256", type=sha256, required=True, help="approved candidate SHA-256")
    parser.add_argument("--warmup", type=positive_int, default=3, help="complete turns excluded from statistics")
    parser.add_argument("--samples", type=positive_int, default=30)
    parser.add_argument("--timeout", type=positive_int, default=30, help="setup/sample timeout in seconds (not a latency criterion)")
    args = parser.parse_args()
    if sys.version_info < (3, 11):
        parser.error("Python 3.11 or newer is required; no fixture was started")
    result = asyncio.run(run(args))
    samples = result["samples"]
    print(json.dumps({
        "binary": str(args.binary.resolve()), "binary_sha256": args.binary_sha256,
        "wire_command_type": "user_message",
        "send_path": "plain Send",
        "chat_mode": CHAT_MODE, "model": MODEL, "provider": "local streaming OpenAI stub",
        "profile": "serial short text turns in one warm idle ordinary pre-titled chat; growing history; no tools invoked",
        "warmup_excluded": args.warmup, "samples_requested": args.samples, "timeout_seconds": args.timeout,
        "observation_definitions": OBSERVATIONS,
        "latency_note": "Driver observations from one monotonic clock. SSE can be observed after provider arrival; signed cross-stream differences are intentional. No internal engine spans.",
        "phase_endpoints": PHASES, "percentile_method": "nearest rank (ceil(p * N))",
        "summary_ms": {name: {label: percentile([item["latency_ms"][name] for item in samples], fraction)
                              for label, fraction in (("p50", .50), ("p95", .95))} for name in PHASES},
        **result,
    }, indent=2))


if __name__ == "__main__":
    main()
