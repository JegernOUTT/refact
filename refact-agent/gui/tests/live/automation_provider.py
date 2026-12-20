"""Pipe-owned live harness for the Python `browser`, `feeds` and `desktop` suite.

One process owns everything a scenario needs and nothing else:

* a deterministic loopback OpenAI-compatible model that emits genuine Python programs and
  classifies every request (arm, final, wake, follow-up, auxiliary) by unique page tokens,
  never by the engine's message format;
* a loopback fixture site (/fixture/*) whose page events the test fires through /test/fire,
  so the watched page throws or fails without any model turn;
* an isolated refact-lsp (pinned binary and GUI bundle, private HOME/XDG/config/cache, dead-end
  proxy) opened on the actual Refact checkout or on a disposable workspace;
* with --desktop, a private Xvfb display with its own session and accessibility buses, visible
  only to the owned engine and to fixture dialogs started through /test/dialog;
* with --synthetic-voice, a local stdio-only voice CLI fixture and an empty CODEX_HOME.

It prints one JSON line when everything is ready and serves until stdin closes. Teardown stops
every process, moves the .refact/ directory its own engine created in the checkout into the
evidence directory, and exits non-zero if anything could not be confirmed. A checkout that
already has a .refact/ directory is never opened. No external network, real display, user
D-Bus, user browser profile or user engine is used.
"""
import argparse
import ast
import asyncio
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'engine' / 'tests'))
from owned_engine import Engine, MODEL, StubProvider, owns_listener, verified_copy, web, write_fixture

NONCE = re.compile(r'[0-9a-z]{8,32}')
LABEL = re.compile(r'[A-Z0-9]{1,24}')
PROMPT = re.compile(r'AUTOMATION ([a-z-]+) ([0-9a-z]{8,32})')
TOKEN = re.compile(r'AUTOMATION_E2E_([A-Z0-9]+)_([0-9a-z]{8,32})')
NOTE = re.compile(r'CHANNEL_NOTE_([0-9]+)_([0-9a-z]{8,32})')
GUI_HELLO = re.compile(r'^Hello from automation ([0-9a-z]{8,32}) \| ', re.M)
FAILURE = re.compile(r'Traceback|[A-Za-z]+Error\b|\berror\b|failed|denied|not available', re.I)
DEAD_PROXY = 'http://127.0.0.1:9'
REQUEST_BUDGET = 400
A11Y_CONF = '/usr/share/defaults/at-spi2/accessibility.conf'
REGISTRYD = ('/usr/libexec/at-spi2-registryd', '/usr/lib/at-spi2-core/at-spi2-registryd',
             '/usr/lib/at-spi2/at-spi2-registryd')

# Genuine programs for the engine's Python tool. __NONCE__, __FIXTURE__ and __ENGINE__ are
# replaced per request; page tokens (AUTOMATION_E2E_*) are produced only by the fixture page.
SCRIPTS = {
    'watch': """NONCE = "__NONCE__"
page = await browser.new_tab(name="Fixture " + NONCE)
watch = await feeds.subscribe(
    page.exception(),
    page.response("**/fixture/api/pay", status="5xx"),
    name="errors-" + NONCE,
    include=[page.image()],
    chat="thread",
    model="next",
    dedupe=5,
)
await page.goto("__FIXTURE__/fixture/checkout.html?boot=1&nonce=" + NONCE)
await page.field("Card holder").set("Ada " + NONCE)
await page.button("Pay", exact=True).click()
await page.text("Payment 503 for Ada " + NONCE).wait()
status = await page.test_id("status").text_content()
shot = await page.capture()
await shot.show()
print("feed:", watch.id, watch.name)
print("status:", status)
print("OK watch " + NONCE)""",
    'wake': """NONCE = "__NONCE__"
page = await browser.new_tab(name="Wake " + NONCE)
watch = await feeds.subscribe(
    page.exception(),
    name="wake-" + NONCE,
    include=[page.image()],
    chat="thread",
    model="wake",
    wake_at="first",
    max_events=1,
)
await page.goto("__FIXTURE__/fixture/checkout.html?nonce=" + NONCE)
await page.text("Idle").wait()
print("feed:", watch.id, watch.name)
print("OK wake " + NONCE)""",
    'channel': """NONCE = "__NONCE__"
channel = await feeds.channel("triage-" + NONCE)
notes = await feeds.subscribe(channel, name="triage-" + NONCE, chat="thread", model="off")
for step in [1, 2, 3]:
    note = "CHANNEL_NOTE_" + str(step) + "_" + NONCE
    await channel.emit({"step": step, "note": note}, summary=note)
first = await notes.next(timeout=20)
info = await notes.status()
print("first seq:", first["seq"])
print("emitted:", info["emitted"])
print("OK channel " + NONCE)""",
    'media': """NONCE = "__NONCE__"
page = await browser.new_tab(name="Media " + NONCE)
clips = await feeds.subscribe(
    page.exception(),
    name="media-" + NONCE,
    include=[page.image(), page.clip(before=2, after=1, fps=4)],
    chat="latest",
    model="off",
)
await page.goto("__FIXTURE__/fixture/checkout.html?nonce=" + NONCE)
await page.text("Idle").wait()
print("feed:", clips.id, clips.name)
print("OK media " + NONCE)""",
    'gui': """NONCE = "__NONCE__"
first = read("docs/rust-test-policy.md", 1, 1, numbered=False).strip()
message = "Hello from automation " + NONCE + " | " + first
gui = await browser.open("__ENGINE__/", name="Refact " + NONCE)
await gui.button("New Chat", exact=True).click()
await gui.test_id("chat-form-textarea").set(message)
await gui.button("Send message", exact=True).click()
await gui.text(message).first().wait(timeout=60)
await gui.css("[data-assistant-prose]").filter(has_text="GUI target reply " + NONCE).wait(timeout=60)
shot = await gui.capture()
await shot.show()
print("project line:", first)
print("OK gui " + NONCE)""",
    'workflow': """import asyncio
NONCE = "__NONCE__"
label = "Triage " + NONCE
controls = await desktop.progress(label, done=0, total=3, controls={"branch": "all"})
seen = [controls["branch"]]
controls = await desktop.progress(label, done=1, total=3)
seen.append(controls["branch"])
waited = 0
while controls["branch"] == "all" and waited < 360:
    await asyncio.sleep(0.25)
    waited = waited + 1
    controls = await desktop.progress(label, done=1, total=3)
for step in [2, 3]:
    controls = await desktop.progress(label, done=step, total=3)
    seen.append(controls["branch"])
print("branches:", " ".join(seen))
print("OK workflow " + NONCE)""",
    'forms': """NONCE = "__NONCE__"
URL = "__FIXTURE__/fixture/checkout.html?poll=0&nonce=" + NONCE
a = await browser.open(URL + "&tab=a", name="Orders A " + NONCE)
b = await browser.open(URL + "&tab=b", name="Orders B " + NONCE)
holder = a.field("Card holder")
pay = a.button("Pay", exact=True)
await holder.set("Ada " + NONCE)
skipped = await pay.click(when=a.test_id("status").equals("Ready"))
raced = await pay.click(until={
    "declined": a.response("**/fixture/api/pay", status="5xx"),
    "crashed": a.exception(),
}, timeout=20)
await a.text("Payment 503 for Ada " + NONCE).wait()
rows = await a.table("Orders").rows(key="Order")
review = a.table("Review")
updated = await review.upsert([{"Order": "A-100", "Owner": "Ada"}], key="Order")
created = await review.upsert([{"Order": "A-102", "Owner": "Grace"}], key="Order", insert=True)
assert updated.value.changed == ["A-100"] and created.value.inserted == ["A-102"]
print("review:", await a.eval("Array.from(document.querySelectorAll('#review input'), el => el.value).join('|')"))
opened = await a.button("Receipt", exact=True).click(until=a.popup(), timeout=15)
assert opened.value.opener_scoped and opened.value.opener_tab_id == a.tab_id
print("popup:", opened.effect, opened.value.tab_id != a.tab_id)
remember = await a.button("Remember", exact=True).click(
    until=a.test_id("remembered").equals("Ada " + NONCE), timeout=15,
)
assert remember.effect == "confirmed" and remember.evidence.tab_id == a.tab_id
shared = await browser.open(URL + "&tab=c", name="Orders C " + NONCE)
qa = await browser.session("qa-" + NONCE)
isolated = await qa.open(URL + "&tab=d", name="Orders D " + NONCE)
print("skipped:", skipped.case, skipped.effect)
print("raced:", raced.case, raced.effect, raced.value["status"])
print("rows:", ";".join([row["Order"] + "=" + row["State"] + "/" + row["Total"] for row in rows]))
print("tabs distinct:", a.tab_id != b.tab_id)
print("tab a holder:", await holder.value())
print("tab b holder:", repr(await b.field("Card holder").value()))
print("shared remembered:", await shared.test_id("remembered").text_content())
print("qa remembered:", repr(await isolated.test_id("remembered").text_content()))
await qa.close()
print("OK forms " + NONCE)""",
    'desktop': """NONCE = "__NONCE__"
dialog = await desktop.window(title="Refact automation " + NONCE).pin()
assert (await desktop.status()).enabled
frame = await dialog.capture()
assert frame.width > 0 and frame.height > 0
await frame.show()
pressed = await desktop.keyboard.down("shift")
released = await desktop.keyboard.up("shift")
assert pressed.effect == "confirmed" and released.effect == "confirmed"
field = dialog.field("Name")
expected = "desktop-ok-" + NONCE
written = await field.set(expected)
assert written.effect == "confirmed" and written.value == expected
assert len(written.steps) == 1 and written.steps[0].tool == "set_value"
assert await field.value() == expected
await dialog.button("Approve").click()
print("OK desktop " + NONCE)""",
}

