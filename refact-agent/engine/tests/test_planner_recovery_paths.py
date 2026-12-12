"""Planner recovery regressions using a disposable worker and loopback provider."""

import asyncio
import json
import os
import subprocess
from contextlib import asynccontextmanager
from pathlib import Path

import pytest
import yaml
from owned_chat_sessions import Chat
from owned_engine import MODEL, until, verified_copy, write_fixture
from test_planner_board_ownership import open_bound_chat, running_engine
from test_planner_lifecycle import LifecycleProvider, call


@asynccontextmanager
async def scenario(tmp):
    source = Path(os.environ["REFACT_TEST_BINARY"]).resolve(strict=True)
    binary = verified_copy(
        source, os.environ["REFACT_TEST_BINARY_SHA256"], tmp / "refact-lsp"
    )
    ws, cfg, cache = (tmp / name for name in ("workspace", "config", "cache"))
    provider = LifecycleProvider(ws)
    await provider.start()
    try:
        write_fixture(
            ws, cfg, cache, provider.port, model_context=262144, max_output_tokens=4096
        )
        (ws / ".refact/integrations.d/cmdline_smoke.yaml").unlink()
        (ws / "barrier_tool.py").unlink()
        (ws / ".refact/model_defaults.yaml").write_text(
            yaml.safe_dump({"chat": {"model": MODEL}, "chat_light": {"model": MODEL}})
        )
        (cfg / ".config/refact/privacy.yaml").write_text("privacy_rules: {}\n")
        git_env = {
            "PATH": os.environ["PATH"],
            "HOME": str(cfg),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }

        def git(*args):
            return subprocess.check_output(
                ["git", *args], cwd=ws, env=git_env, text=True
            ).strip()

        git("init", "-q", "-b", "main", "--template=")
        git("config", "user.name", "Audit fixture")
        git("config", "user.email", "audit@example.invalid")
        (ws / ".gitignore").write_text(".refact/\n")
        git("add", ".gitignore")
        git("commit", "-qm", "Initialize disposable audit repository")
        head = git("rev-parse", "HEAD")
        s = Scenario(tmp, provider, ws, cfg, cache, git)
        async with running_engine(binary, ws, cfg, cache, "planner-recovery") as (
            engine,
            http,
        ):
            await s.open(engine, http)
            yield s
            assert git("rev-parse", "main") == head or s.allow_main_merge
    finally:
        await provider.stop()


