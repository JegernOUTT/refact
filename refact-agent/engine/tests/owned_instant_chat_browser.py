"""Opt-in Luna browser acceptance against the engine's embedded GUI (Linux).

Use a trusted, prebuilt GUI-bearing refact-lsp and separately approved executable,
index.umd.cjs and style.css SHA256s taken from the intended build artifacts.
Requires Python 3.10+, the owned-engine test dependencies, local GUI node_modules
and Chromium installed for Playwright. No builds or installs are performed.

Unauthenticated negative preflight (fresh HOME, outbound proxy blocked, no browser):
  python3 refact-agent/engine/tests/owned_instant_chat_browser.py \
    --binary /absolute/path/refact-lsp --binary-sha256 APPROVED_SHA256 \
    --preflight-only
Use a candidate that implements the event bus and strict Send v1.1. Expect a nonzero exit: the fresh HOME is unauthenticated.

Real browser run, only after authorizing inference and manually authenticating the
exact openai_codex provider in a private dedicated test HOME via the normal UI.
Enable only the discovered gpt-6-luna model in that HOME, with no chat default;
use no shared profiles, other provider credentials, integrations, presets or user project data. Stop the
provisioning engine first. The runner does not log in, import, inspect, or copy
credentials. The dedicated HOME remains under the operator's control. If it has
an existing privacy.yaml, preserve that policy and make it read-only for the
launch user (e.g. chmod 0400 in the dedicated HOME after provisioning stops).
  python3 refact-agent/engine/tests/owned_instant_chat_browser.py \
    --binary /absolute/path/refact-lsp --binary-sha256 APPROVED_SHA256 \
    --gui-js-sha256 APPROVED_JS_SHA256 --gui-css-sha256 APPROVED_CSS_SHA256 \
    --browser-spec-sha256 APPROVED_SPEC_SHA256 --evidence-out /private/dir/new-result.jsonl \
    --test-home /private/isolated-luna-home --allow-real-luna

The evidence path must be new and absolute, in an operator-owned private directory
outside any checkout, the test HOME and runner temporary directory. Acceptance
requires both complete, newline-terminated NDJSON records (a partial start and
a final pass with matching schema version and expected values) and a zero runner
exit after evidence sync and close. The evidence file alone is not acceptance.
The output checks do not protect against arbitrary same-user tampering.

A pre-v1 binary cannot be compared with this driver. There is no model fallback.
There is one unmeasured first Send from New Chat and four measured Sends (two serial, two concurrent),
no test retries, and no claim about exact physical inference-request counts.
"""

import argparse
import contextlib
from enum import Enum
import fcntl
import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid

from unittest import TestCase, mock

from event_bus_test_client import open_chat_sync, worker_bus_sync

from owned_engine import ephemeral_port, owns_listener, verified_copy
from owned_instant_chat_latency import require, sha256


PROVIDER = "openai_codex"
SLUG = "gpt-6-luna"
MODEL = f"{PROVIDER}/{SLUG}"
MODE = "luna_acceptance"
BLOCKED_PROXIES = {
    name: "http://127.0.0.1:9"
    for scheme in ("http", "https", "all")
    for name in (f"{scheme}_proxy", f"{scheme.upper()}_PROXY")
} | {"no_proxy": "127.0.0.1", "NO_PROXY": "127.0.0.1"}


SLOTS = ("serial-1", "serial-2", "concurrent-1", "concurrent-2")
CHAT_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")
METRICS = ("click_to_visible_ms", "visible_to_useful_assistant_ms")
MAX_EVENT_BYTES = 512
MAX_EVENTS = 19
FILE_READ_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
NEW_FILE_FLAGS = os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
CHECKOUT = Path(__file__).resolve().parents[3]
GUI = CHECKOUT / "refact-agent/gui"
BROWSER_SPEC = GUI / "tests/e2e/instantChatLuna.live.spec.ts"


class Phase(str, Enum):
    SPOOL_SETUP = "spool_setup"
    PREREQUISITES = "launcher_prerequisites"
    SPEC_BEFORE = "browser_spec_before_launch"
    ENGINE_PREFLIGHT = "launcher_engine_preflight"
    ENGINE_BEFORE = "launcher_engine_before_browser"
    BROWSER = "browser_process"
    BROWSER_TIMEOUT = "browser_timeout"
    BROWSER_NONZERO = "browser_exit_nonzero"
    ENGINE_AFTER = "launcher_engine_after_browser"
    SPEC_AFTER = "browser_spec_after_browser"
    SPOOL_INVALID = "browser_evidence_invalid"
    SPOOL_INCOMPLETE = "browser_evidence_incomplete"
    CLEANUP = "runner_cleanup"


def evidence_expected(args):
    pins = {
        "engine_sha256": args.binary_sha256,
        "browser_spec_sha256": args.browser_spec_sha256,
        "gui_js_sha256": args.gui_js_sha256,
        "gui_css_sha256": args.gui_css_sha256,
    }
    require(all(type(pin) is str and re.fullmatch(r"[0-9a-f]{64}", pin) for pin in pins.values()),
            "live Luna requires explicit SHA-256 pins")
    return pins | {"model": MODEL}


def checked_spec(pin):
    limit = 1024 * 1024
    require(BROWSER_SPEC.resolve(strict=True) == BROWSER_SPEC, "Luna browser spec path must not traverse symlinks")
    with os.fdopen(os.open(BROWSER_SPEC, FILE_READ_FLAGS), "rb") as spec:
        info = os.fstat(spec.fileno())
        require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= limit,
                "live Luna browser spec must be a bounded regular file")
        data = spec.read(limit + 1)
        after = os.fstat(spec.fileno())
        entry = BROWSER_SPEC.lstat()
    require(len(data) == info.st_size == after.st_size == entry.st_size
            and info.st_ctime_ns == after.st_ctime_ns == entry.st_ctime_ns
            and os.path.samestat(info, entry) and hashlib.sha256(data).hexdigest() == pin,
            "live Luna browser spec SHA-256 mismatch")
    return pin


