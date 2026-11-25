"""Offline recovery tests using the recorded event bus V1 wire corpus."""

import base64
from copy import deepcopy
from io import BytesIO
import json
from pathlib import Path
from types import SimpleNamespace
import unittest

from event_bus_test_client import (
    AsyncBus, BusClosed, BusControlRejected, BusProtocolViolation, BusRecoveryRequired,
    Interest, SyncBus, _Wire,
)


_CORPUS = json.loads((Path(__file__).resolve().parents[1]
                      / "crates/refact-runtime-api/fixtures/event-bus-v1.json").read_text())


def recorded(topic, kind, *, scope=None, **fields):
    return deepcopy(next(frame for frame in _CORPUS["records"]
                         if frame["topic"] == topic and frame["type"] == kind
                         and (scope is None or frame.get("scope") == scope)
                         and all(frame.get(name) == value for name, value in fields.items())))


def sse(*frames):
    return b"".join(b"data: " + json.dumps(frame).encode() + b"\n\n" for frame in frames)


HELLO = recorded("_bus", "hello")
THREAD = _CORPUS["controls"][0]["replace"][1]
CHAT_ID = THREAD["scope"]["chat_id"]
CHAT = ("chat.thread", CHAT_ID)
ROOTS = ("workspace.roots", None)
HISTORY = ("history.list", None)
SKILLS = ("chat.skills", CHAT_ID)
QUOTA = ("provider.quota", None)
VARIANT = next(frame["scope"]["variant"] for frame in _CORPUS["records"]
               if frame["topic"] == "history.list" and "variant" in frame["scope"])
CHAT_DELTA = recorded("chat.thread", "delta", seq="18446744073709551615")
CHAT_SNAPSHOT = {**CHAT_DELTA, "type": "snapshot", "seq": "0",
                 "payload": {"type": "snapshot", "chat_id": CHAT_ID}}
GAP = recorded("chat.thread", "gap")
ROOT_BEGIN = recorded("workspace.roots", "snapshot_begin")
ROOT_CHUNKS = [frame for frame in _CORPUS["records"]
               if frame["topic"] == "workspace.roots" and frame["type"] == "snapshot_chunk"
               and frame["seq"] == ROOT_BEGIN["seq"]]
ROOT_END = recorded("workspace.roots", "snapshot_end")


def ack(request_id=1, revision=1):
    return {**recorded("_bus", "subscription_ack"),
            "payload": {"request_id": request_id, "subscription_revision": revision}}


def stage(bus, *, replace=None, reset=(), revision=1):
    control = bus.control(replace, reset=reset)
    frame = ack(control["request_id"], revision)
    bus.control_response(200, frame["payload"])
    return frame


def start(*keys, bus=None):
    bus = _Wire() if bus is None else bus
    bus.feed(HELLO)
    bus.feed(stage(bus, replace=keys))
    return bus


