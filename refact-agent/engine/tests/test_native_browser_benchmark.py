"""Required owned native-browser benchmark; entry point: owned_browser_benchmark.py."""
import hashlib
import json
import math
from pathlib import Path
import statistics
import sys
import subprocess
import threading
import time
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from event_bus_test_client import open_chat_sync, worker_bus_sync
from test_native_browser_smoke import text_report

HTML = b'''<!doctype html><title>Local pinned benchmark</title>
<button id="click" onclick="window.clicks++">Count</button>
<form onsubmit="event.preventDefault();window.submits++;window.saved=document.querySelector('#text').value">
<input id="text"><button id="save">Save</button></form>
<script>window.clicks=0;window.submits=0;window.saved='';</script>'''


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class Client:
    def __init__(self, engine):
        from owned_engine import owns_listener
        assert engine.process.poll() is None and owns_listener(engine.process.pid, engine.port)
        self.engine = f'http://127.0.0.1:{engine.port}'
        self.workspace = engine.workspace
        self.chat = 'isolated-perf-' + uuid.uuid4().hex
        self.generation = None
        self.project_runtime = None
        self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        self.profiles = []
        open_chat_sync(self.engine, self.chat, opener=self.http)

    def call(self, steps, **options):
        assert 0 < len(steps) <= 64
        call = 'call_' + uuid.uuid4().hex
        request = dict(page_context='none', network='none', attach_screenshot=False,
                       steps=steps, **options)
        payload = dict(messages=[dict(role='assistant', content='', tool_calls=[dict(
            id=call, type='function', function=dict(name='chrome', arguments=json.dumps(dict(request=request))))])],
            n_ctx=262144, maxgen=4096, subchat_tool_parameters={}, postprocess_parameters={},
            model_name='', chat_id=self.chat)
        req = urllib.request.Request(self.engine + '/v1/tools-execute',
                                     data=json.dumps(payload).encode(), headers={'Content-Type': 'application/json'})
        start = time.perf_counter_ns()
        with self.http.open(req, timeout=120) as response:
            envelope = json.loads(response.read(24 * 1024 * 1024))
        resolved = []
        for message in envelope['messages']:
            job = message.get('tool_job')
            if not job:
                resolved.append(message)
                continue
            assert message.get('tool_call_id', job.get('tool_call_id')) == call, message
            with worker_bus_sync(self.engine, opener=self.http, timeout=120) as feed:
                feed.subscribe(("jobs.status", self.chat, job['job_id']))
                while True:
                    state = feed.record()['payload']
                    if state['status'] in {'succeeded', 'failed', 'cancelled', 'unknown'}:
                        break
            assert state['status'] == 'succeeded', state
            path = f"/v1/chats/{self.chat}/tool-jobs/{job['job_id']}/result"
            deadline = time.monotonic() + 20
            while (remaining := deadline - time.monotonic()) > 0:
                with self.http.open(self.engine + path, timeout=remaining) as response:
                    result = json.loads(response.read(24 * 1024 * 1024))
                    if response.status != 202:
                        break
                time.sleep(min(0.1, max(0, deadline - time.monotonic())))
            else:
                raise TimeoutError(f"Job result stayed pending: {path}")
            resolved.extend(result['result']['messages'])
        elapsed = (time.perf_counter_ns() - start) / 1e9
        messages = [m for m in resolved if m.get('tool_call_id') == call and m['role'] == 'tool']
        assert all(not m.get('tool_failed') for m in messages), messages
        assert len(messages) == 1
        report, _ = text_report({'messages': messages}, call, workspace=self.workspace, chat_id=self.chat)
        assert report.get('ok') is True, report
        completion = report['completion']
        assert not any(completion.get(k) for k in ['failed', 'unknown', 'skipped', 'incomplete']), completion
        assert completion['steps_requested'] == completion['steps_reported'] == len(steps)
        assert len(report['steps']) == len(steps) and all(s['ok'] for s in report['steps'])
        generation = report['session_generation']
        if self.generation is None:
            self.generation = generation
        assert generation == self.generation, 'generation changed during baseline'
        project = messages[0].get('browser_project')
        if project is not None:
            assert project.get('runtime_id') == generation, f'project browser evidence {project} is not runtime {generation}'
            self.project_runtime = generation
        profile = report.get('browser_profile', envelope.get('browser_profile'))
        assert isinstance(profile, dict) and profile, 'browser_profile evidence required for every completed call'
        self.profiles.append(profile)
        return report, elapsed


    def stop_browser(self):
        """Stops the browser this chat drove through the lifecycle that owns it.

        A chat-owned runtime is stopped by the chat-keyed endpoint, which must confirm it. A
        project chat's default session runs in the project browser instead: its owner is
        `project-browser:<project id>`, never a chat id, and the project's chats share it, so the
        chat-keyed endpoints cannot see or stop it by design. It closes when the owned worker
        shuts down, which `stop_project_worker` proves and the entry point's Chrome descendant
        observer confirms.
        """
        if self.project_runtime is not None:
            return dict(owner='project', runtime_id=self.project_runtime, stopped_by='worker_shutdown')
        request = urllib.request.Request(self.engine + '/v1/browser/stop',
            data=json.dumps({'chat_id': self.chat}).encode(),
            headers={'Content-Type': 'application/json'})
        with self.http.open(request, timeout=30) as response:
            assert response.status == 200
        return dict(owner='chat', runtime_id=self.generation, stopped_by='/v1/browser/stop')


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def close_owned_tabs(client, owned, attempt):
    for tab in sorted(owned):
        def close(tab=tab):
            client.call([action('close_tab', tab=dict(type='id', id=tab))])
            owned.remove(tab)
        attempt(close)