def private_file(info):
    return (stat.S_ISREG(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o600
            and info.st_uid == os.getuid() and info.st_nlink == 1)


@contextlib.contextmanager
def fresh_private_file(parent, name, flags):
    fd = os.open(name, NEW_FILE_FLAGS | flags, 0o600, dir_fd=parent)
    try:
        os.fchmod(fd, 0o600)
        info = os.fstat(fd)
        require(private_file(info) and info.st_size == 0, "unsafe new Luna evidence file")
        yield fd
    finally:
        os.close(fd)


def check_same_private_file(fd, parent, name):
    info = os.fstat(fd)
    entry = os.stat(name, dir_fd=parent, follow_symlinks=False)
    require(private_file(info) and private_file(entry) and os.path.samestat(info, entry),
            "Luna evidence file identity changed")
    return info


@contextlib.contextmanager
def private_evidence_parent(path):
    def has_entry(parent, name):
        try:
            os.stat(name, dir_fd=parent, follow_symlinks=False)
        except FileNotFoundError:
            return False
        return True

    uid = os.getuid()
    with contextlib.ExitStack() as directories:
        parent = os.open("/", DIR_FLAGS)
        directories.callback(os.close, parent)
        for part in (*path.parent.parts[1:], None):
            info = os.fstat(parent)
            require(info.st_uid in (0, uid) and (not info.st_mode & 0o022
                    or (info.st_uid == 0 and info.st_mode & stat.S_ISVTX)),
                    "--evidence-out has an unsafe directory ancestor")
            require(not has_entry(parent, ".git") and not all(has_entry(parent, name)
                    for name in ("HEAD", "objects", "refs")), "--evidence-out must be outside Git repositories")
            if part is not None:
                parent = os.open(part, DIR_FLAGS, dir_fd=parent)
                directories.callback(os.close, parent)
        require(info.st_uid == uid and not info.st_mode & 0o077,
                "--evidence-out parent must be operator-owned and private")
        yield parent


@contextlib.contextmanager
def evidence_output(path, test_home, root):
    require(path.anchor == "/" and path.name and ".." not in path.parts,
            "--evidence-out must be an absolute file path without traversal")
    excluded = (CHECKOUT, Path(test_home).resolve(), root.resolve())
    require(not any(path == entry or entry in path.parents for entry in excluded),
            "--evidence-out must be outside the checkout, test HOME and runner temporary directory")
    with private_evidence_parent(path) as parent:
        with fresh_private_file(parent, path.name, os.O_RDWR | os.O_APPEND) as fd:
            start = None

            def append(record):
                nonlocal start
                data = (json.dumps(record, allow_nan=False, separators=(",", ":")) + "\n").encode("ascii")
                with private_evidence_parent(path) as current:
                    require(os.path.samestat(os.fstat(current), os.fstat(parent)), "Luna evidence parent changed")
                    info = check_same_private_file(fd, parent, path.name)
                    require(info.st_size == len(start or b"") and len(data) <= 8192, "unsafe Luna evidence write")
                    if start is not None:
                        require(os.pread(fd, len(start), 0) == start, "Luna evidence start record changed")
                    require(os.write(fd, data) == len(data), "short Luna evidence write")
                    os.fsync(fd)
                    os.fsync(parent)
                    if start is None:
                        start = data

            yield append


@contextlib.contextmanager
def evidence_spool(root):
    name = "luna-typed-events.ndjson"
    parent = os.open(root, DIR_FLAGS)
    try:
        info = os.fstat(parent)
        require(info.st_uid == os.getuid() and not info.st_mode & 0o077, "unsafe Luna spool directory")
        with fresh_private_file(parent, name, os.O_RDONLY) as fd:
            yield root / name, parent, fd
    finally:
        os.close(parent)


def require_event(condition):
    require(condition, "invalid Luna evidence event")


def unique_json_object(pairs):
    obj = dict(pairs)
    require_event(len(obj) == len(pairs))
    return obj


def timing_ms(value):
    require_event(type(value) in (int, float) and 0 <= value <= 1_000_000_000 and math.isfinite(value))
    return value


class LunaEvidence:
    def __init__(self, args):
        self.expected = evidence_expected(args)
        self.phase = Phase.SPOOL_SETUP
        self.failures = []
        self.launcher = dict(engine_at_startup_sha256=None, engine_before_browser_sha256=None,
                             engine_after_browser_sha256=None, spec_before_engine_sha256=None,
                             spec_before_browser_sha256=None, spec_after_browser_sha256=None,
                             exact_discovered_caps_model=None, strict_open_verified=None)
        self.browser_exit = None
        self.browser_identity = False
        self.rows = {}
        self.reopened = False
        self.overlap = False
        self.spool_valid = False

    def fail(self, phase):
        if phase not in self.failures:
            self.failures.append(phase)

    def start(self):
        return {"schema_version": 1, "kind": "start", "outcome": "partial", "expected": self.expected}

    def accept(self, event):
        require_event(type(event) is dict and type(event.get("kind")) is str and not self.overlap)
        kind = event["kind"]
        if not self.browser_identity:
            expected = {key: self.expected[key] for key in
                        ("engine_sha256", "gui_js_sha256", "gui_css_sha256", "model")}
            require_event(event == {"kind": "browser_identity", **expected, "worker_identity_matched": True})
            self.browser_identity = True
            return
        if kind == "overlap_verified":
            require_event(event.keys() == {"kind"} and self.reopened and len(self.rows) == len(SLOTS)
                          and all(row["sample"] is not None for row in self.rows.values()))
            pair = [self.rows[slot] for slot in SLOTS[2:]]
            require_event(max(row["receipt_driver_ms"] for row in pair)
                          <= min(row["terminal_driver_ms"] for row in pair))
            self.overlap = True
            return
        extra = {
            "assets_verified": set(), "receipt": {"driver_ms"}, "terminal": {"driver_ms"},
            "sample": {"surface", *METRICS}, "reopen_verified": set(),
        }.get(kind)
        require_event(extra is not None and event.keys() == {"kind", "slot", "chat_id"} | extra)
        slot, chat_id = event["slot"], event["chat_id"]
        require_event(slot in SLOTS and type(chat_id) is str and CHAT_UUID.fullmatch(chat_id))
        if kind == "assets_verified":
            require_event(slot not in self.rows and all(row["chat_id"] != chat_id for row in self.rows.values()))
            if slot == "serial-2":
                require_event(self.reopened)
            elif slot in SLOTS[2:]:
                require_event(self.rows.get("serial-2", {}).get("sample") is not None)
            self.rows[slot] = dict(slot=slot, chat_id=chat_id, assets_verified=True,
                                   receipt_driver_ms=None, terminal_driver_ms=None, sample=None)
            return
        row = self.rows.get(slot)
        require_event(row is not None and row["chat_id"] == chat_id)
        if kind in ("receipt", "terminal"):
            key = f"{kind}_driver_ms"
            require_event(row[key] is None)
            row[key] = timing_ms(event["driver_ms"])
        elif kind == "sample":
            require_event(row["sample"] is None and row["receipt_driver_ms"] is not None
                          and row["terminal_driver_ms"] is not None
                          and event["surface"] in ("pending", "queued", "canonical"))
            row["sample"] = {"surface": event["surface"], **{key: timing_ms(event[key]) for key in METRICS}}
        else:
            require_event(slot == "serial-1" and not self.reopened and row["sample"] is not None)
            self.reopened = True

    def collect(self, path, parent, fd):
        before = check_same_private_file(fd, parent, path.name)
        data = os.pread(fd, MAX_EVENTS * MAX_EVENT_BYTES + 1, 0)
        size = len(data)
        count = 0
        while data:
            line, newline, data = data.partition(b"\n")
            count += 1
            require_event(newline and len(line) < MAX_EVENT_BYTES and count <= MAX_EVENTS)
            try:
                event = json.loads(line.decode("utf-8"), object_pairs_hook=unique_json_object)
            except (ValueError, RecursionError):
                raise RuntimeError("invalid Luna evidence NDJSON") from None
            self.accept(event)
        after = check_same_private_file(fd, parent, path.name)
        require_event(before.st_size == size == after.st_size and before.st_ctime_ns == after.st_ctime_ns)
        self.spool_valid = True

    @property
    def protocol_complete(self):
        return self.spool_valid and self.overlap

    def distributions(self):
        def stats(samples, key):
            values = sorted(sample[key] for sample in samples)
            n = len(values)
            return {"n": n, "p50": values[math.ceil(n * 0.50) - 1] if n else None,
                    "p95": values[math.ceil(n * 0.95) - 1] if n else None}

        groups = {}
        for group, slots in (("serial", SLOTS[:2]), ("concurrent", SLOTS[2:])):
            samples = [self.rows[slot]["sample"] for slot in slots
                       if slot in self.rows and self.rows[slot]["sample"] is not None]
            groups[group] = {key: stats(samples, key) for key in METRICS}
        return groups

    def final(self):
        if self.browser_exit == "zero":
            if self.launcher["exact_discovered_caps_model"] != MODEL:
                self.fail(Phase.ENGINE_PREFLIGHT)
            if self.launcher["engine_before_browser_sha256"] != self.expected["engine_sha256"]:
                self.fail(Phase.ENGINE_BEFORE)
            if self.launcher["spec_before_browser_sha256"] != self.expected["browser_spec_sha256"]:
                self.fail(Phase.SPEC_BEFORE)
            if self.launcher["engine_after_browser_sha256"] != self.expected["engine_sha256"]:
                self.fail(Phase.ENGINE_AFTER)
            if self.launcher["spec_after_browser_sha256"] != self.expected["browser_spec_sha256"]:
                self.fail(Phase.SPEC_AFTER)
        elif not self.failures:
            self.fail(Phase.BROWSER)
        if not self.protocol_complete and Phase.SPOOL_INVALID not in self.failures:
            self.fail(Phase.SPOOL_INCOMPLETE)
        asset_slots = [slot for slot in SLOTS if slot in self.rows]
        receipt_slots = [slot for slot in asset_slots if self.rows[slot]["receipt_driver_ms"] is not None]
        return {
            "schema_version": 1, "kind": "final", "outcome": "failed" if self.failures else "pass",
            "failure_phases": self.failures, "protocol_complete": self.protocol_complete,
            "browser_exit": self.browser_exit, "expected": self.expected, "launcher_verified": self.launcher,
            "browser_verified": {
                "worker_identity_matched": self.browser_identity,
                "sole_caps_model": MODEL if self.browser_identity else None,
                "gui_js_sha256": self.expected["gui_js_sha256"] if asset_slots else None,
                "gui_css_sha256": self.expected["gui_css_sha256"] if asset_slots else None,
                "asset_verified_slots": asset_slots,
                "local_thread_model": MODEL if asset_slots else None,
                "local_strict_send_capability": True if asset_slots else None,
                "local_strict_send_capability_slots": asset_slots,
                "matching_strict_send_receipt_slots": receipt_slots,
            },
            "upstream_model_negotiation": "unsupported_not_observed",
            "chats": [self.rows[slot] | {
                "receipt_observed": self.rows[slot]["receipt_driver_ms"] is not None,
                "terminal_observed": self.rows[slot]["terminal_driver_ms"] is not None,
            } for slot in asset_slots],
            "unobserved_slots": [slot for slot in SLOTS if slot not in self.rows],
            "serial_1_reopen_verified": self.reopened,
            "driver_overlap_verified": self.overlap,
            "timing_scope": "browser_render_opportunity_and_driver_observations_not_upstream_execution",
            "sample_distributions": {"method": "nearest_rank", "descriptive_only": True,
                                     "groups": self.distributions()},
        }


class NoRedirects(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def read_local(origin, path, data=None, limit=8 * 1024 * 1024):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirects())
    payload = None if data is None else json.dumps(data).encode()
    request = urllib.request.Request(origin + path, data=payload,
                                     headers={"Content-Type": "application/json"})
    try:
        with opener.open(request, timeout=30) as response:
            body = response.read(limit + 1)
            require(len(body) <= limit, f"Luna preflight: oversized response from {path}")
            return response.status, body
    except urllib.error.HTTPError as error:
        status = error.code
        error.close()
        return status, b""
    except (OSError, TimeoutError):
        raise RuntimeError(f"Luna preflight: owned engine did not respond at {path}") from None


def read_json(origin, path, data=None):
    status, body = read_local(origin, path, data)
    require(status == 200, f"Luna preflight: {path} returned HTTP {status}")
    try:
        value = json.loads(body)
    except ValueError:
        raise RuntimeError(f"Luna preflight: invalid JSON from {path}") from None
    require(isinstance(value, dict), f"Luna preflight: invalid envelope from {path}")
    return value


def metadata(path):
    try:
        return path.lstat()
    except FileNotFoundError:
        return None


def home_has_engine(home):
    expected_home = b"HOME=" + os.fsencode(home)
    expected_config = b"XDG_CONFIG_HOME=" + os.fsencode(home / ".config")
    for process in Path("/proc").iterdir():
        if not process.name.isdecimal():
            continue
        try:
            if process.stat().st_uid != os.getuid():
                continue
            executable = (process / "comm").read_bytes().strip()
            argv = (process / "cmdline").read_bytes().split(b"\0")
            if not (executable.startswith(b"refact-lsp") or
                    b"--http-port" in argv or b"--ping-message" in argv):
                continue
            environment = (process / "environ").read_bytes().split(b"\0")
            if expected_home in environment or expected_config in environment:
                return True
        except (FileNotFoundError, ProcessLookupError):
            continue
        except PermissionError:
            return True
    return False


def check_stale_config_lock(path, home):
    with contextlib.ExitStack() as stack:
        fd = os.open(path, FILE_READ_FLAGS)
        stack.callback(os.close, fd)
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and
                info.st_uid == os.getuid() and not info.st_mode & 0o022 and
                info.st_size == 0 and os.path.samestat(info, path.lstat()),
                "dedicated HOME provider config lock is not a safe zero-byte file")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise RuntimeError("dedicated HOME provider config lock is held") from None
        require(not home_has_engine(home), "dedicated HOME already has a running engine")


