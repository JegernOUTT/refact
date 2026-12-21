# Shared private helpers for the built-in `browser`, `desktop` and `feeds` namespaces.
#
# The kernel runs this file once per session (and again when its version changes) in the
# session namespace, before any facade file. Every name here is private (`_rf_` / `_Rf`):
# the variable list hides underscore names and scripts keep the public ones.
# Facade files may use these helpers; they must not import each other.
#
# Monty subset: no `del`, `__getattr__` fallback, `len()` on instances, `bool()` via
# `__bool__`, builtin subclassing, super(), decorators, globals(), yield, async with/for
# or eval. Host bindings (`_refact_show`, ...) are bound before every run and are looked up
# when a function runs, never captured at import time.

import base64 as _rf_base64

_RF_DOMAINS = ("browser", "desktop", "process", "timer", "channel")
_RF_RECORD_METHODS = ("get", "to_dict", "keys", "values")


class _RfMissing:
    pass


_RF_MISSING = _RfMissing()


class _RfRecord:
    # A read-only view of a JSON object: each key is an attribute (nested objects are
    # records, lists are converted item by item) and item access works as on a dict, with
    # keys(), values(), items() and to_dict(); dict(r.items()) copies it. Common receipt and
    # event fields read as None when a payload lacks them; item access (`r["case"]`) still
    # raises KeyError for an absent key. Keys that are not str, start with `_rf_` or `__`, or
    # are named like a method are reachable only as `r[key]`. A payload field named `items`
    # (a page of rows or feed items) is that field, not the method.
    case = None
    value = None
    effect = None
    id = None
    seq = None
    status = None
    filename = None
    path = None
    error = None
    kind = None
    name = None
    url = None
    text = None
    title = None
    state = None
    reason = None
    delivery = None
    route = None
    steps = None
    evidence = None
    elapsed_ms = None
    count = None
    total = None
    cursor = None
    data = None
    mime = None
    source = None
    source_index = None

    def __init__(self, data=None):
        if data is None:
            data = {}
        if isinstance(data, _RfRecord):
            data = data.to_dict()
        if not isinstance(data, dict):
            raise TypeError("_RfRecord expects a dict, not " + type(data).__name__)
        keys = []
        extra = {}
        for key in data:
            value = _rf_record(data[key])
            keys.append(key)
            if (
                isinstance(key, str)
                and not key.startswith("_rf_")
                and not key.startswith("__")
                and key not in _RF_RECORD_METHODS
            ):
                setattr(self, key, value)
            else:
                extra[key] = value
        self._rf_keys = tuple(keys)
        if extra:
            self._rf_extra = extra

    def _rf_lookup(self, key, default):
        if key not in self._rf_keys:
            return default
        extra = getattr(self, "_rf_extra", None)
        if extra is not None and key in extra:
            return extra[key]
        return getattr(self, key)

    def __getitem__(self, key):
        value = self._rf_lookup(key, _RF_MISSING)
        if value is _RF_MISSING:
            raise KeyError(key)
        return value

    def get(self, key, default=None):
        return self._rf_lookup(key, default)

    def keys(self):
        return list(self._rf_keys)

    def values(self):
        return [self._rf_lookup(key, None) for key in self._rf_keys]

    def items(self):
        return [(key, self._rf_lookup(key, None)) for key in self._rf_keys]

    def __contains__(self, key):
        return key in self._rf_keys

    def __iter__(self):
        return iter(list(self._rf_keys))

    def __eq__(self, other):
        if isinstance(other, _RfRecord):
            other = other.to_dict()
        return isinstance(other, dict) and self.to_dict() == other

    def to_dict(self):
        out = {}
        for key in self._rf_keys:
            out[key] = _rf_plain(self._rf_lookup(key, None))
        return out

    def __repr__(self):
        return "_RfRecord(" + repr(self.to_dict()) + ")"


def _rf_record(data):
    """A dict as an `_RfRecord`, lists and tuples converted item by item, other values as they are."""
    if isinstance(data, _RfRecord):
        return data
    if isinstance(data, dict):
        return _RfRecord(data)
    if isinstance(data, (list, tuple)):
        return [_rf_record(item) for item in data]
    return data


def _rf_plain(value):
    """Plain JSON-shaped data: records become dicts and tuples lists, recursively."""
    if isinstance(value, _RfRecord):
        return value.to_dict()
    if isinstance(value, dict):
        out = {}
        for key in value:
            out[key] = _rf_plain(value[key])
        return out
    if isinstance(value, (list, tuple)):
        return [_rf_plain(item) for item in value]
    return value


def _rf_options(**options):
    """The keyword arguments that are not None."""
    return {key: options[key] for key in options if options[key] is not None}


def _rf_source(domain, target=None, kind="", options=None):
    """A plain source descriptor: {"domain", "target", "kind", "options"}."""
    if domain not in _RF_DOMAINS:
        raise ValueError(
            "source domain must be one of " + ", ".join(_RF_DOMAINS) + ", not " + repr(domain)
        )
    if not isinstance(kind, str) or not kind:
        raise ValueError("source kind must be a non-empty str, not " + repr(kind))
    plain_target = {} if target is None else _rf_plain(target)
    if not isinstance(plain_target, dict):
        raise TypeError("source target must be a dict, not " + type(plain_target).__name__)
    plain_options = {} if options is None else _rf_plain(options)
    if not isinstance(plain_options, dict):
        raise TypeError("source options must be a dict, not " + type(plain_options).__name__)
    kept = {key: plain_options[key] for key in plain_options if plain_options[key] is not None}
    return {"domain": domain, "target": plain_target, "kind": kind, "options": kept}


def _rf_is_source(value):
    """Whether a value is a source descriptor built by `_rf_source` (or the same shape)."""
    return (
        isinstance(value, dict)
        and isinstance(value.get("domain"), str)
        and isinstance(value.get("target"), dict)
        and isinstance(value.get("kind"), str)
    )


def _rf_active(root):
    """Whether the namespace `root` is offered in this run."""
    try:
        return root in _rf_facades
    except NameError:
        return False


async def _rf_show(mime, data):
    """Shows an image (or other media the host accepts) in this run's output; returns None."""
    if not isinstance(mime, str) or not mime:
        raise TypeError("_rf_show(): mime must be a non-empty str")
    if isinstance(data, bytes):
        data = _rf_base64.b64encode(data).decode("ascii")
    if not isinstance(data, str):
        raise TypeError("_rf_show(): data must be base64 str or bytes, not " + type(data).__name__)
    # The host answers with its own transport record (image indexes); scripts get None.
    await _refact_show(mime=mime, data=data)
    return None
