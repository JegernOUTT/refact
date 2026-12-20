"""Loopback model for collaboration lanes. Scripts only what a model would say; routing,
context assembly, tools, approvals, mail and publication all run in the real engine.

Every scripted turn is keyed by a unique body token from the live spec, so the captured
payloads (GET /test/calls) prove which history each request actually carried."""
import asyncio
import json
import re
import sys

from owned_engine import StubProvider, web

MODELS = ('collab-critic', 'collab-builder')
MAIN_REPLY = 'first-turn-receipt-acknowledged'
# Every thread run's question message starts with this heading (runner/context.rs).
BRIEF = '# Thread question'
MAX_CALLS = 160
HOLD_SECONDS = 90

# Workspace facts the fork can only learn through real tool dispatch.
CHECKPOINT = 'fern-27-step-4200'
RESTART = '16:50'
WORKSPACE_FILES = {
    'eval.cfg': f'checkpoint={CHECKPOINT}\nsplit=heldout\n',
    'train.log': f'restarted_at={RESTART} run=fern-27\n',
    'train.py': 'WARMUP_STEPS = 500\nSCHEDULE = "cosine"\n',
}

# Tokens shared with tests/live/collaboration.spec.ts.
ASK_CHECKPOINT = 'ckpt-ask-7731'
INTERIM = 'interim-note-8080'
CHECKPOINT_ANSWER = 'ckpt-answer-3317'
ASK_TAG = 'tag-ask-6060'
TAG_DONE = 'tag-done-6061'
TAG_DENIED = 'tag-denied-6062'
ASK_HOLD = 'hold-ask-7070'
HOLD_DONE = 'hold-done-7071'
ASK_PANEL = 'panel-ask-8080'
PANEL_CRITIC = 'panel-critic-8081'
PANEL_BUILDER = 'panel-builder-8082'
ASK_AGREE = 'agree-ask-1111'
AGREE_PROPOSAL = 'agree-proposal-1112'
AGREE_SECOND = 'agree-second-1113'
ASK_INDEPENDENT = 'indep-ask-9090'
INDEPENDENT_CRITIC = 'indep-critic-9091'
INDEPENDENT_BUILDER = 'indep-builder-9092'
ASK_EXPERT = 'expert-ask-5150'
EXPERT_ANSWER = 'expert-answer-5151'
MAIL_ASK = 'mail-ask-3030'
MAIL_QUESTION = 'mail-question-3031'
MAIL_ANSWER = 'mail-answer-3032'
MAIL_DONE = 'mail-done-3033'
MATRIX_ASK = 'table-anchor-5353'
MATRIX = ('Eval matrix ready. matrix-5354\n\n'
          '| split | checkpoint |\n|---|---|\n'
          f'| held-out | {CHECKPOINT} |\n| validation | fern-26-step-3900 |\n\n'
          '```mermaid\ngraph LR\n  data[dataset v3] --> train[fern-27]\n```\n\n'
          '```python\nSPLITS = ["held-out", "validation"]\nCHECKPOINT = "fern-27"\n```\n')
READ_THREADS = 'read-threads-4040'
READ_THREADS_DONE = 'read-threads-done-4041'
AGENT_REACT = 'agent-react-4545'
AGENT_REACT_DONE = 'agent-react-done-4546'
AGENT_DECIDE = 'agent-decide-4747'
AGENT_DECIDE_DONE = 'agent-decide-done-4748'
AGENT_DECISION = 'Evaluate fern-27-step-4200 on the held-out split.'

ARTIFACT_FILE = 'eval-plan.md'
ARTIFACT_BODY = 'artifact-body-6161'
ARTIFACT_IMPORT = 'from pathlib import Path\n'
ARTIFACT_WRITE = f"Path(ARTIFACTS_DIR + '/{ARTIFACT_FILE}')"
# Written next to the published file but never linked: it must stay private.
SCRATCH_FILE = 'scratch.md'
SCRATCH_WRITE = f"Path(ARTIFACTS_DIR + '/{SCRATCH_FILE}')"
# `ARTIFACTS_DIR` is `<...>/python/<chat id>/artifacts`; links name that chat id.
ARTIFACT_DIR_RE = re.compile(r'ARTIFACT-DIR \S*/([^/\s]+)/artifacts')

# Fixed shell effect: inside the disposable workspace only.
TAG_COMMAND = 'printf rc1 > release.tag'
LONG_TAG_COMMAND = TAG_COMMAND + '\n# review' * 7 + '\n# ' + 'scope-' * 55 + 'end-of-request'
TAG_FILE = 'release.tag'
ALLOWED_TOOLS = {'cat', 'shell', 'agent_message', 'list_threads', 'read_thread',
                 'add_reaction', 'propose_decision'}