def finish_cleanup(primary_error, errors):
    if primary_error is not None:
        for error in errors:
            primary_error.add_note(f'Cleanup failed: {error!r}')
    elif errors:
        raise BaseExceptionGroup('Benchmark cleanup failed', errors)


def worker_serving(engine):
    """The owned worker still serves: it owns its listener and its event bus reports it ready."""
    from owned_engine import owns_listener
    require(owns_listener(engine.process.pid, engine.port), 'owned worker no longer owns its listener')
    with worker_bus_sync(f'http://127.0.0.1:{engine.port}', timeout=10) as bus:
        bus.subscribe(('worker.health', None))
        health = bus.snapshot('worker.health')
    require(health.get('state') == 'ready' and health.get('instance_id') == bus.identity.get('instance_id'),
            f'owned worker is not ready: {health}')
    return health['state']


def stop_project_worker(engine, cleanup, serving=worker_serving):
    """Stops the owned worker that holds the project browser and proves the shutdown that closes it.

    The project browser has no chat-keyed stop; its worker's shutdown closes it. That only counts
    if the worker still served immediately before SIGTERM and then exited by itself with status 0:
    a worker that had already died or had to be killed never ran that shutdown.
    """
    evidence = cleanup['worker_shutdown'] = {}
    try:
        require(engine.process is not None and engine.process.poll() is None,
                'owned worker exited before the shutdown that must close the project browser')
        evidence['serving'] = serving(engine)
    finally:
        engine.stop()
        evidence.update(engine.stop_evidence)
    require(evidence['running'] and not evidence['killed'] and evidence['returncode'] == 0,
            f'owned worker did not shut down gracefully: {evidence}')


def action(name, **kw):
    return dict(action=name, **kw)


def locator(selector):
    return dict(by='css', value=selector)


def oracle(expression):
    return action('eval', expression="(()=>{if(!(" + expression + "))throw Error('benchmark exact effect');return true})()")


def summary(values):
    ordered = sorted(values)
    return dict(samples=values, median=statistics.median(values), p95=ordered[math.ceil(.95 * len(values)) - 1])


