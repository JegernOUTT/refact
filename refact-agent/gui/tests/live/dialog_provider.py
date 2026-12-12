"""Two loopback model identities; routing, delivery, and storage belong to the real engine."""
import json
import re

from owned_engine import StubProvider, web


class DialogProvider(StubProvider):
    def __init__(self, barrier, counter):
        super().__init__(barrier, counter)
        self.issued = set()

    async def completion(self, request):
        payload = await request.json()
        self.calls.append(payload)
        names = {entry['function']['name'] for entry in payload.get('tools', [])}
        child = payload['model'] == 'dialog-child'
        history = '\n'.join(str(m.get('content', '')) for m in payload['messages']
                            if m['role'] not in ('assistant', 'tool'))
        message = {'role': 'assistant'}
        tool = self.next_call(history, child) if 'python' in names else None
        if tool:
            kind, args = tool
            if kind not in names:
                raise web.HTTPBadRequest(text=f'Missing fixture tool: {kind}')
            message.update(content=None, tool_calls=[{
                'id': f'dialog-{len(self.calls)}', 'type': 'function',
                'function': {'name': kind, 'arguments': json.dumps(args)},
            }])
        elif child and 'Use the cobalt swatch.' in history:
            message['content'] = 'Cobalt confirmed in the palette.'
        elif '[background subagent finished]' in history:
            message['content'] = 'Palette review complete.'
        else:
            message['content'] = 'Palette review pending.'
        return self.respond(payload, {
            'id': f'palette-{len(self.calls)}', 'object': 'chat.completion',
            'created': len(self.calls), 'model': payload['model'],
            'choices': [{'index': 0, 'finish_reason': 'tool_calls' if tool else 'stop',
                         'message': message}],
        })

    def next_call(self, history: str, child: bool):
        if len(self.calls) > 32:
            raise web.HTTPBadRequest(text='Dialog fixture exceeded its turn limit')
        if child:
            if 'Use the cobalt swatch.' in history:
                return None
            if 'question' not in self.issued and 'Check the palette.' in history:
                return self.python('question', 'agent_message', to='parent',
                                   text='Which swatch should I use?', expects_reply=True)
            return 'wait', {'target': {'kind': 'duration', 'duration_ms': 1000,
                                       'description': 'Wait for the palette decision'}}
        if 'launch' not in self.issued and 'Start the palette review.' in history:
            return self.python('launch', 'subagent', task='Check the palette.',
                               expected_result='Confirm the selected swatch.',
                               tools=['wait'], model_name='localstub/dialog-child')
        question = re.search(r'Which swatch should I use\? — answer with agent_message\('
                             r'to="([\w-]+)", reply_to="([\w-]+)"', history)
        if question and 'answer' not in self.issued:
            return self.python('answer', 'agent_message', to=question[1],
                               reply_to=question[2], text='Use the cobalt swatch.')
        return None

    def python(self, step, tool, **kwargs):
        self.issued.add(step)
        args = ', '.join(f'{key}={value!r}' for key, value in kwargs.items())
        return 'python', {'description': f'Palette review: {step}', 'code': (
            f'call = await {tool}({args})\nassert call["ok"], call["error"]\nprint(call["text"])'
        )}
