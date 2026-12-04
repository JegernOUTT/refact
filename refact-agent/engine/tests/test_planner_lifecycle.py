"""Owned-worker planner lifecycle. Set REFACT_TEST_BINARY and REFACT_TEST_BINARY_SHA256."""

import json
import os
from pathlib import Path
import subprocess

from aiohttp import web
import pytest
import yaml

from owned_chat_sessions import Chat
from owned_engine import MODEL, until, verified_copy, write_fixture
from test_planner_board_ownership import PlannerProvider, open_bound_chat, running_engine


class LifecycleProvider(PlannerProvider):
    async def completion(self, request):
        payload = await request.json()
        if any("Review this completed task card." in str(m["content"]) for m in payload["messages"]):
            message = {"role": "assistant", "content": "PASS"}
            response = {"id": "fixture-review", "model": MODEL, "created": 1}
            if not payload.get("stream"):
                return web.json_response({**response, "object": "chat.completion", "choices": [
                    {"index": 0, "message": message, "finish_reason": "stop"},
                ]})
            chunk = {**response, "object": "chat.completion.chunk", "choices": [
                {"index": 0, "delta": message, "finish_reason": "stop"},
            ]}
            return web.Response(content_type="text/event-stream", text=f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n")
        return await super().completion(request)


async def call(chat, provider, label, tool, *, accept=None, terminal="idle", **args):
    tool_id = f"call-{label}"
    prompt = f"Planner lifecycle fixture: {label}"
    provider.turn = (tool_id, prompt, tool, args)
    async with chat.subscribe():
        await chat.next("snapshot")
        await chat.command("user_message", content=prompt)
        if accept is not None:
            await chat.next("pause_required", lambda e: any(
                r["tool_call_id"] == tool_id for r in e["reasons"]
            ))
            await chat.command("tool_decision", tool_call_id=tool_id, accepted=accept)
        event = await chat.next("message_added", lambda e: (
            e["message"]["role"] in {"tool", "diff"} and e["message"].get("tool_call_id") == tool_id
        ))
        await chat.next("runtime_updated", lambda e: e["state"] == terminal)
    assert provider.calls[-1:] == [tool_id]
    return event["message"]


@pytest.mark.asyncio
async def test_owned_planner_lifecycle(tmp_path):
    source = Path(os.environ["REFACT_TEST_BINARY"]).resolve(strict=True)
    binary = verified_copy(source, os.environ["REFACT_TEST_BINARY_SHA256"], tmp_path / "refact-lsp")
    ws, cfg, cache = (tmp_path / name for name in ("workspace", "config", "cache"))
    provider = LifecycleProvider(ws)
    await provider.start()
    try:
        write_fixture(ws, cfg, cache, provider.port, model_context=262144, max_output_tokens=4096)
        (ws / ".refact/integrations.d/cmdline_smoke.yaml").unlink()
        (ws / "barrier_tool.py").unlink()
        defaults = {"chat": {"model": MODEL}, "chat_light": {"model": MODEL}}
        (ws / ".refact/model_defaults.yaml").write_text(yaml.safe_dump(defaults))
        # Only synthetic data and a loopback provider are present. The checkout
        # executor also requires paths allowed by its ordinary local policy.
        (cfg / ".config/refact/privacy.yaml").write_text("privacy_rules: {}\n")
        git_env = {"PATH": os.environ["PATH"], "HOME": str(cfg), "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}

        def git(*args):
            return subprocess.check_output(["git", *args], cwd=ws, env=git_env, text=True).strip()

        git("init", "-q", "-b", "main", "--template=")
        git("config", "user.name", "Planner fixture")
        git("config", "user.email", "planner@example.invalid")
        (ws / ".gitignore").write_text(".refact/\n")
        git("add", ".gitignore")
        git("commit", "-qm", "Create planner fixture")
        head = git("rev-parse", "main")
        branch = "planner-lifecycle"
        git("branch", branch)
        async with running_engine(binary, ws, cfg, cache, "planner-lifecycle") as (engine, http):
            task = (await http.request("POST", "/tasks", {"name": "Planner lifecycle"}))["id"]
            route = f"/tasks/{task}/planner-chats"
            owner, successor, reviewer = [
                (await http.request("POST", route, {"mode": "task_planner"}))["chat_id"]
                for _ in range(3)
            ]
            planner = await open_bound_chat(engine, http, owner, task, "task_planner", "planner")
            next_planner = await open_bound_chat(engine, http, successor, task, "task_planner", "planner")
            peer = await open_bound_chat(engine, http, reviewer, task, "task_planner", "planner")
            task_dir = ws / ".refact/tasks" / task

            def board():
                return yaml.safe_load((task_dir / "board.yaml").read_text())

            def card(card_id):
                return next(c for c in board()["cards"] if c["id"] == card_id)

            async def ok(label, tool, *, chat=planner, **args):
                result = await call(chat, provider, label, tool, **args)
                assert not result.get("tool_failed"), result
                return result["content"]

            assert yaml.safe_load(await ok("discover", "board_discover", task_id=task))["owner_chat_id"] == owner
            assert json.loads(await ok("overview", "work_overview", scope="root"))["root"] == owner
            await ok("install-goal", "set_goal", content="Keep this workflow local", plan={"content": "Build two fixture cards."})
            goal = json.loads(await ok("paused-goal", "get_goal"))["goal"]
            assert goal["status"] == "paused" and goal["owner"]["id"] == task
            await ok("create-doc", "doc_create", slug="fixture", name="Fixture", kind="brief", content="Disposable notes")
            assert "Disposable notes" in await ok("read-doc", "doc_get", slug="fixture")
            for card_id, name, dependency in (("T-1", "alpha", ""), ("T-2", "beta", "T-1")):
                await ok(f"create-{name}", "board_create", card_id=card_id, title=name,
                         depends_on=dependency, target_files=f"{name}.txt",
                         instructions=f"Create {name}.txt.\nVerify: `grep -Fx 'fixture {name}' {name}.txt`")
            baseline = board()["rev"]
            forbidden = await call(peer, provider, "nonowner-update", "board_update", card_id="T-1", title="Stolen")
            assert forbidden.get("tool_failed") and board()["rev"] == baseline
            blocked = await call(planner, provider, "blocked-spawn", "spawn_agent", card_id="T-2", base_branch=branch)
            assert "dependency_unsatisfied" in blocked["content"] and board()["rev"] == baseline
            await ok("claim", "board_claim", card_id="T-1", idempotency_key="fixture")
            assert json.loads(await ok("repeat-claim", "board_claim", card_id="T-1", idempotency_key="fixture"))["already_held"]
            await ok("release", "board_claim", card_id="T-1", release=True)
            assert "T-1" not in board().get("card_claims", {})
            await ok("comment", "card_comment_add", card_id="T-1", body="Planner fixture comment")
            assert "Planner fixture comment" in await ok("comments", "card_comment_list", card_id="T-1")
            await ok("create-disposable", "board_create", card_id="T-3", title="Disposable")
            await ok("fail-disposable", "mark_failed", card_id="T-3", reason="Intentional")
            assert card("T-3")["column"] == "failed"
            await ok("reopen-disposable", "board_move", card_id="T-3", column="planned")
            await ok("delete-disposable", "board_delete", card_id="T-3")
            assert [c["id"] for c in board()["cards"]] == ["T-1", "T-2"]
            await ok("add-reviewer", "task_board_authority", action="add_reviewer", target_chat_id=reviewer)
            assert board()["reviewer_chat_ids"] == [reviewer]
            rev = board()["rev"]
            await call(planner, provider, "deny-policy", "task_board_authority", accept=False,
                       action="set_review_policy", review_policy="independent_required")
            assert board()["rev"] == rev
            await ok("approve-policy", "task_board_authority", accept=True,
                     action="set_review_policy", review_policy="independent_required")
            assert board()["review_policy"] == "independent_required"

            async def handoff():
                before = board()
                assert before["owner_chat_id"] == owner
                assert card("T-1")["column"] == "done" and card("T-2")["column"] == "planned"
                assert card("T-1")["verifier_report"]["passed"]
                assert before["review_attestations"]["T-1"]["reviewer_chat_id"] == reviewer
                assert before["card_outcomes"]["T-1"]["finalized"]["finalized_by"] == owner
                request = json.loads(await ok("request-handoff", "task_board_authority", chat=next_planner,
                                              action="request_transfer"))
                assert not request["changed"] and request["notice"]["outcome"] == "delivered"
                assert (request["task_id"], request["owner_chat_id"], request["target_chat_id"]) == (task, owner, successor)
                assert request["owner_epoch"] == before["owner_epoch"] and board() == before

                args = {"action": "transfer_owner", "target_chat_id": successor,
                        "expected_owner_epoch": request["owner_epoch"]}
                await call(planner, provider, "deny-handoff", "task_board_authority", accept=False, **args)
                assert board() == before
                transfer = json.loads(await ok("approve-handoff", "task_board_authority", accept=True, **args))
                after = board()
                assert transfer["changed"] and transfer["task_id"] == task
                assert after["owner_chat_id"] == transfer["owner_chat_id"] == successor
                assert after["rev"] == transfer["rev"] == before["rev"] + 1
                assert after["owner_epoch"] == before["owner_epoch"] + 1
                assert after["owner_custody"][:-1] == before["owner_custody"]
                entry = after["owner_custody"][-1]
                assert (entry["from"], entry["to"], entry["epoch"]) == (owner, successor, after["owner_epoch"])
                assert after["reviewer_chat_ids"] == before["reviewer_chat_ids"] == [reviewer]
                assert after["review_policy"] == before["review_policy"]
                assert not after.get("review_attestations")
                assert not card("T-1").get("verifier_report")
                assert after["card_outcomes"]["T-1"] == {
                    **before["card_outcomes"]["T-1"], "finalized": None,
                }
                assert after["cards"] == [
                    {key: value for key, value in previous.items() if key != "verifier_report"}
                    for previous in before["cards"]
                ]

                denied = await call(planner, provider, "former-owner-update", "board_update",
                                    card_id="T-2", title="Former owner write must not land")
                assert denied.get("tool_failed") and "owning planner" in denied["content"]
                assert board() == after
                assert yaml.safe_load(await ok("discover-after-handoff", "board_discover", chat=next_planner,
                                               task_id=task))["owner_chat_id"] == successor
                inherited = json.loads(await ok("goal-after-handoff", "get_goal", chat=next_planner))["goal"]
                for key in ("owner", "status", "content", "revision"):
                    assert inherited[key] == goal[key], inherited
                assert inherited["plan"]["content"] == goal["plan"]["content"]
                goal_path = task_dir / "goal.json"
                saved_goal = goal_path.read_bytes()
                denied = await call(planner, provider, "former-owner-goal", "update_goal",
                                    plan={"note": "Former owner plan note must not land"})
                assert denied.get("tool_failed") and "owns the task board" in denied["content"]
                assert goal_path.read_bytes() == saved_goal
                next_plan = "Finish beta from the merged alpha fixture."
                await ok("successor-updates-plan", "update_goal", chat=next_planner,
                         plan={"note": next_plan})
                updated = json.loads(await ok("successor-reads-plan", "get_goal", chat=next_planner,
                                              include_history=True))["goal"]
                assert updated["revision"] > inherited["revision"]
                assert updated["status"] == "paused"
                assert updated["plan"]["history"][-1]["content"] == next_plan
                assert "Disposable notes" in await ok("read-doc-after-handoff", "doc_get", chat=next_planner,
                                                       slug="fixture")

            for card_id, name in (("T-1", "alpha"), ("T-2", "beta")):
                controller = planner if card_id == "T-1" else next_planner
                assert board()["owner_chat_id"] == controller.id
                launch = json.loads(await ok(f"spawn-{name}", "spawn_agent", chat=controller,
                                             card_id=card_id, base_branch=branch, base_commit=git("rev-parse", branch)))
                agent_id = launch["agent_chat_id"]

                async def admitted():
                    current = card(card_id)
                    assert current["column"] != "failed", current
                    return current.get("agent_worktree") and list((task_dir / "trajectories/agents").glob(f"*/{agent_id}.json"))

                await until(f"{card_id} persisted worker", admitted)
                agent = Chat(engine, http.session, agent_id)
                snapshot = await agent.snapshot()
                thread = snapshot["thread"]
                assert thread["task_meta"]["card_id"] == card_id
                assert thread["task_meta"]["planner_chat_id"] == controller.id
                assert thread["parent_id"] == thread["root_chat_id"] == controller.id
                checkout = Path(thread["worktree"]["root"])
                assert checkout.is_relative_to(tmp_path) and checkout != ws
                if card_id == "T-2":
                    assert (checkout / "alpha.txt").read_text() == "fixture alpha\n"
                await agent.command("set_params_versioned", expected=200, patch={"code_mode_enabled": False})
                await ok(f"write-{name}", "create_textdoc", chat=agent,
                         path=str(checkout / f"{name}.txt"), content=f"fixture {name}\n")
                assert (checkout / f"{name}.txt").read_text() == f"fixture {name}\n"
                assert not (ws / f"{name}.txt").exists()
                await ok(f"finish-{name}", "agent_finish", chat=agent, terminal="completed",
                         success=True, report=f"Created {name} fixture", files_changed=[f"{name}.txt"])

                async def verifier_report():
                    return card(card_id).get("verifier_report")

                report = await until(f"{card_id} automatic verification", verifier_report)
                assert report["passed"], report
                assert any(r["exit_code"] == 0 and r["passed"] for r in report["command_results"]), report
                refused = json.loads(await ok(f"no-attestation-{name}", "finalize_card", chat=controller,
                                               card_id=card_id))
                assert not refused["finalized"] and any(
                    block["kind"] == "review_denied" for block in refused["decision"]["blocks"]
                )
                attested = json.loads(await ok(f"attest-{name}", "task_board_authority", chat=peer,
                                               action="attest", card_id=card_id))
                assert attested["reviewer_chat_id"] == reviewer
                assert json.loads(await ok(f"finalize-{name}", "finalize_card", chat=controller,
                                            card_id=card_id))["finalized"]
                assert board()["card_outcomes"][card_id]["finalized"]["finalized_by"] == controller.id
                merged = await ok(f"merge-{name}", "merge_agent", chat=controller, card_id=card_id, strategy="squash")
                assert "worktree_deleted=true" in merged
                assert not checkout.exists()
                assert git("show", f"{branch}:{name}.txt") == f"fixture {name}"
                assert git("rev-parse", "main") == head
                if card_id == "T-1":
                    await handoff()
            assert git("show", f"{branch}:alpha.txt") == "fixture alpha"
    finally:
        await provider.stop()