CALL_RE = re.compile(r'await\s+([A-Za-z_]\w*)\s*\(')
# `(peer mail req-<12hex> from chat <alias>; ...)` follows every delivered request.
# Later discussion turns list contributions as `### C<n> — <author>` (runner/protocol.rs).
CONTRIBUTION_RE = re.compile(r'### C(\d+) — [^\n]*\n(.*?)(?=\n### C\d+ — |\n## Your turn|\Z)', re.S)
# Every delivered request names its mail id, whether it came from another chat
# (`peer mail req-… from chat <alias>;`) or from a discussion (`peer mail req-… from a
# discussion on message …`), and ends with `answer_instructions` (directory/post.rs).
MAIL_NOTICE_RE = re.compile(r'peer mail (req-[0-9a-f]{12}) from (?:chat [^;\s]+;|a discussion on message )')
# An assignment from a discussion names its own mail id instead (`dispatch_assignment`).
ASSIGNMENT_NOTICE_RE = re.compile(r'peer mail (asg-[0-9a-f]{12}) from a discussion on message ')


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(str(part.get('text', '')) for part in content if isinstance(part, dict))
    return '' if content is None else str(content)


def guard(code):
    """Refuse any scripted code that could reach outside the disposable project."""
    names = set(CALL_RE.findall(code))
    unknown = names - ALLOWED_TOOLS
    if unknown or not names:
        raise web.HTTPBadRequest(text=f'collaboration fixture refused tools: {sorted(unknown)}')
    # The only import and the only direct write: a file in the fork's own artifacts folder.
    checked = code.replace(ARTIFACT_IMPORT, '').replace(ARTIFACT_WRITE, '').replace(SCRATCH_WRITE, '')
    for banned in ('import ', 'open(', 'Path(', '/etc', '/home', '~/', '..', 'http', 'rm ', 'curl', 'wget'):
        if banned in checked:
            raise web.HTTPBadRequest(text=f'collaboration fixture refused code containing {banned!r}')
    if 'shell(' in code and not any(f'shell(command={cmd!r},' in code for cmd in (TAG_COMMAND, LONG_TAG_COMMAND)):
        raise web.HTTPBadRequest(text='collaboration fixture only runs its fixed workspace command')
    return code


def read_step(name):
    """Read one workspace file through cat's structured result, not its display text."""
    return (f"r = await cat(paths={name!r})\n"
            "assert r['ok'], r['error']\n"
            "data = r['data']\n"
            "assert not data['errors'], data['errors']\n"
            f"assert len(data['files']) == 1 and data['files'][0]['path'].endswith({name!r}), data['files']\n"
            f"print('READ-OK {name}', data['files'][0]['content'])")