class Scenario:
    def __init__(self, tmp, provider, ws, cfg, cache, git):
        self.tmp, self.provider, self.ws, self.cfg, self.cache, self.git = (
            tmp,
            provider,
            ws,
            cfg,
            cache,
            git,
        )
        self.allow_main_merge = False

    async def open(self, engine, http):
        self.engine, self.http = engine, http
        self.task = (
            await http.request("POST", "/tasks", {"name": "Planner audit fixture"})
        )["id"]
        self.dir = self.ws / ".refact/tasks" / self.task
        self.current = await self.planner()
        self.seq = 0

    async def planner(self):
        cid = (
            await self.http.request(
                "POST", f"/tasks/{self.task}/planner-chats", {"mode": "task_planner"}
            )
        )["chat_id"]
        return await open_bound_chat(
            self.engine, self.http, cid, self.task, "task_planner", "planner"
        )

    def board(self):
        return yaml.safe_load((self.dir / "board.yaml").read_text())

    def card(self, cid):
        return next(c for c in self.board()["cards"] if c["id"] == cid)

    async def tool(self, tool, chat=None, failed=False, **args):
        self.seq += 1
        label = f"audit-{self.seq}-{tool}"
        target = chat or self.current
        start = len(target.events)
        try:
            result = await call(target, self.provider, label, tool, **args)
        except TimeoutError as error:
            stages, states, recoveries = [], [], []
            for event in target.events[start:]:
                if event["type"] == "turn_progress_updated":
                    stages.append(event["turn_progress"]["stage"])
                elif event["type"] == "runtime_updated":
                    states.append(event["state"])
                elif event["type"] == "message_added":
                    notice = event["message"].get("event") or {}
                    if notice.get("source") == "chat.recovery":
                        payload = notice.get("payload") or {}
                        recoveries.append(
                            (payload.get("code"), payload.get("delivery_state"))
                        )
            raise AssertionError(
                f"{label} timed out; provider calls: {self.provider.calls[-6:]}; "
                f"stages: {stages[-8:]}; states: {states[-6:]}; recovery: {recoveries[-3:]}"
            ) from error
        text = result["content"]
        print(f"{label}: {str(text)[:1400]}", flush=True)
        if failed:
            assert result.get("tool_failed"), result
        else:
            assert not result.get("tool_failed"), result
        return text

    async def create(self, cid, file=None, depends_on=""):
        file = file or f"{cid}.txt"
        await self.tool(
            "board_create",
            card_id=cid,
            title=cid,
            depends_on=depends_on,
            target_files=file,
            instructions=f"Create {file}.\nVerify: `grep -Fx 'expected' {file}`",
        )

    async def spawn(self, cid):
        if self.git("branch", "--list", "audit") == "":
            self.git("branch", "audit")
        launch = json.loads(
            await self.tool("spawn_agent", card_id=cid, base_branch="audit")
        )
        return await self.worker(launch["agent_chat_id"], first_launch=True)

    async def worker(self, cid, *, first_launch=False, replacement=False):
        async def persisted():
            return next(
                (
                    p
                    for p in (self.dir / "trajectories/agents").glob(f"*/{cid}.json")
                    if p.is_file()
                ),
                None,
            )

        await until(f"{cid} trajectory persisted", persisted, seconds=24)
        chat = Chat(self.engine, self.http.session, cid)
        snap = await chat.snapshot()
        path = Path(snap["thread"]["worktree"]["root"])
        assert path.is_relative_to(self.tmp)
        if first_launch or replacement:
            assert snap["thread"]["code_mode_enabled"] is True, snap["thread"]
        return chat, path

    async def write(self, chat, path, file, body):
        await self.tool(
            "create_textdoc", chat=chat, path=str(path / file), content=body
        )
        assert (path / file).read_text() == body

    async def finish(self, chat, file):
        return await self.tool(
            "agent_finish",
            chat=chat,
            terminal="completed",
            success=True,
            report="Fixture written",
            files_changed=[file],
        )

    async def report(self, cid):
        async def current():
            return self.card(cid).get("verifier_report")

        return await until(f"{cid} verifier report", current, seconds=22)


