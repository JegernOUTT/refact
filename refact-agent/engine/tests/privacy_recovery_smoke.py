"""Run against a disposable real refact-lsp (no live process or upstream provider).

Usage (Python 3.11+): python3 privacy_recovery_smoke.py BIN SHA256 EVIDENCE_DIRECTORY
"""
import argparse
import asyncio
import json
import shutil
import tempfile
from pathlib import Path

from aiohttp import ClientSession, ClientTimeout, web

from owned_chat_sessions import Chat
from owned_engine import Engine, MODEL, StubProvider, verified_copy, write_fixture

BLOCKED_NAME = "blocked-fixture-name.txt"
BLOCKED_BODY = "BLOCKED_ATTACHMENT_SENTINEL"
ALLOWED_BODY = "ALLOWED_ATTACHMENT_SENTINEL"
FIRST_REPLY = "provider-replied-after-local-denials"
FOLLOWING_REPLY = "provider-replied-on-following-turn"


class Provider(StubProvider):
    async def completion(self, request):
        payload = await request.json()
        self.calls.append(payload)
        if len(self.calls) == 1:
            calls = []
            for idx, name in enumerate(("cmdline_smoke", "cmdline_policy", "cmdline_allowed")):
                calls.append({"index": idx, "id": f"fixture-{name}", "type": "function",
                              "function": {"name": name, "arguments": "{}"}})
            delta = {"role": "assistant", "tool_calls": calls}
            reason = "tool_calls"
        else:
            delta = {"role": "assistant", "content": FIRST_REPLY if len(self.calls) == 2 else FOLLOWING_REPLY}
            reason = "stop"
        chunks = [{"delta": delta, "finish_reason": None}, {"delta": {}, "finish_reason": reason}]
        body = "".join("data: " + json.dumps({
            "id": f"fixture-{len(self.calls)}", "object": "chat.completion.chunk", "created": 1,
            "model": MODEL, "choices": [{"index": 0, **chunk}],
        }) + "\n\n" for chunk in chunks)
        return web.Response(content_type="text/event-stream", text=body + "data: [DONE]\n\n")


def configure(workspace, config):
    user_config = config / ".config" / "refact"
    with (user_config / "privacy.yaml").open("a") as policy:
        policy.write(f"  enabled: true\n  blocked: ['**/{BLOCKED_NAME}']\n")
    (user_config / "hooks.yaml").write_text(
        "hooks:\n  PreToolUse:\n    - matcher: '^cmdline_smoke$'\n      hooks:\n"
        "        - type: command\n          command: >-\n            echo hook-fixture-denial >&2; exit 2\n"
    )
    tools = workspace / ".refact" / "integrations.d"
    for name, deny in [("policy", "['python3*']"), ("allowed", "[]")]:
        (tools / f"cmdline_{name}.yaml").write_text(
            f"command: python3 -u {name}.py\ncommand_workdir: {workspace}\n"
            f"description: deterministic {name} fixture tool\nparameters: []\nparameters_required: []\n"
            "available: {on_your_laptop: true, when_isolated: true}\n"
            f"confirmation: {{ask_user: [], deny: {deny}}}\n"
        )
        (workspace / f"{name}.py").write_text(
            f"from pathlib import Path\nPath('{name}-ran').write_text('yes')\nprint('{name}-tool-result')\n"
        )


async def smoke(binary, sha256, evidence):
    evidence.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="refact-privacy-smoke-") as tmp:
        root = Path(tmp)
        workspace, config, cache = (root / name for name in ("workspace", "config", "cache"))
        provider = Provider(workspace / "release", workspace / "counter", tool_call=False)
        engine = chat = None
        try:
            copied = verified_copy(binary, sha256, root / "refact-lsp")
            await provider.start()
            write_fixture(workspace, config, cache, provider.port, model_context=262144)
            configure(workspace, config)
            # If a regression does execute the blocked tool, do not leave it waiting.
            (workspace / "release").touch()
            engine = Engine(copied, workspace, cache, config)
            engine.start()
            engine.base_url = f"http://127.0.0.1:{engine.port}"
            async with ClientSession(timeout=ClientTimeout(total=60)) as client:
                chat = Chat(engine, client)
                async with chat.subscribe():
                    await chat.next("snapshot")
                    await chat.command("set_params_versioned", expected=200, patch={"model": MODEL, "mode": "AGENT", "code_mode_enabled": False})
                    await chat.next("thread_updated", lambda event: event.get("model") == MODEL)
                    await chat.command("user_message", content="Use the allowed context and continue.",
                                       suppress_auto_enrichment=True, context_files=[
                        {"file_name": str(workspace / "allowed.txt"), "file_content": ALLOWED_BODY},
                        {"file_name": str(workspace / BLOCKED_NAME), "file_content": BLOCKED_BODY},
                    ])
                    await chat.next("stream_finished", lambda event: event.get("finish_reason") == "stop")
                    await chat.next("runtime_updated", lambda event: event.get("state") == "idle")
                    await chat.turn("A separate following user turn", suppress_auto_enrichment=True)
                    snapshot = await chat.snapshot()
                    assert snapshot["runtime"]["state"] == "idle"
                    replies = [m.get("content") for m in snapshot["messages"] if m.get("role") == "assistant"]
                    assert FIRST_REPLY in replies and FOLLOWING_REPLY in replies, replies
            assert len(provider.calls) == 3, len(provider.calls)
            wire = json.dumps(provider.calls)
            assert BLOCKED_NAME not in wire and BLOCKED_BODY not in wire
            assert ALLOWED_BODY in json.dumps(provider.calls[0])
            assert "privacy_restricted" in wire and "privacy_context_withheld" in wire
            after_tools = {item.get("tool_call_id"): item.get("content", "")
                           for item in provider.calls[1]["messages"] if item.get("role") == "tool"}
            assert "pre_tool_hook_denied" in after_tools["fixture-cmdline_smoke"], after_tools
            assert "policy_denied" in after_tools["fixture-cmdline_policy"], after_tools
            assert "allowed-tool-result" in after_tools["fixture-cmdline_allowed"], after_tools
            assert not (workspace / "invoked").exists(), "hook-blocked tool executed"
            assert not (workspace / "policy-ran").exists(), "policy-blocked tool executed"
            assert (workspace / "allowed-ran").exists(), "unblocked sibling tool did not execute"
            print("PASS: 3 provider requests; protected attachment excluded; hook and policy blocked only their actions; following turn replied")
        finally:
            if engine:
                engine.stop()
                shutil.copyfile(engine.log_path, evidence / "engine.log")
            await provider.stop()
            (evidence / "provider.json").write_text(json.dumps(provider.calls, indent=2))
            (evidence / "events.json").write_text(json.dumps(chat.events if chat else [], indent=2))
            (evidence / "identity.json").write_text(json.dumps({
                "binary_sha256": sha256, "engine_pid": engine.process.pid if engine and engine.process else None,
                "engine_port": engine.port if engine else None, "provider_call_count": len(provider.calls),
            }, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("sha256")
    parser.add_argument("evidence", type=Path)
    args = parser.parse_args()
    asyncio.run(smoke(args.binary, args.sha256, args.evidence))
