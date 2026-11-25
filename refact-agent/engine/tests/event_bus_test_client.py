"""Small blocking and async clients for the worker's test wire protocol."""

import asyncio
import base64
from collections import deque
from contextlib import aclosing, asynccontextmanager, contextmanager
from dataclasses import dataclass, field
import json
import re
from urllib.error import HTTPError
from urllib.parse import quote
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
import uuid


MAX_RECORD_BYTES = 256 * 1024
MAX_SNAPSHOT_BYTES = 64 * 1024 * 1024
ORDINARY_FIELDS = frozenset({
    "model", "mode", "tool_use", "parallel_tool_calls", "context_tokens_cap",
    "auto_compression_cap", "include_project_info", "auto_enrichment_enabled",
    "auto_compact_enabled", "boost_reasoning", "reasoning_effort", "thinking_budget",
    "temperature", "frequency_penalty", "max_tokens",
})


class NoRedirects(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def command_url(origin, chat_id):
    return f"{origin.rstrip('/')}/v1/chats/{quote(chat_id, safe='')}/commands"


def open_command(seed=None):
    return {"type": "open_chat", "client_request_id": uuid.uuid4().hex,
            **({"seed": seed} if seed is not None else {})}


def opened_revision(receipt):
    assert receipt["status"] in {"created", "existing"}, receipt
    revision = receipt["settings_revision"]
    assert isinstance(revision, str) and revision, receipt
    assert isinstance(receipt["incarnation"], str) and len(receipt["incarnation"]) == 32, receipt
    return revision


def settings_command(revision, patch, request_id=None, mutation_id=None):
    assert patch and patch.keys() <= ORDINARY_FIELDS, patch
    return {"type": "set_params_versioned", "client_request_id": request_id or uuid.uuid4().hex,
            "mutation": {"expected_revision": revision, "mutation_id": mutation_id or str(uuid.uuid4()),
                         "patch": patch}}


def send_command(revision, window, content, request_id=None, **fields):
    nonce = request_id or uuid.uuid4().hex
    request_id = nonce if nonce.count(".") == 2 else f"{window}.{nonce}"
    return {"type": "user_message_versioned", "client_request_id": request_id,
            "settings": {"revision": revision}, "content": content, **fields}


async def post_chat_command(session, origin, chat_id, body):
    async with session.post(command_url(origin, chat_id), json=body, allow_redirects=False) as response:
        return response.status, await response.json()


async def open_chat(session, origin, chat_id, *, seed=None, send_identity=False):
    command = open_command(seed)
    status, receipt = await post_chat_command(session, origin, chat_id, command)
    assert status == 200 and receipt.get("client_request_id") == command["client_request_id"], (status, receipt)
    revision = opened_revision(receipt)
    return (revision, receipt["admission_window"]) if send_identity else revision


async def fixture_command(session, origin, chat_id, payload, *, expected=None):
    """Send ordinary settings and Send on their strict wire; keep metadata separate."""
    payload = dict(payload)
    request_id = payload.setdefault("client_request_id", uuid.uuid4().hex)
    kind = payload["type"]
    if kind == "set_params_versioned":
        revision = await open_chat(session, origin, chat_id)
        payload = settings_command(revision, payload["patch"], request_id)
        if expected is None:
            expected = (200,)
    elif kind == "set_params":
        assert not (payload["patch"].keys() & ORDINARY_FIELDS), payload
        await open_chat(session, origin, chat_id)
        if expected is None:
            expected = (200,)
    elif kind == "user_message_versioned":
        revision, window = await open_chat(session, origin, chat_id, send_identity=True)
        payload.pop("type")
        payload.pop("client_request_id")
        payload = send_command(revision, window, request_id=request_id, **payload)
        if expected is None:
            expected = (202,)
    status, receipt = await post_chat_command(session, origin, chat_id, payload)
    assert status in (expected or (200, 202)), (kind, status, receipt)
    return receipt


def open_chat_sync(origin, chat_id, *, seed=None, opener=None, timeout=15):
    command = open_command(seed)
    opener = opener or build_opener(ProxyHandler({}), NoRedirects())
    request = Request(command_url(origin, chat_id), data=json.dumps(command).encode(),
                      headers={"Content-Type": "application/json"}, method="POST")
    with opener.open(request, timeout=timeout) as response:
        receipt = json.load(response)
        assert response.status == 200 and receipt.get("client_request_id") == command["client_request_id"], receipt
    return opened_revision(receipt)


class BusProtocolViolation(AssertionError):
    def __init__(self, reason, frame):
        self.frame = frame
        super().__init__(reason, frame)


class BusClosed(AssertionError):
    def __init__(self, code):
        self.code = code
        super().__init__(f"event bus closed: {code}")


class BusRecoveryRequired(AssertionError):
    def __init__(self, frame):
        self.frame = frame
        super().__init__("event bus lost continuity", frame)


class BusControlRejected(AssertionError):
    pass


def _check(condition, reason, frame):
    if not condition:
        raise BusProtocolViolation(reason, frame)


def _text(value):
    return isinstance(value, str) and bool(value)


_SEQ = re.compile(r"(?:0|[1-9][0-9]{0,19})")
_MAX_SEQ = "18446744073709551615"
_SCOPE_FIELDS = {"kind", "project_id", "chat_id", "resource_id", "variant"}
_GAP_REASONS = {"replay_expired", "epoch_changed", "source_lag", "retention_boundary"}


def _seq(value):
    return (isinstance(value, str) and _SEQ.fullmatch(value)
            and (len(value) < len(_MAX_SEQ) or value <= _MAX_SEQ))


def _key(topic, scope, frame):
    _check(_text(topic) and topic != "_bus", "invalid data topic", frame)
    _check(isinstance(scope, dict) and (scope == {"kind": "daemon"} or (
        scope.get("kind") == "project" and "project_id" in scope and scope.keys() <= _SCOPE_FIELDS
        and all(_text(value) for value in scope.values())
    )), "invalid scope", frame)
    return topic, json.dumps(scope, sort_keys=True, separators=(",", ":"))


def _invalid_json_constant(value):
    raise ValueError(value)


def _json_bytes(data):
    return json.loads(data.decode("utf-8"), parse_constant=_invalid_json_constant)


@dataclass(frozen=True)
class Interest:
    topic: str
    chat_id: str | None = None
    resource_id: str | None = None
    variant: str | None = None
    cursor: dict | None = None


@dataclass
class _Chunks:
    position: tuple
    size: int
    count: int
    data: bytearray = field(default_factory=bytearray)
    received: int = 0


@dataclass
class _KeyState:
    since_revision: int
    cursor: tuple | None = None
    chunk: _Chunks | None = None
    interruption: dict | None = None
    seen_snapshot: bool = False
    reset: bool = False


class _Wire:
    def __init__(self):
        self.connection_id = None
        self.revision = self.request_id = 0
        self.errors, self.recoveries = [], []
        self._line = None
        self._pending = None
        self._rejected = set()
        self._keys = {}
        self._revoked = {}
        self._chat_losses = {}
        self._buffer = deque()
        self.last_record = None

    def frame(self, line):
        if not line:
            _check(self._line is None, "unterminated event bus record", self._line)
            raise BusClosed("eof")
        _check(len(line) <= MAX_RECORD_BYTES + 16, "oversized event bus line", line)
        line = line.rstrip(b"\r\n")
        if line.startswith(b"data:"):
            _check(self._line is None, "multiple data lines in event bus record", line)
            self._line = line[5:].removeprefix(b" ")
            _check(len(self._line) <= MAX_RECORD_BYTES, "oversized event bus record", line)
        elif not line and self._line is not None:
            data, self._line = self._line, None
            try:
                frame = _json_bytes(data)
            except (ValueError, RecursionError) as exc:
                raise BusProtocolViolation("invalid event bus JSON", data) from exc
            _check(isinstance(frame, dict), "invalid event bus envelope", frame)
            return frame

    def _hello(self, payload, frame):
        identity = payload.get("identity")
        _check(isinstance(identity, dict) and identity.get("kind") in ("worker", "daemon")
               and _text(identity.get("instance_id")) and _text(payload.get("connection_id"))
               and (identity["kind"] != "worker" or _text(identity.get("project_id"))), "invalid hello", frame)
        self.identity, self.connection_id = identity, payload["connection_id"]

    def _interest(self, interest, *, reset=False):
        if isinstance(interest, tuple):
            assert 2 <= len(interest) <= 3, interest
            interest = Interest(*interest)
        if isinstance(interest, Interest):
            scope = {"kind": "project", "project_id": self.identity["project_id"],
                     **{name: value for name, value in vars(interest).items()
                        if name in ("chat_id", "resource_id", "variant") and value is not None}}
            interest = {"topic": interest.topic, "scope": scope,
                        **({"cursor": interest.cursor} if interest.cursor is not None else {})}
        assert isinstance(interest, dict) and {"topic", "scope"} <= interest.keys() <= {
            "topic", "scope", "cursor"
        }, interest
        key = _key(interest["topic"], interest["scope"], interest)
        entry = {"topic": key[0], "scope": json.loads(key[1])}
        if "cursor" in interest:
            cursor = interest["cursor"]
            assert not reset and isinstance(cursor, dict) and cursor.keys() == {"epoch", "seq"} and (
                _text(cursor["epoch"]) and _seq(cursor["seq"])
            ), interest
            entry["cursor"] = dict(cursor)
        return key, entry

    def _entries(self, interests, *, reset=False):
        entries = {}
        for interest in interests:
            key, entry = self._interest(interest, reset=reset)
            assert key not in entries, ("duplicate event bus key", key)
            entries[key] = entry
        return entries

    def control(self, interests=None, *, reset=()):
        assert self.connection_id and self._pending is None, "event bus is not ready for another control"
        resets = self._entries(reset, reset=True)
        replace = self._entries(interests) if interests is not None else None
        assert replace is not None or resets, "missing replace/reset"
        assert resets.keys() <= (self._keys if replace is None else replace).keys(), "cannot reset an unsubscribed key"
        self.request_id += 1
        self._pending = (replace, resets, None)
        return {"connection_id": self.connection_id, "request_id": self.request_id,
                **({"replace": list(replace.values())} if replace is not None else {}),
                **({"reset": list(resets.values())} if resets else {})}

    def control_response(self, status, receipt):
        replace, resets, _ = self._pending
        if not 200 <= status < 300:
            self._rejected.add(self.request_id)
            self._pending = None
            raise BusControlRejected(status, receipt)
        _check(self._valid_ack(receipt), "invalid HTTP subscription ack", receipt)
        self._pending = (replace, resets, dict(receipt))

    def _valid_ack(self, ack):
        return (isinstance(ack, dict) and ack.keys() == {"request_id", "subscription_revision"}
                and type(ack["request_id"]) is int and ack["request_id"] == self.request_id
                and type(ack["subscription_revision"]) is int and ack["subscription_revision"] > self.revision)

    def _commit(self, ack, frame):
        _check(self._pending is not None and self._valid_ack(ack) and ack == self._pending[2],
               "stream ack does not match the HTTP subscription ack", frame)
        replace, resets, _ = self._pending
        revision = ack["subscription_revision"]
        if replace is not None:
            keys = {}
            for key, interest in replace.items():
                if key in self._keys:
                    keys[key] = self._keys[key]
                else:
                    cursor = interest.get("cursor")
                    keys[key] = _KeyState(revision, (cursor["epoch"], cursor["seq"]) if cursor else None)
                    self._revoked.pop(key, None)
                    self._chat_losses.pop(key, None)
            self._keys = keys
        for key in resets:
            _check(key in self._keys, "ack reset a revoked key", frame)
            state = self._keys[key]
            state.cursor = state.chunk = None
            state.since_revision, state.reset = revision, True
        self.revision, self._pending = revision, None

    def cursors(self):
        return {key: {"epoch": state.cursor[0], "seq": state.cursor[1]}
                for key, state in self._keys.items() if state.cursor is not None}

    @staticmethod
    def _resume_interests(cursors):
        return ({"topic": topic, "scope": json.loads(scope), "cursor": cursor}
                for (topic, scope), cursor in cursors.items())

    def _snapshot_key(self, topic, selectors):
        assert selectors.keys() <= _SCOPE_FIELDS, selectors
        keys = [key for key in self._keys if key[0] == topic
                and all(json.loads(key[1]).get(name) == value for name, value in selectors.items())]
        assert len(keys) == 1, ("expected exactly one subscribed scope", topic, selectors, keys)
        return keys[0]

    def _is_snapshot(self, frame, key):
        return (frame["type"] == "snapshot" and _key(frame["topic"], frame["scope"], frame) == key
                and frame["subscription_revision"] >= self._keys[key].since_revision)

    def _lose(self, key, frame, *, transient=False):
        state = self._keys[key]
        if key[0] == "chat.thread" and state.seen_snapshot and not transient:
            self._chat_losses.setdefault(key, frame)
        state.cursor = state.chunk = None
        state.interruption = frame

    def _topic_error(self, payload, frame):
        key = _key(payload.get("topic"), payload.get("scope"), frame)
        code = payload.get("code")
        _check(_text(code), "invalid topic error code", frame)
        self.errors.append(dict(payload))
        if "request_id" in payload:
            request = payload["request_id"]
            _check(type(request) is int and request in self._rejected,
                   "stream rejected a control without a failed POST", frame)
            self._rejected.remove(request)
            return
        _check(key in self._keys, "topic error for an unsubscribed key", frame)
        self._lose(key, frame, transient=code == "unavailable")
        if code in ("revoked", "unauthorized"):
            self._revoked[key] = frame
            del self._keys[key]

    def _snapshot(self, state, position, frame):
        state.cursor, state.chunk, state.seen_snapshot = position, None, True
        if state.interruption is not None:
            self.recoveries.append({"interruption": state.interruption, "snapshot": frame})
            state.interruption = None
        return frame

    def _chunk(self, state, position, kind, payload, frame):
        _check(isinstance(payload, dict), "invalid snapshot transaction payload", frame)
        if kind == "snapshot_begin":
            size, count = payload.get("byte_length"), payload.get("chunk_count")
            _check(payload.get("encoding") == "base64-json" and type(size) is int and type(count) is int
                   and 0 < count <= size <= MAX_SNAPSHOT_BYTES, "invalid snapshot transaction sizes or encoding", frame)
            state.chunk = _Chunks(position, size, count)
            return
        chunk = state.chunk
        _check(chunk is not None and chunk.position == position, "no matching snapshot transaction", frame)
        if kind == "snapshot_chunk":
            index, data = payload.get("index"), payload.get("data")
            _check(type(index) is int and index == chunk.received < chunk.count and _text(data),
                   "invalid or out-of-order snapshot chunk", frame)
            try:
                piece = base64.b64decode(data, validate=True)
            except ValueError as exc:
                raise BusProtocolViolation("invalid snapshot chunk base64", frame) from exc
            _check(piece and len(chunk.data) + len(piece) <= chunk.size, "invalid snapshot chunk length", frame)
            chunk.data.extend(piece)
            chunk.received += 1
            return
        count = payload.get("chunk_count")
        _check(type(count) is int and count == chunk.received == chunk.count and len(chunk.data) == chunk.size,
               "incomplete snapshot transaction", frame)
        try:
            decoded = _json_bytes(chunk.data)
        except (ValueError, RecursionError) as exc:
            raise BusProtocolViolation("invalid snapshot JSON", frame) from exc
        return self._snapshot(state, position, {**frame, "type": "snapshot", "payload": decoded})

    def feed(self, frame):
        _check(isinstance(frame, dict) and type(frame.get("v")) is int and frame["v"] == 1
               and _text(frame.get("topic")) and _text(frame.get("type")) and "payload" in frame,
               "invalid event bus envelope", frame)
        topic, kind, payload = frame["topic"], frame["type"], frame["payload"]
        _check(self.connection_id is not None or (topic, kind) == ("_bus", "hello"), "expected initial hello", frame)
        if topic == "_bus":
            _check(not {"epoch", "seq", "scope", "subscription_revision"} & frame.keys()
                   and isinstance(payload, dict), "invalid control envelope", frame)
            if kind == "hello":
                _check(self.connection_id is None, "duplicate hello", frame)
                self._hello(payload, frame)
            elif kind == "subscription_ack":
                self._commit(payload, frame)
            elif kind == "topic_error":
                self._topic_error(payload, frame)
            elif kind == "closing":
                _check(_text(payload.get("code")), "invalid closing code", frame)
                raise BusClosed(payload["code"])
            else:
                _check(kind == "heartbeat", "unknown control type", frame)
            return
        revision = frame.get("subscription_revision")
        _check(type(revision) is int and revision == self.revision, "data outside committed subscription revision", frame)
        key = _key(topic, frame.get("scope"), frame)
        epoch, seq = frame.get("epoch"), frame.get("seq")
        _check(_text(epoch) and _seq(seq), "invalid data cursor", frame)
        position = (epoch, seq)
        if key not in self._keys:
            _check(self._pending is not None and key not in self._revoked, "data for an unsubscribed key", frame)
            return
        state = self._keys[key]
        if state.reset:
            _check(kind in ("snapshot", "snapshot_begin", "unavailable"), "reset did not start with a snapshot or unavailable", frame)
            state.reset = False
        if kind in ("gap", "unavailable"):
            _check(isinstance(payload, dict) and ((kind == "gap" and _text(payload.get("reason"))
                   and payload["reason"] in _GAP_REASONS) or (kind == "unavailable" and _text(payload.get("code")))),
                   "invalid recovery notice", frame)
            self._lose(key, frame)
        elif kind == "snapshot":
            return self._snapshot(state, position, frame)
        elif kind in ("snapshot_begin", "snapshot_chunk", "snapshot_end"):
            return self._chunk(state, position, kind, payload, frame)
        else:
            _check(kind == "delta", "unknown data type", frame)
            _check(state.chunk is None and state.cursor is not None and state.cursor[0] == epoch
                   and int(state.cursor[1]) + 1 == int(seq), "delta without contiguous certified cursor", frame)
            state.cursor = position
            return frame

    def _buffer_frame(self, frame):
        if (data := self.feed(frame)) is not None:
            self._buffer.append(data)

    def _check_read(self, key, *, chat=False):
        if chat and key in self._chat_losses:
            raise BusRecoveryRequired(self._chat_losses[key])
        if key in self._revoked:
            raise BusRecoveryRequired(self._revoked[key])
        assert key is None or key in self._keys, ("event bus key is not subscribed", key)


class AsyncBus(_Wire):
    def __init__(self, session, origin, response):
        super().__init__()
        self.session, self.origin, self.response = session, origin, response

    async def raw(self):
        while (frame := self.frame(await self.response.content.readline())) is None:
            pass
        return frame

    async def _change(self, control):
        async with self.session.post(self.origin + "/v1/event-bus/control", json=control,
                                     allow_redirects=False) as response:
            self.control_response(response.status, await response.json())
        while self._pending is not None:
            self._buffer_frame(await self.raw())

    async def subscribe(self, *interests, reset=()):
        await self._change(self.control(interests, reset=reset))

    async def reset(self, *keys):
        await self._change(self.control(reset=keys))

    async def resume(self, cursors):
        await self.subscribe(*self._resume_interests(cursors))

    async def _record(self, key=None, *, chat=False):
        while True:
            self._check_read(key, chat=chat)
            if self._buffer:
                self.last_record = self._buffer.popleft()
                return self.last_record
            self._buffer_frame(await self.raw())

    async def record(self):
        return await self._record()

    async def snapshot(self, topic, **scope_selectors):
        key = self._snapshot_key(topic, scope_selectors)
        while True:
            frame = await self._record(key)
            if self._is_snapshot(frame, key):
                return frame["payload"]

    async def chat_events(self, chat_id):
        key = self._snapshot_key("chat.thread", {"chat_id": chat_id})
        while True:
            frame = await self._record(key, chat=True)
            if _key(frame["topic"], frame["scope"], frame) != key:
                continue
            event = frame["payload"]
            _check(isinstance(event, dict) and event.get("chat_id") == chat_id, "chat event scope mismatch", frame)
            yield event


@asynccontextmanager
async def worker_bus(session, origin, *, timeout=30):
    async with asyncio.timeout(timeout):
        async with session.get(origin.rstrip("/") + "/v1/event-bus", allow_redirects=False,
                               read_bufsize=MAX_RECORD_BYTES + 16) as response:
            assert response.status == 200 and response.content_type == "text/event-stream", (
                response.status, response.content_type)
            bus = AsyncBus(session, origin.rstrip("/"), response)
            bus.feed(await bus.raw())
            assert bus.identity["kind"] == "worker", bus.identity
            yield bus


@asynccontextmanager
async def chat_bus(session, origin, chat_id, *, timeout=30):
    async with asyncio.timeout(timeout):
        await open_chat(session, origin, chat_id)
        async with worker_bus(session, origin, timeout=timeout) as bus:
            await bus.subscribe(("chat.thread", chat_id))
            yield bus


@asynccontextmanager
async def chat_events(session, origin, chat_id, *, timeout=30):
    async with chat_bus(session, origin, chat_id, timeout=timeout) as bus:
        async with aclosing(bus.chat_events(chat_id)) as feed:
            yield feed


async def worker_ready(session, origin, *, timeout=10):
    async with worker_bus(session, origin, timeout=timeout) as bus:
        await bus.subscribe(("worker.health", None))
        health = await bus.snapshot("worker.health")
        assert health["state"] == "ready" and health["instance_id"] == bus.identity["instance_id"], health
        return bus.identity


class SyncBus(_Wire):
    def __init__(self, opener, origin, response, timeout):
        super().__init__()
        self.opener, self.origin, self.response, self.timeout = opener, origin, response, timeout

    def raw(self):
        while (frame := self.frame(self.response.readline(MAX_RECORD_BYTES + 17))) is None:
            pass
        return frame

    def _change(self, control):
        request = Request(self.origin + "/v1/event-bus/control", data=json.dumps(control).encode(),
                          headers={"Content-Type": "application/json"}, method="POST")
        try:
            response = self.opener.open(request, timeout=self.timeout)
        except HTTPError as error:
            response = error
        with response:
            self.control_response(response.status, json.load(response))
        while self._pending is not None:
            self._buffer_frame(self.raw())

    def subscribe(self, *interests, reset=()):
        self._change(self.control(interests, reset=reset))

    def reset(self, *keys):
        self._change(self.control(reset=keys))

    def resume(self, cursors):
        self.subscribe(*self._resume_interests(cursors))

    def _record(self, key=None):
        while True:
            self._check_read(key)
            if self._buffer:
                return self._buffer.popleft()
            self._buffer_frame(self.raw())

    def record(self):
        return self._record()

    def records(self, topic, **scope_selectors):
        key = self._snapshot_key(topic, scope_selectors)
        while True:
            frame = self._record(key)
            if (_key(frame["topic"], frame["scope"], frame) == key
                    and frame["subscription_revision"] >= self._keys[key].since_revision):
                yield frame

    def snapshot(self, topic, **scope_selectors):
        for frame in self.records(topic, **scope_selectors):
            if frame["type"] == "snapshot":
                return frame["payload"]


@contextmanager
def worker_bus_sync(origin, *, opener=None, timeout=15):
    opener = opener or build_opener(ProxyHandler({}), NoRedirects())
    origin = origin.rstrip("/")
    with opener.open(origin + "/v1/event-bus", timeout=timeout) as response:
        assert response.status == 200 and response.headers.get_content_type() == "text/event-stream"
        bus = SyncBus(opener, origin, response, timeout)
        bus.feed(bus.raw())
        assert bus.identity["kind"] == "worker", bus.identity
        yield bus