@pytest.mark.asyncio
async def test_parallel_batch_and_ab(tmp_path):
    async with scenario(tmp_path) as s:
        s.git("branch", "audit")
        await s.create("T-1", "one.txt")
        await s.create("T-2", "two.txt")
        batch = json.loads(
            await s.tool(
                "spawn_agents_batch",
                cards=[
                    {"card_id": cid, "base_branch": "audit"} for cid in ("T-1", "T-2")
                ],
            )
        )
        assert len(batch) == 2 and all(r["success"] for r in batch), batch
        workers = [await s.worker(r["agent_chat_id"], first_launch=True) for r in batch]
        assert len({str(path) for _, path in workers}) == 2
        for (worker, path), file in zip(workers, ("one.txt", "two.txt")):
            await s.write(worker, path, file, "expected\n")
            await s.finish(worker, file)
        assert all(
            report["passed"]
            for report in await asyncio.gather(s.report("T-1"), s.report("T-2"))
        )
        merged = json.loads(
            await s.tool("merge_ready_in_order", strategy="squash", max_merges=2)
        )
        assert len(merged) == 2 and all(r["merged"] for r in merged), merged
        assert all(
            s.git("show", f"audit:{file}") == "expected"
            for file in ("one.txt", "two.txt")
        )
        await s.create("T-3", "ab.txt")
        ab = json.loads(
            await s.tool(
                "spawn_ab",
                card_id="T-3",
                variant_a={"model": MODEL},
                variant_b={"model": MODEL},
            )
        )
        a, ap = await s.worker(ab["variant_a"]["agent_chat_id"], first_launch=True)
        b, bp = await s.worker(ab["variant_b"]["agent_chat_id"], first_launch=True)
        assert ap != bp
        early = await s.tool("pick_ab_winner", card_id="T-3", winner="a", failed=True)
        assert "winner a for card T-3 has not finished yet" in early, early
        for worker, path, text in ((a, ap, "expected\n"), (b, bp, "loser\n")):
            await s.write(worker, path, "ab.txt", text)
            await s.finish(worker, "ab.txt")
        await s.tool("pick_ab_winner", card_id="T-3", winner="a")
        assert s.card("T-3")["agent_chat_id"] == a.id
        assert not bp.exists() and ap.exists()
        assert any(
            row["message"] == "A/B winner: a, loser b cleaned up"
            for row in s.card("T-3")["status_updates"]
        )
        assert (await s.report("T-3"))["passed"]
        manual = await s.tool("task_verify_card", card_id="T-3")
        assert "**Passed:** true" in manual, manual
        s.allow_main_merge = (
            True  # The A/B card is based on this fixture's task branch.
        )
        await s.tool("merge_agent", card_id="T-3", strategy="squash")
        assert s.git("show", "main:ab.txt") == "expected"
        assert not ap.exists()


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ["resume", "fresh"])
@pytest.mark.parametrize("stop", ["failed-finish", "retained-cancel"])
async def test_restart_replaces_failed_attempt(tmp_path, mode, stop):
    async with scenario(tmp_path) as s:
        await s.create("T-1", "restart.txt")
        original, checkout = await s.spawn("T-1")
        await s.write(original, checkout, "restart.txt", "retained-dirty-sentinel\n")
        if stop == "failed-finish":
            await s.tool(
                "agent_finish",
                chat=original,
                terminal="completed",
                success=False,
                report="Intentional worker failure",
            )
        else:
            await s.tool(
                "cancel_agent",
                card_id="T-1",
                reason="Fixture cancellation",
                retain_worktree=True,
            )
        assert s.card("T-1")["column"] == "failed"
        assert (checkout / "restart.txt").read_text() == "retained-dirty-sentinel\n"

        restart = json.loads(await s.tool("restart_agent", card_id="T-1", mode=mode))
        replacement, new_checkout = await s.worker(
            restart["agent_chat_id"], replacement=True
        )
        assert replacement.id != original.id

        async def replacement_started():
            card = s.card("T-1")
            assert (
                card["column"] == "doing" and card["agent_chat_id"] == replacement.id
            ), card
            snapshot = await replacement.snapshot()
            return snapshot["runtime"]["state"] == "idle" and any(
                msg["role"] == "assistant"
                and msg["content"] == "Ownership test turn finished."
                for msg in snapshot["messages"]
            )

        await until("replacement initial turn settled", replacement_started)
        rejected, _ = await original.command(
            "user_message", expected=403, content="Do not reopen the replaced attempt"
        )
        assert rejected["code"] == "worker_custody_transfer", rejected
        assert rejected["custody_state"] == "transferred", rejected
        assert {"detach", "request_reassignment", "inspect_history", "yield"}.issubset(
            set(rejected.get("recovery_actions") or ())
        ), rejected
        card = s.card("T-1")
        assert card["column"] == "doing" and card["agent_chat_id"] == replacement.id, (
            card
        )
        if mode == "resume":
            assert new_checkout == checkout
            assert (
                new_checkout / "restart.txt"
            ).read_text() == "retained-dirty-sentinel\n"
            await s.tool(
                "update_textdoc",
                chat=replacement,
                path=str(new_checkout / "restart.txt"),
                old_str="retained-dirty-sentinel",
                replacement="expected",
            )
        else:
            assert (
                new_checkout != checkout and not (new_checkout / "restart.txt").exists()
            )
            assert any(
                "+retained-dirty-sentinel" in entry["message"]
                for entry in card["status_updates"]
            ), card
            await s.write(replacement, new_checkout, "restart.txt", "expected\n")
        assert (new_checkout / "restart.txt").read_text() == "expected\n"
        await s.finish(replacement, "restart.txt")
        report = await s.report("T-1")
        assert report["passed"], report
        assert any(
            row["passed"] and row["exit_code"] == 0 for row in report["command_results"]
        ), report
        assert s.card("T-1")["agent_chat_id"] == replacement.id
