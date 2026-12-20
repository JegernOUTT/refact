# Refact `feeds` facade: live subscriptions that the engine owns for this chat.
#
# Sources and include= captures are plain descriptor dicts built locally; building them does no
# I/O. Every awaited method sends one `_refact_feeds(op=..., args=...)` request. The engine owns
# the subscription, its journal and delivery to the chat and the model, so a Python run can end
# while the feed keeps observing. Results are handles, items and records. Engine errors arrive as
# builtin exceptions (ValueError, LookupError, PermissionError, RuntimeError); this file raises
# TimeoutError when a next()/get() deadline passes.
#
# Monty subset: no del, super(), decorators, generators, globals(), eval, async with/for or
# builtin subclassing. Host bindings are looked up when a method runs, never at load time.

import base64 as _rf_feeds_base64

# @help feeds
# Live subscriptions the engine keeps for this chat; the Python run can end while they observe.
#   errors = await feeds.subscribe(page.exception(), page.response("**/api/**", status="5xx"),
#                                  name="errors", include=[page.image()], model="wake")
#   item = await errors.next(timeout=20)    # item.seq, .kind, .summary, .data, .parts
# Sources (OR-ed): page events and media, desktop conditions such as w.field("X").changes(),
# feeds.every(30), feeds.process(pid).line(regex=...), await feeds.channel(name).
# include=[...] adds captures to each item. The chat shows a feed card; model= decides whether
# the model gets the items on its next request ("next"), is woken ("wake") or not ("off").
# Later runs: sub = await feeds.get("errors"); page = await sub.read(after=0); await sub.stop().
# Topics: feeds.subscribe, feeds.options, feeds.sources, feeds.Subscription, feeds.Item,
#   feeds.Channel, feeds.recipes, feeds.errors.

_RF_FEEDS_STREAMS = ("all", "stdout", "stderr", "combined")
_RF_FEEDS_METHODS = (
    "next", "read", "get", "changes", "status", "pause", "resume", "flush", "update", "stop",
    "close", "to_dict",
)
_RF_FEEDS_READER = ("cursor", "changes_cursor", "gap")
_RF_FEEDS_TEXT_LIMIT = 2000


def _rf_feeds_seconds(value, what, positive=False):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(what + " must be a number of seconds, not " + type(value).__name__)
    if value != value or value < 0 or (positive and value == 0):
        need = "positive" if positive else "non-negative"
        raise ValueError(what + " must be a " + need + " number of seconds, not " + repr(value))
    return value


def _rf_feeds_int(value, what, minimum):
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(what + " must be an int, not " + type(value).__name__)
    if value < minimum:
        raise ValueError(what + " must be at least " + str(minimum) + ", not " + str(value))
    return value


def _rf_feeds_str(value, what):
    if not isinstance(value, str):
        raise TypeError(what + " must be a str, not " + type(value).__name__)
    if not value.strip():
        raise ValueError(what + " must not be empty")
    return value


def _rf_feeds_flag(value, what):
    if not isinstance(value, bool):
        raise TypeError(what + " must be True or False, not " + repr(value))
    return value


def _rf_feeds_cursor(value):
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    return None


def _rf_feeds_reply(op, value):
    if isinstance(value, _RfRecord):
        value = value.to_dict()
    if not isinstance(value, dict):
        raise RuntimeError("feeds " + op + ": unexpected engine reply " + repr(value)[:200])
    return value


def _rf_feeds_wait(timeout):
    if timeout is None:
        return "before the wait ended"
    return "within " + str(timeout) + "s"


def _rf_feeds_size(count):
    if count < 1024:
        return str(count) + " B"
    if count < 1024 * 1024:
        return str(round(count / 1024, 1)) + " KB"
    return str(round(count / (1024 * 1024), 1)) + " MB"


