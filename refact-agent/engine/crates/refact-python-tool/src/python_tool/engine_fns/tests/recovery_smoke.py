#!/usr/bin/env python3
"""Run only against an explicitly pinned, freshly built disposable refact-lsp.

Uses the existing owned-engine fixture (unique cache/HOME, ephemeral loopback
ports, no external credential or network authority). The provider only returns
scripted OpenAI responses; the real Rust HTTP, chat queue, Python runtime, approval
and follow-up generation run without mocks.
"""
import argparse
import asyncio
import json
import sys
import tempfile
import uuid
from pathlib import Path

import aiohttp
from aiohttp import web

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "tests"))
from event_bus_test_client import chat_events
from owned_engine import Engine, HTTP, MODEL, StubProvider, verified_copy, write_fixture


SCRIPTS = {
    "inspect-invalid": """s = await engine('recovery.status')
v = await engine('recovery.validate')
t = await engine('recovery.retry')
b = await engine('recovery.rebind', project_root='/not-approved', provider='not-approved')
{'status': s['data'], 'validation': v['data'], 'retry': t['data'], 'rebind': b['data']}""",
    "schedule-repair": """v = await engine('recovery.validate')
receipt = await engine('recovery.refresh')
{'validation': v['data'], 'refresh': receipt['data']}""",
    "observe-repair": """s = await engine('recovery.observe', publication_receipt=receipt['data']['publication_receipt'])
{'observation': s['data']}""",
}
MARKER = "recovery-smoke-completed-new-turn"
SYNTHETIC_SECRET = "smoke-synthetic-secret-never-echo-this"


def message_text(content):
    if isinstance(content, list):
        return ''.join(p.get('text', '') for p in content if isinstance(p, dict))
    return content or ''


class RecoveryProvider(StubProvider):
    def __init__(self, workspace):
        super().__init__(workspace / "unused", workspace / "unused-counter", tool_call=False)
        self.scripted = set()

    async def completion(self, request):
        payload = await request.json()
        users = [message_text(m.get('content')) for m in payload.get('messages', []) if m['role'] == 'user']
        phase = next((p for p in reversed(users) if p in (*SCRIPTS, MARKER)), None)
        assert phase, users
        self.calls.append(phase)
        if phase in SCRIPTS and phase not in self.scripted:
            names = [t['function']['name'] for t in payload['tools']]
            assert 'python' in names, names
            self.scripted.add(phase)
            message = {'role': 'assistant', 'content': None, 'tool_calls': [
                {'id': 'recovery-' + phase, 'index': 0, 'type': 'function', 'function': {
                    'name': 'python', 'arguments': json.dumps({'code': SCRIPTS[phase]})}}]}
            finish = 'tool_calls'
        else:
            message = {'role': 'assistant', 'content': ('assistant-finished-' + phase)}
            finish = 'stop'
        response = {'id': 'receipt-' + phase, 'object': 'chat.completion', 'created': 1, 'model': MODEL}
        if not payload.get('stream'):
            return web.json_response({**response, 'choices': [
                {'index': 0, 'message': message, 'finish_reason': finish}]})
        frames = [{**response, 'object': 'chat.completion.chunk', 'choices': [
            {'index': 0, 'delta': delta, 'finish_reason': reason}]}
            for delta, reason in ((message, None), ({}, finish))]
        return web.Response(content_type='text/event-stream', text=''.join(
            'data: ' + json.dumps(frame) + '\n\n' for frame in frames) + 'data: [DONE]\n\n')


async def turn(http, chat, phase):
    approvals = []
    async with chat_events(http.session, http.base.removesuffix('/v1'), chat, timeout=45) as feed:
        assert (await anext(feed))['type'] == 'snapshot'
        await http.command(chat, 'user_message', content=phase)
        async with asyncio.timeout(40):
            async for event in feed:
                if event['type'] == 'python_approval_requested':
                    request = event['request']
                    function = (request.get('engine') or {}).get('function')
                    assert function == 'recovery.refresh' and request['needs_person'], request
                    assert phase == 'schedule-repair' and not approvals
                    await http.command(chat, 'python_approval_decision',
                                       request_id=request['request_id'], decision='allow_once')
                    approvals.append(function)
                if event['type'] == 'runtime_updated':
                    # Retain the feed for approvals; verify committed assistant text via snapshot.
                    break
            while True:
                snap = await http.snapshot(chat)
                if any(m.get('role') == 'assistant' and f'assistant-finished-{phase}' in
                       message_text(m.get('content')) for m in snap.get('messages', [])):
                    return snap, approvals
                # Keep receiving; approvals may arrive after the first runtime update.
                event = await anext(feed)
                if event['type'] == 'python_approval_requested':
                    request = event['request']
                    function = (request.get('engine') or {}).get('function')
                    assert function == 'recovery.refresh' and request['needs_person'], request
                    assert phase == 'schedule-repair' and not approvals
                    await http.command(chat, 'python_approval_decision',
                                       request_id=request['request_id'], decision='allow_once')
                    approvals.append(function)