DESCRIPTIONS = {
    'watch': 'Watch the fixture checkout',
    'wake': 'Wake on fixture exceptions',
    'channel': 'Publish triage notes',
    'media': 'Capture a fixture clip',
    'gui': 'Drive the Refact GUI',
    'workflow': 'Steerable triage loop',
    'forms': 'Exercise forms, races, tabs and tables',
    'desktop': 'Fill the desktop dialog',
}

FIXTURE_PAGE = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Automation checkout fixture</title>
<style>body{font:16px system-ui,sans-serif;margin:24px}#clock{font:24px monospace}</style>
</head>
<body>
<h1>Checkout fixture</h1>
<label>Card holder <input id="holder" name="holder" autocomplete="off"></label>
<button id="pay" type="button">Pay</button>
<p id="status" data-testid="status">Idle</p>
<button id="remember" type="button">Remember</button>
<p id="remembered" data-testid="remembered"></p>
<table aria-label="Orders">
<thead><tr><th>Order</th><th>State</th><th>Total</th></tr></thead>
<tbody>
<tr><td>A-100</td><td>Paid</td><td>12.50</td></tr>
<tr><td>A-101</td><td>Overdue</td><td>40.00</td></tr>
<tr><td>A-102</td><td>Failed</td><td>7.25</td></tr>
</tbody>
</table>
<table id="review" aria-label="Review">
<thead><tr><th>Order</th><th>Owner</th></tr></thead>
<tbody>
<tr><td>A-100</td><td><input aria-label="Owner" value="Lin"></td></tr>
<tr><td><input aria-label="New order"></td><td><input aria-label="New owner"></td></tr>
</tbody>
</table>
<button type="button" onclick="window.open('about:blank', '_blank')">Receipt</button>
<p id="clock" aria-hidden="true">0</p>
<script>
"use strict";
const params = new URLSearchParams(location.search);
const nonce = /^[0-9a-z]{8,32}$/.test(params.get("nonce") || "") ? params.get("nonce") : "invalid";
const status = document.getElementById("status");
const clock = document.getElementById("clock");
let ticks = 0;
// A moving element keeps frames flowing for stills and clips.
setInterval(() => { ticks += 1; clock.textContent = String(ticks); }, 100);
function ack(label, kind) {
  navigator.sendBeacon("/fixture/ack?nonce=" + nonce + "&label=" + encodeURIComponent(label) +
    "&kind=" + encodeURIComponent(kind));
}
// Observes (never handles) uncaught errors, so the harness knows a page event really happened.
window.addEventListener("error", (event) => {
  const match = /AUTOMATION_E2E_([A-Z0-9]+)_/.exec(String(event.message));
  if (match) ack(match[1], "exception");
});
async function pay(holder, label) {
  const response = await fetch("/fixture/api/pay", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ nonce, holder, label }),
  });
  return response.status;
}
// The holder cookie shows whether two tabs share one browser session.
const remembered = document.getElementById("remembered");
const saved = document.cookie.split("; ").find((entry) => entry.startsWith("holder="));
remembered.textContent = saved ? decodeURIComponent(saved.slice("holder=".length)) : "";
document.getElementById("remember").addEventListener("click", () => {
  const holder = document.getElementById("holder").value;
  document.cookie = "holder=" + encodeURIComponent(holder) + "; path=/; SameSite=Lax";
  remembered.textContent = holder;
  ack("REMEMBER", params.get("tab"));
});
document.getElementById("pay").addEventListener("click", async () => {
  const holder = document.getElementById("holder").value;
  const code = await pay(holder, "PAY");
  status.textContent = "Payment " + code + " for " + holder;
});
if (params.get("boot") === "1") {
  setTimeout(() => { throw new Error("AUTOMATION_E2E_BOOT_" + nonce); }, 0);
}
async function poll() {
  for (;;) {
    let command = {};
    try {
      const response = await fetch("/fixture/poll?nonce=" + nonce, { cache: "no-store" });
      command = await response.json();
    } catch (error) {
      await new Promise((done) => setTimeout(done, 250));
      continue;
    }
    if (command.action === "exception") {
      setTimeout(() => { throw new Error("AUTOMATION_E2E_" + command.label + "_" + nonce); }, 0);
    } else if (command.action === "http503") {
      ack(command.label, "http" + await pay("fixture", command.label));
    }
  }
}
if (params.get("poll") !== "0") poll();
</script>
</body>
</html>
"""


def text_of(content):
    """Visible text of an OpenAI message content (string, parts or nested records)."""
    if content is None:
        return ''
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(text_of(part) for part in content)
    if isinstance(content, dict):
        for key in ('text', 'content', 'm_content'):
            if key in content and not str(content.get('m_type', '')).startswith(('image/', 'video/')):
                return text_of(content[key])
        return ''
    return str(content)


def message_text(message):
    parts = [text_of(message.get('content'))]
    for call in message.get('tool_calls') or []:
        parts.append(str(call.get('function', {}).get('arguments', '')))
    return '\n'.join(parts)


def evidence(messages, nonce, start=0):
    """Page labels and channel notes of `nonce` visible to the model in non-assistant messages."""
    labels, notes = set(), set()
    for message in messages[start:]:
        if message.get('role') == 'assistant':
            continue
        text = message_text(message)
        labels.update(label for label, seen in TOKEN.findall(text) if seen == nonce)
        notes.update('NOTE' + step for step, seen in NOTE.findall(text) if seen == nonce)
    return sorted(labels), sorted(notes)


def ready_text(scenario, nonce):
    return f'Scenario {scenario} ready {nonce}.'


def is_turn_end(text, nonce):
    return any(marker in text for marker in (
        f' ready {nonce}.', f'Automation script failed {nonce}', f'Follow-up {nonce} saw:',
        f'Wake handled {nonce}:', f'Unprompted request {nonce}.', f'Unknown automation scenario'))


def assistant(content):
    return {'role': 'assistant', 'content': content}


def script(scenario, nonce, fixture, engine):
    return (SCRIPTS[scenario].replace('__NONCE__', nonce)
            .replace('__FIXTURE__', fixture or 'http://127.0.0.1:9')
            .replace('__ENGINE__', engine or 'http://127.0.0.1:9'))


def is_scenario_call(call, call_id, scenario, nonce):
    """This scenario's Python call, even if the engine renamed the tool call id."""
    if call.get('id') == call_id:
        return True
    arguments = call.get('function', {}).get('arguments')
    if isinstance(arguments, str):
        try:
            arguments = json.loads(arguments)
        except ValueError:
            return False
    return (isinstance(arguments, dict) and arguments.get('description') == DESCRIPTIONS[scenario]
            and f'NONCE = "{nonce}"' in str(arguments.get('code', '')))


