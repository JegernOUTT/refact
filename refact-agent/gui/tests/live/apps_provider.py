"""Loopback model only. Discovery, tool calls, grants and presentation run in the engine."""
import json
import re

from owned_engine import StubProvider, web


INSPECT = """import json
found = await app(action='tool_search', query='list_tests')
assert found['ok'], found['error']
[hit] = json.loads(found['text'])['tools']
result = await app(action='capability', app_id=hit['app_id'], binding_id=hit['binding_id'],
                   expected_revision=hit['expected_revision'], op='call',
                   params={'tool':'list_tests', 'arguments':{'status':'failed'}})
assert result['ok'], result['error']
[row] = json.loads(result['text'])['rows']
proposal = await app(action='present', app_id=hit['app_id'], binding_id=hit['binding_id'],
                     data={'selection':[row['id']], 'annotation':'Inspect ' + row['name']})
assert proposal['ok'], proposal['error']
print('observed-test:', row['id'])"""


class AppsProvider(StubProvider):
    async def completion(self, request):
        payload = await request.json()
        self.calls.append(payload)
        if len(self.calls) > 12:
            raise web.HTTPBadRequest(text='App fixture exceeded its turn limit')
        names = {entry['function']['name'] for entry in payload.get('tools', [])}
        prompt = next((str(m['content']) for m in reversed(payload['messages'])
                       if m['role'] == 'user'), '')
        grant = re.search(r'Grant work source: ([0-9a-f-]{36}) ([0-9a-f]{64})', prompt)
        code = None
        if 'python' in names and not self.emitted:
            if grant:
                app_id, revision = grant.groups()
                code = (f"result = await app_source(action='control', app_id='{app_id}', "
                        f"source_id='work', operation='grant', expected_revision='{revision}')\n"
                        "assert result['ok'], result['error']\nprint(result['text'])")
            elif 'Inspect my bound test records.' in prompt:
                code = INSPECT
        message = {'role': 'assistant'}
        if code:
            self.emitted += 1
            message.update(content=None, tool_calls=[{
                'id': 'app-fixture-call', 'type': 'function', 'function': {
                    'name': 'python', 'arguments': json.dumps({
                        'description': 'Check the bound App', 'code': code,
                    }),
                },
            }])
        else:
            message['content'] = 'App tool turn finished.' if self.emitted else 'App chat ready.'
        return self.respond(payload, {
            'id': f'app-{len(self.calls)}', 'object': 'chat.completion',
            'created': len(self.calls), 'model': payload['model'],
            'choices': [{'index': 0, 'finish_reason': 'tool_calls' if code else 'stop',
                         'message': message}],
        })