def python_result(snapshot, phase, owned_root):
    messages = snapshot.get('messages', [])
    python = next((m['python'] for m in reversed(messages) if isinstance(m.get('python'), dict)
                   and m.get('tool_call_id') == 'recovery-' + phase), None)
    assert python, [(m.get('role'), m.get('tool_call_id'), list(m)) for m in messages]
    result = Path(python['run_dir']).resolve() / 'result.json'
    assert result.is_relative_to(owned_root)
    raw = result.read_text()
    assert SYNTHETIC_SECRET not in raw
    return json.loads(raw)


async def smoke(binary, binary_sha256):
    with tempfile.TemporaryDirectory(prefix='python-recovery-smoke-') as tmp:
        root = Path(tmp)
        workspace, config, cache = (root / n for n in ('workspace', 'config', 'cache'))
        binary = verified_copy(binary, binary_sha256, root / 'refact-lsp')
        provider = RecoveryProvider(workspace)
        await provider.start()
        write_fixture(workspace, config, cache, provider.port, model_context=131072)
        defaults = config / '.config/refact/providers.d/defaults.yaml'
        chat = 'python-recovery-' + uuid.uuid4().hex
        engine = Engine(binary, workspace, cache, config)
        try:
            engine.start()
            async with aiohttp.ClientSession(read_bufsize=2 ** 20) as session:
                http = HTTP(session, engine.port)
                await http.ready()
                await http.request('POST', '/lsp-initialize', {'project_roots': [workspace.as_uri()]})
                params = await http.command(chat, 'set_params_versioned', patch={
                    'model': MODEL, 'mode': 'agent', 'code_mode_enabled': True})
                assert params.get('status') == 'applied', params
                # Invalid optional provider defaults must not change the committed explicit model.
                defaults.write_text(f'chat_model: [{SYNTHETIC_SECRET}\n')
                first, approvals = await turn(http, chat, 'inspect-invalid')
                assert not approvals
                failed = python_result(first, 'inspect-invalid', root)
                assert failed['status']['publications']['project_root'] == str(workspace), failed
                assert failed['status']['publications']['model'] == MODEL, failed
                assert failed['validation']['valid'] is False, failed
                assert 'provider_defaults_invalid_or_unreadable' in failed['validation']['issues'], failed
                assert failed['retry']['state'] == failed['rebind']['state'] == 'not_available_until_native_recovery_binding'
                defaults.write_text('{}\n')
                next_snapshot, approvals = await turn(http, chat, 'schedule-repair')
                repaired = python_result(next_snapshot, 'schedule-repair', root)
                assert approvals == ['recovery.refresh'], (approvals, repaired)
                assert repaired['validation']['valid'] and repaired['refresh']['state'] == 'queued', repaired
                assert repaired['refresh']['publication_receipt'] != '***', repaired
                observed, approvals = await turn(http, chat, 'observe-repair')
                assert not approvals
                outcome = python_result(observed, 'observe-repair', root)['observation']
                assert outcome['state'] in ('published', 'pending', 'superseded'), outcome
                final, approvals = await turn(http, chat, MARKER)
                assert not approvals
                assert sum(p == MARKER for p in provider.calls) == 1, provider.calls
                assert len(provider.calls) == 7, provider.calls
                print(json.dumps({'disposable_engine_sha256': binary_sha256, 'invalid_defaults_rejected': True,
                    'secret_echoed': False, 'native_retry_and_rebind_unbound': True, 'queued': True,
                    'observed': outcome['state'], 'subsequent_turn': 'completed', 'provider_calls': provider.calls}))
        except Exception:
            if engine.log_path.exists():
                print(engine.log_path.read_text(errors='replace')[-16000:], file=sys.stderr)
            raise
        finally:
            engine.stop()
            await provider.stop()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--binary-sha256', required=True)
    args = parser.parse_args()
    asyncio.run(smoke(args.binary, args.binary_sha256))