def isolated_home(path):
    home = Path(os.path.abspath(path))
    current = Path.home().resolve()
    for directory in (*reversed(home.parents), home):
        require(stat.S_ISDIR(directory.lstat().st_mode), "dedicated HOME path must not traverse symlinks")
    info = home.lstat()
    require(home != current and home not in current.parents
            and info.st_uid == os.getuid() and not info.st_mode & 0o077,
            "--test-home must be a private (0700), operator-owned dedicated directory, not the normal HOME")
    config = home / ".config/refact"
    cache = home / ".cache/refact"
    providers = config / "providers.d"
    for directory in (home / ".config", home / ".cache", home / ".claude", config,
                      cache, providers, config / "integrations.d", config / "plugins"):
        info = metadata(directory)
        require(info is None or (stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
                                 and not info.st_mode & 0o022),
                "dedicated HOME config directories must be owned and must not redirect or share writes")
    for path in (config / "hooks.yaml", cache / "hooks.yaml", home / ".claude/settings.json",
                 home / ".claude/settings.local.json", config / "plugins/installed"):
        require(metadata(path) is None, "dedicated HOME contains an executable-hook configuration source")
    require(not any((config / "integrations.d").glob("*")), "dedicated HOME must not configure integrations")
    require(metadata(cache / "privacy.yaml") is None and metadata(cache / "default-checksums.yaml") is None,
            "dedicated HOME must not contain migratable legacy privacy settings")
    for name in ("privacy.yaml", "default-checksums.yaml", "indexing.yaml", "builtin_tools.yaml"):
        path = config / name
        info = metadata(path)
        require(info is None or (stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                                 and info.st_uid == os.getuid() and not info.st_mode & 0o022),
                "dedicated HOME must not redirect or share Refact settings files")
        if name == "privacy.yaml" and info is not None:
            # Startup can rewrite a tracked default with File::create; do not open it for write.
            require(not info.st_mode & 0o222 and not os.access(path, os.W_OK),
                    "existing dedicated HOME privacy.yaml must be read-only to prevent a startup rewrite")
    if providers.is_dir():
        require(not home_has_engine(home), "dedicated HOME already has a running engine")
        for entry in providers.iterdir():
            info = entry.lstat()
            if (entry.name == f".{PROVIDER}.config.lock" and stat.S_ISREG(info.st_mode)):
                check_stale_config_lock(entry, home)
                continue
            require(entry.name == "openai_codex.yaml" and stat.S_ISREG(info.st_mode)
                    and info.st_nlink == 1 and info.st_uid == os.getuid(),
                    "dedicated HOME providers.d must only contain a regular, unshared openai_codex.yaml")
    return home


def make_workspace(root):
    workspace = root / "synthetic-project"
    modes = workspace / ".refact/modes"
    modes.mkdir(parents=True)
    (modes / f"{MODE}.yaml").write_text(f"""schema_version: 21
id: {MODE}
title: Luna Acceptance
specific: false
prompt: Follow the user's instruction and reply with plain text only.
tools: []
allow_integrations: false
allow_mcp: false
allow_subagents: false
thread_defaults:
  include_project_info: false
  auto_approve_editing_tools: false
  auto_approve_dangerous_commands: false
""", encoding="utf-8")
    return workspace


def assert_identity(process, port, origin, expected, launch_argv, instance_id=None):
    require(process.poll() is None and owns_listener(process.pid, port),
            "owned loopback listener does not belong to the spawned engine")
    cmdline = Path(f"/proc/{process.pid}/cmdline").read_bytes()
    require(cmdline == b"\0".join(os.fsencode(arg) for arg in launch_argv) + b"\0",
            "running engine argv did not match its exact launch nonce and arguments")
    digest = hashlib.sha256()
    with Path(f"/proc/{process.pid}/exe").open("rb") as executable:
        for chunk in iter(lambda: executable.read(1024 * 1024), b""):
            digest.update(chunk)
    require(digest.hexdigest() == expected, "running engine executable SHA256 mismatch")
    with worker_bus_sync(origin) as bus:
        bus.subscribe(("worker.health", None))
        health = bus.snapshot("worker.health")
        actual = bus.identity["instance_id"]
        require(health.get("state") == "ready" and health.get("instance_id") == actual,
                "owned worker health did not match bus hello")
        require(instance_id is None or instance_id == actual, "owned worker instance changed")
        return actual