class OracleTests(unittest.TestCase):
    def violation(self, bus, frame, reason):
        with self.assertRaisesRegex(BusProtocolViolation, reason) as caught:
            bus.feed(frame)
        self.assertIs(caught.exception.frame, frame)

    def test_gap_requires_recovery_snapshot(self):
        bus = start(CHAT)
        self.assertEqual(bus.feed(CHAT_SNAPSHOT), CHAT_SNAPSHOT)
        bus.feed(stage(bus, replace=(CHAT,), revision=2))
        self.assertIsNone(bus.feed(GAP))
        self.assertEqual(bus.cursors(), {})
        self.assertEqual(bus.recoveries, [])
        after = {"epoch": GAP["epoch"], "subscription_revision": 2}
        self.violation(bus, {**CHAT_DELTA, **after, "seq": "1"}, "without contiguous")
        recovery = {**CHAT_SNAPSHOT, **after}
        self.assertEqual(bus.feed(recovery), recovery)
        self.assertEqual(bus.recoveries, [{"interruption": GAP, "snapshot": recovery}])
        self.assertEqual(list(bus.cursors().values()), [{"epoch": GAP["epoch"], "seq": "0"}])

    def test_chunk_omission_and_full_reassembly(self):
        zero, one = ROOT_CHUNKS
        for before, invalid, reason in (((), one, "out-of-order"), ((zero,), ROOT_END, "incomplete")):
            with self.subTest(invalid=invalid["type"]):
                bus = start(ROOTS)
                self.assertIsNone(bus.feed(ROOT_BEGIN))
                for piece in before:
                    self.assertIsNone(bus.feed(piece))
                self.violation(bus, invalid, reason)
        bus = start(ROOTS)
        for frame in (ROOT_BEGIN, zero, one):
            self.assertIsNone(bus.feed(frame))
        self.assertEqual(bus.cursors(), {})
        self.assertEqual(bus.feed(ROOT_END), {**ROOT_END, "type": "snapshot",
                                              "payload": {"workspace_roots": [], "project_root": None}})
        self.assertEqual(list(bus.cursors().values()), [{"epoch": "a", "seq": "3"}])

    def test_invalid_chunk_base64_and_json(self):
        bus = start(ROOTS)
        bus.feed(ROOT_BEGIN)
        zero, _ = ROOT_CHUNKS
        invalid = {**zero, "payload": {**zero["payload"], "data": "bad!"}}
        self.violation(bus, invalid, "invalid snapshot chunk base64")
        size = ROOT_BEGIN["payload"]["byte_length"]
        bus.feed({**ROOT_BEGIN, "payload": {**ROOT_BEGIN["payload"], "chunk_count": 1}})
        bus.feed({**zero, "payload": {**zero["payload"], "data": base64.b64encode(b"!" * size).decode()}})
        self.violation(bus, {**ROOT_END, "payload": {"chunk_count": 1}}, "invalid snapshot JSON")

    def test_epoch_change_requires_snapshot(self):
        bus = start(CHAT)
        bus.feed(CHAT_SNAPSHOT)
        delta = {**CHAT_DELTA, "epoch": "b", "seq": "1"}
        self.violation(bus, delta, "without contiguous")
        snap = {**CHAT_SNAPSHOT, "epoch": "b"}
        self.assertEqual(bus.feed(snap), snap)
        self.assertEqual(bus.feed(delta), delta)

    def test_multiple_scopes_and_snapshot_selector(self):
        default = recorded("history.list", "snapshot", scope=recorded("history.list", "delta")["scope"])
        page = recorded("history.list", "snapshot", scope={**default["scope"], "variant": VARIANT})
        delta = recorded("history.list", "delta")
        bus = start(HISTORY, Interest("history.list", variant=VARIANT),
                    bus=SyncBus(None, "", BytesIO(sse(default, page, delta)), 0))
        with self.assertRaisesRegex(AssertionError, "exactly one subscribed scope"):
            bus.snapshot("history.list")
        self.assertEqual(bus.snapshot("history.list", variant=VARIANT), page["payload"])
        self.assertEqual(bus.record(), delta)
        self.assertEqual({json.loads(scope).get("variant"): cursor for (_, scope), cursor in bus.cursors().items()},
                         {None: {"epoch": "a", "seq": "1"}, VARIANT: {"epoch": "a", "seq": "0"}})

    def test_duplicate_and_resource_scopes(self):
        bus = start(HISTORY)
        with self.assertRaisesRegex(AssertionError, "duplicate event bus key"):
            bus.control((HISTORY, Interest("history.list")))
        body = bus.control((("review.runs", CHAT_ID, "run-fixture"),),
                           reset=(("review.runs", CHAT_ID, "run-fixture"),))
        self.assertEqual(body["replace"], body["reset"])
        self.assertEqual(body["replace"][0]["scope"], {**THREAD["scope"], "resource_id": "run-fixture"})

    def test_canonical_u64_sequence(self):
        bus = start(CHAT)
        for value in ("01", "-1", "1.0", " 1", "1\n", "18446744073709551616", 1):
            with self.subTest(value=value):
                self.violation(bus, {**CHAT_SNAPSHOT, "seq": value}, "invalid data cursor")
        bus.feed({**CHAT_SNAPSHOT, "seq": str(int(CHAT_DELTA["seq"]) - 1)})
        self.assertEqual(bus.feed(CHAT_DELTA), CHAT_DELTA)
        self.assertEqual(list(bus.cursors().values()), [{"epoch": "a", "seq": CHAT_DELTA["seq"]}])

    def test_delta_before_snapshot_or_during_chunk_rejected(self):
        bus = start(ROOTS)
        roots = recorded("workspace.roots", "snapshot")
        delta = {**roots, "type": "delta", "seq": "1"}
        self.violation(bus, delta, "without contiguous")
        bus.feed(roots)
        bus.feed(ROOT_BEGIN)
        self.violation(bus, delta, "without contiguous")

    def test_continuing_keys_keep_cursor_and_chunks_across_ack(self):
        bus = start(ROOTS, HISTORY)
        default = recorded("history.list", "snapshot", scope=recorded("history.list", "delta")["scope"])
        delta = recorded("history.list", "delta")
        bus.feed(default)
        bus.feed(ROOT_BEGIN)
        change = stage(bus, replace=(ROOTS, HISTORY, QUOTA), revision=2)
        self.assertEqual(bus.feed(delta), delta)
        self.assertIsNone(bus.feed(ROOT_CHUNKS[0]))
        self.assertIsNone(bus.feed(change))
        advanced = {**delta, "seq": "2", "subscription_revision": 2}
        self.assertEqual(bus.feed(advanced), advanced)
        self.assertIsNone(bus.feed({**ROOT_CHUNKS[1], "subscription_revision": 2}))
        self.assertEqual(bus.feed({**ROOT_END, "subscription_revision": 2})["payload"],
                         {"workspace_roots": [], "project_root": None})
        self.violation(bus, delta, "outside committed subscription revision")

    def test_ack_rejects_early_revision_and_receipt_mismatch(self):
        bus = start(ROOTS)
        change = stage(bus, replace=(ROOTS, HISTORY), revision=2)
        self.violation(bus, {**ROOT_BEGIN, "subscription_revision": 2}, "outside committed subscription revision")
        self.violation(bus, ack(2, 3), "does not match the HTTP")
        self.assertIsNone(bus.feed(change))
        self.assertEqual(bus.revision, 2)

    def test_removed_key_only_streams_before_ack(self):
        bus = start(CHAT)
        change = stage(bus, replace=(ROOTS,), revision=2)
        self.assertIsNone(bus.feed(recorded("workspace.roots", "snapshot")))
        self.assertEqual(bus.feed(CHAT_SNAPSHOT), CHAT_SNAPSHOT)
        bus.feed(change)
        self.assertEqual(bus.cursors(), {})
        self.violation(bus, {**CHAT_SNAPSHOT, "subscription_revision": 2}, "unsubscribed key")

    def test_reset_clears_cursor_and_chunk_at_ack(self):
        bus = start(CHAT, ROOTS)
        bus.feed(CHAT_SNAPSHOT)
        bus.feed(ROOT_BEGIN)
        change = stage(bus, reset=(CHAT, ROOTS), revision=2)
        delta = {**CHAT_DELTA, "seq": "1"}
        self.assertEqual(bus.feed(delta), delta)
        bus.feed(change)
        self.assertEqual(bus.cursors(), {})
        for frame in (delta, ROOT_CHUNKS[0]):
            self.violation(bus, {**frame, "subscription_revision": 2}, "reset did not start")
        recovery = {**CHAT_SNAPSHOT, "subscription_revision": 2}
        self.assertEqual(bus.feed(recovery), recovery)

    def test_revocation_is_key_scoped(self):
        bus = start(CHAT, SKILLS)
        bus.feed(CHAT_SNAPSHOT)
        skills = recorded("chat.skills", "snapshot")
        bus.feed(skills)
        revoke = recorded("_bus", "topic_error")
        self.assertIsNone(bus.feed(revoke))
        self.assertEqual(bus.errors, [revoke["payload"]])
        self.assertEqual([topic for topic, _ in bus.cursors()], ["chat.thread"])
        delta = {**CHAT_DELTA, "seq": "1"}
        self.assertEqual(bus.feed(delta), delta)
        self.violation(bus, skills, "unsubscribed key")

    def test_control_rejection_does_not_commit(self):
        bus = start(CHAT)
        bus.feed(CHAT_SNAPSHOT)
        req = bus.control((SKILLS,))
        error = recorded("_bus", "topic_error")
        error["payload"]["request_id"] = req["request_id"]
        with self.assertRaises(BusControlRejected) as rejected:
            bus.control_response(403, {"code": "revoked"})
        self.assertEqual(rejected.exception.args, (403, {"code": "revoked"}))
        self.assertIsNone(bus.feed(error))
        self.assertEqual(bus.errors, [error["payload"]])
        self.assertEqual(bus.revision, 1)
        self.assertEqual([topic for topic, _ in bus.cursors()], ["chat.thread"])
        self.violation(bus, ack(req["request_id"], 2), "does not match the HTTP")
        self.assertEqual(bus.control((CHAT,))["request_id"], req["request_id"] + 1)

    def test_closing_and_first_hello(self):
        self.violation(_Wire(), recorded("_bus", "heartbeat"), "expected initial hello")
        daemon = next(frame for frame in _CORPUS["records"]
                      if frame["type"] == "hello" and frame["payload"]["identity"]["kind"] == "daemon")
        bus = _Wire()
        self.assertIsNone(bus.feed(daemon))
        self.violation(bus, HELLO, "duplicate hello")
        with self.assertRaises(BusClosed) as closing:
            bus.feed(recorded("_bus", "closing"))
        self.assertEqual(closing.exception.code, "revoked")

    def test_sync_snapshot_waits_for_initial_unavailable_and_recovery(self):
        unavailable = recorded("provider.quota", "unavailable")
        snapshot = recorded("provider.quota", "snapshot")
        bus = start(QUOTA, bus=SyncBus(None, "", BytesIO(sse(unavailable, snapshot)), 0))
        self.assertEqual(bus.snapshot("provider.quota"), snapshot["payload"])
        self.assertEqual(bus.recoveries, [{"interruption": unavailable, "snapshot": snapshot}])

    def test_sse_invalid_envelope_is_not_silently_dropped(self):
        bus = SyncBus(None, "", BytesIO(sse(None, HELLO)), 0)
        with self.assertRaisesRegex(BusProtocolViolation, "invalid event bus envelope") as caught:
            bus.raw()
        self.assertIsNone(caught.exception.frame)