def decide(payload, fixture=None, engine=None):
    """(record, assistant message) for one model request; pure, so --self-test covers it."""
    messages = payload.get('messages') or []
    tools = {entry.get('function', {}).get('name') for entry in payload.get('tools') or []}
    record = {'kind': 'aux', 'scenario': None, 'nonce': None, 'labels': [], 'notes': []}
    users = [(index, text_of(m.get('content'))) for index, m in enumerate(messages)
             if m.get('role') == 'user']
    if any('Summarize this chat in' in text for _, text in users):
        return record, assistant('Automation checks')
    for _, text in reversed(users):
        hello = GUI_HELLO.search(text)
        if hello:
            record.update(kind='gui-chat', nonce=hello.group(1), prompt=text[hello.start():][:400])
            return record, assistant(f'GUI target reply {hello.group(1)}')
    if 'python' not in tools:
        return record, assistant('Automation fixture idle.')
    prompt = next(((index, match) for index, text in reversed(users)
                   for match in [PROMPT.search(text)] if match), None)
    if prompt is None:
        return record, assistant('Automation fixture idle.')
    index, match = prompt
    scenario, nonce = match.groups()
    record.update(scenario=scenario, nonce=nonce)
    tail = messages[index + 1:]
    ended = any(m.get('role') == 'assistant' and not m.get('tool_calls')
                and is_turn_end(text_of(m.get('content')), nonce) for m in tail)
    if ended:
        # The prompted turn is over and no new human prompt arrived: whatever started this
        # request did so on its own. Count the page evidence that arrived after the last answer.
        last = max(i for i, m in enumerate(messages) if m.get('role') == 'assistant')
        labels, notes = evidence(messages, nonce, last + 1)
        record.update(kind='wake' if labels or notes else 'unprompted', labels=labels, notes=notes)
        if labels or notes:
            return record, assistant(f'Wake handled {nonce}: ' + ' '.join(labels + notes))
        return record, assistant(f'Unprompted request {nonce}.')
    if scenario == 'follow-up':
        # Everything visible counts as labels/notes; what arrived after the previous answer
        # (passive feed context for this request) is fresh. A script's own tool result, such as
        # its nested call log, is not feed delivery.
        labels, notes = evidence(messages, nonce)
        prior = max((i for i, m in enumerate(messages[:index]) if m.get('role') == 'assistant'),
                    default=-1)
        fresh_labels, fresh_notes = evidence(messages, nonce, prior + 1)
        record.update(kind='follow-up', labels=labels, notes=notes,
                      fresh_labels=fresh_labels, fresh_notes=fresh_notes)
        return record, assistant(f'Follow-up {nonce} saw: '
                                 + (' '.join(fresh_labels + fresh_notes) or 'nothing'))
    if scenario not in SCRIPTS:
        record['kind'] = 'unknown'
        return record, assistant(f'Unknown automation scenario {scenario} {nonce}.')
    call_id = f'automation-{scenario}-{nonce}'
    calls = [i for i, m in enumerate(tail) if m.get('role') == 'assistant'
             and any(is_scenario_call(call, call_id, scenario, nonce) for call in m.get('tool_calls') or [])]
    if not calls:
        record['kind'] = 'arm'
        arguments = json.dumps({'description': DESCRIPTIONS[scenario],
                                'code': script(scenario, nonce, fixture, engine)})
        return record, {'role': 'assistant', 'content': None, 'tool_calls': [{
            'id': call_id, 'type': 'function',
            'function': {'name': 'python', 'arguments': arguments}}]}
    result = '\n'.join(message_text(m) for m in tail[calls[0] + 1:] if m.get('role') != 'assistant')
    record['result'] = result[:4000] + result[4000:][-4000:]
    if f'OK {scenario} {nonce}' in result:
        record['kind'] = 'final'
        return record, assistant(ready_text(scenario, nonce))
    failure = FAILURE.search(result)
    if failure:
        excerpt = ' '.join(result[max(0, failure.start() - 300):failure.start() + 700].split())
        record.update(kind='failed', error=excerpt)
        return record, assistant(f'Automation script failed {nonce}: {excerpt}')
    # A detached run answers with a receipt first; its result starts another request later.
    record['kind'] = 'pending'
    return record, assistant(f'Automation run pending {nonce}.')