@contextlib.contextmanager
def owned_process(command, **kwargs):
    process = subprocess.Popen(command, start_new_session=True, stdin=subprocess.DEVNULL, **kwargs)
    try:
        yield process
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)


def wait_for_caps(origin, *, timeout=30):
    deadline_error = "Luna preflight: deadline expired waiting for usable catalog.caps; no Send attempted"

    def expired(_signum, _frame):
        raise RuntimeError(deadline_error)

    previous_handler = signal.signal(signal.SIGALRM, expired)
    try:
        signal.setitimer(signal.ITIMER_REAL, timeout)
        with worker_bus_sync(origin, timeout=timeout) as bus:
            bus.subscribe(("catalog.caps", None))
            for frame in bus.records("catalog.caps"):
                payload = frame["payload"]
                if frame["type"] == "snapshot":
                    caps = payload["sections"]["caps"]
                elif frame["type"] == "delta" and payload.get("section") == "caps":
                    caps = payload["value"]
                else:
                    continue
                if caps is None:
                    continue
                require(caps.get("status") != "unavailable",
                        "Luna preflight: catalog.caps is unavailable; no Send attempted")
                if PROVIDER in caps.get("metadata", {}).get("pending_model_discovery", []):
                    continue
                models = caps.get("chat_models", {})
                require(set(models) == {MODEL} and models[MODEL].get("enabled") is True,
                        f"Luna preflight: catalog.caps must expose only exact {MODEL}; no fallback allowed")
                require(caps.get("chat_default_model") == "",
                        "Luna preflight: leave the chat default unset to exercise lone-model preselection")
                return
            raise RuntimeError("Luna preflight: catalog.caps stream ended before usable caps; no Send attempted")
    except TimeoutError:
        raise RuntimeError(deadline_error) from None
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous_handler)


def preflight(origin, negative):
    with worker_bus_sync(origin) as bus:
        bus.subscribe(("provider.catalog", None))
        providers = bus.snapshot("provider.catalog").get("providers", [])
    provider = next((item for item in providers if item.get("name") == PROVIDER), {})
    require(provider.get("base_provider") == PROVIDER and provider.get("has_credentials") is True,
            f"Luna preflight: unauthenticated {PROVIDER} in this isolated HOME; no Send attempted")
    require(not negative, "Luna preflight: unexpected credentials in empty HOME; no Send attempted")
    require(provider.get("enabled") is True and provider.get("status") == "active",
            f"Luna preflight: {PROVIDER} is not active (check session and enabled Luna); no Send attempted")
    require(not any(item.get("name") != PROVIDER and item.get("enabled") is True
                    and item.get("has_credentials") is True for item in providers),
            "Luna preflight: another authenticated provider is enabled; no fallback allowed")
    discovery = read_json(origin, f"/v1/providers/{PROVIDER}/available-models")
    require(discovery.get("source") == "api" and any(
        item.get("id") == SLUG and item.get("enabled") is True and item.get("is_custom") is False
        for item in discovery.get("models", [])
    ), f"Luna preflight: API did not discover enabled non-custom {MODEL}; no Send attempted")
    wait_for_caps(origin)


def check_capability(origin):
    chat_id = str(uuid.uuid4())
    revision = open_chat_sync(origin, chat_id)
    with worker_bus_sync(origin) as bus:
        bus.subscribe(("chat.thread", chat_id))
        snapshot = bus.snapshot("chat.thread")
    require(snapshot.get("chat_id") == chat_id and snapshot.get("type") == "snapshot"
            and snapshot.get("settings_revision") == revision,
            "Luna preflight: strict open_chat did not match the bus chat snapshot; no Send attempted")


