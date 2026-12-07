import contextlib
import io
import json
import os
import shlex
import subprocess
import tempfile
from pathlib import Path
import unittest
from unittest.mock import Mock

import ci_tests as ci


class InventoryTests(unittest.TestCase):
    def test_exact_identity(self):
        ci.identity('a' * 40, '1.90.0', 'a' * 40)
        ci.identity('a' * 40, 'nightly-2026-11-04', 'a' * 40)
        for sha, toolchain, head in [('main', '1.90.0', 'main'), ('a' * 40, 'stable', 'a' * 40),
                                     ('a' * 40, '1.90.0', 'b' * 40)]:
            with self.assertRaises(ValueError):
                ci.identity(sha, toolchain, head)

    def test_required_dependency_never_skips(self):
        data = ci.load_inventory()
        needs = {lane: {'result': 'success'} for lane in data['required_jobs']}
        self.assertTrue(all(r['status'] == 'PASS' for r in ci.qualification(data, needs)))
        for lane in needs:
            for result in ['failure', 'cancelled', 'skipped', None]:
                changed = {**needs, lane: {'result': result}}
                self.assertTrue(any(r['status'] == 'BLOCKED' for r in ci.qualification(data, changed)))
        self.assertTrue(all(r['status'] == 'BLOCKED' for r in ci.qualification(data, {})))

    def test_fake_execution_evidence(self):
        entry = {'id': 'fixture', 'cwd': '.', 'command': ['fixture'],
                 'positive_evidence': r'[1-9][0-9]* passed', 'reject_evidence': r'[1-9][0-9]* skipped'}
        for code, output, status in [(0, '2 passed', 'PASS'), (0, '0 passed', 'FAIL'),
                                      (0, '2 passed 1 skipped', 'FAIL'), (7, '2 passed', 'FAIL')]:
            fake = Mock(return_value=subprocess.CompletedProcess([], code, output))
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(ci.execute(entry, fake)['status'], status)
            self.assertEqual(fake.call_args.args[0], ['fixture'])
        self.assertEqual(ci.execute(entry, Mock(side_effect=FileNotFoundError('fixture')))['status'], 'BLOCKED')

    def test_named_suite_completion_rejects_compile_only_empty_and_partial(self):
        entry = next(e for e in ci.load_inventory()['entries'] if e['id'] == 'vscode-npm-test')
        prior_suites = '\n'.join('CI_SUITE_COMPLETED ' + name + '.test.js'
                                 for name in ('sidebar', 'refactDaemon', 'launchRustHealth', 'hostRelease'))
        complete = prior_suites + '\nCI_SUITE_COMPLETED clientState.test.js'
        for output, expected in [('', 'FAIL'), ('compile passed; lint ok', 'FAIL'),
                                 ('CI_SUITE_COMPLETED hostRelease.test.js', 'FAIL'), (prior_suites, 'FAIL'),
                                 (complete, 'PASS'), (complete + '\n' + complete, 'FAIL')]:
            executor = Mock(return_value=subprocess.CompletedProcess([], 0, output))
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(ci.execute(entry, executor)['status'], expected)

    def test_vscode_execution_requires_each_declared_script_and_exit_success(self):
        package = {'scripts': {'test': ' && '.join('node ./out/' + name for name in ci.VSCODE_SUITE_FILES)}}
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / 'out').mkdir()
            for name in ci.VSCODE_SUITE_FILES:
                (directory / 'out' / name).write_text('fixture')
            command_count = 1 + len(ci.VSCODE_SUITE_FILES)
            for failure in range(command_count):
                executor = Mock(side_effect=[subprocess.CompletedProcess([], 1 if i == failure else 0)
                                             for i in range(command_count)])
                output = io.StringIO()
                with contextlib.redirect_stdout(output):
                    self.assertEqual(ci.vscode_test(executor, package, directory), 1)
                self.assertEqual(output.getvalue().count('CI_SUITE_COMPLETED'), max(0, failure - 1))
            (directory / 'out' / ci.VSCODE_SUITE_FILES[0]).unlink()
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(ci.vscode_test(Mock(return_value=subprocess.CompletedProcess([], 0)), package, directory), 1)
            with self.assertRaises(ValueError):
                ci.vscode_test(package={'scripts': {'test': 'npm run compile'}}, directory=directory)

    def test_unavailable_and_empty_lanes(self):
        data = {'entries': [{'id': 'external', 'lane': 'external', 'required': True,
                             'unavailable': 'missing isolated capability'}]}
        fake = Mock()
        self.assertEqual(ci.run_lane(data, 'external', fake)[0]['status'], 'BLOCKED')
        data['entries'][0]['required'] = False
        self.assertEqual(ci.run_lane(data, 'external', fake)[0]['status'], 'EXCLUDED')
        fake.assert_not_called()
        with self.assertRaises(ValueError):
            ci.run_lane(data, 'missing', fake)

    def test_junit_requires_positive_fresh_non_skipped_tests(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'TEST-fixture.xml'
            for tests, skipped, expected in [(0, 0, False), (2, 1, False), (2, 0, True)]:
                path.write_text(f'<testsuite tests="{tests}" failures="0" errors="0" skipped="{skipped}">' + '<testcase/>' * tests + '</testsuite>')
                if expected:
                    self.assertEqual(ci.junit_count([path]), 2)
                else:
                    with self.assertRaises(ValueError):
                        ci.junit_count([path])
            with self.assertRaises(ValueError):
                ci.junit_count([])
            for xml in ['<testsuite tests="1"/>', '<testsuite tests="0"><testcase/></testsuite>',
                        '<testsuite><testcase><skipped/></testcase></testsuite>',
                        '<testsuite><testcase><failure/></testcase></testsuite>',
                        '<testsuite><testcase><error/></testcase></testsuite>']:
                path.write_text(xml)
                with self.assertRaises(ValueError):
                    ci.junit_count([path])
            path.write_text('<testsuite tests="1"><testsuite tests="1"><testcase/></testsuite></testsuite>')
            self.assertEqual(ci.junit_count([path]), 1)

    def test_collected_entry_identity_and_missing_evidence(self):
        data = {'required_jobs': ['gui'], 'entries': [{'id': 'fixture', 'lane': 'gui', 'kind': 'test', 'required': True}]}
        needs = {'gui': {'result': 'success'}}
        inputs = {'rust': '1.90.0', 'node': '22.23.4', 'java': '17', 'build_profile': 'ci-release', 'test_profile': 'ci-test'}
        with tempfile.TemporaryDirectory() as temporary:
            self.assertEqual(ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, inputs)[1]['status'], 'BLOCKED')
            report = {**ci.report_identity(), 'source_sha': 'a' * 40, 'inventory_sha256': 'b' * 64,
                      'kind': 'refact-tests-qualification', 'inputs': inputs, 'results': [{'id': 'fixture', 'status': 'PASS'}]}
            path = Path(temporary) / 'gui-report.json'
            path.write_text(json.dumps(report))
            self.assertEqual(ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, inputs)[1]['status'], 'PASS')
            for key in inputs:
                report['inputs'] = {**inputs, key: 'wrong'}
                path.write_text(json.dumps(report))
                self.assertEqual(ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, inputs)[1]['status'], 'BLOCKED')
            report['inputs'] = inputs
            report['run_id'] = 'wrong'
            path.write_text(json.dumps(report))
            self.assertEqual(ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, inputs)[1]['status'], 'BLOCKED')

    def test_rust_output_requires_execution(self):
        self.assertTrue(ci.test_output_valid('test result: ok. 12 passed; 0 failed'))
        self.assertFalse(ci.test_output_valid('test result: ok. 0 passed; 0 failed'))
        self.assertFalse(ci.test_output_valid('skipped: set REFACT_BROWSER_E2E=1\ntest result: ok. 12 passed'))
        self.assertFalse(ci.test_output_valid('compilation finished'))

    def test_daemon_e2e_requires_exact_named_passes(self):
        lines = ['test daemon_e2e::' + name + ' ... ok' for name in ci.DAEMON_E2E_TESTS]
        summary = 'test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 321 filtered out; finished in 123.45s'
        complete = '\n'.join(['running 11 tests', *lines, '', summary, ''])
        self.assertEqual(len(set(ci.DAEMON_E2E_TESTS)), 11)
        self.assertTrue(ci.daemon_e2e_output_valid(complete))
        for line in lines:
            for output in [complete.replace(line, ''), complete + line + '\n',
                           complete.replace(line, line.replace(' ... ok', ' ... ignored')),
                           complete.replace(line, line.replace(' ... ok', ' ... FAILED'))]:
                with self.subTest(output=output):
                    self.assertFalse(ci.daemon_e2e_output_valid(output))
        for output in ['', 'compilation finished', complete + summary + '\n',
                       complete + 'skipped: set REFACT_DAEMON_E2E=1\n',
                       complete + 'test daemon_e2e::unexpected::extra ... ok\n',
                       complete + 'test daemon_e2e::unexpected::extra ... ignored\n']:
            with self.subTest(output=output):
                self.assertFalse(ci.daemon_e2e_output_valid(output))
        for before, after in [('11 passed', '0 passed'), ('11 passed', '10 passed'),
                              ('11 passed', '12 passed'), ('0 failed', '1 failed'),
                              ('0 ignored', '1 ignored')]:
            with self.subTest(after=after):
                self.assertFalse(ci.daemon_e2e_output_valid(complete.replace(before, after)))

    def test_daemon_e2e_registration_requires_owned_runner(self):
        import re
        directory = ci.ROOT / 'refact-agent/engine/tests/it'
        source = (directory / 'daemon_e2e.rs').read_text()
        modules = re.findall(r'^#\[path = "([^"\n]+)"\]\nmod (\w+);', source, re.MULTILINE)
        sources = [('', source)] + [(name + '::', (directory / path).read_text()) for path, name in modules]
        registered = []
        for prefix, text in sources:
            for case in re.split(r'^#\[tokio::test\([^\n]+\)\]\n', text, flags=re.MULTILINE)[1:]:
                match = re.match(r'#\[ignore = "requires owned [^"\n]+"\]\n'
                                 r'async fn (\w+)\(\) \{\n', case)
                self.assertIsNotNone(match, prefix + case.splitlines()[0])
                self.assertRegex(case.split('\n}', 1)[0], r'assert!\(\s*e2e_enabled\(\)\s*[,)]')
                registered.append(prefix + match.group(1))
            self.assertNotIn('print_skip', text)
            self.assertNotIn('if !e2e_enabled()', text)
            self.assertNotIn('#[cfg(unix)]', text)
        self.assertCountEqual(registered, ci.DAEMON_E2E_TESTS)
        self.assertIn('daemon_e2e:: --ignored --nocapture --test-threads=1', source)
        self.assertRegex(source, r'fake_worker_cmd\(\)\s*\.expect\(\s*"install Python 3 and set PYTHON3')

    def test_daemon_e2e_linux_runner_is_required_and_explicit(self):
        import yaml
        entry = next(e for e in ci.load_inventory()['entries'] if e['id'] == 'engine-reusable')
        self.assertTrue(entry['required'])
        self.assertEqual(entry['source'], '.github/workflows/agent_engine_check.yml')
        daemon_command = next(command for command in entry['commands'] if 'daemon_e2e::' in command)
        self.assertIn('--ignored', daemon_command)
        workflow = yaml.safe_load((ci.ROOT / entry['source']).read_text())
        self.assertEqual(workflow['jobs']['check']['runs-on'], 'ubuntu-22.04')
        steps = workflow['jobs']['check']['steps']
        build = next(step for step in steps if step.get('name') == 'Build refact daemon binary')
        run = next(step for step in steps if step.get('name') == 'Run daemon E2E suite')
        self.assertLess(steps.index(build), steps.index(run))
        self.assertIn('cargo build --bin refact --profile ci-test', build['run'])
        self.assertIn('set -o pipefail', run['run'])
        self.assertIn('REFACT_DAEMON_E2E=1 PYTHON3=python3 cargo test --profile ci-test --test it -- '
                      'daemon_e2e:: --ignored --nocapture --test-threads=1 2>&1 | tee daemon-output.txt\n'
                      'python ../../tools/dev/ci_tests.py verify-daemon-e2e daemon-output.txt\n', run['run'])
        for step in [build, run]:
            self.assertNotIn('if', step)
            self.assertNotIn('continue-on-error', step)

    def test_inventory_job_entry_collision_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'inventory.json'
            path.write_text(json.dumps({'required_jobs': ['collision'], 'entries': [{'id': 'collision'}]}))
            with unittest.mock.patch.object(ci, 'INVENTORY', path), self.assertRaises(ValueError):
                ci.load_inventory()

    def test_reusable_build_blocks_export_selected_source(self):
        import re
        for name in ['agent_engine_check.yml', 'agent_browser_e2e.yml', 'engine_perf.yml']:
            text = (ci.ROOT / '.github/workflows' / name).read_text()
            self.assertIn('  REFACT_SOURCE_SHA:', text)
            for step in re.split(r'(?m)^      - ', text)[1:]:
                if '        run:' not in step:
                    continue
                block = step.split('        run:', 1)[1]
                if any(token in block for token in ['cargo test', 'cargo build', 'browser_artifact_witness.py',
                                                   'browser_windows_roadmap_qualification.ps1']):
                    expected = '$env:GITHUB_SHA = $env:REFACT_SOURCE_SHA' if 'shell: pwsh' in step else 'export GITHUB_SHA="$REFACT_SOURCE_SHA"'
                    self.assertEqual(block.splitlines()[1].strip(), expected)

    def test_inventory_contract(self):
        data = ci.load_inventory()
        for entry in data['entries']:
            for key in ['command', 'platform', 'prerequisites', 'features', 'secrets']:
                self.assertIn(key, entry)
            self.assertFalse(entry['secrets'])
            self.assertIsInstance(entry['command'], list)
            self.assertNotIn('npm pack', ' '.join(entry['command']))
            if entry['kind'] == 'test':
                self.assertIn('positive_evidence', entry)

    def test_reviewed_owned_worker_suites_are_wired_without_relaxing_other_gaps(self):
        entries = {e['id']: e for e in ci.load_inventory()['entries']}
        for name in ['test_background_notifications_e2e.py', 'test_pty_stdin_e2e.py',
                     'test_scheduler_e2e.py', 'test_hidden_roles_e2e.py']:
            entry = entries['python-' + name]
            self.assertTrue(entry['required'])
            self.assertEqual(entry['lane'], 'engine')
            self.assertEqual(entry['kind'], 'reusable')
            self.assertIn('tests/owned_engine.py', entry['command'])
            self.assertNotIn('unavailable', entry)
        self.assertNotIn('unavailable', entries['python-test_chat_session_basic.py'])
        workflow = (ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text()
        self.assertIn('python3 tests/owned_engine.py --binary "$binary" --binary-sha256', workflow)
        self.assertIn('path: .refact/verification/owned-integration/', workflow)
        self.assertIn('if: always()\n        uses: actions/upload-artifact@v4', workflow)
        self.assertIn('pytest==8.4.2 pytest-asyncio==0.25.3 httpx==0.28.1', workflow)

    def test_reviewed_owned_utility_wiring_preserves_pending_gaps(self):
        entries = {e['id']: e for e in ci.load_inventory()['entries']}
        for name in ['test03_at_commands_completion.py', 'test12_tools_authorize_calls.py',
                     'test_knowledge_graph_content_param.py', 'test_knowledge_ops.py']:
            entry = entries['python-' + name]
            self.assertTrue(entry['required'])
            self.assertEqual((entry['lane'], entry['kind'], entry['cwd']),
                             ('engine', 'reusable', 'refact-agent/engine'))
            self.assertIn('tests/owned_utility_tests.py', entry['command'])
            self.assertNotIn('unavailable', entry)
        for entry in entries.values():
            if 'tests/owned_engine.py' in entry['command']:
                self.assertEqual(entry['cwd'], 'refact-agent/engine')
        for name in ['basic', 'abort', 'attachments', 'editing', 'errors', 'reliability']:
            self.assertNotIn('unavailable', entries['python-test_chat_session_' + name + '.py'])
        workflow = (ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text()
        self.assertIn('python3 tests/owned_utility_tests.py --binary "$binary" --binary-sha256', workflow)
        self.assertIn('path: .refact/verification/owned-utility/', workflow)
        self.assertIn('name: Retain owned utility evidence\n        if: always()', workflow)

    def test_reviewed_owned_browser_benchmark_is_required_and_hash_pinned(self):
        import re
        data = ci.load_inventory()
        entry = next(e for e in data['entries'] if e['id'] == 'python-test_native_browser_benchmark.py')
        self.assertTrue(entry['required'])
        self.assertEqual((entry['lane'], entry['kind'], entry['cwd'], entry['platform']),
                         ('browser', 'reusable', 'refact-agent/engine', 'linux-x64'))
        self.assertNotIn('unavailable', entry)
        self.assertEqual(entry['source'], '.github/workflows/agent_browser_e2e.yml')
        self.assertEqual(entry['command'], [
            'python3', 'tests/owned_browser_benchmark.py', '--binary', 'target/debug/refact-lsp',
            '--binary-sha256', '<sha256 of freshly built subject>', '--samples', '7',
            '--actions', '24', '--transport', 'readiness_mio', '--output',
            '../../.refact/verification/owned-browser-benchmark/details.json'])
        self.assertEqual(entry['commands'], [
            ['cargo', 'build', '--locked', '--bin', 'refact-lsp'],
            ['python3', '-m', 'pytest', '-q', 'tests/test_native_browser_benchmark.py']])
        workflow = (ci.ROOT / entry['source']).read_text()
        steps = re.split(r'(?m)^      - ', workflow)[1:]
        build = next(s for s in steps if s.startswith('name: Build fresh owned browser benchmark'))
        benchmark = next(s for s in steps if s.startswith('name: Run required owned browser benchmark'))
        self.assertIn('cargo build --locked --bin refact-lsp\n', build)
        self.assertNotIn('--profile', build)
        self.assertLess(workflow.index(build), workflow.index(benchmark))
        self.assertIn('binary="$PWD/target/debug/refact-lsp"', benchmark)
        self.assertIn('binary_sha256="$(sha256sum "$binary" | cut -d \' \' -f 1)"', benchmark)
        self.assertIn('set -o pipefail', benchmark)
        self.assertIn('xvfb-run -a python3 tests/owned_browser_benchmark.py --binary "$binary" '
                      '--binary-sha256 "$binary_sha256" --samples 7 --actions 24 '
                      '--transport readiness_mio --output "$evidence/details.json" '
                      '2>&1 | tee "$evidence/runner.log"', benchmark)
        self.assertNotIn('continue-on-error', benchmark)
        self.assertNotIn('if:', benchmark)
        self.assertIn('transport_observed=unverified', benchmark)
        self.assertIn('uses: actions/setup-python@v5\n        with:\n          python-version: "3.11"', workflow)
        self.assertIn('python3 -m pip install aiohttp==3.11.18 pytest==8.4.2 '
                      'pytest-asyncio==0.25.3 httpx==0.28.1', workflow)
        self.assertIn('run: python3 -m pytest -q tests/test_native_browser_benchmark.py', workflow)
        upload = next(s for s in steps if s.startswith('name: Retain owned browser benchmark evidence'))
        self.assertIn('if: always()\n        uses: actions/upload-artifact@v4', upload)
        self.assertIn('path: ' + entry['evidence_path'], upload)
        # Successful browser job is real reusable evidence, never a parser self-check substitute.
        needs = {lane: {'result': 'success'} for lane in data['required_jobs']}
        with tempfile.TemporaryDirectory() as temporary:
            reports = ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, {})
        rows = {row['id']: row for row in reports}
        self.assertEqual(rows[entry['id']]['status'], 'PASS')
        gaps = {e['id'] for e in data['entries'] if e['required'] and e.get('unavailable')}
        self.assertEqual(gaps, set())

    def test_approved_chat_suites_are_required_and_job_backed(self):
        import yaml
        data = ci.load_inventory()
        entries = {entry['id']: entry for entry in data['entries']}
        chat_ids = {'python-test_chat_session_' + name + '.py'
                    for name in ['basic', 'abort', 'attachments', 'editing', 'errors', 'reliability']}
        for name in chat_ids:
            entry = entries[name]
            self.assertTrue(entry['required'])
            self.assertNotIn('unavailable', entry)
            self.assertEqual((entry['lane'], entry['kind'], entry['cwd'], entry['platform']),
                             ('engine', 'reusable', 'refact-agent/engine', 'linux-x64'))
            self.assertEqual(entry['command'], [
                'python3', 'tests/owned_chat_sessions.py', '--binary', 'target/ci-test/refact-lsp',
                '--binary-sha256', '<sha256 of freshly built subject>'])
            self.assertEqual(entry['source'], 'refact-agent/engine/tests/' + name.removeprefix('python-'))
            self.assertEqual(entry['evidence_path'], '.refact/verification/owned-chat-sessions/')
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text())
        steps = workflow['jobs']['check']['steps']
        build = next(step for step in steps if step.get('name') == 'Build owned tool-job fixture subject')
        chat = next(step for step in steps if step.get('name') == 'Run required owned chat session suites')
        self.assertIn('export GITHUB_SHA="$REFACT_SOURCE_SHA"', build['run'])
        self.assertIn('cargo build --locked --bin refact-lsp --profile ci-test', build['run'])
        self.assertLess(steps.index(build), steps.index(chat))
        self.assertEqual(chat['run'], 'binary="$PWD/target/ci-test/refact-lsp"\n'
                         'python3 tests/owned_chat_sessions.py --binary "$binary" '
                         '--binary-sha256 "$(sha256sum "$binary" | cut -d\' \' -f1)"\n')
        self.assertNotIn('if', chat)
        self.assertNotIn('continue-on-error', chat)
        needs = {lane: {'result': 'success'} for lane in data['required_jobs']}
        with tempfile.TemporaryDirectory() as temporary:
            rows = {r['id']: r for r in ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, {})}
            self.assertTrue(all(rows[name]['status'] == 'PASS' for name in chat_ids))
            # Reusable entries require successful jobs; absent lane reports still block report-backed tests.
            self.assertEqual(rows['gui-test:integration']['status'], 'BLOCKED')
            for lane in data['required_jobs']:
                missing = {key: value for key, value in needs.items() if key != lane}
                rows = {r['id']: r for r in ci.collect_results(data, missing, temporary, 'a' * 40, 'b' * 64, {})}
                self.assertEqual(rows[lane]['status'], 'BLOCKED')
                if lane == 'engine':
                    self.assertTrue(all(rows[name]['status'] == 'BLOCKED' for name in chat_ids))

    def test_no_required_gaps_and_external_audits_remain_excluded(self):
        data = ci.load_inventory()
        gaps = {e['id']: e for e in data['entries'] if e.get('unavailable') and e['required']}
        freshness = next(e for e in data['entries'] if e['id'] == 'build-freshness-fixtures')
        self.assertNotIn('unavailable', freshness)
        self.assertIn('build-freshness', data['required_jobs'])
        self.assertNotIn('gui-live-chat-fixture-gap', gaps)
        gui = next(e for e in data['entries'] if e['id'] == 'gui-test:integration')
        self.assertIn('src/__tests__/integration/chatSubscription.live.integration.test.ts', gui['command'])
        self.assertNotIn('src/__tests__/integration/chatSubscription.integration.test.ts', gui['command'])
        self.assertIn('reject_evidence', gui)
        self.assertNotIn('legacy-python-applicability-audit', gaps)
        self.assertEqual(gaps, {})
        self.assertNotIn('python-test03_at_commands_completion.py', gaps)
        self.assertTrue(all(r['status'] == 'EXCLUDED'
                            for r in ci.run_lane(data, 'external')))

    def test_lane_profile_remains_data_in_shell(self):
        workflow = (ci.ROOT / '.github/workflows/tests.yml').read_text()
        commands = [line.strip().removeprefix('run: ') for line in workflow.splitlines()
                    if 'run: python3 tools/dev/ci_tests.py ' in line]
        self.assertEqual(len(commands), 5)
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            sentinel = directory / 'injected'
            payload = '$(touch ' + shlex.quote(str(sentinel)) + ')'
            for command in commands:
                self.assertNotIn('${{', command)
                self.assertIn('--build-profile "$BUILD_PROFILE"', command)
                shell = 'python3() { printf "%s\\n" "$@"; }; ' + command
                result = subprocess.run(['bash', '-c', shell], cwd=directory,
                                        env={**os.environ, 'BUILD_PROFILE': payload},
                                        capture_output=True, text=True, check=True)
                self.assertIn(payload, result.stdout.splitlines())
                self.assertFalse(sentinel.exists())

    def test_owned_evidence_uploads_include_only_named_hidden_directories(self):
        import yaml
        expected = {
            'agent_engine_check.yml': {'owned-integration', 'owned-utility', 'owned-chat-sessions'},
            'agent_browser_e2e.yml': {'owned-browser-benchmark'},
        }
        for name, directories in expected.items():
            workflow = yaml.safe_load((ci.ROOT / '.github/workflows' / name).read_text())
            steps = [step for job in workflow['jobs'].values() for step in job.get('steps', [])
                     if step.get('uses') == 'actions/upload-artifact@v4'
                     and step.get('with', {}).get('path', '').startswith('.refact/')]
            self.assertEqual({step['with']['path'] for step in steps},
                             {f'.refact/verification/{directory}/' for directory in directories})
            for step in steps:
                self.assertEqual(step['if'], 'always()')
                self.assertIs(step['with']['include-hidden-files'], True)
                self.assertEqual(step['with']['if-no-files-found'], 'error')

    def test_browser_witness_anchors_match_on_lf_and_crlf(self):
        from browser_artifact_witness import mutation_bytes, witness_cases

        for name, path, before, after, count, *_ in witness_cases(ci.ROOT):
            original = path.read_bytes().replace(b"\r\n", b"\n")
            for newline in [b"\n", b"\r\n"]:
                with self.subTest(witness=name, newline=newline):
                    saved = original.replace(b"\n", newline)
                    mutant = mutation_bytes(name, saved, before, after, count)
                    self.assertNotEqual(saved, mutant)
                    needle = before.encode().replace(b"\n", newline)
                    with self.assertRaisesRegex(RuntimeError, "production mutation anchors"):
                        mutation_bytes(name, saved + newline + needle, before, after, count)
                    if name == "blocked_expired_read":
                        guard = b"if now.saturating_duration_since(entry.last) >= TTL {"
                        self.assertEqual(saved.count(guard), 2)
                        self.assertEqual(mutant.count(guard), 1)
                        report = saved.index(b"pub fn read_report(", saved.index(guard))
                        self.assertEqual(mutant[:report], saved[:report])

    def test_distribution_toolchains_include_rustfmt(self):
        workflow = (ci.ROOT / '.github/workflows/agent_engine_build.yml').read_text()
        self.assertIn('RUSTUP_TOOLCHAIN: ${{ inputs.rust_toolchain }}', workflow)
        self.assertIn('ref: ${{ inputs.source_sha }}', workflow)
        host = workflow.split('- name: Disable local development defaults and install the exact CI toolchain', 1)[1].split('\n      - name:', 1)[0]
        arm = workflow.split('- name: Build native linux ARM artifact', 1)[1].split('\n      - name:', 1)[0]
        self.assertIn('rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src,rustfmt --target ${{ matrix.target }} --no-self-update', host)
        self.assertIn('-e RUSTUP_TOOLCHAIN', arm)
        self.assertIn('rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src,rustfmt --target aarch64-unknown-linux-gnu --no-self-update', arm)
        cross = workflow.split('- name: Build linux-like artifact', 1)[1].split('\n      - name:', 1)[0]
        self.assertIn('test "${sysroot##*/}" = "$RUSTUP_TOOLCHAIN-x86_64-unknown-linux-gnu"', cross)
        self.assertIn('CROSS_NO_WARNINGS=0 cross build', cross)
        self.assertNotIn('cross +', cross)
        self.assertIn("if: matrix.target == 'aarch64-unknown-linux-gnu'", arm)

    def test_manual_distribution_verification_uses_the_dispatched_revision_without_publish(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/tests.yml').read_text())
        inputs = workflow[True]['workflow_dispatch']['inputs']
        self.assertIs(inputs['verify_distribution']['default'], False)
        self.assertEqual(inputs['rust_toolchain']['default'], 'stable')
        self.assertEqual(workflow['permissions'], {'contents': 'read'})
        job = workflow['jobs']['distribution']
        self.assertEqual(job, {
            'if': "github.event_name == 'workflow_dispatch' && inputs.verify_distribution",
            'needs': 'resolve',
            'uses': './.github/workflows/agent_engine_build.yml',
            'with': {
                'source_sha': '${{ needs.resolve.outputs.source_sha }}',
                'rust_toolchain': '${{ needs.resolve.outputs.rust_toolchain }}',
                'node_version': '${{ needs.resolve.outputs.node_version }}',
                'build_version': '${{ needs.resolve.outputs.distribution_version }}',
            },
        })
        identity = next(step for step in workflow['jobs']['resolve']['steps'] if step.get('id') == 'identity')
        self.assertIn('test "$SOURCE_SHA" = "$GITHUB_SHA"', identity['run'])
        self.assertIn('"$resolved" == "$pinned"', identity['run'])

    def test_distribution_solver_is_scoped_to_all_release_builds(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_build.yml').read_text())
        steps = workflow['jobs']['dist']['steps']
        self.assertEqual(workflow['env']['REFACT_RELEASE_RUSTFLAGS'],
                         'profile.ci-release.package.refact-lsp.rustflags=["-Znext-solver=globally"]')
        commands = [line for step in steps for line in step.get('run', '').splitlines()
                    if '--profile ci-release' in line]
        self.assertEqual(len(commands), 4)
        for command in commands:
            self.assertIn('-Zprofile-rustflags --config "$REFACT_RELEASE_RUSTFLAGS"', command)
        arm = next(step for step in steps if step.get('name') == 'Build native linux ARM artifact')
        self.assertIn('-e REFACT_RELEASE_RUSTFLAGS', arm['run'])
        config = (ci.ROOT / 'refact-agent/engine/.cargo/config.toml').read_text()
        self.assertNotIn('profile-rustflags', config)

    def test_cross_build_mounts_checked_out_compile_time_inputs_read_only(self):
        import re
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_build.yml').read_text())
        steps = workflow['jobs']['dist']['steps']
        checkout = next(step for step in steps if step.get('uses') == 'actions/checkout@v4')
        self.assertEqual(checkout['with']['ref'], '${{ inputs.source_sha }}')
        self.assertIs(checkout['with']['persist-credentials'], False)
        identity = next(step for step in steps if step.get('name') == 'Assert source SHA and toolchain inputs')
        self.assertEqual(identity['env']['SOURCE_SHA'], '${{ inputs.source_sha }}')
        self.assertIn('test "$(git rev-parse HEAD)" = "$SOURCE_SHA"', identity['run'])
        build = next(step for step in steps if step.get('name') == 'Build linux-like artifact')
        self.assertEqual(build['if'], 'matrix.cross')
        self.assertLess(steps.index(checkout), steps.index(identity))
        self.assertLess(steps.index(identity), steps.index(build))
        workspace = '/checked out/source with spaces'
        options = shlex.split(build['env']['CROSS_CONTAINER_OPTS'].replace('${{ github.workspace }}', workspace))
        expected_mounts = []
        for source, manifest_relative, repository_path, container_path in [
            ('refact-agent/engine/crates/refact-self-update/src/public_release.rs', True,
             'tools/dev/ci_test_inventory.json', '/tools/dev/ci_test_inventory.json'),
            ('refact-agent/engine/src/daemon/runtime_coordinator.rs', False,
             'packaging/runtime-compatibility.json', '/packaging/runtime-compatibility.json'),
        ]:
            text = (ci.ROOT / source).read_text()
            if manifest_relative:
                relative = re.search(r'include_bytes!\(concat!\(\s*env!\("CARGO_MANIFEST_DIR"\),\s*"([^"]+)"', text).group(1)
                base = Path('/project/crates/refact-self-update')
                resolved = os.path.normpath(str(base) + relative)
                host = os.path.normpath(str(ci.ROOT / 'refact-agent/engine/crates/refact-self-update') + relative)
            else:
                relative = re.search(r'include_bytes!\(\s*"([^"]+)"', text).group(1)
                base = Path('/project/src/daemon')
                resolved = os.path.normpath(base / relative)
                host = os.path.normpath(ci.ROOT / source / '..' / relative)
            self.assertEqual(resolved, container_path)
            self.assertEqual(Path(host), ci.ROOT / repository_path)
            self.assertTrue(Path(host).is_file())
            expected_mounts.extend(['--mount', f'type=bind,source={workspace}/{repository_path},target={container_path},readonly'])
        gui_test = Path('src/services/refact/eventBus/eventBus.test.ts')
        gui_source = (ci.ROOT / 'refact-agent/gui' / gui_test).read_text()
        relative = re.search(r'import engineGolden from "([^"]+)"', gui_source).group(1)
        host_fixture = Path(os.path.normpath(ci.ROOT / 'refact-agent/gui' / gui_test.parent / relative))
        self.assertTrue(host_fixture.is_file())
        container_fixture = os.path.normpath(Path('/gui') / gui_test.parent / relative)
        expected_mounts.extend(['--mount', f'type=bind,source={workspace}/{host_fixture.relative_to(ci.ROOT)},target={container_fixture},readonly'])
        self.assertEqual(options, ['--volume', f'{workspace}/refact-agent/gui:/gui:rw',
                                   *expected_mounts, '--env', 'REFACT_BUILD_VERSION', '--env', 'REFACT_SOURCE_SHA'])

    def test_workflow_dependencies_and_sha(self):
        workflow = (ci.ROOT / '.github/workflows/tests.yml').read_text()
        for lane in ci.load_inventory()['required_jobs']:
            self.assertIn(f'  {lane}:', workflow)
        self.assertIn('needs: [resolve, engine, browser, windows-browser, performance, gui, vscode, jetbrains, tooling, build-freshness]', workflow)
        import yaml
        jobs = yaml.safe_load(workflow)['jobs']
        for lane in ['engine', 'browser', 'windows-browser', 'performance', 'distribution']:
            self.assertEqual(jobs[lane]['with']['source_sha'], '${{ needs.resolve.outputs.source_sha }}')
        self.assertIn('if: always()', workflow)
        self.assertIn('run: cargo fetch --locked', workflow)
        self.assertIn('  pull_request:', workflow)
        self.assertIn('    branches: [main]', workflow)
        for name in ['agent_engine_check.yml', 'agent_browser_e2e.yml', 'engine_perf.yml']:
            text = (ci.ROOT / '.github/workflows' / name).read_text()
            self.assertIn('  workflow_call:', text)
            self.assertIn('persist-credentials: false', text)
            if name == 'agent_engine_check.yml':
                self.assertIn('${{ inputs.browser_artifacts_only }}-${{ inputs.browser_roadmap_windows }}', text)
            self.assertIn('test "$(git rev-parse HEAD)" = "$SOURCE_SHA"', text)

    def test_freshness_removes_local_cargo_defaults_before_cache_and_cargo(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/tests.yml').read_text())
        steps = workflow['jobs']['build-freshness']['steps']
        checkout = next(i for i, step in enumerate(steps) if step.get('uses') == 'actions/checkout@v4')
        cleanup = next(i for i, step in enumerate(steps) if step.get('name') == 'Disable local nightly Cargo defaults for stable fixtures')
        cache = next(i for i, step in enumerate(steps) if step.get('uses') == 'swatinem/rust-cache@v2')
        self.assertLess(checkout, cleanup)
        self.assertLess(cleanup, cache)
        self.assertNotIn('working-directory', steps[cleanup])
        self.assertEqual(steps[cleanup]['run'], 'rm -f .cargo/config.toml')
        self.assertTrue(all(cleanup < i for i, step in enumerate(steps) if 'cargo ' in step.get('run', '')))
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / '.cargo').mkdir()
            local = root / '.cargo/config.toml'
            local.write_text('[unstable]\nprofile-rustflags = true\n')
            sentinel = root / 'Cargo.lock'
            sentinel.write_text('unchanged')
            subprocess.run(['bash', '-eu', '-c', steps[cleanup]['run']], cwd=root, check=True)
            self.assertFalse(local.exists())
            self.assertEqual(sentinel.read_text(), 'unchanged')

    def test_gui_runner_matches_locked_playwright_supported_platform(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/tests.yml').read_text())
        gui = workflow['jobs']['gui']
        self.assertEqual(gui['runs-on'], 'ubuntu-24.04')
        steps = gui['steps']
        install = next(i for i, step in enumerate(steps) if step.get('run') == 'npx --no-install playwright install --with-deps chromium')
        execute = next(i for i, step in enumerate(steps) if step.get('name') == 'Execute required gui inventory')
        self.assertLess(install, execute)
        self.assertEqual(steps[install]['working-directory'], 'refact-agent/gui')
        self.assertNotIn('continue-on-error', steps[install])

    def test_performance_uses_the_engine_test_stack_without_skipping_fixtures(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/engine_perf.yml').read_text())
        self.assertEqual(str(workflow['env']['RUST_MIN_STACK']), '67108864')
        steps = workflow['jobs']['engine-perf']['steps']
        performance = next(step for step in steps if step.get('name') == 'Run engine performance benchmarks')
        coordination = next(step for step in steps if step.get('name') == 'Run all ignored coordination benchmarks')
        self.assertIn('chat::perf_harness --include-ignored --test-threads=1 --nocapture', performance['run'])
        self.assertIn('coordination:: --ignored --test-threads=1 --nocapture', coordination['run'])
        for step in [performance, coordination]:
            self.assertNotIn('continue-on-error', step)
            self.assertNotIn('if', step)

    def test_large_builds_fit_hosted_runner_concurrency_budget(self):
        import yaml

        def jobs(name):
            return yaml.safe_load((ci.ROOT / '.github/workflows' / name).read_text())['jobs']

        check = jobs('agent_engine_check.yml')
        platform = check['platform-tests']
        self.assertEqual(platform['env']['CARGO_BUILD_JOBS'],
                         "${{ startsWith(matrix.os, 'windows') && '1' || '2' }}")
        roadmap = next(step for step in check['browser-artifacts-windows']['steps']
                       if step.get('name') == 'Run isolated Windows Chrome roadmap qualification')
        self.assertEqual(roadmap['env']['CARGO_BUILD_JOBS'], '1')
        for workflow, job in [('agent_browser_e2e.yml', 'browser-e2e'), ('engine_perf.yml', 'engine-perf')]:
            self.assertEqual(jobs(workflow)[job]['env']['CARGO_BUILD_JOBS'], '2')

        steps = jobs('agent_engine_build.yml')['dist']['steps']
        windows = next(step for step in steps if step.get('name') == 'Build artifact'
                       and "startsWith(matrix.os, 'windows')" in step.get('if', ''))
        arm = next(step for step in steps if step.get('name') == 'Build native linux ARM artifact')
        self.assertEqual(windows['env']['CARGO_BUILD_JOBS'], '1')
        self.assertEqual(arm['env']['CARGO_BUILD_JOBS'], '2')
        self.assertIn('-e CARGO_BUILD_JOBS ', arm['run'])

    def test_windows_integration_compilation_is_separate_from_execution(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text())
        steps = workflow['jobs']['platform-tests']['steps']
        compile_step = next(step for step in steps if step.get('name') == 'Compile workspace integration tests (Windows)')
        run_step = next(step for step in steps if step.get('name') == 'Run workspace integration tests (Windows)')
        self.assertLess(steps.index(compile_step), steps.index(run_step))
        self.assertEqual(compile_step['timeout-minutes'], 120)
        self.assertEqual(run_step['timeout-minutes'], 60)
        expected_env = {'RUST_MIN_STACK': '67108864',
                        'REFACT_GUI_DIR': '${{ github.workspace }}\\refact-agent\\gui',
                        'CMAKE_POLICY_DEFAULT_CMP0091': 'NEW',
                        'CMAKE_MSVC_RUNTIME_LIBRARY': 'MultiThreaded'}
        for step in [compile_step, run_step]:
            self.assertEqual(step['if'], "startsWith(matrix.os, 'windows')")
            self.assertEqual(step['shell'], 'bash')
            self.assertEqual(step['env'], expected_env)
            self.assertNotIn('continue-on-error', step)
        prefix = 'export GITHUB_SHA="$REFACT_SOURCE_SHA"\n'
        command = "cargo test --locked --workspace --profile ci-test --test '*' --target ${{ matrix.target }}"
        self.assertEqual(compile_step['run'], prefix + command + ' --no-run\n')
        self.assertEqual(run_step['run'], prefix + 'set -o pipefail\n' + command
                         + ' -- --nocapture --test-threads=1 2>&1 | tee test-output.txt\n'
                         + 'python ../../tools/dev/ci_tests.py verify-output test-output.txt\n')

    def test_windows_native_compilation_precedes_isolated_test_profiles(self):
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        library = "Run-Logged 'precompile-root-lib-tests' 'cargo' @('test','--locked','--profile','ci-test','--lib','--no-run')"
        engine = "Run-Logged 'precompile-engine' 'cargo' @('build','--locked','--profile','ci-test','--bin','refact-lsp')"
        isolation = "$env:HOME = Join-Path $owned 'home'"
        self.assertLess(script.index('$env:LIBCLANG_PATH ='), script.index(library))
        self.assertLess(script.index(library), script.index(engine))
        self.assertLess(script.index(engine), script.index(isolation))
        for name in ['windows-profiles', 'named-sessions', 'named-live-chrome', 'tool-chrome']:
            self.assertLess(script.index(isolation), script.index(f"Run-Logged '{name}'"))
        self.assertNotIn('--no-default-features', script)

    def test_windows_isolated_known_folder_layout_and_evidence_order(self):
        import re
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        assignments = dict(re.findall(r"\$env:(HOME|LOCALAPPDATA|APPDATA) = Join-Path (\$\w+(?::\w+)? '[^']+')", script))
        self.assertEqual(assignments, {'HOME': "$owned 'home'",
                                      'LOCALAPPDATA': "$env:USERPROFILE 'AppData/Local'",
                                      'APPDATA': "$env:USERPROFILE 'AppData/Roaming'"})
        self.assertIn('$env:USERPROFILE = $env:HOME', script)
        ordered = ['$env:CHROME = $chrome', "Write-KnownFolderEvidence 'before-isolation'",
                   "$env:HOME = Join-Path $owned 'home'", '$env:LOCALAPPDATA =',
                   'foreach ($dir in @($env:HOME,$env:LOCALAPPDATA,$env:APPDATA,',
                   "Write-KnownFolderEvidence 'after-isolation'", "Run-Logged 'windows-profiles'",
                   'try { $controlFailure = Invoke-PlainChromeControl $chrome }']
        positions = [script.index(token) for token in ordered]
        self.assertEqual(positions, sorted(positions))
        self.assertEqual(script.count("Write-KnownFolderEvidence '"), 2)

    def test_windows_plain_chrome_control_is_diagnostic_and_never_replaces_named_gate(self):
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        isolation = "$env:HOME = Join-Path $owned 'home'"
        probe = 'try { $controlFailure = Invoke-PlainChromeControl $chrome }'
        named = "Run-Logged 'named-sessions'"
        self.assertEqual(script.count(probe), 1)
        self.assertLess(script.index(isolation), script.index(probe))
        self.assertLess(script.index(probe), script.index(named))
        self.assertIn('if ($controlFailure) { Fail "Plain Chrome control: $controlFailure" }', script)
        body = script.split('function Invoke-PlainChromeControl', 1)[1].split('\nfunction ', 1)[0]
        self.assertIn("Join-Path $env:RUNNER_TEMP ('browser-control-'", body)
        self.assertIn('[DateTime]::UtcNow.AddSeconds(30)', body)
        self.assertIn('-RedirectStandardError $stderr', body)
        self.assertEqual(body.count('.Kill()'), 1)
        self.assertIn('$proc.Kill()', body)
        self.assertNotIn('Stop-Process', script)
        self.assertNotIn('taskkill', script.lower())
        self.assertNotIn('--no-sandbox', script.split('function Invoke-PlainChromeControl', 1)[0])
        for arg in ['--headless', '--disable-gpu', '--log-level=2', '--remote-debugging-port=0']:
            self.assertIn(f"'{arg}'", body)
        self.assertIn("Run-Logged 'named-live-chrome' 'cargo' @('test','--locked','--profile','ci-test','--lib',"
                      "'live_named_children_are_isolated_and_generation_fenced','--','--include-ignored',"
                      "'--nocapture','--test-threads=1') $true", script)
        self.assertIn('no unknown process was killed', script)
        self.assertIn("Fail \"Found $($profiles.Count) named profile leftovers\"", script)

    def test_windows_profile_leftover_diagnostics_are_bounded_and_keep_failure_gate(self):
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        body = script.split('function Write-ProfileLeftoversEvidence', 1)[1].split('\nfunction ', 1)[0]
        for token in ['Select-Object -First 128', 'Select-Object -First 16',
                      'total_count = $profiles.Count', 'records = $records.ToArray()',
                      'omitted_count = [Math]::Max(0, $profiles.Count - $records.Count)',
                      "classification = 'fixture_or_other'", "$record.classification = 'engine'",
                      "'home/.cache/refact/named_browser_profiles'", 'DirectorySeparatorChar',
                      '$record.inspection_error = "$_"; Fail', "'profile-leftovers.json'"]:
            self.assertIn(token, body)
        for forbidden in ['Get-Content', 'Remove-Item', '-Recurse', 'New-Item', 'Set-Acl']:
            self.assertNotIn(forbidden, body)
        self.assertIn('try { Write-ProfileLeftoversEvidence $profiles }\n'
                      '        finally { if ($profiles.Count) { Fail "Found $($profiles.Count) named profile leftovers" } }', script)
        self.assertIn('} catch { Fail "Cleanup inspection: $_" }', script)
        self.assertIn('if ($failed) { exit 1 }', script)

    def test_windows_owned_tree_identity_does_not_require_command_line(self):
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        body = script.split('function Capture-OwnedTree', 1)[1].split('\nfunction ', 1)[0]
        self.assertNotIn('-not $p.CommandLine) { throw', script)
        self.assertNotIn('CommandLine) { throw', body)
        self.assertIn('$worker.StartTime.ToUniversalTime()', body)
        self.assertIn("throw 'Cannot verify live worker identity'", body)
        self.assertIn('$q.CreationDate -lt $parentCreated', body)
        self.assertIn('command_unavailable = -not $q.CommandLine', body)
        self.assertEqual(body.count('Get-CimInstance Win32_Process -Filter "ProcessId = $id"'), 1)
        self.assertIn('$snapshotCreated = $q.CreationDate', body)
        self.assertIn('$snapshotCreated -and $q.CreationDate -ne $snapshotCreated', body)
        for reason in ["'vanished' $false", "'identity_unavailable' $true", "'reused_or_reparented' $false"]:
            self.assertIn(reason, body)
        gap = script.split('function Add-InspectionGap', 1)[1].split('\nfunction ', 1)[0]
        self.assertIn('if ($incomplete) { $script:inspectionFailed = $true }', gap)
        self.assertIn('-ge 128) { $script:inspectionGapsOmitted++; return }', gap)
        self.assertIn("if ($inspectionFailed) { Fail 'Owned process inspection was incomplete' }", script)
        self.assertIn('inspection_gaps = $inspectionGaps.ToArray(); inspection_gaps_omitted = $inspectionGapsOmitted', script)
        self.assertIn("if ($p -and $p.CreationDate.ToUniversalTime().ToString('o') -eq $entry.created) { $remaining += $entry }", script)
        for forbidden in ['Stop-Process', 'taskkill', '.Kill()', 'Set-Acl', 'Registry]::']:
            self.assertNotIn(forbidden, body + gap)


if __name__ == '__main__':
    unittest.main()