class AutomationProvider(StubProvider):
    """Loopback model plus fixture site; every reply comes from `decide`."""

    def __init__(self, root):
        super().__init__(root / 'release', root / 'count')
        self.engine_origin = None
        self.desktop = None
        self.log = []
        self.queues = {}
        self.acks = {}
        self.payments = {}
        self.dialogs = {}
        route = self.app.router
        route.add_get('/fixture/checkout.html', self.fixture_page)
        route.add_post('/fixture/api/pay', self.fixture_pay)
        route.add_get('/fixture/poll', self.fixture_poll)
        route.add_post('/fixture/ack', self.fixture_ack)
        route.add_get('/test/log', self.test_log)
        route.add_post('/test/fire', self.test_fire)
        route.add_get('/test/fixture', self.test_fixture)
        route.add_post('/test/dialog', self.test_dialog_open)
        route.add_get('/test/dialog', self.test_dialog_state)

    @property
    def origin(self):
        return f'http://127.0.0.1:{self.port}'

    async def completion(self, request):
        payload = await request.json()
        self.calls.append(payload)
        if len(self.calls) > REQUEST_BUDGET:
            raise web.HTTPBadRequest(text='automation fixture exceeded its request budget')
        record, message = decide(payload, self.origin, self.engine_origin)
        record.update(n=len(self.calls), at_ms=int(time.time() * 1000))
        self.log.append(record)
        finish = 'tool_calls' if message.get('tool_calls') else 'stop'
        return self.respond(payload, {
            'id': f'automation-{len(self.calls)}', 'object': 'chat.completion',
            'created': len(self.calls), 'model': payload['model'],
            'choices': [{'index': 0, 'finish_reason': finish, 'message': message}],
        })

    def queue(self, nonce):
        return self.queues.setdefault(nonce, asyncio.Queue())

    @staticmethod
    def nonce_of(value):
        if not isinstance(value, str) or not NONCE.fullmatch(value):
            raise web.HTTPBadRequest(text='invalid nonce')
        return value

    async def fixture_page(self, _request):
        return web.Response(text=FIXTURE_PAGE, content_type='text/html',
                            headers={'Cache-Control': 'no-store'})

    async def fixture_pay(self, request):
        body = await request.json()
        nonce = self.nonce_of(body.get('nonce'))
        self.payments.setdefault(nonce, []).append({
            'holder': str(body.get('holder', ''))[:200], 'label': str(body.get('label', ''))[:24],
            'at_ms': int(time.time() * 1000)})
        return web.json_response({'error': 'payment backend unavailable'}, status=503)

    async def fixture_poll(self, request):
        nonce = self.nonce_of(request.query.get('nonce'))
        try:
            command = await asyncio.wait_for(self.queue(nonce).get(), timeout=5)
        except asyncio.TimeoutError:
            command = {}
        return web.json_response(command, headers={'Cache-Control': 'no-store'})

    async def fixture_ack(self, request):
        nonce = self.nonce_of(request.query.get('nonce'))
        label = request.query.get('label', '')
        if not LABEL.fullmatch(label):
            raise web.HTTPBadRequest(text='invalid label')
        self.acks.setdefault(nonce, []).append({
            'label': label, 'kind': request.query.get('kind', '')[:16],
            'at_ms': int(time.time() * 1000)})
        return web.Response(status=204)

    async def test_log(self, request):
        nonce = request.query.get('nonce')
        return web.json_response([r for r in self.log if nonce is None or r.get('nonce') == nonce])

    async def test_fire(self, request):
        body = await request.json()
        nonce = self.nonce_of(body.get('nonce'))
        label, action = body.get('label', ''), body.get('action', 'exception')
        if not isinstance(label, str) or not LABEL.fullmatch(label) or action not in ('exception', 'http503'):
            raise web.HTTPBadRequest(text='fire needs label [A-Z0-9]{1,24} and action exception|http503')
        self.queue(nonce).put_nowait({'action': action, 'label': label})
        return web.json_response({'queued': label})

    async def test_fixture(self, request):
        nonce = self.nonce_of(request.query.get('nonce'))
        return web.json_response({'acks': self.acks.get(nonce, []),
                                  'payments': self.payments.get(nonce, []),
                                  'pending': self.queue(nonce).qsize()})

    async def test_dialog_open(self, request):
        if self.desktop is None:
            raise web.HTTPConflict(text='no private desktop in this harness (run with --desktop)')
        title = (await request.json()).get('title', '')
        if not isinstance(title, str) or not re.fullmatch(r'Refact automation [0-9a-z]{8,32}', title):
            raise web.HTTPBadRequest(text='invalid dialog title')
        if title in self.dialogs:
            raise web.HTTPConflict(text='dialog already open')
        process = await asyncio.create_subprocess_exec(
            'zenity', '--entry', '--title', title, '--text', 'Name',
            '--ok-label', 'Approve', '--cancel-label', 'Reject',
            env=self.desktop.child_env(), stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        state = {'process': process, 'stdout': '', 'stderr': '', 'returncode': None}
        self.dialogs[title] = state

        async def collect():
            out, err = await process.communicate()
            state.update(stdout=out.decode(errors='replace'), stderr=err.decode(errors='replace')[-2000:],
                         returncode=process.returncode)

        state['task'] = asyncio.ensure_future(collect())
        mapped = await self.desktop.wait_for_window(title, process)
        return web.json_response({'pid': process.pid, 'mapped': mapped})

    async def test_dialog_state(self, request):
        state = self.dialogs.get(request.query.get('title', ''))
        if state is None:
            raise web.HTTPNotFound(text='no such dialog')
        return web.json_response({key: state[key] for key in ('stdout', 'stderr', 'returncode')}
                                 | {'running': state['returncode'] is None})

    async def close_dialogs(self):
        for state in self.dialogs.values():
            process = state['process']
            if process.returncode is None:
                process.terminate()
            try:
                await asyncio.wait_for(state['task'], timeout=10)
            except asyncio.TimeoutError:
                process.kill()
                await state['task']


class PrivateDesktop:
    """A private X display with its own session and accessibility buses (never the user's)."""

    def __init__(self, root):
        self.root = root / 'desktop'
        self.processes = []
        self.env = {}
        self.log = None

    def start(self):
        missing = [tool for tool in ('Xvfb', 'xauth', 'dbus-daemon', 'zenity') if not shutil.which(tool)]
        registryd = next((path for path in REGISTRYD if Path(path).is_file()), None)
        if missing or registryd is None or not Path(A11Y_CONF).is_file():
            raise SystemExit('private desktop needs Xvfb, xauth, dbus-daemon, zenity and at-spi2-core; '
                             f'missing: {missing or []} registryd={registryd} a11y_conf={Path(A11Y_CONF).is_file()}')
        self.root.mkdir(mode=0o700)
        run = self.root / 'run'
        run.mkdir(mode=0o700)
        self.home = self.root / 'home'
        self.home.mkdir()
        self.log = (self.root / 'desktop.log').open('wb')
        base = {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'LANG': 'C.UTF-8',
                'HOME': str(self.home), 'XDG_RUNTIME_DIR': str(run)}
        auth = self.root / 'Xauthority'
        cookie = secrets.token_hex(16)
        for number in range(150, 260):
            if Path(f'/tmp/.X11-unix/X{number}').exists() or Path(f'/tmp/.X{number}-lock').exists():
                continue
            display = f':{number}'
            auth.write_bytes(b'')
            auth.chmod(0o600)
            subprocess.run(['xauth', '-f', str(auth), 'add', display, '.', cookie], check=True,
                           env=base, stdout=subprocess.DEVNULL, stderr=self.log)
            xvfb = subprocess.Popen(['Xvfb', display, '-screen', '0', '1280x800x24', '-nolisten', 'tcp',
                                     '-auth', str(auth)], env=base, stdout=self.log, stderr=self.log,
                                    start_new_session=True)
            if self.wait(lambda: Path(f'/tmp/.X11-unix/X{number}').exists(), xvfb, 15):
                self.processes.append(xvfb)
                break
            stop_process(xvfb)
        else:
            raise SystemExit('no free private X display between :150 and :259')
        env = {**base, 'DISPLAY': display, 'XAUTHORITY': str(auth)}
        session = self.bus(['dbus-daemon', '--session', '--nofork', '--nopidfile',
                            f'--address=unix:path={run}/bus', '--print-address=1'], env)
        a11y = self.bus(['dbus-daemon', f'--config-file={A11Y_CONF}', '--nofork', '--nopidfile',
                         f'--address=unix:path={run}/at-spi-bus', '--print-address=1'], env)
        env.update(DBUS_SESSION_BUS_ADDRESS=session, AT_SPI_BUS_ADDRESS=a11y)
        registry = subprocess.Popen([registryd], env=env, stdout=self.log, stderr=self.log,
                                    start_new_session=True)
        self.processes.append(registry)
        time.sleep(.5)
        if registry.poll() is not None:
            raise SystemExit('at-spi2-registryd exited; see desktop.log')
        self.env = {key: env[key] for key in ('DISPLAY', 'XAUTHORITY', 'DBUS_SESSION_BUS_ADDRESS',
                                              'AT_SPI_BUS_ADDRESS', 'XDG_RUNTIME_DIR')}
        self.env['XDG_SESSION_TYPE'] = 'x11'
        return dict(self.env)

    @staticmethod
    def wait(condition, process, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if condition():
                return True
            if process.poll() is not None:
                return False
            time.sleep(.05)
        return False

    def bus(self, command, env):
        process = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=self.log,
                                   start_new_session=True)
        self.processes.append(process)
        ready, _, _ = select.select([process.stdout], [], [], 10)
        address = process.stdout.readline().decode().strip() if ready else ''
        if not address.startswith('unix:'):
            raise SystemExit(f'private bus did not start: {command[1]}')
        return address

    def child_env(self):
        return {'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'LANG': 'C.UTF-8',
                'HOME': str(self.home), 'GSETTINGS_BACKEND': 'memory', 'GDK_BACKEND': 'x11',
                **self.env}

    async def wait_for_window(self, title, process):
        """True once the dialog is mapped and registered with the private accessibility bus."""
        xdotool = shutil.which('xdotool')
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline and process.returncode is None:
            if xdotool is None:
                await asyncio.sleep(2)
                return True
            probe = await asyncio.create_subprocess_exec(
                xdotool, 'search', '--onlyvisible', '--name', '^' + title + '$',
                env=self.child_env(), stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
            if await probe.wait() == 0:
                await asyncio.sleep(.5)
                return True
            await asyncio.sleep(.2)
        return False

    def stop(self):
        errors = []
        for process in reversed(self.processes):
            try:
                stop_process(process)
            except Exception as error:  # noqa: BLE001 - every process must still be attempted
                errors.append(repr(error))
        if self.log:
            self.log.close()
        if errors:
            raise AssertionError('private desktop cleanup: ' + '; '.join(errors))


def stop_process(process, seconds=10):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
    assert process.poll() is not None, 'process cleanup unconfirmed'


class IsolatedEngine(Engine):
    """`Engine` whose temporary files, log and extra environment stay inside the harness root."""

    def __init__(self, binary, workspace, cache, config, root, extra_env):
        super().__init__(binary, workspace, cache, config)
        self.root = root
        self.extra_env = dict(extra_env)

    def start(self):
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', self.port))
        for name in ('tmp', 'data', 'state'):
            (self.root / name).mkdir(exist_ok=True)
        runtime = self.root / 'runtime'
        runtime.mkdir(mode=0o700, exist_ok=True)
        env = {key: os.environ[key] for key in ('PATH', 'LANG', 'LC_ALL') if key in os.environ}
        env.update({
            'TMPDIR': str(self.root / 'tmp'), 'HOME': str(self.config),
            'XDG_CONFIG_HOME': str(self.config), 'XDG_CACHE_HOME': str(self.cache),
            'XDG_DATA_HOME': str(self.root / 'data'), 'XDG_STATE_HOME': str(self.root / 'state'),
            'XDG_RUNTIME_DIR': str(runtime), 'REFACT_CACHE_DIR': str(self.cache),
            'REFACT_CONFIG_DIR': str(self.config),
            # Never refresh the shared checkout's index or ask git for credentials.
            'GIT_OPTIONAL_LOCKS': '0', 'GIT_CONFIG_NOSYSTEM': '1', 'GIT_TERMINAL_PROMPT': '0',
            'DO_NOT_TRACK': '1', 'CUA_DRIVER_RS_TELEMETRY_ENABLED': 'false',
            'HTTP_PROXY': DEAD_PROXY, 'HTTPS_PROXY': DEAD_PROXY, 'ALL_PROXY': DEAD_PROXY,
            'http_proxy': DEAD_PROXY, 'https_proxy': DEAD_PROXY, 'all_proxy': DEAD_PROXY,
            'NO_PROXY': '127.0.0.1,localhost', 'no_proxy': '127.0.0.1,localhost',
        })
        env.update(self.extra_env)
        self.log_path = self.root / 'engine.log'
        self.log = self.log_path.open('wb')
        args = ['--http-port', str(self.port), '--workspace-folder', str(self.workspace),
                '--no-scheduler', '--logs-stderr']
        # Own process group: teardown can find Chrome, Python or desktop workers it left behind.
        self.process = subprocess.Popen([str(self.binary), *args], cwd=self.workspace, env=env,
                                        stdout=self.log, stderr=self.log, start_new_session=True)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError('owned engine exited before readiness; see engine.log in the evidence')
            try:
                with socket.create_connection(('127.0.0.1', self.port), timeout=.25):
                    assert owns_listener(self.process.pid, self.port), \
                        'port occupied by a different process; refusing adoption'
                    return
            except OSError:
                time.sleep(.1)
        raise AssertionError('owned engine readiness timeout')

    def group(self):
        """Live processes in the engine's own process group (Linux /proc)."""
        members = []
        for entry in Path('/proc').iterdir():
            if not entry.name.isdigit():
                continue
            try:
                stat = (entry / 'stat').read_text()
            except OSError:
                continue
            fields = stat[stat.rfind(')') + 2:].split()
            if len(fields) > 2 and fields[0] != 'Z' and int(fields[2]) == self.process.pid:
                members.append(int(entry.name))
        return members

    def stop(self):
        members = self.group() if self.process is not None and self.process.poll() is None else []
        try:
            super().stop()
        finally:
            leftovers = [pid for pid in self.group() if pid in members] if members else []
            for sig in (signal.SIGTERM, signal.SIGKILL):
                for pid in leftovers:
                    try:
                        os.kill(pid, sig)
                    except ProcessLookupError:
                        pass
                time.sleep(1)
                leftovers = [pid for pid in self.group() if pid in leftovers]
                if not leftovers:
                    break
        if members and any(pid in members for pid in self.group()):
            raise AssertionError('engine helper processes survived teardown')
        stray = [pid for pid in members if pid != self.process.pid]
        if stray and self.stop_evidence.get('killed') is False:
            # Reported, not fatal: they were reaped above, but a graceful exit should not need it.
            print(f'automation harness: reaped engine helpers {stray} after shutdown', file=sys.stderr)


class CheckoutGuard:
    """Opening the real checkout must leave its Refact state exactly as found."""

    def __init__(self, checkout):
        self.state = checkout / '.refact'
        self.owned = None
        # The engine writes chats, Python workspaces and traces under .refact/ and prunes old
        # traces there, so a checkout that already has one is never opened.
        if self.state.exists() or self.state.is_symlink():
            raise SystemExit(f'refusing to open {checkout}: it already has .refact/ state; '
                             'use --workspace temp or a checkout without .refact/')

    def create(self):
        self.state.mkdir(mode=0o700)
        self.owned = self.state.stat()

    def finish(self, evidence):
        """Moves the .refact/ created by this run into the evidence; returns what was moved."""
        if not (self.state.exists() or self.state.is_symlink()):
            return None
        if (self.owned is None or self.state.is_symlink() or not self.state.is_dir()
                or not os.path.samestat(self.owned, self.state.stat())):
            raise AssertionError(f'{self.state} is not a directory created by the owned engine')
        target = evidence / 'checkout-state' / '.refact'
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.exists():
            raise AssertionError(f'evidence already holds {target}; refusing to merge')
        shutil.move(str(self.state), str(target))
        assert not self.state.exists(), 'checkout .refact/ still present after relocation'
        return str(target)


def checkout_root(explicit):
    if explicit:
        return explicit.resolve(strict=True)
    if os.environ.get('REFACT_AUTOMATION_CHECKOUT'):
        return Path(os.environ['REFACT_AUTOMATION_CHECKOUT']).resolve(strict=True)
    top = subprocess.run(['git', 'rev-parse', '--show-toplevel'], cwd=Path(__file__).resolve().parent,
                         check=True, capture_output=True, text=True,
                         env={'PATH': os.environ.get('PATH', '/usr/bin:/bin'), 'GIT_OPTIONAL_LOCKS': '0'})
    return Path(top.stdout.strip()).resolve(strict=True)


def browser_settings(chrome, sandbox):
    """Isolated browser.yaml: headless, explicit executable, loopback-only network."""
    launch = {'headless': True, 'chromium_sandbox': sandbox, 'proxy_server': DEAD_PROXY,
              'proxy_bypass': '127.0.0.1;localhost'}
    if chrome:
        launch['chrome_path'] = chrome
    lines = ['launch:']
    for key, value in launch.items():
        lines.append(f'  {key}: {json.dumps(value)}')
    return '\n'.join(lines) + '\n'


def write_config(config, workspace, chrome, sandbox, indexing):
    refact = config / '.config' / 'refact'
    models = '\n'.join(f'{kind}:\n  model: {MODEL}' for kind in (
        'chat', 'chat_light', 'chat_thinking', 'chat_buddy', 'chat_memory', 'task_planner_agent_model'))
    with (workspace / '.refact' / 'model_defaults.yaml').open('x') as defaults:
        defaults.write(models + '\n')
    (refact / 'browser.yaml').write_text(browser_settings(chrome, sandbox))
    if not indexing:
        # Opening the real checkout must not index it into the disposable cache.
        (refact / 'indexing.yaml').write_text('blocklist:\n  - "*"\n')


def voice_environment(root):
    """Expose only our stdio fixture as codex. Neither an installed CLI nor a user home is used."""
    node = shutil.which('node')
    if not node:
        raise SystemExit('the synthetic voice test needs Node.js')
    home = root / 'voice-home'
    tools = root / 'voice-bin'
    home.mkdir(mode=0o700)
    tools.mkdir(mode=0o700)
    (tools / 'node').symlink_to(Path(node).resolve(strict=True))
    peer = tools / 'codex'
    shutil.copyfile(Path(__file__).with_name('automationVoice.cjs'), peer)
    peer.chmod(0o700)
    path = os.pathsep.join([str(tools), os.defpath])
    if shutil.which('codex', path=path) != str(peer) or shutil.which('codex', path=os.defpath):
        raise SystemExit('cannot isolate the synthetic voice peer')
    return {'PATH': path, 'CODEX_HOME': str(home)}


def served_bundle(origin):
    local = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with local.open(origin + '/dist/chat/index.umd.cjs', timeout=30) as response:
        return hashlib.sha256(response.read()).hexdigest()


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n', 1)[0])
    parser.add_argument('--evidence', type=Path, help='directory for logs and relocated checkout state')
    parser.add_argument('--workspace', choices=('checkout', 'temp'), default='checkout')
    parser.add_argument('--checkout', type=Path,
                        help='checkout to open (default: $REFACT_AUTOMATION_CHECKOUT or this repository)')
    parser.add_argument('--chrome', help='Chrome or Chromium executable for the engine-owned browser')
    parser.add_argument('--desktop', action='store_true', help='start a private Xvfb desktop for the engine')
    parser.add_argument('--synthetic-voice', action='store_true', help='use the disposable voice CLI fixture')
    parser.add_argument('--self-test', action='store_true', help='check the harness logic; starts nothing')
    args = parser.parse_args(argv)
    if not args.self_test and args.evidence is None:
        parser.error('--evidence is required')
    return args


async def main(args):
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    sandbox = os.environ.get('REFACT_TEST_CHROME_SANDBOX', '1') != '0'
    indexing = os.environ.get('REFACT_AUTOMATION_INDEXING') == '1'
    with tempfile.TemporaryDirectory(prefix='live-automation-') as temporary:
        root = Path(temporary)
        binary = verified_copy(Path(os.environ['REFACT_TEST_BINARY']), os.environ['REFACT_TEST_BINARY_SHA256'],
                               root / 'refact-lsp')
        guard = None
        if args.workspace == 'checkout':
            workspace = checkout_root(args.checkout)
            guard = CheckoutGuard(workspace)
        provider = AutomationProvider(root)
        desktop = PrivateDesktop(root) if args.desktop else None
        engine = None
        failures = []
        try:
            await provider.start()
            config, cache, scratch = root / 'config', root / 'cache', root / 'workspace'
            write_fixture(scratch, config, cache, provider.port, extra_models=(),
                          max_output_tokens=4096, model_context=131072)
            if guard is None:
                workspace = scratch
                subprocess.run(['git', 'init', '--template=', '--quiet'], cwd=workspace,
                               env={'HOME': str(config), 'GIT_CONFIG_NOSYSTEM': '1',
                                    'PATH': os.environ.get('PATH', '/usr/bin:/bin')}, check=True)
            else:
                guard.create()
            write_config(config, workspace, args.chrome, sandbox, indexing)
            extra_env = desktop.start() if desktop else {}
            if args.synthetic_voice:
                extra_env.update(voice_environment(root))
            provider.desktop = desktop
            engine = IsolatedEngine(binary, workspace, cache, config, root, extra_env)
            provider.engine_origin = f'http://127.0.0.1:{engine.port}'
            engine.start()
            bundle = served_bundle(provider.engine_origin)
            assert bundle == os.environ['REFACT_TEST_GUI_SHA256'], 'served GUI did not match pinned build'
            print(json.dumps({
                'origin': provider.engine_origin, 'mount': '/', 'provider': provider.origin,
                'fixture': provider.origin + '/fixture/checkout.html', 'pid': engine.process.pid,
                'bundle': bundle, 'workspace': str(workspace), 'checkout': guard is not None,
                'desktop': desktop.env['DISPLAY'] if desktop else None, 'evidence': str(evidence),
            }), flush=True)
            await asyncio.to_thread(sys.stdin.buffer.read)
        finally:
            steps = []
            if engine is not None and engine.process is not None:
                steps.append(('engine', engine.stop))
            steps.append(('dialogs', None))
            if desktop is not None:
                steps.append(('desktop', desktop.stop))
            for name, step in steps:
                try:
                    if name == 'dialogs':
                        await provider.close_dialogs()
                    else:
                        step()
                except BaseException as error:  # noqa: BLE001 - finish teardown, then report
                    failures.append(f'{name}: {error!r}')
            for source in (root / 'engine.log', root / 'desktop' / 'desktop.log'):
                if source.exists():
                    shutil.copyfile(source, evidence / source.name)
            (evidence / 'model-log.json').write_text(json.dumps(provider.log, indent=1))
            try:
                await provider.stop()
            except BaseException as error:  # noqa: BLE001
                failures.append(f'provider: {error!r}')
            if guard is not None:
                try:
                    moved = guard.finish(evidence)
                    if moved:
                        print(f'automation harness: moved engine-created checkout state to {moved}',
                              file=sys.stderr)
                except BaseException as error:  # noqa: BLE001
                    failures.append(f'checkout: {error!r}')
            if failures:
                print('automation harness teardown failed: ' + '; '.join(failures), file=sys.stderr)
                raise SystemExit(1)


def self_test():
    """Behavioral checks of the pure harness logic; no engine, browser, display or socket."""
    nonce = 'a1b2c3d4e5'
    tools = [{'type': 'function', 'function': {'name': 'python'}}]

    def ask(messages, with_tools=True):
        return decide({'messages': messages, 'tools': tools if with_tools else []},
                      'http://127.0.0.1:1', 'http://127.0.0.1:2')

    def user(text):
        return {'role': 'user', 'content': text}

    def tool(call, text):
        return {'role': 'tool', 'tool_call_id': call, 'content': text}

    record, _ = ask([user(f'AUTOMATION watch {nonce}')], with_tools=False)
    assert record['kind'] == 'aux', record
    record, armed = ask([user(f'AUTOMATION watch {nonce}')])
    assert record['kind'] == 'arm', record
    call = armed['tool_calls'][0]
    code = json.loads(call['function']['arguments'])['code']
    assert call['id'] == f'automation-watch-{nonce}' and f'NONCE = "{nonce}"' in code
    assert 'http://127.0.0.1:1/fixture/checkout.html' in code and '__' not in code
    assert not TOKEN.search(code), 'scripts must never contain page tokens'
    history = [user(f'AUTOMATION watch {nonce}'), armed]
    record, reply = ask(history + [tool(call['id'], f'status: Payment 503 for Ada {nonce}\nOK watch {nonce}')])
    assert record['kind'] == 'final' and reply['content'] == ready_text('watch', nonce), record
    record, reply = ask(history + [tool(call['id'], 'Traceback: AttributeError: no feeds')])
    assert record['kind'] == 'failed' and 'AttributeError' in reply['content'], record
    renamed = dict(armed, tool_calls=[dict(call, id='call_engine_7')])
    record, _ = ask([user(f'AUTOMATION watch {nonce}'), renamed, tool('call_engine_7', f'OK watch {nonce}')])
    assert record['kind'] == 'final', 'a renamed tool call id must not re-arm the scenario'
    record, _ = ask(history + [tool(call['id'], 'Python run continues in background, job 7')])
    assert record['kind'] == 'pending', record
    pending = history + [tool(call['id'], 'job 7'), assistant(f'Automation run pending {nonce}.')]
    record, _ = ask(pending + [user(f'<event>run finished: OK watch {nonce}</event>')])
    assert record['kind'] == 'final', record
    done = history + [tool(call['id'], f'OK watch {nonce} AUTOMATION_E2E_BOOT_{nonce}'),
                      assistant(ready_text('watch', nonce))]
    record, _ = ask(done + [user(f'<event subkind="feed">Uncaught Error: AUTOMATION_E2E_WAKE_{nonce}</event>')])
    assert record['kind'] == 'wake' and record['labels'] == ['WAKE'], record
    record, _ = ask(done + [user('<event>unrelated</event>')])
    assert record['kind'] == 'unprompted', record
    other = 'ffffeeee00'
    record, _ = ask(done + [user(f'AUTOMATION_E2E_WAKE_{other}')])
    assert record['kind'] == 'unprompted', 'another scenario token must not count as this wake'
    follow = done + [user(f'feed delta AUTOMATION_E2E_PASSIVE_{nonce}'), user(f'AUTOMATION follow-up {nonce}')]
    record, reply = ask(follow)
    assert record['kind'] == 'follow-up' and record['labels'] == ['BOOT', 'PASSIVE'], record
    assert record['fresh_labels'] == ['PASSIVE'], 'evidence from the arming run is not fresh'
    assert reply['content'] == f'Follow-up {nonce} saw: PASSIVE', reply
    answered = follow + [reply, user(f'<event>AUTOMATION_E2E_RESUMED_{nonce}</event>')]
    record, _ = ask(answered)
    assert record['kind'] == 'wake' and record['labels'] == ['RESUMED'], record
    record, reply = ask([user(f'AUTOMATION follow-up {nonce}'),
                         assistant(None) | {'tool_calls': [{'id': 'x', 'function': {
                             'arguments': f'CHANNEL_NOTE_1_{nonce}'}}]}])
    assert record['kind'] == 'follow-up' and record['notes'] == [], 'assistant text is not model input'
    record, _ = ask([user(f'AUTOMATION follow-up {nonce}'), tool('x', f'CHANNEL_NOTE_2_{nonce}')])
    assert record['notes'] == ['NOTE2'], record
    # A channel script's own nested-call log is visible but not fresh feed context.
    channel_turn = [user(f'AUTOMATION channel {nonce}'), assistant(None) | {'tool_calls': [{'id': 'c'}]},
                    tool('c', f'- feeds_emit: ok CHANNEL_NOTE_1_{nonce}\nOK channel {nonce}'),
                    assistant(ready_text('channel', nonce)), user(f'AUTOMATION follow-up {nonce}')]
    record, reply = ask(channel_turn)
    assert record['notes'] == ['NOTE1'] and record['fresh_notes'] == [], record
    assert reply['content'] == f'Follow-up {nonce} saw: nothing', reply
    record, reply = ask([user(f'Hello from automation {nonce} | # Refact Monorepo')])
    assert record['kind'] == 'gui-chat' and reply['content'] == f'GUI target reply {nonce}', record
    for prompt in [f'AUTOMATION watch {nonce}', f'Hello from automation {nonce} | # Refact']:
        record, reply = ask([user(f'Chat conversation:\nuser: {prompt}\nSummarize this chat in 2-5 words.')])
        assert record['kind'] == 'aux' and not reply.get('tool_calls'), record
    record, _ = ask([user(f'Hello from automation {nonce} | # Refact'), user('<event>update</event>')])
    assert record['kind'] == 'gui-chat', record
    record, _ = ask([user(f'AUTOMATION nonsense {nonce}')])
    assert record['kind'] == 'unknown', record
    for scenario in SCRIPTS:
        body = script(scenario, nonce, 'http://f', 'http://e')
        tree = ast.parse(body.replace('await ', ''), scenario)
        # Keep to the Monty subset the engine's Python tool runs.
        banned = (ast.GeneratorExp, ast.Lambda, ast.JoinedStr, ast.Yield, ast.With, ast.AsyncWith,
                  ast.AsyncFor, ast.Delete, ast.ClassDef, ast.Global)
        assert not [n for n in ast.walk(tree) if isinstance(n, banned)], scenario
        assert f'"OK {scenario} " + NONCE' in body and scenario in DESCRIPTIONS
    assert 'wake_at' not in SCRIPTS['watch'] and 'wake_at' not in SCRIPTS['media']
    assert 'model="wake"' in SCRIPTS['wake'] and 'wake_at="first"' in SCRIPTS['wake']
    settings = browser_settings('/opt/chrome', False)
    assert 'headless: true' in settings and 'chrome_path: "/opt/chrome"' in settings
    assert 'chromium_sandbox: false' in settings and f'proxy_server: "{DEAD_PROXY}"' in settings
    assert 'extra_args' not in settings and 'proxy_bypass' in settings
    assert 'chrome_path' not in browser_settings(None, True)
    for needle in ('Card holder', 'data-testid="status"', '/fixture/poll', 'AUTOMATION_E2E_BOOT_',
                   'sendBeacon', '/fixture/api/pay', 'aria-label="Orders"', 'data-testid="remembered"',
                   '<th>Order</th>', 'params.get("poll") !== "0"'):
        assert needle in FIXTURE_PAGE, needle
    with tempfile.TemporaryDirectory() as directory:
        checkout, evidence = Path(directory) / 'checkout', Path(directory) / 'evidence'
        checkout.mkdir()
        (checkout / '.refact-fmt-err').write_text('unrelated')
        guard = CheckoutGuard(checkout)
        assert guard.finish(evidence) is None
        guard.create()
        (checkout / '.refact' / 'trajectories').mkdir()
        (checkout / '.refact' / 'trajectories' / 'chat.json').write_text('{}')
        moved = guard.finish(evidence)
        assert moved and (Path(moved) / 'trajectories' / 'chat.json').is_file()
        assert not (checkout / '.refact').exists() and (checkout / '.refact-fmt-err').is_file()
        (checkout / '.refact').mkdir()
        try:
            CheckoutGuard(checkout)
        except SystemExit as refused:
            assert 'refusing' in str(refused)
        else:
            raise AssertionError('a checkout with prior .refact/ must be refused')
        assert (checkout / '.refact').is_dir(), 'refusal must not touch prior state'
    # Teardown reaps helpers (Chrome, kernels, desktop workers) left in the engine's group.
    child = subprocess.Popen(['sh', '-c', 'sleep 30 & exec sleep 30'], start_new_session=True)
    engine = IsolatedEngine.__new__(IsolatedEngine)
    engine.process, engine.log = child, open(os.devnull, 'wb')
    deadline = time.monotonic() + 5
    while len(engine.group()) < 2 and time.monotonic() < deadline:
        time.sleep(.05)
    assert child.pid in engine.group() and len(engine.group()) == 2, engine.group()
    engine.stop()
    assert engine.group() == [], 'stop must reap helpers left in the engine group'
    print('automation_provider self-test: ok')


if __name__ == '__main__':
    arguments = parse_args()
    if arguments.self_test:
        self_test()
    else:
        asyncio.run(main(arguments))
