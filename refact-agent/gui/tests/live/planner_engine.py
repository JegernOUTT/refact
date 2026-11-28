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
from owned_engine import Engine, MODEL, StubProvider, verified_copy, web, write_fixture


async def main():
    with tempfile.TemporaryDirectory(prefix='live-browser-') as temporary:
        root = Path(temporary)
        workspace, config, cache = (root / name for name in ('workspace', 'config', 'cache'))
        binary = verified_copy(Path(os.environ['REFACT_TEST_BINARY']), os.environ['REFACT_TEST_BINARY_SHA256'], root / 'refact-lsp')
        provider = None
        engine = None
        try:
            if '--chat-settings' in sys.argv:
                provider = StubProvider(root / 'release', root / 'count', tool_call=False)

                async def calls(_request):
                    return web.json_response(provider.calls)

                provider.app.router.add_get('/test/calls', calls)
                await provider.start()
                write_fixture(workspace, config, cache, provider.port,
                              extra_models=('settings-first', 'settings-second'), max_output_tokens=4096)
                (workspace / '.refact/model_defaults.yaml').write_text(f'chat:\n  model: {MODEL}\n')
            else:
                write_fixture(workspace, config, cache, 9)
            subprocess.run(['git', 'init', '--template=', '--quiet'], cwd=workspace,
                           env={'HOME': str(config), 'GIT_CONFIG_NOSYSTEM': '1'}, check=True)
            engine = Engine(binary, workspace, cache, config)
            engine.start()
            origin = f'http://127.0.0.1:{engine.port}'
            with urllib.request.urlopen(origin + '/dist/chat/index.umd.cjs', timeout=20) as response:
                bundle = hashlib.sha256(response.read()).hexdigest()
            assert bundle == os.environ['REFACT_TEST_GUI_SHA256'], 'served GUI did not match pinned build'
            print(json.dumps({'origin': origin, 'bundle': bundle, 'pid': engine.process.pid,
                              'callsUrl': f'http://127.0.0.1:{provider.port}/test/calls' if provider else None}), flush=True)
            await asyncio.to_thread(sys.stdin.buffer.read)
        finally:
            if engine:
                engine.stop()
            if provider:
                await provider.stop()


if __name__ == '__main__':
    asyncio.run(main())