def run(engine, args):
    assert args.samples >= 3 and 2 <= args.actions <= 30 and args.actions % 2 == 0

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Length', str(len(HTML)))
            self.end_headers()
            self.wfile.write(HTML)

        def log_message(self, *_args):
            pass

    server = thread = c = None
    owned = set()
    output = {}
    try:
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever)
        c = Client(engine)
        rows = {name: [] for name in ['click', 'form', 'tab_churn', 'empty_report']}
        profiles = []
        output = dict(timer_scope=('single calls: HTTP send through job completion and response envelope parsing, '
                                   'excluding saved-file reads and report decoding; tab churn: entire batch including '
                                   'report validation; setup excluded, final exact-effect oracle included'),
                      warmup_samples=1, browser_version=subprocess.check_output(['/usr/bin/google-chrome', '--version'], text=True).strip(),
                      fixture_sha256=hashlib.sha256(HTML).hexdigest(), binary_sha256=sha(args.binary),
                      build_profile='explicit prebuilt binary; compiled-source provenance unverified', source_head=subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip(),
                      source_hashes_scope='observed at run time, not compiled-source proof; see external build/prebuild pins',
                       source_hashes={}, requested_actions_per_sample=args.actions,
                      config=dict(headless=True, chromium_sandbox=True, gpu='disabled', viewport='1280x720', transport_requested=args.transport, transport_observed='unverified'))
        source_paths = ['crates/refact-browser/src', 'vendor/headless_chrome/src/browser/transport', 'crates/refact-integrations-rt/src/integrations/browser_controller.rs', 'src/tools/tool_chrome.rs', 'crates/refact-tools/src/tools/tool_chrome.rs']
        for source in source_paths:
            path = Path(__file__).resolve().parents[1] / source
            assert path.exists(), path
            for file in sorted(path.rglob('*') if path.is_dir() else [path]):
                if file.is_file():
                    output['source_hashes'][str(file)] = sha(file)
        url = f'http://127.0.0.1:{server.server_port}/'
        thread.start()
        report, _ = c.call([action('open_tab', url=url)])
        primary = report['steps'][0]['data']['tab_id']
        owned.add(primary)
        initial_report, _ = c.call([action('list_tabs')])
        initial_tabs = {t.get('id', t.get('tab_id')) for t in initial_report['steps'][0]['data']['tabs']}
        assert primary in initial_tabs
        preexisting = initial_tabs - owned
        output['initial_unowned_tab_count'] = len(preexisting)
        for sample in range(args.samples + 1):
            c.call([action('eval', expression="window.clicks=0;window.submits=0;window.saved='';true")])
            batches = {
                'click': [action('click', locator=locator('#click')) for _ in range(args.actions)] + [oracle(f'window.clicks==={args.actions}')],
                'form': [s for i in range(args.actions // 2) for s in [action('fill', locator=locator('#text'), text=f'value-{i}'), action('click', locator=locator('#save'))]] + [oracle(f'window.submits==={args.actions // 2} && window.saved==="value-{args.actions // 2 - 1}"')],
                'empty_report': [oracle('true')],
            }
            for name, steps in batches.items():
                before = len(c.profiles)
                _, elapsed = c.call(steps)
                if sample:
                    rows[name].append(elapsed)
                    profiles.append(dict(sample=sample, workload=name, profiles=c.profiles[before:]))
            before = len(c.profiles)
            start = time.perf_counter_ns()
            for _ in range(2):
                report, _ = c.call([action('open_tab', url=url)])
                tab = report['steps'][0]['data']['tab_id']
                assert tab not in owned
                owned.add(tab)
                c.call([action('close_tab', tab=dict(type='id', id=tab))])
                owned.remove(tab)
            report, _ = c.call([action('list_tabs')])
            tabs = report['steps'][0]['data']['tabs']
            assert {t.get('id', t.get('tab_id')) for t in tabs} == owned | preexisting, tabs
            if sample:
                rows['tab_churn'].append((time.perf_counter_ns() - start) / 1e9)
                profiles.append(dict(sample=sample, workload='tab_churn', profiles=c.profiles[before:]))
        output.update(results={k: summary(v) for k, v in rows.items()}, profiles=profiles,
                      exact_effects=dict(clicks=args.actions * (args.samples + 1), submits=(args.actions // 2) * (args.samples + 1), tabs_opened_and_closed=2 * (args.samples + 1)),
                      profile_present=bool(c.profiles))
    finally:
        primary_error = sys.exception()
        errors = []
        def attempt(callback):
            try:
                callback()
            except BaseException as error:
                errors.append(error)
        if c is not None:
            close_owned_tabs(c, owned, attempt)
            output['cleanup_owned_tabs_remaining'] = len(owned)
            if c.generation is not None:
                attempt(lambda: output.update(browser_cleanup=c.stop_browser()))
        if server is not None:
            if thread is not None and thread.ident is not None:
                attempt(server.shutdown)
                attempt(lambda: thread.join(timeout=10))
                attempt(lambda: require(not thread.is_alive(), 'fixture thread still alive'))
            attempt(server.server_close)
            output['fixture_closed'] = server.socket.fileno() == -1
        output['profile_present'] = bool(c and c.profiles)
        output['cleanup_errors'] = [repr(error) for error in errors]
        attempt(lambda: Path(args.output).write_text(json.dumps(output, indent=2, allow_nan=False)))
        finish_cleanup(primary_error, errors)
    print(json.dumps({k: v for k, v in output.items() if k in ('results', 'profile_present', 'exact_effects')}, indent=2))
    assert output.get('profile_present'), 'instrumented baseline requires browser_profile evidence'
    return output


def test_cleanup_attempts_every_tab_and_retains_primary():
    from types import SimpleNamespace
    seen, errors = [], []
    def call(steps):
        tab = steps[0]['tab']['id']
        seen.append(tab)
        if tab in ('a', 'b'):
            raise RuntimeError(tab)
    def attempt(callback):
        try:
            callback()
        except BaseException as error:
            errors.append(error)
    owned = {'a', 'b', 'c'}
    close_owned_tabs(SimpleNamespace(call=call), owned, attempt)
    assert seen == ['a', 'b', 'c'] and owned == {'a', 'b'}
    primary = ValueError('primary')
    finish_cleanup(primary, errors)
    assert len(primary.__notes__) == 2 and str(primary) == 'primary'
    try:
        finish_cleanup(None, errors)
    except BaseExceptionGroup as error:
        assert len(error.exceptions) == 2
    else:
        raise AssertionError('cleanup errors must be fatal')


def test_early_setup_failure_closes_fixture(monkeypatch, tmp_path):
    from types import SimpleNamespace
    closed = []
    class Server:
        server_port = 1
        socket = SimpleNamespace(fileno=lambda: -1)
        def serve_forever(self):
            raise AssertionError('must not start')
        def server_close(self):
            closed.append(True)
    monkeypatch.setattr(__import__(__name__), 'ThreadingHTTPServer', lambda *args: Server())
    def fail(_engine):
        raise ValueError('early setup')
    monkeypatch.setattr(__import__(__name__), 'Client', fail)
    output = tmp_path / 'failure.json'
    try:
        run(None, SimpleNamespace(samples=7, actions=24, output=output))
    except ValueError as error:
        assert str(error) == 'early setup'
    else:
        raise AssertionError('primary failure lost')
    assert closed == [True] and json.loads(output.read_text())['fixture_closed']


class OfflineResponse:
    def __init__(self, body, status=200):
        self.body, self.status = json.dumps(body).encode(), status

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False

    def read(self, _limit=-1):
        return self.body


class OfflineEngine:
    """The owned engine's HTTP surface for one chat: every chrome call reports `generation`, the
    first one also names `project_runtime` the way the engine marks a project-browser call, and
    the chat-keyed stop answers `stop_status`, raising for an error status as urllib does."""

    def __init__(self, generation, project_runtime=None, stop_status=200):
        self.generation, self.project_runtime, self.stop_status = generation, project_runtime, stop_status
        self.paths = []

    def open(self, request, timeout):
        import io
        import urllib.error
        import urllib.parse
        path = urllib.parse.urlsplit(request.full_url).path
        self.paths.append(path)
        if path == '/v1/browser/stop':
            if self.stop_status >= 400:
                raise urllib.error.HTTPError(request.full_url, self.stop_status, 'stop refused', {}, io.BytesIO())
            return OfflineResponse({'status': 'stopped'}, self.stop_status)
        assert path == '/v1/tools-execute', path
        call = json.loads(request.data)['messages'][0]['tool_calls'][0]
        steps = json.loads(call['function']['arguments'])['request']['steps']
        report = dict(tool='chrome', ok=True, session_generation=self.generation, browser_profile=dict(total_ms=1),
                      completion=dict(steps_requested=len(steps), steps_reported=len(steps)),
                      steps=[dict(ok=True) for _ in steps])
        message = dict(role='tool', tool_call_id=call['id'], content=json.dumps(report))
        if self.project_runtime is not None and len(self.paths) == 1:
            message['browser_project'] = dict(open_browser_tab=True, runtime_id=self.project_runtime,
                                              tab_id='tab-1', tab_name=None)
        return OfflineResponse(dict(messages=[message]))


def offline_client(monkeypatch, engine):
    from types import SimpleNamespace
    monkeypatch.setitem(sys.modules, 'owned_engine', SimpleNamespace(owns_listener=lambda _pid, _port: True))
    monkeypatch.setattr(__import__(__name__), 'open_chat_sync', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(urllib.request, 'build_opener', lambda *_handlers: engine)
    return Client(SimpleNamespace(port=1, workspace=None, process=SimpleNamespace(pid=1, poll=lambda: None)))


def test_project_browser_is_left_to_worker_shutdown_not_the_chat_stop(monkeypatch):
    # A project chat's default session runs in the shared project browser, which no chat owns,
    # so the engine refuses the chat-keyed stop by design; cleanup must not depend on it.
    engine = OfflineEngine('rt-project', project_runtime='rt-project', stop_status=404)
    client = offline_client(monkeypatch, engine)
    client.call([action('open_tab', url='http://127.0.0.1:1/')])
    client.call([action('close_tab', tab=dict(type='id', id='tab-1'))])
    assert client.stop_browser() == dict(owner='project', runtime_id='rt-project', stopped_by='worker_shutdown')
    assert engine.paths == ['/v1/tools-execute'] * 2


def test_chat_owned_browser_stop_must_be_confirmed(monkeypatch):
    import urllib.error
    for stop_status in (200, 204, 404):
        engine = OfflineEngine('rt-chat', stop_status=stop_status)
        client = offline_client(monkeypatch, engine)
        client.call([action('list_tabs')])
        try:
            stopped = client.stop_browser()
        except urllib.error.HTTPError as error:
            assert error.code == stop_status == 404
        except AssertionError:
            assert stop_status == 204, f'a stop answered {stop_status} was refused'
        else:
            assert stop_status == 200, f'an unconfirmed stop ({stop_status}) of a chat-owned browser was accepted'
            assert stopped == dict(owner='chat', runtime_id='rt-chat', stopped_by='/v1/browser/stop')
        assert engine.paths == ['/v1/tools-execute', '/v1/browser/stop']


def test_project_evidence_must_name_the_reporting_runtime(monkeypatch):
    client = offline_client(monkeypatch, OfflineEngine('rt-chat', project_runtime='rt-elsewhere'))
    try:
        client.call([action('list_tabs')])
    except AssertionError as error:
        assert 'rt-elsewhere' in str(error)
    else:
        raise AssertionError('project evidence for another runtime was accepted')


class OfflineWorker:
    """A worker process as `owned_engine.Engine.stop` sees it: running, already `exited`, ignoring
    SIGTERM (`stubborn`) or exiting with `status` once signalled."""
    pid = 1

    def __init__(self, exited=None, stubborn=False, status=0):
        self.returncode, self.stubborn, self.status = exited, stubborn, status
        self.signals = []

    def poll(self):
        return self.returncode

    def terminate(self):
        self.signals.append('SIGTERM')
        if not self.stubborn:
            self.returncode = self.status

    def kill(self):
        self.signals.append('SIGKILL')
        self.returncode = -9

    def wait(self, timeout):
        if self.returncode is None:
            raise subprocess.TimeoutExpired('refact-lsp', timeout)
        return self.returncode


def test_project_worker_must_serve_until_sigterm_and_exit_gracefully():
    # The project browser closes only with its worker: that worker must still serve right before
    # SIGTERM and then exit by itself with status 0, and it is stopped whatever the outcome.
    from owned_engine import Engine
    def ready(_engine):
        return 'ready'
    def not_ready(_engine):
        raise AssertionError('owned worker is not ready')
    def shut_down(process, serving=ready):
        engine = Engine(Path('unused'), Path('unused'), Path('unused'), Path('unused'))
        engine.process, cleanup = process, {}
        try:
            stop_project_worker(engine, cleanup, serving=serving)
        except AssertionError as error:
            refusal = str(error)
        else:
            refusal = None
        assert process.poll() is not None, 'the owned worker must be stopped either way'
        return cleanup['worker_shutdown'], refusal
    graceful = OfflineWorker()
    assert shut_down(graceful) == (dict(serving='ready', running=True, killed=False, returncode=0), None)
    assert graceful.signals == ['SIGTERM']
    for process, serving, expected in [
        (OfflineWorker(exited=0), ready, 'exited before the shutdown'),
        (OfflineWorker(), not_ready, 'not ready'),
        (OfflineWorker(stubborn=True), ready, 'did not shut down gracefully'),
        (OfflineWorker(status=1), ready, 'did not shut down gracefully'),
    ]:
        evidence, refusal = shut_down(process, serving)
        assert refusal is not None and expected in refusal, (evidence, refusal)


if __name__ == '__main__':
    from owned_browser_benchmark import main
    main()
