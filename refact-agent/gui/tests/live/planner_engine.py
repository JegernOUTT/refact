"""Pipe-owned test worker: print its origin only after checking listener ownership."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'engine' / 'tests'))
from owned_engine import Engine, MODEL, StubProvider, owns_listener, verified_copy, web, write_fixture


async def main():
    with tempfile.TemporaryDirectory(prefix='live-browser-') as temporary:
        root = Path(temporary)
        workspace, config, cache = (root / name for name in ('workspace', 'config', 'cache'))
        daemon = '--daemon' in sys.argv
        key = 'REFACT_TEST_DAEMON' if daemon else 'REFACT_TEST_BINARY'
        binary = verified_copy(Path(os.environ[key]), os.environ[key + '_SHA256'],
                               root / ('refact' if daemon else 'refact-lsp'))
        worker = None
        provider = None
        engine = None
        collaboration = '--collaboration' in sys.argv
        multiuser = '--multiuser' in sys.argv or collaboration
        dialog = '--dialog' in sys.argv
        app_tools = '--app-tools' in sys.argv
        try:
            if '--chat-settings' in sys.argv or multiuser or dialog or app_tools:
                if collaboration:
                    from collaboration_provider import MODELS, CollaborationProvider
                    provider = CollaborationProvider(root / 'release', root / 'count')
                    models = MODELS
                elif app_tools:
                    from apps_provider import AppsProvider
                    provider = AppsProvider(root / 'release', root / 'count')
                    models = ()
                elif dialog:
                    from dialog_provider import DialogProvider
                    provider = DialogProvider(root / 'release', root / 'count')
                    models = ('dialog-child',)
                else:
                    provider = StubProvider(root / 'release', root / 'count', tool_call=False)
                    models = () if multiuser else ('settings-first', 'settings-second')

                async def calls(_request):
                    return web.json_response(provider.calls)

                provider.app.router.add_get('/test/calls', calls)
                await provider.start()
                write_fixture(workspace, config, cache, provider.port,
                              extra_models=models, max_output_tokens=4096,
                              model_context=131072 if dialog or app_tools or collaboration else 32768)
                (workspace / '.refact/model_defaults.yaml').write_text(f'chat:\n  model: {MODEL}\n')
                if collaboration:
                    provider.prepare(workspace)
            else:
                write_fixture(workspace, config, cache, 9)
            subprocess.run(['git', 'init', '--template=', '--quiet'], cwd=workspace,
                           env={'HOME': str(config), 'GIT_CONFIG_NOSYSTEM': '1'}, check=True)
            engine = Engine(binary, workspace, cache, config, multiuser=multiuser, daemon=daemon)
            engine.start()
            origin = f'http://127.0.0.1:{engine.port}'
            local = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with local.open(origin + '/dist/chat/index.umd.cjs', timeout=20) as response:
                bundle = hashlib.sha256(response.read()).hexdigest()
            assert bundle == os.environ['REFACT_TEST_GUI_SHA256'], 'served GUI did not match pinned build'
            mount = '/'
            if daemon:
                registration = urllib.request.Request(origin + '/daemon/v1/projects/open',
                    data=json.dumps({'root': str(workspace), 'settings': {'ast': False}}).encode(),
                    headers={'Origin': origin, 'Content-Type': 'application/json'})
                with local.open(registration, timeout=45) as response:
                    project = json.load(response)
                worker = project['worker']
                assert owns_listener(worker['pid'], worker['http_port']), 'unexpected project listener'
                assert Path(f"/proc/{worker['pid']}/exe").samefile(binary), 'unexpected project executable'
                mount = f"/p/{project['project_id']}/"
            print(json.dumps({'origin': origin, 'mount': mount, 'bundle': bundle, 'pid': engine.process.pid,
                              'callsUrl': f'http://127.0.0.1:{provider.port}/test/calls' if provider else None}), flush=True)
            if not collaboration:
                await asyncio.to_thread(sys.stdin.buffer.read)
                return
            # Collaboration lanes may ask for a graceful restart of the same project state
            # (workspace, accounts, chats, collaboration store); EOF still ends the worker.
            while (command := await asyncio.to_thread(sys.stdin.readline)):
                assert command.strip() == 'restart', f'unknown harness command: {command!r}'
                engine.stop()
                assert not engine.stop_evidence['killed'], 'engine did not stop gracefully'
                assert not owns_listener(engine.process.pid, engine.port), 'old engine still listening'
                engine = Engine(binary, workspace, cache, config, multiuser=True, reuse_daemon_dir=True)
                engine.start()
                origin = f'http://127.0.0.1:{engine.port}'
                with local.open(origin + '/dist/chat/index.umd.cjs', timeout=20) as response:
                    assert hashlib.sha256(response.read()).hexdigest() == bundle, 'restarted GUI changed'
                print(json.dumps({'origin': origin, 'mount': mount, 'bundle': bundle, 'pid': engine.process.pid,
                                  'callsUrl': f'http://127.0.0.1:{provider.port}/test/calls'}), flush=True)
        finally:
            if engine:
                engine.stop()
                if worker:
                    assert not engine.stop_evidence['killed'], 'daemon did not stop gracefully'
                    assert not owns_listener(worker['pid'], worker['http_port']), 'project worker still listening'
            if provider:
                await provider.stop()


if __name__ == '__main__':
    asyncio.run(main())
