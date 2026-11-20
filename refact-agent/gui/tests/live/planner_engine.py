"""Pipe-owned test worker: print its origin only after checking listener ownership."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'engine' / 'tests'))
from owned_engine import Engine, verified_copy, write_fixture

with tempfile.TemporaryDirectory(prefix='planner-browser-') as temporary:
    root = Path(temporary)
    workspace, config, cache = (root / name for name in ('workspace', 'config', 'cache'))
    binary = verified_copy(Path(os.environ['REFACT_TEST_BINARY']), os.environ['REFACT_TEST_BINARY_SHA256'], root / 'refact-lsp')
    write_fixture(workspace, config, cache, 9)
    subprocess.run(['git', 'init', '--template=', '--quiet'], cwd=workspace, env={'HOME': str(config), 'GIT_CONFIG_NOSYSTEM': '1'}, check=True)
    engine = Engine(binary, workspace, cache, config)
    try:
        engine.start()
        origin = f'http://127.0.0.1:{engine.port}'
        with urllib.request.urlopen(origin + '/dist/chat/index.umd.cjs', timeout=20) as response:
            bundle = hashlib.sha256(response.read()).hexdigest()
        assert bundle == os.environ['REFACT_TEST_GUI_SHA256'], 'served GUI did not match pinned build'
        print(json.dumps({'origin': origin, 'bundle': bundle, 'pid': engine.process.pid}), flush=True)
        sys.stdin.buffer.read()
    finally:
        engine.stop()