def run(args, root, evidence=None, spool_path=None):
    require(__debug__ and Path("/proc/net/tcp").is_file(),
            "Linux /proc and Python without -O are required for listener/binary provenance")
    home = isolated_home(args.test_home) if args.test_home else root / "empty-home"
    if evidence is not None:
        evidence.phase = Phase.SPEC_BEFORE
        evidence.launcher["spec_before_engine_sha256"] = checked_spec(args.browser_spec_sha256)
        evidence.phase = Phase.PREREQUISITES
    else:
        require(args.preflight_only, "live Luna requires a private evidence export")
    binary = verified_copy(args.binary.resolve(strict=True), args.binary_sha256, root / "refact-lsp")
    home.mkdir(mode=0o700, exist_ok=True)
    temporary = root / "tmp"
    temporary.mkdir()
    workspace = make_workspace(root)
    port = ephemeral_port()
    require(port != 8001, "reserved live port selected by OS; refusing to bind")
    origin = f"http://127.0.0.1:{port}"
    minimal = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL") if key in os.environ}
    engine_env = minimal | {"HOME": str(home), "TMPDIR": str(temporary),
                            "XDG_CONFIG_HOME": str(home / ".config"),
                            "XDG_CACHE_HOME": str(home / ".cache")}
    if args.preflight_only:
        engine_env |= BLOCKED_PROXIES
    else:
        evidence.phase = Phase.ENGINE_PREFLIGHT
    launch_argv = [str(binary), "--http-host", "127.0.0.1", "--http-port", str(port),
                   "--ping-message", uuid.uuid4().hex,
                   "--workspace-folder", str(workspace), "--no-scheduler", "--logs-stderr"]
    with owned_process(launch_argv, cwd=workspace, env=engine_env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as engine:
        deadline = time.monotonic() + 35
        while not owns_listener(engine.pid, port):
            require(engine.poll() is None, "owned engine exited before opening its loopback listener")
            require(time.monotonic() < deadline, "owned engine loopback readiness timeout")
            time.sleep(0.1)
        instance_id = assert_identity(engine, port, origin, args.binary_sha256, launch_argv)
        if args.preflight_only:
            check_capability(origin)
            preflight(origin, True)
            return 1
        evidence.launcher["engine_at_startup_sha256"] = args.binary_sha256
        preflight(origin, False)
        evidence.launcher["exact_discovered_caps_model"] = MODEL
        read_json(origin, "/v1/lsp-initialize", {"project_roots": [workspace.as_uri()]})
        check_capability(origin)
        evidence.launcher["strict_open_verified"] = True
        status, index = read_local(origin, "/", limit=65536)
        require(status == 200 and b'/dist/chat/index.umd.cjs' in index and b'refact-chat' in index,
                "Luna preflight: approved binary did not serve its embedded GUI entrypoint")
        playwright = GUI / "node_modules/.bin/playwright"
        require(playwright.is_file(), "local Playwright dependency is missing; no browser Send attempted")
        evidence.phase = Phase.ENGINE_BEFORE
        assert_identity(engine, port, origin, args.binary_sha256, launch_argv, instance_id)
        evidence.launcher["engine_before_browser_sha256"] = args.binary_sha256
        print(json.dumps({"engine_sha256": args.binary_sha256, "engine_pid": engine.pid,
                          "loopback_port": port, "model": MODEL}),
              flush=True)
        browser_env = minimal | {
            "HOME": str(root / "empty-browser-home"), "TMPDIR": str(temporary),
            "PLAYWRIGHT_BROWSERS_PATH": os.environ.get("PLAYWRIGHT_BROWSERS_PATH")
            or str(Path.home() / ".cache/ms-playwright"),
            "PLAYWRIGHT_NO_COPY_PROMPT": "1",
            "REFACT_LUNA_LIVE": "1", "REFACT_LUNA_ORIGIN": origin,
            "REFACT_LUNA_ENGINE_INSTANCE_ID": instance_id, "REFACT_LUNA_OUTPUT_DIR": str(root / "playwright"),
            "REFACT_LUNA_ENGINE_SHA256": args.binary_sha256,
            "REFACT_LUNA_GUI_JS_SHA256": args.gui_js_sha256,
            "REFACT_LUNA_GUI_CSS_SHA256": args.gui_css_sha256,
            "REFACT_LUNA_EVIDENCE_SPOOL": str(spool_path),
        }
        Path(browser_env["HOME"]).mkdir()
        evidence.phase = Phase.SPEC_BEFORE
        evidence.launcher["spec_before_browser_sha256"] = checked_spec(args.browser_spec_sha256)
        evidence.phase = Phase.BROWSER
        try:
            with owned_process([str(playwright), "test", "--config=playwright.luna-live.config.ts"],
                               cwd=GUI, env=browser_env) as browser:
                code = browser.wait(timeout=400)
            evidence.browser_exit = "zero" if code == 0 else "nonzero"
            if code != 0:
                evidence.fail(Phase.BROWSER_NONZERO)
        except subprocess.TimeoutExpired:
            evidence.fail(Phase.BROWSER_TIMEOUT)
        except Exception:
            evidence.fail(Phase.BROWSER)

        evidence.phase = Phase.ENGINE_AFTER
        try:
            assert_identity(engine, port, origin, args.binary_sha256, launch_argv, instance_id)
            evidence.launcher["engine_after_browser_sha256"] = args.binary_sha256
        except Exception:
            evidence.fail(Phase.ENGINE_AFTER)
        evidence.phase = Phase.SPEC_AFTER
        try:
            evidence.launcher["spec_after_browser_sha256"] = checked_spec(args.browser_spec_sha256)
        except Exception:
            evidence.fail(Phase.SPEC_AFTER)
        evidence.phase = Phase.CLEANUP


def run_live(args):
    evidence = LunaEvidence(args)
    with contextlib.ExitStack() as export:
        append = None
        try:
            with tempfile.TemporaryDirectory(prefix="owned-luna-browser-") as directory:
                root = Path(directory).absolute()
                writer = export.enter_context(evidence_output(args.evidence_out, args.test_home, root))
                writer(evidence.start())
                append = writer
                try:
                    with evidence_spool(root) as (path, parent, fd):
                        evidence.phase = Phase.PREREQUISITES
                        try:
                            run(args, root, evidence, path)
                        except Exception:
                            evidence.fail(evidence.phase)
                        try:
                            evidence.collect(path, parent, fd)
                        except Exception:
                            evidence.fail(Phase.SPOOL_INVALID)
                        evidence.phase = Phase.CLEANUP
                except Exception:
                    evidence.fail(evidence.phase)
        except Exception:
            if append is None:
                raise
            evidence.fail(Phase.CLEANUP)
        final = evidence.final()
        append(final)
    return 0 if final["outcome"] == "pass" else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--binary-sha256", type=sha256, required=True)
    parser.add_argument("--gui-js-sha256", type=sha256)
    parser.add_argument("--gui-css-sha256", type=sha256)
    parser.add_argument("--browser-spec-sha256", type=sha256, help="required for live Luna only")
    parser.add_argument("--evidence-out", type=Path, help="new absolute private evidence file for live Luna only")
    parser.add_argument("--test-home", type=Path)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--allow-real-luna", action="store_true")
    group.add_argument("--preflight-only", action="store_true")
    args = parser.parse_args()
    if args.preflight_only and args.test_home:
        parser.error("--preflight-only always uses a fresh unauthenticated HOME and never starts Playwright")
    if args.preflight_only and (args.evidence_out or args.browser_spec_sha256):
        parser.error("--evidence-out and --browser-spec-sha256 are live-only options")
    if args.allow_real_luna:
        if not all((args.test_home, args.gui_js_sha256, args.gui_css_sha256,
                    args.browser_spec_sha256, args.evidence_out)):
            parser.error("real Luna requires --test-home, --gui-js-sha256, --gui-css-sha256, "
                         "--browser-spec-sha256 and --evidence-out")
        try:
            result = run_live(args)
        except Exception:
            parser.exit(1, "Luna runner could not safely finalize private evidence; do not accept the evidence file.\n")
        if result != 0:
            parser.exit(1, "Luna runner failed; see bounded failure phases in the private evidence.\n")
        return result
    try:
        with tempfile.TemporaryDirectory(prefix="owned-luna-browser-") as directory:
            return run(args, Path(directory))
    except (AssertionError, RuntimeError) as error:
        parser.exit(1, f"{error}\n")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        parser.exit(1, "Luna runner failed to resolve a prerequisite, read engine metadata, or finish within its timeout.\n")


class CapsPreflightTests(TestCase):
    ready = {"chat_models": {MODEL: {"enabled": True}}, "chat_default_model": ""}

    def run_caps(self, *frames):
        with mock.patch(f"{__name__}.worker_bus_sync") as connect:
            bus = connect.return_value.__enter__.return_value
            records = iter(frames)
            bus.records.return_value = records
            wait_for_caps("unused")
            bus.subscribe.assert_called_once_with(("catalog.caps", None))
            bus.records.assert_called_once_with("catalog.caps")
            self.assertEqual(list(records), [], "preflight returned before consuming ready caps")

    def test_ready_initial_snapshot(self):
        self.run_caps({"type": "snapshot", "payload": {"sections": {"caps": self.ready}}})

    def test_null_and_pending_snapshots_wait_for_caps_delta(self):
        provisional = {"chat_models": {"other/model": {"enabled": True}},
                       "metadata": {"pending_model_discovery": [PROVIDER]}}
        for initial in (None, provisional):
            with self.subTest(initial=initial):
                self.run_caps(
                    {"type": "snapshot", "payload": {"sections": {"caps": initial}}},
                    {"type": "delta", "payload": {"section": "modes", "value": self.ready}},
                    {"type": "delta", "payload": {"section": "caps", "value": self.ready}},
                )

    def test_non_pending_catalog_fails_without_waiting_for_a_replacement(self):
        for invalid, diagnostic in (
            ({"chat_models": {"other/model": {"enabled": True}},
              "metadata": {"pending_model_discovery": ["some_other_provider"]}}, "only exact"),
            (self.ready | {"chat_models": {MODEL: {"enabled": False}}}, "only exact"),
            (self.ready | {"chat_default_model": MODEL}, "default unset"),
            ({"status": "unavailable"}, "catalog.caps is unavailable"),
        ):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(RuntimeError, diagnostic):
                self.run_caps(
                    {"type": "snapshot", "payload": {"sections": {"caps": invalid}}},
                    {"type": "delta", "payload": {"section": "caps", "value": self.ready}},
                )

    def test_deadline_interrupts_a_blocking_read_after_null_snapshot(self):
        def records():
            yield {"type": "snapshot", "payload": {"sections": {"caps": None}}}
            time.sleep(2)
            yield {"type": "delta", "payload": {"section": "caps", "value": self.ready}}

        with mock.patch(f"{__name__}.worker_bus_sync") as connect:
            bus = connect.return_value.__enter__.return_value
            bus.records.return_value = records()
            with self.assertRaisesRegex(RuntimeError, "deadline expired waiting for usable catalog.caps"):
                wait_for_caps("unused", timeout=0.05)


class HomeGuardTests(TestCase):
    def test_stale_config_lock_requires_safe_empty_unheld_file_and_engine_stopped(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            lock = home / f".config/refact/providers.d/.{PROVIDER}.config.lock"
            for subdir in (home / ".config", home / ".config/refact", lock.parent):
                subdir.mkdir(mode=0o700)
            lock.touch(mode=0o600)
            with mock.patch(f"{__name__}.home_has_engine", return_value=False):
                self.assertEqual(isolated_home(home), home)
                self.assertTrue(lock.exists())
                with lock.open("rb") as held:
                    fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    with self.assertRaisesRegex(RuntimeError, "lock is held"):
                        isolated_home(home)
                lock.write_bytes(b"occupied")
                with self.assertRaisesRegex(RuntimeError, "not a safe zero-byte file"):
                    isolated_home(home)
                lock.write_bytes(b"")
            with mock.patch(f"{__name__}.home_has_engine", return_value=True):
                with self.assertRaisesRegex(RuntimeError, "running engine"):
                    isolated_home(home)

    def test_identity_checks_exact_argv_before_hash_and_bus(self):
        argv = ["/trusted/refact-lsp", "--ping-message", "fresh-launch"]
        executable = b"approved binary"
        digest = hashlib.sha256(executable).hexdigest()
        process = mock.Mock(pid=123, poll=lambda: None)
        bus = mock.Mock(identity={"instance_id": "worker-fixture"})
        bus.snapshot.return_value = {"state": "ready", "instance_id": "worker-fixture"}
        with mock.patch(f"{__name__}.owns_listener", return_value=True), \
                mock.patch(f"{__name__}.worker_bus_sync", return_value=contextlib.nullcontext(bus)), \
                mock.patch.object(Path, "read_bytes", return_value=b"/trusted/refact-lsp\0--ping-message\0different\0") as cmdline, \
                mock.patch.object(Path, "open", return_value=io.BytesIO(executable)) as open_exe:
            with self.assertRaisesRegex(RuntimeError, "exact launch nonce"):
                assert_identity(process, 19019, "http://127.0.0.1:19019", digest, argv)
            open_exe.assert_not_called()
            bus.subscribe.assert_not_called()
            cmdline.return_value = b"\0".join(os.fsencode(arg) for arg in argv) + b"\0"
            self.assertEqual(assert_identity(process, 19019, "http://127.0.0.1:19019", digest, argv), "worker-fixture")
            bus.subscribe.assert_called_once_with(("worker.health", None))

    def test_config_sources_are_refused_before_launch(self):
        for relative, kind, message in (
            (".config/refact/hooks.yaml", "file", "executable-hook"),
            (".cache/refact/hooks.yaml", "file", "executable-hook"),
            (".claude/settings.json", "file", "executable-hook"),
            (".claude/settings.local.json", "dangling", "executable-hook"),
            (".config/refact/plugins/installed", "dir", "executable-hook"),
            (".claude", "dangling", "must not redirect"),
            (".config/refact/privacy.yaml", "file", "privacy.yaml must be read-only"),
            (".config/refact/privacy.yaml", "dangling", "must not redirect"),
            (".cache/refact/privacy.yaml", "file", "migratable legacy privacy"),
        ):
            with self.subTest(relative=relative, kind=kind), tempfile.TemporaryDirectory() as directory:
                home = Path(directory)
                self.assertEqual(isolated_home(home), home)
                path = home / relative
                for parent in reversed(list(path.parents)):
                    if parent != home and home in parent.parents:
                        parent.mkdir(mode=0o700, exist_ok=True)
                if kind == "file":
                    path.write_text("{}\n", encoding="utf-8")
                    path.chmod(0o600)
                elif kind == "dir":
                    path.mkdir()
                else:
                    path.symlink_to(home / "missing")
                with mock.patch.object(subprocess, "Popen") as spawn:
                    with self.assertRaisesRegex(RuntimeError, message):
                        run(argparse.Namespace(test_home=home), home)
                    spawn.assert_not_called()


class EvidenceTests(TestCase):
    def setUp(self):
        self.directory = Path(self.enter_temp())
        self.args = argparse.Namespace(
            binary_sha256="1" * 64, browser_spec_sha256="2" * 64,
            gui_js_sha256="3" * 64, gui_css_sha256="4" * 64,
            evidence_out=self.directory / "evidence.jsonl", test_home=self.directory / "test-home",
        )
        self.args.test_home.mkdir(mode=0o700)
        self.ids = {slot: f"1a111111-2222-4333-8444-{i:012x}" for i, slot in enumerate(SLOTS, 1)}
        patcher = mock.patch.object(subprocess, "Popen", side_effect=AssertionError("unexpected launch"))
        guard = patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(guard.assert_not_called)

    def enter_temp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        return directory.name

    def identity(self):
        return dict(kind="browser_identity", engine_sha256=self.args.binary_sha256,
                    gui_js_sha256=self.args.gui_js_sha256, gui_css_sha256=self.args.gui_css_sha256,
                    model=MODEL, worker_identity_matched=True)

    def event(self, kind, slot, **fields):
        return {"kind": kind, "slot": slot, "chat_id": self.ids[slot], **fields}

    def sample(self, slot, click, assistant, surface="pending"):
        return self.event("sample", slot, surface=surface, click_to_visible_ms=click,
                          visible_to_useful_assistant_ms=assistant)

    def complete_events(self):
        return [
            self.identity(),
            self.event("assets_verified", "serial-1"),
            self.event("receipt", "serial-1", driver_ms=2),
            self.event("terminal", "serial-1", driver_ms=3),
            self.sample("serial-1", 1, 8),
            self.event("reopen_verified", "serial-1"),
            self.event("assets_verified", "serial-2"),
            self.event("receipt", "serial-2", driver_ms=4),
            self.event("terminal", "serial-2", driver_ms=5),
            self.sample("serial-2", 7, 2),
            self.event("assets_verified", "concurrent-1"),
            self.event("assets_verified", "concurrent-2"),
            self.event("terminal", "concurrent-2", driver_ms=14),
            self.event("receipt", "concurrent-1", driver_ms=11),
            self.event("terminal", "concurrent-1", driver_ms=13),
            self.event("receipt", "concurrent-2", driver_ms=13),
            self.sample("concurrent-2", 19.5, 3, "canonical"),
            self.sample("concurrent-1", 2, 70, "queued"),
            {"kind": "overlap_verified"},
        ]

    def fixture_run(self, events, roots, *, outcome="zero", omit=(), error=None, tail=b""):
        def fake_run(args, root, evidence, spool_path):
            roots.append(root)
            self.assertIn(root, spool_path.parents)
            self.assertEqual(stat.S_IMODE(spool_path.stat().st_mode), 0o600)
            initial = args.evidence_out.read_bytes()
            self.assertEqual(initial.count(b"\n"), 1)
            self.assertEqual(json.loads(initial)["outcome"], "partial")
            data = b"".join((json.dumps(event) + "\n").encode() for event in events) + tail
            with spool_path.open("ab") as spool:
                spool.write(data)
            evidence.browser_exit = outcome
            if outcome == "nonzero":
                evidence.fail(Phase.BROWSER_NONZERO)
            elif error is not None:
                evidence.phase = Phase.BROWSER_TIMEOUT if isinstance(error, subprocess.TimeoutExpired) else Phase.BROWSER
                raise error
            verified = dict(engine_at_startup_sha256=args.binary_sha256,
                            engine_before_browser_sha256=args.binary_sha256,
                            engine_after_browser_sha256=args.binary_sha256,
                            spec_before_engine_sha256=args.browser_spec_sha256,
                            spec_before_browser_sha256=args.browser_spec_sha256,
                            spec_after_browser_sha256=args.browser_spec_sha256,
                            exact_discovered_caps_model=MODEL)
            evidence.launcher.update((key, value) for key, value in verified.items() if key not in omit)
        return fake_run

    def run_export(self, events, **options):
        roots = []
        with mock.patch(f"{__name__}.run", side_effect=self.fixture_run(events, roots, **options)):
            code = run_live(self.args)
        self.assertEqual(len(roots), 1)
        self.assertFalse(roots[0].exists())
        self.assertEqual(stat.S_IMODE(self.args.evidence_out.stat().st_mode), 0o600)
        output = self.args.evidence_out.read_bytes()
        start, final = map(json.loads, output.splitlines())
        self.assertEqual((start["kind"], start["outcome"], final["kind"]), ("start", "partial", "final"))
        self.assertEqual(code, 0 if final["outcome"] == "pass" else 1)
        return final, output

    def test_crossed_samples_remain_paired_and_get_descriptive_nearest_ranks(self):
        final, _ = self.run_export(self.complete_events())
        self.assertEqual(final["outcome"], "pass")
        self.assertTrue(final["protocol_complete"])
        rows = {row["slot"]: row for row in final["chats"]}
        self.assertEqual(rows["concurrent-1"]["chat_id"], self.ids["concurrent-1"])
        self.assertEqual(rows["concurrent-2"]["chat_id"], self.ids["concurrent-2"])
        self.assertEqual(rows["concurrent-1"]["sample"], dict(surface="queued", **dict(zip(METRICS, (2, 70)))))
        self.assertEqual(rows["concurrent-2"]["sample"], dict(surface="canonical", **dict(zip(METRICS, (19.5, 3)))))
        self.assertEqual(final["sample_distributions"]["groups"]["concurrent"], {
            METRICS[0]: {"n": 2, "p50": 2, "p95": 19.5}, METRICS[1]: {"n": 2, "p50": 3, "p95": 70},
        })
        self.assertTrue(final["sample_distributions"]["descriptive_only"])
        self.assertIsNone(final["launcher_verified"]["strict_open_verified"])
        self.assertTrue(final["browser_verified"]["local_strict_send_capability"])
        self.assertEqual(final["upstream_model_negotiation"], "unsupported_not_observed")

    def test_timeout_keeps_one_concurrent_receipt_without_inventing_terminal(self):
        events = self.complete_events()[:12] + [self.event("receipt", "concurrent-1", driver_ms=20)]
        final, output = self.run_export(events, outcome=None,
                                        error=subprocess.TimeoutExpired("/seeded-private-path", 400))
        self.assertEqual(final["outcome"], "failed")
        self.assertIn(Phase.BROWSER_TIMEOUT, final["failure_phases"])
        self.assertFalse(final["driver_overlap_verified"])
        concurrent = next(row for row in final["chats"] if row["slot"] == "concurrent-1")
        self.assertEqual(concurrent["chat_id"], self.ids["concurrent-1"])
        self.assertTrue(concurrent["receipt_observed"])
        self.assertEqual(concurrent["receipt_driver_ms"], 20)
        self.assertFalse(concurrent["terminal_observed"])
        self.assertIsNone(concurrent["terminal_driver_ms"])
        self.assertIsNone(concurrent["sample"])
        self.assertEqual(final["sample_distributions"]["groups"]["concurrent"][METRICS[0]]["n"], 0)
        self.assertNotIn(b"/seeded-private-path", output)

    def test_seeded_extra_fields_and_raw_errors_are_never_copied(self):
        bad = self.event("receipt", "serial-1", driver_ms=1, prompt="SYNTHETIC-PROMPT-SENTINEL",
                         token="SYNTHETIC-SECRET-SENTINEL", path="/SYNTHETIC-PATH-SENTINEL")
        prefixes = self.complete_events()[:2]
        for events, tail in ((prefixes + [bad, self.complete_events()[2]], b""),
                             (prefixes, b"SYNTHETIC-RAW-ERROR\n"),
                             (prefixes, b'{"kind":"receipt","kind":"SYNTHETIC-RAW-ERROR"}\n')):
            with self.subTest(tail=tail):
                final, output = self.run_export(events, outcome=None, tail=tail,
                                                error=RuntimeError("SYNTHETIC-RAW-EXCEPTION"))
                self.assertNotIn(b"SYNTHETIC-", output)
                self.assertIn(Phase.SPOOL_INVALID, final["failure_phases"])
                self.assertEqual(len(final["chats"]), 1)
                self.assertFalse(final["chats"][0]["receipt_observed"])
                self.args.evidence_out.unlink()

    def test_no_pass_for_invalid_protocol_unpinned_postcheck_or_nonzero_exit(self):
        complete = self.complete_events()
        for options, events, phase in (
            ({}, complete[:-1], Phase.SPOOL_INCOMPLETE),
            ({"tail": b"trailing raw without LF"}, complete, Phase.SPOOL_INVALID),
            ({"tail": b"\n" * (MAX_EVENTS * MAX_EVENT_BYTES + 1)}, complete, Phase.SPOOL_INVALID),
            ({"outcome": "nonzero"}, complete, Phase.BROWSER_NONZERO),
            ({"omit": ("engine_after_browser_sha256",)}, complete, Phase.ENGINE_AFTER),
            ({"omit": ("spec_after_browser_sha256",)}, complete, Phase.SPEC_AFTER),
            ({}, complete[:15] + [complete[15] | {"driver_ms": 15}] + complete[16:], Phase.SPOOL_INVALID),
        ):
            with self.subTest(phase=phase):
                final, _ = self.run_export(events, **options)
                self.assertEqual(final["outcome"], "failed")
                self.assertIn(phase, final["failure_phases"])
                self.args.evidence_out.unlink()

    def test_identity_does_not_verify_assets_or_send_and_uses_expected_pins(self):
        final, _ = self.run_export([self.identity()])
        self.assertTrue(final["browser_verified"]["worker_identity_matched"])
        self.assertEqual(final["browser_verified"]["sole_caps_model"], MODEL)
        for field in ("gui_js_sha256", "gui_css_sha256", "local_strict_send_capability", "local_thread_model"):
            self.assertIsNone(final["browser_verified"][field])
        self.assertEqual(final["expected"]["gui_js_sha256"], self.args.gui_js_sha256)
        self.args.evidence_out.unlink()
        final, _ = self.run_export([self.identity() | {"worker_identity_matched": False}])
        self.assertFalse(final["browser_verified"]["worker_identity_matched"])
        self.assertIn(Phase.SPOOL_INVALID, final["failure_phases"])

    def test_rejects_wrong_chat_lifecycle_and_unbounded_values(self):
        base = self.complete_events()[:2]
        receipt = self.complete_events()[2]
        for invalid in (
            receipt | {"chat_id": self.ids["serial-2"]},
            receipt | {"driver_ms": True}, receipt | {"driver_ms": -1}, receipt | {"driver_ms": float("nan")},
            receipt | {"driver_ms": float("inf")}, receipt | {"driver_ms": 1_000_000_001},
            self.sample("serial-1", 1, 8), self.event("reopen_verified", "serial-1"),
            self.event("assets_verified", "serial-2") | {"chat_id": self.ids["serial-1"]},
            self.event("assets_verified", "serial-2") | {"chat_id": self.ids["serial-2"].upper()},
        ):
            with self.subTest(invalid=invalid):
                final, _ = self.run_export(base + [invalid])
                self.assertIn(Phase.SPOOL_INVALID, final["failure_phases"])
                self.assertEqual(len(final["chats"]), 1)
                self.assertFalse(final["chats"][0]["receipt_observed"])
                self.args.evidence_out.unlink()

    def test_rejects_mislabeled_serial_schedule_and_premature_concurrent_setup(self):
        complete = self.complete_events()
        for prefix, next_event, verified in (
            (complete[:1], complete[1] | {"slot": "serial-2"}, []),
            (complete[:5], complete[6], ["serial-1"]),
            (complete[:9], complete[10], ["serial-1", "serial-2"]),
        ):
            with self.subTest(next_slot=next_event["slot"], already_verified=verified):
                final, _ = self.run_export(prefix + [next_event])
                self.args.evidence_out.unlink()
                self.assertIn(Phase.SPOOL_INVALID, final["failure_phases"])
                self.assertEqual(final["browser_verified"]["asset_verified_slots"], verified)

    def test_output_rejects_overwrite_symlinks_and_unsafe_paths_before_run(self):
        existing = self.args.evidence_out
        existing.write_bytes(b"existing")
        symlink = self.directory / "symlink"
        symlink.symlink_to(existing)
        dangling = self.directory / "dangling"
        dangling.symlink_to(self.directory / "nonexistent")
        unsafe = self.directory / "shared"
        unsafe.mkdir()
        unsafe.chmod(0o777)
        unsafe_child = unsafe / "private"
        unsafe_child.mkdir(mode=0o700)
        linked_home = self.directory / "linked-home"
        linked_home.symlink_to(self.args.test_home, target_is_directory=True)
        repo = self.directory / "repo"
        repo.mkdir(mode=0o700)
        (repo / ".git").write_bytes(b"fixture")
        for path in (existing, symlink, dangling, unsafe / "new", unsafe_child / "new", linked_home / "new",
                     self.args.test_home / "new", CHECKOUT / "new", repo / "new",
                     self.directory / ".." / "new", Path("relative.jsonl"),
                     Path("/" + str(self.directory)) / "new"):
            with self.subTest(path=path), mock.patch(f"{__name__}.run") as launch:
                self.args.evidence_out = path
                with self.assertRaises((RuntimeError, OSError)):
                    run_live(self.args)
                launch.assert_not_called()
        self.assertEqual(existing.read_bytes(), b"existing")
        self.assertFalse((self.directory / "nonexistent").exists())
        with self.assertRaisesRegex(RuntimeError, "outside"):
            with evidence_output(self.directory / "new", self.args.test_home, self.directory):
                self.fail("opened output within the runner temp tree")

    def test_output_refuses_final_append_after_same_size_start_change(self):
        evidence = LunaEvidence(self.args)
        path = self.args.evidence_out
        with evidence_output(path, self.args.test_home, self.args.test_home / "unused-root") as append:
            append(evidence.start())
            start = path.read_bytes()
            changed = start.replace(b'"start"', b'"other"', 1)
            self.assertEqual(len(changed), len(start))
            self.assertNotEqual(changed, start)
            path.write_bytes(changed)
            with self.assertRaisesRegex(RuntimeError, "start record changed"):
                append(evidence.final())
        self.assertEqual(path.read_bytes(), changed)

    def test_cli_reports_nonzero_if_final_evidence_write_sync_or_close_fails(self):
        args = self.args
        argv = ["runner", "--binary", "unused", "--binary-sha256", args.binary_sha256,
                "--allow-real-luna", "--test-home", str(args.test_home),
                "--gui-js-sha256", args.gui_js_sha256, "--gui-css-sha256", args.gui_css_sha256,
                "--browser-spec-sha256", args.browser_spec_sha256, "--evidence-out", str(args.evidence_out)]
        initial_size = []

        def fake_run(*run_args):
            initial_size[:] = [args.evidence_out.stat().st_size]
            return self.fixture_run(self.complete_events(), [])(*run_args)

        def fault(method):
            original = getattr(os, method)

            def fail(fd, *values):
                info = os.fstat(fd)
                if initial_size and os.path.samestat(info, args.evidence_out.stat()):
                    if method == "write" and info.st_size == initial_size[0]:
                        return original(fd, values[0][:-1])
                    if method != "write" and info.st_size > initial_size[0]:
                        if method == "close":
                            original(fd)
                        raise OSError("synthetic final evidence failure")
                return original(fd, *values)

            return fail

        for method in ("write", "fsync", "close"):
            with self.subTest(method=method), mock.patch.object(sys, "argv", argv), \
                    mock.patch(f"{__name__}.run", side_effect=fake_run), \
                    mock.patch.object(os, method, side_effect=fault(method)), \
                    contextlib.redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit) as caught:
                main()
            self.assertEqual(caught.exception.code, 1)
            self.assertNotIn("synthetic final evidence failure", stderr.getvalue())
            data = args.evidence_out.read_bytes()
            self.assertEqual(data.endswith(b"\n"), method != "write")
            start, final = map(json.loads, data.splitlines())
            self.assertEqual((start["outcome"], final["outcome"]), ("partial", "pass"))
            self.assertEqual(start["expected"], final["expected"])
            args.evidence_out.unlink()
            initial_size.clear()

    def test_spool_replacement_is_not_followed_and_interrupt_leaves_partial(self):
        replacement = self.directory / "replacement"
        replacement.write_text(json.dumps(self.identity()) + "\n")

        def replace_spool(_args, _root, _evidence, spool_path):
            spool_path.unlink()
            spool_path.symlink_to(replacement)

        with mock.patch(f"{__name__}.run", side_effect=replace_spool):
            self.assertEqual(run_live(self.args), 1)
        _, final = map(json.loads, self.args.evidence_out.read_bytes().splitlines())
        self.assertIn(Phase.SPOOL_INVALID, final["failure_phases"])
        self.assertFalse(final["browser_verified"]["worker_identity_matched"])
        self.args.evidence_out.unlink()
        with mock.patch(f"{__name__}.run", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            run_live(self.args)
        self.assertEqual(json.loads(self.args.evidence_out.read_bytes())["outcome"], "partial")

    def test_real_spec_hash_mismatch_prevents_launch_then_recheck_detects_change(self):
        spec = self.directory / "spec.ts"
        spec.write_bytes(b"// synthetic browser spec\n")
        with mock.patch(f"{__name__}.BROWSER_SPEC", spec):
            self.assertEqual(run_live(self.args), 1)
            _, final = map(json.loads, self.args.evidence_out.read_bytes().splitlines())
            self.assertIn(Phase.SPEC_BEFORE, final["failure_phases"])
            self.assertIsNone(final["launcher_verified"]["spec_before_engine_sha256"])
            pin = hashlib.sha256(spec.read_bytes()).hexdigest()
            self.assertEqual(checked_spec(pin), pin)
            spec.write_bytes(b"// updated synthetic browser spec\n")
            with self.assertRaisesRegex(RuntimeError, "SHA-256 mismatch"):
                checked_spec(pin)

    def test_runner_rechecks_pin_after_successful_browser_and_keeps_valid_observations(self):
        gui = self.directory / "gui"
        playwright = gui / "node_modules/.bin/playwright"
        playwright.parent.mkdir(parents=True)
        playwright.touch()
        spec = gui / "spec.ts"
        spec.write_bytes(b"// approved synthetic spec\n")
        self.args.browser_spec_sha256 = hashlib.sha256(spec.read_bytes()).hexdigest()
        self.args.binary = self.directory / "unused-engine"
        self.args.binary.touch()
        self.args.preflight_only = False
        browser_envs = []
        identities = []

        @contextlib.contextmanager
        def fake_process(command, **options):
            if command[0] != str(playwright):
                yield mock.Mock(pid=123, poll=lambda: None)
                return
            browser_envs.append(options["env"])

            def browser_exit(timeout):
                spool = Path(options["env"]["REFACT_LUNA_EVIDENCE_SPOOL"])
                spool.write_bytes(b"".join((json.dumps(event) + "\n").encode() for event in self.complete_events()))
                spec.write_bytes(b"// replaced during synthetic browser run\n")
                return 0

            yield mock.Mock(wait=browser_exit)

        stubs = dict(GUI=gui, BROWSER_SPEC=spec, owned_process=fake_process,
                     verified_copy=lambda binary, pin, target: target, ephemeral_port=lambda: 19019,
                     owns_listener=lambda pid, port: True,
                     assert_identity=lambda *args: identities.append(args) or "worker-fixture", preflight=lambda *args: None,
                     check_capability=lambda *args: None,
                     read_json=lambda *args: {}, read_local=lambda *args, **kwargs:
                     (200, b"refact-chat /dist/chat/index.umd.cjs"))
        with mock.patch.multiple(sys.modules[__name__], **stubs), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(run_live(self.args), 1)
        self.assertEqual(len(identities), 3)
        self.assertEqual(len(browser_envs), 1)
        self.assertNotIn(str(self.args.evidence_out), browser_envs[0].values())
        _, final = map(json.loads, self.args.evidence_out.read_bytes().splitlines())
        self.assertTrue(final["protocol_complete"])
        self.assertEqual(final["browser_exit"], "zero")
        self.assertEqual(final["failure_phases"], [Phase.SPEC_AFTER])
        self.assertEqual(final["launcher_verified"]["spec_before_browser_sha256"], self.args.browser_spec_sha256)
        self.assertIsNone(final["launcher_verified"]["spec_after_browser_sha256"])

    def test_live_cli_rejects_absent_or_malformed_pins_and_preflight_rejects_live_options(self):
        base = ["runner", "--binary", "unused", "--binary-sha256", self.args.binary_sha256]
        live = ["--allow-real-luna", "--test-home", str(self.args.test_home),
                "--gui-js-sha256", self.args.gui_js_sha256, "--gui-css-sha256", self.args.gui_css_sha256]
        for options in (live, live + ["--browser-spec-sha256", "not-a-pin"],
                        live + ["--browser-spec-sha256", self.args.browser_spec_sha256],
                        ["--preflight-only", "--browser-spec-sha256", self.args.browser_spec_sha256],
                        ["--preflight-only", "--evidence-out", str(self.args.evidence_out)]):
            with self.subTest(options=options), mock.patch.object(sys, "argv", base + options), \
                    mock.patch.object(sys, "stderr"), self.assertRaises(SystemExit) as caught:
                main()
            self.assertEqual(caught.exception.code, 2)
        self.assertFalse(self.args.evidence_out.exists())


if __name__ == "__main__":
    raise SystemExit(main())