def _rf_feeds_compact(value):
    """Plain data for a repr: base64 media becomes a size note, very long text is cut."""
    if isinstance(value, _RfRecord):
        value = value.to_dict()
    if isinstance(value, dict):
        out = {}
        for key in value:
            item = value[key]
            if key == "m_content" and isinstance(item, str):
                out[key] = "<" + _rf_feeds_size(len(item) * 3 // 4) + " base64>"
            else:
                out[key] = _rf_feeds_compact(item)
        return out
    if isinstance(value, (list, tuple)):
        return [_rf_feeds_compact(item) for item in value]
    if isinstance(value, str) and len(value) > _RF_FEEDS_TEXT_LIMIT:
        extra = len(value) - _RF_FEEDS_TEXT_LIMIT
        return value[:_RF_FEEDS_TEXT_LIMIT] + "...<" + str(extra) + " more chars>"
    return value


def _rf_feeds_init(record, data, methods):
    """Fill an `_RfRecord` subclass; keys named like its methods (a clip part's "bytes" size)
    stay readable as record[key] instead of hiding the method."""
    if isinstance(data, _RfRecord):
        data = data.to_dict()
    if data is None:
        data = {}
    if not isinstance(data, dict):
        raise TypeError("expected a dict, not " + type(data).__name__)
    kept = {}
    moved = {}
    for key in data:
        if key in methods:
            moved[key] = data[key]
        else:
            kept[key] = data[key]
    _RfRecord.__init__(record, kept)
    if moved:
        extra = getattr(record, "_rf_extra", None)
        if extra is None:
            extra = {}
        for key in moved:
            extra[key] = _rf_record(moved[key])
        record._rf_extra = extra
        record._rf_keys = tuple([key for key in data])


def _rf_feeds_item(data):
    if isinstance(data, _RfFeedsItem) or data is None:
        return data
    if isinstance(data, (dict, _RfRecord)):
        return _RfFeedsItem(data)
    return data


def _rf_feeds_items(values):
    if isinstance(values, (list, tuple)):
        return [_rf_feeds_item(value) for value in values]
    return values


def _rf_feeds_descriptor(value, what):
    """A plain descriptor from a dict or record, a Channel, or a ProcessSource (its lines)."""
    if isinstance(value, _RfFeedsChannel):
        return value._rf_descriptor()
    if isinstance(value, _RfFeedsProcess):
        return value.line()
    if isinstance(value, _RfFeedsSubscription):
        raise TypeError(
            what + " cannot be a Subscription; read it with next()/read() or subscribe to its"
            " .sources"
        )
    if isinstance(value, _RfRecord):
        value = value.to_dict()
    if _rf_is_source(value):
        return _rf_plain(value)
    raise TypeError(
        what + " must be a descriptor such as page.exception(), w.field('X').changes(),"
        " page.image(), feeds.every(30), feeds.process(pid).line() or a feeds.channel(), not "
        + type(value).__name__
    )


def _rf_feeds_sources(values):
    out = []
    for value in values:
        if isinstance(value, (list, tuple)):
            for inner in value:
                out.append(_rf_feeds_descriptor(inner, "source"))
        else:
            out.append(_rf_feeds_descriptor(value, "source"))
    return out


def _rf_feeds_include(include):
    if isinstance(include, (list, tuple)):
        return [_rf_feeds_descriptor(value, "include= entry") for value in include]
    return [_rf_feeds_descriptor(include, "include= entry")]


def _rf_feeds_parts(parts):
    if isinstance(parts, (dict, _RfRecord)):
        parts = [parts]
    if not isinstance(parts, (list, tuple)):
        raise TypeError(
            "parts must be a list of dicts such as {'m_type': 'image/png', 'm_content': data}"
        )
    out = []
    for part in parts:
        if isinstance(part, _RfRecord):
            part = part.to_dict()
        if not isinstance(part, dict):
            raise TypeError("each part must be a dict, not " + type(part).__name__)
        plain = {}
        for key in part:
            value = part[key]
            if isinstance(value, bytes):
                plain[key] = _rf_feeds_base64.b64encode(value).decode("ascii")
            else:
                plain[key] = _rf_plain(value)
        out.append(plain)
    return out


class _RfFeeds:
    def __repr__(self):
        return "<feeds: live subscriptions of this chat; await feeds.list(), help('feeds')>"

    # @help async feeds.subscribe(*sources, name=None, include=None, chat=None, model=None, duration=None, max_events=None, **options) -> Subscription
    # Register one engine-owned feed; returns once its listeners and captures are armed, not
    # after an event. Positional sources are OR-ed, each with its own filters. Unset options use
    # the engine defaults: chat="thread" (one card; "latest", "each", "off"), model="next" (items
    # reach the model on its next request; "wake" asks for a reply, "off" never), duration and
    # max_events unlimited (max_events=1 is a one-shot). name= is the chat-local key: the same
    # name and spec returns the live feed (reused=True); a different spec needs replace=True.
    # Timing, grouping, scope and retention: help("feeds.options"). Sources: help("feeds.sources").
    async def subscribe(
        self, *sources, name=None, include=None, chat=None, model=None, duration=None,
        max_events=None, **options
    ):
        for key in ("sources", "caller"):
            if key in options:
                raise TypeError("subscribe() got an unexpected keyword argument '" + key + "'")
        descriptors = _rf_feeds_sources(sources)
        if not descriptors:
            raise ValueError(
                "subscribe() needs at least one source, e.g. page.exception(), feeds.every(30)"
                " or await feeds.channel('notes')"
            )
        args = {"sources": descriptors}
        if name is not None:
            args["name"] = _rf_feeds_str(name, "name")
        if include is not None:
            args["include"] = _rf_feeds_include(include)
        named = [
            ("chat", chat), ("model", model), ("duration", duration), ("max_events", max_events)
        ]
        for pair in named:
            if pair[1] is not None:
                args[pair[0]] = _rf_plain(pair[1])
        for key in options:
            if options[key] is not None:
                args[key] = _rf_plain(options[key])
        return _RfFeedsSubscription(await _refact_feeds(op="subscribe", args=args))

    # @help feeds.options
    # Keyword options of feeds.subscribe (seconds for times). Unset means the engine default shown;
    # invalid or unknown options raise ValueError at registration, nothing is ignored.
    #   include=[...]        captures per item: page.image(), page.clip(before=3, after=2, fps=6),
    #                        w.image(), page.filmstrip(...)
    #   fields=[...]         keep only these source fields in item.data
    #   initial=False        True also emits the first determinate state or sample
    #   debounce=0           trailing quiet period per group; max_wait=None caps it
    #   throttle=0           at most one item per group per window (folded items are counted)
    #   dedupe=0             identical events within the window raise .repeats, no new item
    #   group_by=None        event fields forming independent groups, e.g. ["method", "url"]
    #   batch=0, batch_size=20  deliver items together within the window or count
    #   chat="thread"        thread | latest | each | off
    #   model="next"         off | next | wake;  wake_at="first" | "complete";  push="append" |
    #                        "when_idle";  cooldown=10 between wakes;  context="auto" | "text" |
    #                        "images" | "video"
    #   duration=None, max_events=None   stop after this wall time or this many accepted items
    #   scope="chat"         run (ends with this Python run) | turn | chat
    #   follow="target"      target | document | active
    #   buffer=128, overflow="drop_oldest"   journal size and policy (drop_oldest | latest | stop);
    #                        losses are reported as gaps
    #   origin="any"         any | human | agent where provenance is known
    #   replace=False        True replaces a same-named feed with a new id and baseline
    # chat="off" with model="wake" is rejected (an invisible trigger); off/off is pull-only.

    # @help feeds.sources
    # Sources are descriptor dicts {"domain", "target", "kind", "options"} built without I/O:
    #   browser: page.exception(), page.console(level=), page.response(pattern, status=, method=),
    #     page.request(...), page.request_failed(...), page.download(), page.popup(),
    #     page.dialog(), page.navigation(), q.appears(), q.changes(), table.rows_changed(key=),
    #     page.image(every=5), q.pixels_changed(ratio=, fps=), page.video(segment=, fps=),
    #     page.resource(kind=, loaded=)
    #   desktop: w.field("X").changes(), w.dialog("Export").appears(), w.image(every=5)
    #   feeds.every(seconds), feeds.process(pid).line(...) / .exit(), await feeds.channel(name)
    # page.image() or page.clip() inside include= describe captures per item, not sources; a
    # one-shot screenshot is await page.capture().

    # @help async feeds.get(name=None, id=None, after=None) -> Subscription
    # Reopen a feed of this chat in any later run, by name (an id also matches) or by id=. The
    # handle is an independent reader starting at the oldest retained item; after=seq resumes
    # next() after that item. Unknown feeds raise LookupError.
    async def get(self, name=None, id=None, after=None):
        if isinstance(name, _RfFeedsSubscription) and id is None:
            id = name.id
            name = None
        if name is None and id is None:
            raise TypeError("feeds.get() needs a feed name (or id=)")
        if name is not None and id is not None:
            raise TypeError("feeds.get() takes a feed name or id=, not both")
        if after is not None:
            _rf_feeds_int(after, "after", 0)
        if name is not None:
            args = {"name": _rf_feeds_str(name, "name")}
        else:
            args = {"id": str(id)}
        return _RfFeedsSubscription(await _refact_feeds(op="open", args=args), after=after)

    # @help async feeds.list(items=None, media=None) -> list
    # This chat's feeds as Subscription handles, live ones first: .name, .state, .emitted, .items
    # (the latest `items` retained items each, 20 by default; media=False leaves out image and
    # clip bytes).
    async def list(self, items=None, media=None):
        args = {}
        if items is not None:
            args["items"] = _rf_feeds_int(items, "items", 0)
        if media is not None:
            args["media"] = _rf_feeds_flag(media, "media")
        data = await _refact_feeds(op="list", args=args)
        if not isinstance(data, list):
            raise RuntimeError("feeds list: unexpected engine reply " + repr(data)[:200])
        return [_RfFeedsSubscription(entry) for entry in data]

    # @help async feeds.channel(name) -> Channel
    # Create or open the named producer channel of this chat:
    #   ch = await feeds.channel("triage")
    #   s = await feeds.subscribe(ch, chat="latest", model="off")
    #   await ch.emit({"done": 3, "total": 9}, summary="3/9")
    async def channel(self, name):
        _rf_feeds_str(name, "channel name")
        data = _rf_feeds_reply("channel", await _refact_feeds(op="channel", args={"name": name}))
        return _RfFeedsChannel(data, name)

    # @help feeds.every(seconds, count=None) -> dict
    # Timer source: an item every `seconds` of real (monotonic) time, at most `count` items.
    def every(self, seconds, count=None):
        options = {"every": _rf_feeds_seconds(seconds, "every", True)}
        if count is not None:
            options["count"] = _rf_feeds_int(count, "count", 1)
        return _rf_source("timer", {}, "every", options)

    # @help feeds.process(process_id) -> ProcessSource
    # Output of a managed process this chat started (the id process_start returned):
    # .line(regex=None, contains=None, stream="all") emits matching lines (stream: all, stdout,
    # stderr, combined); .exit() emits one item with the exit code. feeds.process(pid) given
    # directly as a source means .line().
    def process(self, process_id):
        if isinstance(process_id, (dict, _RfRecord)) and "process_id" in process_id:
            process_id = process_id["process_id"]
        return _RfFeedsProcess(_rf_feeds_str(process_id, "process_id"))

    # @help async feeds.capabilities() -> record
    # What this host supports: source domains and kinds, options, media encoders.
    async def capabilities(self):
        data = await _refact_feeds(op="capabilities", args={})
        if isinstance(data, dict):
            return _RfFeedsView(data, "FeedCapabilities")
        return data


# @help feeds.Subscription
# Handle of one engine-owned feed; losing the variable does not stop it (feeds.get(name) finds it).
# Attributes: id, name, state (arming, running, paused, ending, ended), revision, effective
# (settings in force), reused (an identical named feed already existed), sources, emitted
# (accepted items), end_reason, created_at_ms, started_at_ms; from feeds.list() also items.
# Reader state of this handle: cursor (seq of the last item next() returned, 0 at the start;
# assign a saved seq to continue after it), gap (None, or {"missing": n, "events": [...]} when
# the last next() skipped dropped items or passed a source gap), changes_cursor (changes()).
# Methods: next, read, get, changes, status, pause, resume, flush, update, stop (alias close).
# One reader per handle: open another with feeds.get(name) to read in parallel.
class _RfFeedsSubscription:
    id = None
    name = None
    revision = None
    state = None
    created_at_ms = None
    started_at_ms = None
    effective = None
    reused = None
    version = None
    sources = None
    emitted = None
    end_reason = None
    items = None

    def __init__(self, data, after=None):
        data = _rf_feeds_reply("subscription", data)
        if data.get("id") is None:
            raise RuntimeError("feeds: the engine returned no feed id: " + repr(data)[:200])
        self._rf_data = {}
        start = _rf_feeds_cursor(data.get("cursor"))
        self.cursor = 0 if start is None else start
        self.changes_cursor = 0
        self.gap = None
        self._rf_absorb(data)
        if after is not None:
            self.cursor = after

    def _rf_absorb(self, data):
        if isinstance(data, _RfRecord):
            data = data.to_dict()
        if not isinstance(data, dict):
            return
        for key in data:
            if not isinstance(key, str) or key in _RF_FEEDS_READER:
                continue
            value = data[key]
            self._rf_data[key] = value
            if key.startswith("_") or key in _RF_FEEDS_METHODS:
                continue
            if key == "items":
                setattr(self, key, _rf_feeds_items(value))
            else:
                setattr(self, key, _rf_record(value))

    def _rf_what(self):
        if self.name is not None:
            return "feed " + repr(self.name)
        return "feed " + str(self.id)

    def __repr__(self):
        text = "<feeds.Subscription " + self._rf_what() + " id=" + str(self.id)
        text = text + " state=" + str(self.state) + " cursor=" + str(self.cursor)
        if self.emitted is not None:
            text = text + " emitted=" + str(self.emitted)
        if isinstance(self.items, list):
            text = text + " items=" + str(len(self.items))
        if self.gap is not None:
            text = text + " gap=" + repr(_rf_plain(self.gap))
        return text + ">"

    def __getitem__(self, key):
        if key in _RF_FEEDS_READER:
            return getattr(self, key)
        if key not in self._rf_data:
            raise KeyError(key)
        if isinstance(key, str) and not key.startswith("_") and key not in _RF_FEEDS_METHODS:
            return getattr(self, key)
        return _rf_record(self._rf_data[key])

    def to_dict(self):
        out = _rf_plain(self._rf_data)
        out["cursor"] = self.cursor
        out["changes_cursor"] = self.changes_cursor
        out["gap"] = _rf_plain(self.gap)
        return out

    # @help async feeds.Subscription.next(timeout=None) -> Item | None
    # The next item after this handle's cursor; advances the cursor. Waits up to timeout seconds
    # (None: until an item arrives or the feed ends; 0: check once). Returns None once the feed
    # has ended and nothing is left; raises TimeoutError on timeout (the feed keeps running).
    # sub.gap tells whether items between the cursor and this one were dropped.
    async def next(self, timeout=None):
        if timeout is not None:
            _rf_feeds_seconds(timeout, "timeout")
        args = {"id": self.id, "after": self.cursor, "timeout": timeout}
        res = _rf_feeds_reply("next", await _refact_feeds(op="next", args=args))
        cursor = _rf_feeds_cursor(res.get("cursor"))
        if cursor is not None:
            self.cursor = cursor
        gap = res.get("gap")
        self.gap = _rf_record(gap) if gap else None
        state = {}
        for key in ("state", "end_reason"):
            if res.get(key) is not None:
                state[key] = res[key]
        self._rf_absorb(state)
        if res.get("timeout"):
            raise TimeoutError(
                self._rf_what() + ": no new item " + _rf_feeds_wait(timeout) + " after #"
                + str(self.cursor) + " (state " + str(self.state) + ")"
            )
        item = _rf_feeds_item(res.get("item"))
        if item is None:
            if res.get("ended"):
                return None
            raise RuntimeError(
                self._rf_what() + ": next() returned neither an item nor the feed end"
            )
        seq = _rf_feeds_cursor(item.seq)
        if cursor is None and seq is not None and seq > self.cursor:
            self.cursor = seq
        return item

    # @help async feeds.Subscription.read(after=0, limit=20) -> Page
    # Retained items with seq > after, each at its newest revision: page.items, .next (pass it as
    # after= for the following page), .oldest, .latest, .more, .gap, .state. Moves no cursor and
    # consumes nothing: chat and model deliveries are independent of Python reads.
    async def read(self, after=None, limit=None):
        args = {"id": self.id}
        if after is not None:
            args["after"] = _rf_feeds_int(after, "after", 0)
        if limit is not None:
            args["limit"] = _rf_feeds_int(limit, "limit", 1)
        res = _rf_feeds_reply("read", await _refact_feeds(op="read", args=args))
        if res.get("state") is not None:
            self._rf_absorb({"state": res["state"]})
        return _RfFeedsView(res, "FeedPage")

    # @help async feeds.Subscription.get(seq, wait_for=None, timeout=None) -> Item
    # Item `seq` at its newest revision. wait_for="complete" waits up to timeout seconds until it
    # exists and every capture is ready or terminal. LookupError: evicted, or not allocated yet
    # without wait_for; TimeoutError: not complete in time.
    async def get(self, seq, wait_for=None, timeout=None):
        args = {"id": self.id, "seq": _rf_feeds_int(seq, "seq", 1)}
        if wait_for is not None:
            args["wait_for"] = _rf_feeds_str(wait_for, "wait_for")
        if timeout is not None:
            args["timeout"] = _rf_feeds_seconds(timeout, "timeout")
        res = _rf_feeds_reply("get", await _refact_feeds(op="get", args=args))
        label = self._rf_what() + ": item #" + str(seq)
        if res.get("timeout"):
            raise TimeoutError(label + " was not complete " + _rf_feeds_wait(timeout))
        if res.get("evicted"):
            raise LookupError(label + " is no longer retained (evicted from the journal)")
        item = _rf_feeds_item(res.get("item"))
        if item is None:
            raise LookupError(
                label + " does not exist yet; wait with wait_for='complete', timeout=seconds"
            )
        return item

    # @help async feeds.Subscription.changes(after=None, limit=50, timeout=0) -> Page
    # Revision-level deltas (new items, late captures, repeat counts): page.items, .cursor, .more,
    # .timeout, .ended. Without after= it continues from sub.changes_cursor and advances it.
    # timeout>0 waits for the first change; an empty page with .timeout True is not an error.
    async def changes(self, after=None, limit=None, timeout=None):
        own = after is None
        start = self.changes_cursor if own else _rf_feeds_int(after, "after", 0)
        args = {"id": self.id, "after": start}
        if limit is not None:
            args["limit"] = _rf_feeds_int(limit, "limit", 1)
        if timeout is not None:
            args["timeout"] = _rf_feeds_seconds(timeout, "timeout")
        res = _rf_feeds_reply("changes", await _refact_feeds(op="changes", args=args))
        cursor = _rf_feeds_cursor(res.get("cursor"))
        if own and cursor is not None:
            self.changes_cursor = cursor
        return _RfFeedsView(res, "FeedChanges")

    async def _rf_control(self, op, extra=None):
        args = {"id": self.id}
        if extra:
            for key in extra:
                args[key] = extra[key]
        res = _rf_feeds_reply(op, await _refact_feeds(op=op, args=args))
        self._rf_absorb(res)
        return _RfFeedsView(res, "FeedStatus")

    # @help async feeds.Subscription.status() -> record
    # The feed now: state, end_reason, revision, effective, chat, model, scope, sources (with
    # ended flags), counters observed, matched, emitted (accepted items), coalesced, dropped,
    # evicted, gaps, last_gap, last_seq, oldest_seq. Every control method returns this record
    # and refreshes the handle's attributes.
    async def status(self):
        return await self._rf_control("status")

    # @help async feeds.Subscription.pause() -> record
    # Stop matching until resume(); pending candidates are dropped and a gap is recorded.
    async def pause(self):
        return await self._rf_control("pause")

    # @help async feeds.Subscription.resume() -> record
    # Match again from the current state; nothing that happened while paused is replayed.
    async def resume(self):
        return await self._rf_control("resume")

    # @help async feeds.Subscription.flush() -> record
    # Publish pending debounced, throttled or batched items now.
    async def flush(self):
        return await self._rf_control("flush")

    # @help async feeds.Subscription.update(**options) -> record
    # Change timing or delivery for later matches atomically, e.g. dedupe=15, model="next",
    # chat="latest"; option=None resets it (duration=None removes the deadline). Returns the
    # status with the new revision; items already accepted keep their spec. Sources, include,
    # fields, initial, scope and follow need a new feed: feeds.subscribe(..., replace=True).
    async def update(self, **options):
        if "id" in options:
            raise TypeError("update() got an unexpected keyword argument 'id'")
        if not options:
            raise ValueError("update() needs at least one option, e.g. dedupe=15 or model='next'")
        settings = {}
        for key in options:
            settings[key] = _rf_plain(options[key])
        return await self._rf_control("update", settings)

    # @help async feeds.Subscription.stop(flush=False) -> record
    # Stop now: detach sources, cancel pending wakes and post-roll, mark unfinished captures
    # partial. flush=True first finishes pending items (no new wake). Idempotent. Retained
    # items stay readable; next() returns None once they are consumed.
    async def stop(self, flush=False):
        _rf_feeds_flag(flush, "flush")
        return await self._rf_control("stop", {"flush": True} if flush else None)

    # @help async feeds.Subscription.close(flush=False) -> record
    # Same as stop(); for run-local streams: try: ... finally: await stream.close().
    async def close(self, flush=False):
        return await self.stop(flush=flush)


# @help feeds.Item
# One journal entry, read by attribute or key: seq (1, 2, ... per feed), revision (grows while
# late captures land), kind, summary, data (source fields), source_index (which positional
# source matched), state (open, complete, partial, failed, cancelled), parts (captures: id,
# state, m_type, m_content as base64, reason), repeats (dedupe count), folded (throttled or
# batched items), observed_at_ms, accepted_at_ms, feed_id. print(item) elides media bytes;
# item.to_dict() is the full JSON. await item.show() displays its image captures; for one part:
# await part.show(), part.bytes(), part.save(path) (e.g. Path(ARTIFACTS_DIR) / "clip.webm").
# Part keys named like these methods are read by key: part["bytes"] is a clip's size.
class _RfFeedsItem(_RfRecord):
    feed_id = None
    revision = None
    spec_revision = None
    version = None
    summary = None
    parts = None
    repeats = None
    folded = None
    observed_at_ms = None
    accepted_at_ms = None

    def __init__(self, data=None):
        _rf_feeds_init(self, data, ("show",))
        if isinstance(self.parts, list):
            self.parts = [
                _RfFeedsPart(part) if isinstance(part, _RfRecord) else part for part in self.parts
            ]

    def __repr__(self):
        return "FeedItem(" + repr(_rf_feeds_compact(self.to_dict())) + ")"

    async def show(self):
        parts = self.parts if isinstance(self.parts, list) else []
        shown = 0
        for part in parts:
            if isinstance(part, _RfFeedsPart) and part._rf_image():
                await part.show()
                shown = shown + 1
        if shown == 0:
            states = []
            for part in parts:
                if isinstance(part, _RfFeedsPart):
                    states.append(str(part.id) + ": " + str(part.m_type) + " " + str(part.state))
            raise LookupError(
                "feed item #" + str(self.seq) + " has no image to show (parts: "
                + (", ".join(states) if states else "none") + ")"
            )
        return None


class _RfFeedsPart(_RfRecord):
    m_type = None
    m_content = None

    def __init__(self, data=None):
        _rf_feeds_init(self, data, ("show", "bytes", "save"))

    def __repr__(self):
        return "FeedPart(" + repr(_rf_feeds_compact(self.to_dict())) + ")"

    def _rf_image(self):
        return (
            isinstance(self.m_type, str)
            and self.m_type.startswith("image/")
            and isinstance(self.m_content, str)
            and self.m_content != ""
        )

    def _rf_content(self):
        if not isinstance(self.m_content, str) or not self.m_content:
            reason = ", reason " + repr(self.reason) if self.reason else ""
            raise LookupError(
                "feed part " + repr(self.id) + " has no media bytes (state " + repr(self.state)
                + reason + "); wait with await sub.get(seq, wait_for='complete', timeout=...)"
            )
        return self.m_content

    async def show(self):
        content = self._rf_content()
        if not isinstance(self.m_type, str) or not self.m_type.startswith("image/"):
            raise NotImplementedError(
                "only image parts can be shown; part " + repr(self.id) + " is "
                + str(self.m_type) + " (write it to a file with part.save(path))"
            )
        await _rf_show(self.m_type, content)
        return None

    def bytes(self):
        return _rf_feeds_base64.b64decode(self._rf_content())

    def save(self, path):
        data = self.bytes()
        handle = open(str(path), "wb")
        try:
            handle.write(data)
        finally:
            handle.close()
        return str(path)


class _RfFeedsView(_RfRecord):
    # A reply record whose repr elides media bytes; its `items` are feed items.
    def __init__(self, data=None, label="FeedRecord"):
        _RfRecord.__init__(self, data)
        self._rf_label = label
        if "items" in self._rf_keys and isinstance(self.items, list):
            self.items = _rf_feeds_items(self.items)

    def __repr__(self):
        return self._rf_label + "(" + repr(_rf_feeds_compact(self.to_dict())) + ")"


# @help feeds.Channel
# A named producer of this chat from `await feeds.channel(name)`; subscribe to it like any
# source, publish with emit(). Attributes: name, id, descriptor, subscribers, emitted (as of the
# channel() call). Python only publishes on explicit emit calls; the producer can exit afterwards.
class _RfFeedsChannel:
    name = None
    id = None
    descriptor = None
    subscribers = None
    emitted = None

    def __init__(self, data, name):
        self.name = name
        self._rf_data = {}
        self._rf_absorb(data)

    def _rf_absorb(self, data):
        if isinstance(data, _RfRecord):
            data = data.to_dict()
        if not isinstance(data, dict):
            return
        for key in data:
            self._rf_data[key] = data[key]
        for key in ("name", "id", "descriptor", "subscribers", "emitted"):
            if data.get(key) is not None:
                value = data[key]
                setattr(self, key, _rf_plain(value) if key == "descriptor" else _rf_record(value))

    def _rf_descriptor(self):
        if _rf_is_source(self.descriptor):
            return _rf_plain(self.descriptor)
        return _rf_source("channel", {"channel": self.name}, "emit")

    def __repr__(self):
        text = "<feeds.Channel " + repr(self.name)
        if self.subscribers is not None:
            text = text + " subscribers=" + repr(_rf_plain(self.subscribers))
        return text + ">"

    def to_dict(self):
        return _rf_plain(self._rf_data)

    # @help async feeds.Channel.emit(value=None, summary=None, kind=None, parts=None) -> record
    # Publish one item to every feed subscribed to this channel: value is any JSON, summary the
    # card text, parts=[{"m_type": "image/png", "m_content": base64 str or bytes}] attaches media.
    # Returns {channel, subscribers, accepted, results: [{id, name, outcome}]}.
    async def emit(self, value=None, summary=None, kind=None, parts=None):
        args = {"channel": self.name}
        if value is not None:
            args["value"] = _rf_plain(value)
        if summary is not None:
            args["summary"] = str(summary)
        if kind is not None:
            args["kind"] = _rf_feeds_str(kind, "kind")
        if parts is not None:
            args["parts"] = _rf_feeds_parts(parts)
        res = _rf_feeds_reply("emit", await _refact_feeds(op="emit", args=args))
        if res.get("subscribers") is not None:
            self.subscribers = _rf_record(res["subscribers"])
        return _RfFeedsView(res, "FeedEmit")


class _RfFeedsProcess:
    def __init__(self, process_id):
        self.process_id = process_id

    def __repr__(self):
        return "<feeds.process(" + repr(self.process_id) + ")>"

    def line(self, regex=None, contains=None, stream=None):
        options = {}
        if regex is not None:
            options["regex"] = _rf_feeds_str(regex, "regex")
        if contains is not None:
            if not isinstance(contains, str):
                raise TypeError("contains must be a str, not " + type(contains).__name__)
            options["contains"] = contains
        if stream is not None:
            if stream not in _RF_FEEDS_STREAMS:
                raise ValueError(
                    "stream must be one of " + ", ".join(_RF_FEEDS_STREAMS) + ", not "
                    + repr(stream)
                )
            options["stream"] = stream
        return _rf_source("process", {"process_id": self.process_id}, "line", options)

    def exit(self):
        return _rf_source("process", {"process_id": self.process_id}, "exit")


# @help feeds.errors
# ValueError: invalid source, option or spec, or a name already used by a different spec (pass
# replace=True). LookupError: unknown feed or channel, an item that was evicted or does not exist
# yet. TimeoutError: a next()/get() deadline passed; the feed keeps running. PermissionError: a
# source needs a tool this run lacks (chrome for page sources, process_subscribe for processes).
# RuntimeError: a source or encoder could not start, or a wait ended with the run.

# @help feeds.recipes
# Run-local stream (ends with the run, nothing in the chat):
#   s = await feeds.subscribe(page.download(), scope="run", chat="off", model="off")
#   try: item = await s.next(timeout=20)
#   finally: await s.stop()
# Tell the chat later, wake once with the capture:
#   await feeds.subscribe(w.dialog("Error").appears(), include=[w.image()], model="wake")
# Periodic still without model input: page.image(every=5) with chat="latest", model="off".
# Progress from Python: ch = await feeds.channel("triage"); await feeds.subscribe(ch,
#   chat="latest", model="off"); await ch.emit({"done": 3, "total": 9}, summary="3/9").


def _rf_feeds_root():
    return _RfFeeds()