class CollaborationProvider(StubProvider):
    def __init__(self, barrier, counter):
        super().__init__(barrier, counter, tool_call=False)
        self.holds = {}
        self.waiting = set()
        self.refusals = []
        self.workspace = None
        self.app.router.add_post('/test/release', self.release)
        self.app.router.add_get('/test/held', self.held)
        self.app.router.add_get('/test/tag', self.tag)
        self.app.router.add_get('/test/refusals', self.refused)

    async def models(self, _request):
        return web.json_response({'object': 'list', 'data': [
            {'id': model, 'object': 'model'} for model in ('foreground-smoke', *MODELS)]})

    def prepare(self, workspace):
        self.workspace = workspace
        for name, body in WORKSPACE_FILES.items():
            (workspace / name).write_text(body)

    def tagged(self):
        path = self.workspace / TAG_FILE
        return path.read_text() if path.exists() else None

    async def tag(self, _request):
        # The only workspace effect a thread fork may cause, observed on disk.
        return web.json_response({'file': TAG_FILE, 'content': self.tagged()})

    async def release(self, request):
        name = request.query.get('hold', '')
        if name not in (ASK_HOLD,):
            raise web.HTTPBadRequest(text='unknown hold')
        self.holds.setdefault(name, asyncio.Event()).set()
        return web.json_response({'released': name})

    async def held(self, _request):
        return web.json_response(sorted(self.waiting))

    async def refused(self, _request):
        return web.json_response(self.refusals[-10:])

    async def stop(self):
        for event in self.holds.values():
            event.set()
        await super().stop()

    async def completion(self, request):
        try:
            return await self.scripted(request)
        except web.HTTPBadRequest as error:
            # Visible in the lane's output and to the spec's failure evidence.
            reason = (error.text or '')[:500]
            self.refusals.append(reason)
            print(f'collaboration fixture refused a request: {reason}', file=sys.stderr, flush=True)
            raise

    async def scripted(self, request):
        payload = await request.json()
        self.calls.append(payload)
        if len(self.calls) > MAX_CALLS:
            raise web.HTTPBadRequest(text='collaboration fixture exceeded its turn limit')
        messages = payload.get('messages', [])
        model = payload['model']
        tools = {entry['function']['name'] for entry in payload.get('tools', [])}
        prompt = '\n'.join(text_of(m.get('content')) for m in messages
                           if m.get('role') not in ('assistant', 'tool'))
        results = '\n'.join(text_of(m.get('content')) for m in messages if m.get('role') == 'tool')
        if 'python' not in tools and BRIEF not in prompt:
            # Tool-less background requests (titles, memory) are not scripted turns.
            step = 'Collaboration fixture'
        else:
            # Tool steps this request already took: tool rows after the thread brief (a
            # fork) or after the latest user row (a main chat).
            users = [i for i, m in enumerate(messages) if m.get('role') == 'user']
            briefs = [i for i in users if BRIEF in text_of(messages[i].get('content'))]
            start = (briefs or users or [-1])[-1]
            steps = sum(1 for m in messages[start + 1:] if m.get('role') == 'tool')
            step = self.script(model, prompt, results, steps)
        if isinstance(step, str) and step == ASK_HOLD:
            await self.hold(ASK_HOLD)
            step = f'Long evaluation finished. {HOLD_DONE}'
        message = {'role': 'assistant'}
        if isinstance(step, tuple):
            interim, description, code = step
            if 'python' not in tools:
                raise web.HTTPBadRequest(text='collaboration fixture expected the python tool')
            message.update(content=interim, tool_calls=[{
                'id': f'collab-{len(self.calls)}', 'type': 'function',
                'function': {'name': 'python', 'arguments': json.dumps(
                    {'description': description, 'code': guard(code)})},
            }])
        else:
            message['content'] = step
        return self.respond(payload, {
            'id': f'collab-{len(self.calls)}', 'object': 'chat.completion',
            'created': len(self.calls), 'model': model,
            'choices': [{'index': 0, 'finish_reason': 'tool_calls' if isinstance(step, tuple) else 'stop',
                         'message': message}],
        })

    async def hold(self, name):
        event = self.holds.setdefault(name, asyncio.Event())
        self.waiting.add(name)
        try:
            await asyncio.wait_for(event.wait(), HOLD_SECONDS)
        finally:
            self.waiting.discard(name)

    @staticmethod
    def label(prompt, token):
        """Label of the newest listed contribution that contains `token`."""
        labels = [int(n) for n, body in CONTRIBUTION_RE.findall(prompt) if token in body]
        return max(labels) if labels else None

    @staticmethod
    def latest(prompt, tokens):
        """The scripted token whose last mention is newest; older thread questions stay inert."""
        found = [(prompt.rfind(token), token) for token in tokens if token in prompt]
        return max(found)[1] if found else None

    def script(self, model, prompt, results, steps=0):
        token = self.latest(prompt, (
            ASK_CHECKPOINT, ASK_TAG, ASK_HOLD, ASK_PANEL, ASK_AGREE, ASK_INDEPENDENT, ASK_EXPERT,
            MAIL_ASK, MAIL_QUESTION, READ_THREADS, AGENT_REACT, AGENT_DECIDE, MATRIX_ASK))
        if token == ASK_CHECKPOINT:
            # One read per step from cat's structured result; a failed read stops the
            # fixture instead of retrying the same tool.
            if steps == 0:
                return (f'Reading eval.cfg first. {INTERIM}', 'Read the evaluation config',
                        read_step('eval.cfg'))
            if steps == 1:
                if 'READ-OK eval.cfg' not in results or f'checkpoint={CHECKPOINT}' not in results:
                    raise web.HTTPBadRequest(text='eval.cfg read failed: ' + results[-600:])
                return (f'Checking the restart log too. {INTERIM}', 'Read the training log and save a plan', (
                    ARTIFACT_IMPORT
                    + read_step('train.log') + '\n'
                    + f"{ARTIFACT_WRITE}.write_text('# Eval plan\\n\\nEvaluate {CHECKPOINT} on the held-out split. {ARTIFACT_BODY}\\n')\n"
                    + f"{SCRATCH_WRITE}.write_text('unpublished scratch-body-6262\\n')\n"
                    + "print('ARTIFACT-DIR', ARTIFACTS_DIR)"))
            if steps != 2 or 'READ-OK train.log' not in results or f'restarted_at={RESTART}' not in results:
                raise web.HTTPBadRequest(text=f'train.log step failed after {steps} steps: ' + results[-600:])
            fork = ARTIFACT_DIR_RE.search(results)
            if fork is None:
                raise web.HTTPBadRequest(text='the fork reported no artifacts folder: ' + results[-600:])
            return (f'Evaluating **{CHECKPOINT}** after the {RESTART} restart. {CHECKPOINT_ANSWER}\n\n'
                    '| file | value |\n|---|---|\n'
                    f'| eval.cfg | {CHECKPOINT} |\n| train.log | {RESTART} |\n\n'
                    f'```python\nCHECKPOINT = "{CHECKPOINT}"\n```\n\n'
                    f'```mermaid\ngraph LR\n  restart["{RESTART} restart"] --> eval["{CHECKPOINT}"]\n```\n\n'
                    f'[Eval plan](refact://artifact/{fork[1]}/{ARTIFACT_FILE})\n')
        if token == ASK_TAG:
            if 'TAG-DENIED' in results:
                if self.tagged() is not None:
                    raise web.HTTPBadRequest(text='a denied tag still changed the workspace')
                return f'Tagging was denied; nothing changed. {TAG_DENIED}'
            if 'TAG-RESULT True' in results:
                if self.tagged() != 'rc1':
                    raise web.HTTPBadRequest(text=f'approved tag left {self.tagged()!r} on disk')
                return f'Release candidate tagged as rc1. {TAG_DONE}'
            if results:
                raise web.HTTPBadRequest(text='tag step failed: ' + results[-800:])
            command = LONG_TAG_COMMAND if 'long-command-6063' in prompt else TAG_COMMAND
            return (f'Tagging needs approval. {INTERIM}', 'Tag the release candidate', (
                'try:\n'
                f'    r = await shell(command={command!r}, description="Tag the release candidate", '
                'needs_confirmation=True)\n'
                "    assert r['ok'], r['error']\n"
                "    print('TAG-RESULT', r['ok'])\n"
                'except PermissionError as error:\n'
                "    print('TAG-DENIED', error)"))
        if token == ASK_HOLD:
            return ASK_HOLD
        if token == MATRIX_ASK:
            # A rich main answer whose table, diagram and code carry artifact anchors.
            return MATRIX
        if token == ASK_PANEL:
            # Persistent dissent: the run must stop at its cap, never as consensus.
            if model == 'collab-critic':
                target = self.label(prompt, PANEL_BUILDER)
                stance = f'OBJECT C{target}: cosine regressed fern-26' if target else 'CONTINUE'
                return f'Objection: keep linear warmup; cosine regressed fern-26. {PANEL_CRITIC}\nSTANCE: {stance}'
            return f'Position: switch to cosine; fern-27 already uses it. {PANEL_BUILDER}\nSTANCE: PROPOSE'
        if token == ASK_AGREE:
            proposal = self.label(prompt, AGREE_PROPOSAL)
            if model == 'collab-builder':
                if proposal:
                    return f'I still stand by my proposal. {AGREE_SECOND}\nSTANCE: AGREE C{proposal}'
                return f'Ship fern-27 today; eval passed. {AGREE_PROPOSAL}\nSTANCE: PROPOSE'
            if proposal:
                return f'Agreed after checking the eval. {AGREE_SECOND}\nSTANCE: AGREE C{proposal}'
            return f'I need to see a proposal first. {AGREE_SECOND}\nSTANCE: CONTINUE'
        if token == ASK_INDEPENDENT:
            if model == 'collab-critic':
                return f'About 40 minutes on one GPU. {INDEPENDENT_CRITIC}'
            return f'About 25 minutes with the cached shards. {INDEPENDENT_BUILDER}'
        if token == ASK_EXPERT:
            # A thread Ask reaches the expert as a request; a Team handoff as an assignment.
            handoff = ASSIGNMENT_NOTICE_RE.search(prompt, prompt.rfind(ASK_EXPERT)) is not None
            answer = self.answer_assignment if handoff else self.answer_mail
            return answer(prompt, ASK_EXPERT, results, EXPERT_ANSWER,
                          'I changed WARMUP_STEPS to 500 in train.py.')
        if token == MAIL_QUESTION and MAIL_ASK not in prompt:
            return self.answer_mail(prompt, MAIL_QUESTION, results, MAIL_ANSWER,
                                    'Dana owns the fern-27 dataset.')
        if MAIL_ASK in prompt:
            # The asking chat: a delivered answer may quote the question it answers.
            if MAIL_ANSWER in prompt or MAIL_ANSWER in results:
                return f'Dataset owner confirmed: Dana. {MAIL_DONE}'
            if 'MAIL-SENT' in results:
                return 'Waiting for the other chat to answer.'
            target = re.search(r'chat (\S+) ' + MAIL_ASK, prompt)
            if not target:
                raise web.HTTPBadRequest(text='mail ask names no recipient')
            return ('Asking the other chat.', 'Ask another chat',
                    f"r = await agent_message(to={target[1]!r}, kind='request', "
                    f"text='Who owns the fern-27 dataset? {MAIL_QUESTION}')\n"
                    "assert r['ok'], r['error']\nprint('MAIL-SENT', r['text'])")
        if token == READ_THREADS:
            read = re.findall(r'THREAD-REPLY (.+)', results)
            if read:
                return f'Read on request: {" | ".join(read)} {READ_THREADS_DONE}'
            return ('Reading the threads on request.', 'Read collaboration threads', (
                "listed = await list_threads(filter='all', limit=10)\n"
                "assert listed['ok'], listed['error']\n"
                "for row in listed['data']['threads']:\n"
                "    thread = await read_thread(thread_id=row['thread_id'])\n"
                "    assert thread['ok'], thread['error']\n"
                "    for reply in thread['data']['replies']:\n"
                "        print('THREAD-REPLY', reply['body'])"))
        if token == AGENT_REACT:
            if f'REACTED {AGENT_REACT}' in results:
                return f'Marked the answer as reviewed. {AGENT_REACT_DONE}'
            target = re.search(r'message (\S+) ' + AGENT_REACT, prompt)
            if not target:
                raise web.HTTPBadRequest(text='reaction request names no message')
            return ('Adding a reaction.', 'React to a message',
                    f"r = await add_reaction(message_id={target[1]!r}, emoji='\U0001f440')\n"
                    "assert r['ok'], r['error']\n"
                    f"print('REACTED {AGENT_REACT}', r['text'])")
        if token == AGENT_DECIDE:
            if f'PROPOSED {AGENT_DECIDE}' in results:
                return f'Proposed the decision for review. {AGENT_DECIDE_DONE}'
            target = re.search(r'message (\S+) source (\S+) ' + AGENT_DECIDE, prompt)
            if not target:
                raise web.HTTPBadRequest(text='decision request names no anchor')
            return ('Proposing a decision.', 'Propose a decision',
                    f"r = await propose_decision(message_id={target[1]!r}, body={AGENT_DECISION!r}, "
                    f"sources=[{target[2]!r}], scope='thread')\n"
                    "assert r['ok'], r['error']\n"
                    f"print('PROPOSED {AGENT_DECIDE}', r['text'])")
        return MAIN_REPLY

    @staticmethod
    def answer_mail(prompt, question, results, token, text):
        if f'MAIL-REPLIED {token}' in results:
            return 'Answered the request.'
        at = prompt.rfind(question)
        notice = MAIL_NOTICE_RE.search(prompt, at)
        if notice is None:
            raise web.HTTPBadRequest(text=f'no peer mail route after {question}: ' + prompt[at:at + 600])
        mail_id = notice[1]
        instruction = f'agent_message(to="sender", reply_to="{mail_id}"'
        if instruction not in prompt[notice.end():]:
            raise web.HTTPBadRequest(text=f'{mail_id} arrived without its answer instructions')
        return ('Answering the request.', 'Reply to the request',
                f"r = await agent_message(to='sender', reply_to={mail_id!r}, "
                f"text={text + ' ' + token!r})\n"
                "assert r['ok'], r['error']\n"
                f"print('MAIL-REPLIED {token}', r['text'])")

    @staticmethod
    def answer_assignment(prompt, question, results, token, text):
        """Responds to an assignment by its own `asg-` id with an explicit outcome."""
        if f'MAIL-REPLIED {token}' in results:
            return 'Answered the handoff.'
        at = prompt.rfind(question)
        notice = ASSIGNMENT_NOTICE_RE.search(prompt, at)
        if notice is None:
            raise web.HTTPBadRequest(text=f'no assignment route after {question}: ' + prompt[at:at + 600])
        mail_id = notice[1]
        instruction = f'agent_message(to="sender", reply_to="{mail_id}", outcome='
        if instruction not in prompt[notice.end():]:
            raise web.HTTPBadRequest(text=f'{mail_id} arrived without its response instructions')
        return ('Answering the handoff.', 'Respond to the handoff',
                f"r = await agent_message(to='sender', reply_to={mail_id!r}, outcome='replied', "
                f"text={text + ' ' + token!r})\n"
                "assert r['ok'], r['error']\n"
                f"print('MAIL-REPLIED {token}', r['text'])")