class FakeStream:
    def __init__(self, *frames):
        self.content = self
        self.stream = BytesIO(sse(*frames))

    async def readline(self):
        return self.stream.readline()


class FakeControlResponse:
    status = 200

    def __init__(self, receipt):
        self.receipt = receipt

    async def json(self):
        return self.receipt

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        pass


class AsyncOracleTests(unittest.IsolatedAsyncioTestCase):
    async def test_resume_sends_saved_cursor_and_replays_delta(self):
        original = start(ROOTS, CHAT)
        original.feed(recorded("workspace.roots", "snapshot"))
        original.feed({**CHAT_SNAPSHOT, "seq": str(int(CHAT_DELTA["seq"]) - 1)})
        saved = original.cursors()
        posts = []

        def post(url, *, json, allow_redirects):
            posts.append(json)
            return FakeControlResponse(ack()["payload"])

        response = FakeStream(HELLO, ack(), CHAT_DELTA)
        fresh = AsyncBus(SimpleNamespace(post=post), "fixture", response)
        fresh.feed(await fresh.raw())
        await fresh.resume(saved)
        expected = deepcopy(_CORPUS["controls"][0])
        expected["replace"][0]["cursor"] = {"epoch": "a", "seq": "0"}
        expected["replace"][1]["cursor"]["seq"] = str(int(CHAT_DELTA["seq"]) - 1)
        self.assertEqual(posts, [expected])
        self.assertEqual(await fresh.record(), CHAT_DELTA)

    async def test_reset_retains_queued_old_revision_data_before_recovering_snapshot(self):
        delta = {**CHAT_DELTA, "seq": "1"}
        recovery = {**CHAT_SNAPSHOT, "subscription_revision": 2, "seq": "1"}
        posts = []

        def post(url, *, json, allow_redirects):
            posts.append(json)
            return FakeControlResponse(ack(json["request_id"], json["request_id"])["payload"])

        bus = AsyncBus(SimpleNamespace(post=post), "fixture",
                       FakeStream(HELLO, ack(), CHAT_SNAPSHOT, delta, ack(2, 2), recovery))
        bus.feed(await bus.raw())
        await bus.subscribe(CHAT)
        feed = bus.chat_events(CHAT_ID)
        try:
            self.assertEqual(await anext(feed), CHAT_SNAPSHOT["payload"])
            await bus.reset(CHAT)
            self.assertEqual(posts[-1], _CORPUS["controls"][1])
            self.assertEqual(await anext(feed), delta["payload"])
            self.assertEqual(bus.last_record, delta)
            self.assertEqual(await anext(feed), recovery["payload"])
            self.assertEqual(bus.last_record, recovery)
        finally:
            await feed.aclose()

    async def test_chat_feed_fails_fast_after_first_snapshot(self):
        gap = {**GAP, "subscription_revision": 1}
        unavailable = {**CHAT_SNAPSHOT, "type": "unavailable", "payload": {"code": "unavailable"}}
        bad_topic = recorded("_bus", "topic_error")
        bad_topic["payload"].update(topic="chat.thread", code="not_found")
        transient_topic = deepcopy(bad_topic)
        transient_topic["payload"]["code"] = "unavailable"
        for notice in (gap, unavailable, bad_topic):
            with self.subTest(notice=notice["type"]):
                bus = start(CHAT, bus=AsyncBus(None, "", FakeStream(unavailable, CHAT_SNAPSHOT,
                                                                   transient_topic, CHAT_SNAPSHOT, notice)))
                await bus.snapshot("chat.thread")
                async for event in bus.chat_events(CHAT_ID):
                    self.assertEqual(event, CHAT_SNAPSHOT["payload"])
                    break
                feed = bus.chat_events(CHAT_ID)
                with self.assertRaises(BusRecoveryRequired) as failed:
                    await anext(feed)
                self.assertEqual(failed.exception.frame, notice)
                self.assertEqual(bus.cursors(), {})
                self.assertEqual([entry["interruption"] for entry in bus.recoveries], [unavailable, transient_topic])


if __name__ == "__main__":
    unittest.main()
