import collections
import contextlib
import io
import json
import os
import re
import shlex
import subprocess
import tempfile
from pathlib import Path
import unittest
from unittest.mock import Mock

import ci_tests as ci

ENGINE_WORKFLOWS = ['agent_engine_check.yml', 'agent_browser_e2e.yml', 'engine_perf.yml']
# Build-reuse guards for the engine workflows. They statically read run blocks as bash:
# backslash-newline continuations are joined; simple commands are split at ; & && || | ( ) and
# keywords; cargo is a command word, possibly behind NAME=value prefixes and COMMAND_WRAPPERS; env
# comes from workflow, job and step `env:`, earlier $GITHUB_ENV/$GITHUB_PATH writes and the run
# block's own export, unset, assignments and `env` wrapper.
# Residual limits, accepted rather than modelled:
# - shell functions, eval, bash -c/sh -c strings, sourced files, heredocs, and backslash-newline
#   inside single quotes;
# - cargo run by path or behind other wrappers such as exec or command;
# - env or PATH changes made by `uses:` actions;
# - errexit beyond `set -e`, `set +e` and pipefail;
# - `continue-on-error`, which the workflow tests forbid on the compile steps instead.
# Conservative choices, which can only over-report:
# - bare lower-case assignments are treated as shell locals;
# - cargo in non-bash steps is never credited as an earlier build;
# - a sudo-wrapped cargo command never shares a build key with an unwrapped one;
# - an owned-subject provider needs credit from the identical `--test` selection;
# - a library-test build needs credit from a `--test '*'` or refact-app [[test]] selection, and an
#   && chain credits only its own later members.
# Unsupported `if:` conditions, `env` options other than -u before cargo, and unrecognised uses of
# $GITHUB_ENV/$GITHUB_PATH in a job that runs cargo, raise ValueError rather than being guessed.
# A binary a step runs straight from target/<profile>/ (optionally under a target triple).
OWNED_SUBJECT = re.compile(r'target/(?:\$\{\{ matrix\.target \}\}/|[a-z0-9_]+-[a-z0-9_-]+/)?(?:debug|ci-test)/([\w-]+)')
# Env that only changes how tests run or how output looks; no build script or env!() in the engine graph tracks it.
RUNTIME_ONLY_ENV = {'RUST_MIN_STACK', 'REFACT_DAEMON_E2E', 'PYTHON3', 'REFACT_BROWSER_E2E',
                    'REFACT_TEST_WINDOWS_POWERSHELL_CACHE',
                    'CARGO_TERM_COLOR', 'CARGO_TERM_VERBOSE', 'RUST_BACKTRACE', 'NO_COLOR'}
TARGET_DIR_ENV = ('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR')
CARGO_VALUE_FLAGS = {'--profile', '--target', '--target-dir', '--features', '-F', '-p', '--package', '--exclude',
                     '--test', '--bin', '--example', '--bench', '--manifest-path', '--config', '-Z', '-C', '-j',
                     '--jobs', '--color', '--message-format'}
# Flags that change what Cargo builds. '+toolchain' records a `cargo +toolchain` override and 'sudo' a
# sudo wrapper, whose reset environment is not modelled.
CARGO_BUILD_FLAGS = ('+toolchain', 'sudo', '--workspace', '--profile', '--release', '--target', '--features', '-F',
                     '--all-features', '--no-default-features', '--exclude', '--manifest-path', '--config', '-Z', '-C')
# Commands that run the command after their options, with the options that take a separate value.
COMMAND_WRAPPERS = {
    'xvfb-run': {'-n', '--server-num', '-s', '--server-args', '-e', '--error-file', '-f', '--auth-file',
                 '-p', '--xauth-protocol', '-w', '--wait'},
    'env': {'-u', '--unset'},
    'time': {'-f', '--format', '-o', '--output'},
    'nice': {'-n', '--adjustment'},
    'timeout': {'-s', '--signal', '-k', '--kill-after'},
    'sudo': {'-u', '--user', '-g', '--group', '-h', '--host', '-p', '--prompt', '-C', '--close-from', '-D',
             '--chdir', '-r', '--role', '-t', '--type', '-T', '--command-timeout', '-U', '--other-user'},
}
# Owned-subject providers allowed to do their job's first engine build instead of reusing an earlier one.
INITIAL_PROVIDERS = {('agent_browser_e2e.yml', 'browser-e2e', 'Build fresh owned browser benchmark subject (dev)')}
ASSIGNMENT = re.compile(r'([A-Za-z_]\w*)=(.*)', re.S)
SHELL_SEPARATORS = {';', ';;', '&', '&&', '|', '||', '|&', '(', ')'}
SHELL_OPENERS = {'if', 'while', 'until', 'for', 'case', 'select'}
SHELL_CLOSERS = {'fi', 'done', 'esac'}
SHELL_KEYWORDS = SHELL_OPENERS | SHELL_CLOSERS | {'!', '{', '}', 'then', 'else', 'elif', 'do', 'time'}
GITHUB_FILE = re.compile(r'GITHUB_(?:ENV|PATH)\b')
CargoCommand = collections.namedtuple('CargoCommand', 'command flags env unconditional after')
Build = collections.namedtuple('Build', 'command flags key unconditional after')
# Suite order of the platform job's launcher smokes, as it was before they reused the integration build.
PLATFORM_SMOKE_ORDER = [
    ('Run workspace integration tests (Windows)', 'Smoke test the native CLI launcher (Windows)'),
    ('Run workspace integration tests (macOS)', 'Smoke test the native CLI launcher (macOS and Linux ARM)'),
    ('Run workspace library tests (Linux ARM)', 'Smoke test the native CLI launcher (macOS and Linux ARM)'),
    ('Compile workspace integration tests (macOS and Linux ARM)', 'Smoke test the native CLI launcher (macOS and Linux ARM)'),
    ('Smoke test the native CLI launcher (macOS and Linux ARM)', 'Run workspace integration tests (Linux ARM)'),
]
# `cargo test` target selections; without any, it builds every target, library tests included.
CARGO_TARGET_SELECTION = ('--lib', '--bins', '--bin', '--examples', '--example', '--tests', '--test',
                          '--benches', '--bench', '--all-targets', '--doc')


def logical_lines(run):
    """Lines of a run block with backslash-newline continuations joined, as bash reads them."""
    lines, pending = [], ''
    for line in run.splitlines():
        if (len(line) - len(line.rstrip('\\'))) % 2:
            pending += line[:-1]
        else:
            lines.append(pending + line)
            pending = ''
    return lines + [pending] if pending else lines


def shell_set(args, pipefail, errexit):
    """Apply `set` options such as -e, +e, -o pipefail and -eo pipefail to (pipefail, errexit)."""
    for index, option in enumerate(args):
        if re.fullmatch(r'[-+][a-zA-Z]+', option):
            if 'e' in option[1:]:
                errexit = option[0] == '-'
            if option.endswith('o') and index + 1 < len(args) and args[index + 1] in ('pipefail', 'errexit'):
                pipefail, errexit = ((option[0] == '-', errexit) if args[index + 1] == 'pipefail'
                                     else (pipefail, option[0] == '-'))
    return pipefail, errexit


def shell_commands(run, pipefail=False):
    """Yield (tokens, unconditional, after) for each simple command of a bash run block.

    A command is unconditional when its failure stops the step: errexit is on, it is not inside
    if/while/until/for/case or negated, does not follow && or ||, is not followed by && || or &,
    and, unless pipefail is set, is not followed by a pipe. `after` holds the yield indices of the
    earlier commands that must have succeeded for this one to run: the members of its && chain
    before it, as long as no || came first, each not negated and, unless pipefail is set, last in
    its pipeline. A line ending in && || or | continues on the next line.
    """
    depth, errexit, count, previous, current = 0, True, 0, ';', []
    chain, pipeline, broken = [], [], False  # guaranteed chain members, the open pipeline, chain met ||
    for line in logical_lines(run):
        line = re.sub(r'\$\{\{\s*(.*?)\s*\}\}', lambda m: '${{' + m.group(1).replace(' ', '') + '}}', line)
        lexer = shlex.shlex(line, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        try:
            tokens = list(lexer)
        except ValueError:
            continue
        if not tokens:
            continue
        for token in tokens + ([] if tokens[-1] in ('&&', '||', '|', '|&') else [';']):
            if token not in SHELL_SEPARATORS:
                current.append(token)
                continue
            negated = False
            while current and current[0] in SHELL_KEYWORDS:
                keyword = current.pop(0)
                depth += (keyword in SHELL_OPENERS) - (keyword in SHELL_CLOSERS)
                negated |= keyword == '!'
                if keyword == 'time' and current[:1] == ['-p']:
                    current.pop(0)
            if current and current[0] == 'set':
                pipefail, errexit = shell_set(current[1:], pipefail, errexit)
            if current:
                yield current, (errexit and depth == 0 and not negated and previous not in ('&&', '||')
                                and token not in ('&&', '||', '&') and (pipefail or token not in ('|', '|&'))), tuple(chain)
                pipeline.append((count, negated))
                count += 1
            if token == '&&' and pipeline and not broken and not any(flag for _, flag in pipeline):
                chain, pipeline = chain + [index for index, _ in (pipeline if pipefail else pipeline[-1:])], []
            elif token not in ('|', '|&'):
                chain, pipeline, broken = [], [], token == '||' or (token == '&&' and broken)
            previous, current = token, []


def cargo_flags(args):
    """Map each cargo flag to its values (True for switches); `-Zname` is recorded as -Z name."""
    flags, index = {}, 0
    while index < len(args):
        token = args[index]
        name, has_value, value = token.partition('=')
        if token.startswith('-Z') and len(token) > 2:
            flags.setdefault('-Z', []).append(token[2:])
        elif has_value and name in CARGO_VALUE_FLAGS:
            flags.setdefault(name, []).append(value)
        elif token in CARGO_VALUE_FLAGS:
            index += 1
            flags.setdefault(token, []).append(args[index] if index < len(args) else '')
        else:
            flags.setdefault(token, []).append(True)
        index += 1
    return flags


def command_start(tokens):
    """Return (index, env, wrappers, unsupported) for the command word of a simple command.

    The command word follows NAME=value prefixes and COMMAND_WRAPPERS with their options (`timeout`
    also takes a duration); index is None when there is none. env holds what the prefixes, `env
    NAME=value` and `env -u NAME` (as None) set for it; unsupported lists other `env` options.
    """
    index, env, wrappers, unsupported = 0, {}, [], []
    while index < len(tokens):
        token, match = tokens[index], ASSIGNMENT.fullmatch(tokens[index])
        if match and wrappers[-1:] in ([], ['env']):
            env[match.group(1)] = match.group(2)
            index += 1
            continue
        if token not in COMMAND_WRAPPERS:
            return index, env, wrappers, unsupported
        wrappers.append(token)
        index += 1
        while index < len(tokens) and tokens[index].startswith('-'):
            option, index = tokens[index], index + 1
            if option == '--':
                break
            name, has_value, value = option.partition('=')
            takes_value = name in COMMAND_WRAPPERS[token] and not has_value
            if token == 'env' and takes_value:
                env[tokens[index] if index < len(tokens) else ''] = None
            elif token == 'env' and name in COMMAND_WRAPPERS['env']:
                env[value] = None
            elif token == 'env':
                unsupported.append(option)
            index += takes_value
        index += token == 'timeout'  # the duration
    return None, env, wrappers, unsupported


def cargo_invocations(run, pipefail=False):
    """Return a CargoCommand for each `cargo test`/`cargo build` command of a bash run block.

    cargo counts only as the command word (see command_start), never as an argument such as in
    `echo cargo test`. env holds what the run block sets before the command: `export NAME=value`,
    `unset NAME` (recorded as None), bare upper-case `NAME=value` (lower-case names are shell locals,
    not environment), the inline `NAME=value cargo ...` prefix and an `env` wrapper's settings.
    after holds the indices of earlier invocations that its && chain guarantees succeeded.
    """
    invocations, block_env, positions = [], {}, {}
    for index, (tokens, unconditional, after) in enumerate(shell_commands(run, pipefail)):
        assignments = [ASSIGNMENT.fullmatch(token) for token in tokens]
        if tokens[0] == 'export':
            block_env.update(match.groups() for match in assignments[1:] if match)
        elif tokens[0] == 'unset':
            block_env.update((name, None) for name in tokens[1:] if re.fullmatch(r'[A-Za-z_]\w*', name))
        elif all(assignments):
            block_env.update(match.groups() for match in assignments if match.group(1).isupper())
        else:
            start, command_env, wrappers, unsupported = command_start(tokens)
            if start is None or tokens[start] != 'cargo':
                continue
            if unsupported:
                raise ValueError(f"unsupported env option before cargo: {' '.join(tokens)}")
            env = {**block_env, **command_env}
            args, global_args = tokens[start + 1:], []
            while args and args[0].startswith(('+', '-')):  # toolchain override and global flags
                global_args.append(args.pop(0))
                if global_args[-1] in CARGO_VALUE_FLAGS and args:
                    global_args.append(args.pop(0))
            end = next((i for i, token in enumerate(args) if token == '--' or token.startswith(('<', '>'))), len(args))
            if 0 < end < len(args) and args[end].startswith(('<', '>')) and args[end - 1].isdigit():
                end -= 1  # file descriptor of a redirection such as 2>&1
            if args[:end] and args[0] in ('test', 'build'):
                flags = cargo_flags([arg for arg in global_args if not arg.startswith('+')] + args[1:end])
                flags.update({'+toolchain': [arg for arg in global_args if arg.startswith('+')]} if global_args else {})
                flags.update({'sudo': [True]} if 'sudo' in wrappers else {})
                positions[index] = len(invocations)
                invocations.append(CargoCommand(args[0], flags, env, unconditional,
                                                tuple(positions[i] for i in after if i in positions)))
    return invocations


def printf_output(fmt, values):
    """bash printf with only %s and %%, or None for other conversions."""
    if re.search(r'%(?![s%])', fmt):
        return None
    output, values = '', list(values)
    while True:
        for piece in re.split(r'(%s|%%)', fmt):
            if piece == '%s':
                output += values.pop(0) if values else ''
            else:
                output += '%' if piece == '%%' else piece.replace('\\n', '\n').replace('\\t', '\t')
        if not values or '%s' not in fmt:
            return output


def github_file_writes(run):
    """Return ([(file, line)], unrecognised lines) for $GITHUB_ENV/$GITHUB_PATH writes of a run block.

    Recognised: bash `echo`/`printf ... >> "$GITHUB_ENV"` (printf with %s and %% only) and PowerShell
    `"NAME=value" >> $env:GITHUB_ENV` or `Add-Content [-Path] $env:GITHUB_ENV [-Value] "NAME=value"`.
    """
    writes, unrecognised = [], []
    for line in logical_lines(run):
        if not GITHUB_FILE.search(line):
            continue
        found = []
        for tokens, _, _ in shell_commands(line):
            redirect = next((i for i, token in enumerate(tokens) if token in ('>', '>>')), None)
            target = tokens[redirect + 1] if redirect is not None and redirect + 1 < len(tokens) else ''
            content = None
            if tokens[0] == 'echo' and GITHUB_FILE.search(target):
                options = [arg for arg in tokens[1:redirect] if re.fullmatch(r'-[neE]+', arg)]
                content = ' '.join(tokens[1 + len(options):redirect])
                content = content.replace('\\n', '\n') if any('e' in option for option in options) else content
            elif tokens[0] == 'printf' and GITHUB_FILE.search(target) and redirect > 1:
                content = printf_output(tokens[1], tokens[2:redirect])
            elif redirect == 1 and target.startswith('$env:GITHUB_'):
                content = tokens[0]
            elif tokens[0].lower() == 'add-content':
                params = [token for token in tokens[1:] if not token.startswith('-')]
                if len(params) == 2 and params[0].startswith('$env:GITHUB_'):
                    target, content = params
            if content is not None:
                kind = 'GITHUB_PATH' if 'GITHUB_PATH' in target else 'GITHUB_ENV'
                found.extend((kind, entry) for entry in content.splitlines() if entry)
        if not found or any(kind == 'GITHUB_ENV' and not ASSIGNMENT.fullmatch(entry) for kind, entry in found):
            unrecognised.append(line.strip())
        else:
            writes.extend(found)
    return writes, unrecognised


def step_runs_on(condition, os_name):
    """Evaluate the matrix.os step conditions used by the engine workflows; anything else is unsupported."""
    if condition is None:
        return True
    text = str(condition).strip()
    if text.startswith('${{') and text.endswith('}}'):
        text = text[3:-2].strip()
    result = True
    for term in (part.strip() for part in text.split('&&')):
        if term == 'success()':
            continue
        match = re.fullmatch(r"(!?)\s*startsWith\(matrix\.os, '([\w-]+)'\)", term)
        if not match:
            raise ValueError(f'unsupported condition on a build-relevant step: {condition!r}')
        result = result and os_name.startswith(match.group(2)) != bool(match.group(1))
    return result


def job_oses(job):
    return [entry['os'] for entry in job.get('strategy', {}).get('matrix', {}).get('include', [])] or [str(job.get('runs-on'))]


def string_env(values):
    return {key: str(value) for key, value in (values or {}).items()}


def build_steps(workflow, job, os_name):
    """Yield (step, run, subjects used, [Build]) for a job's steps on os_name.

    A cargo command's build key combines its package selection, the flags in CARGO_BUILD_FLAGS, its
    working and target directories, and its env. That env is workflow and job env, then earlier
    $GITHUB_ENV/$GITHUB_PATH writes, then step env, then the run block's assignments. Unset,
    runtime-only and target-directory variables are dropped from it.
    """
    env = {**string_env(workflow.get('env')), **string_env(job.get('env'))}
    defaults = [(source.get('defaults') or {}).get('run', {}).get('working-directory') for source in (job, workflow)]
    runs_cargo = any(cargo_invocations(step.get('run', '')) for step in job.get('steps', []))
    for step in job.get('steps', []):
        run = step.get('run', '')
        bash = step.get('shell') == 'bash' or (step.get('shell') is None and not os_name.startswith('windows'))
        commands = cargo_invocations(run, pipefail=step.get('shell') == 'bash')
        used, (writes, unrecognised) = set(OWNED_SUBJECT.findall(run)), github_file_writes(run)
        if not (commands or used or writes or unrecognised) or not step_runs_on(step.get('if'), os_name):
            continue
        if unrecognised and runs_cargo:
            raise ValueError(f"unrecognised $GITHUB_ENV/$GITHUB_PATH write in {step.get('name')}: {unrecognised[0]}")
        cwd = step.get('working-directory') or next((path for path in defaults if path), '.')
        builds = []
        for command in commands:
            merged = {**env, **string_env(step.get('env')), **command.env}
            target_dir = (command.flags.get('--target-dir') or [None])[-1] or next(
                (merged[name] for name in TARGET_DIR_ENV if merged.get(name) is not None), 'target')
            build_env = tuple(sorted((key, value) for key, value in merged.items() if value is not None
                                     and key not in RUNTIME_ONLY_ENV and key not in TARGET_DIR_ENV))
            packages = tuple(sorted(command.flags.get('-p', []) + command.flags.get('--package', [])))
            flags = tuple((name, tuple(map(str, command.flags.get(name, [])))) for name in CARGO_BUILD_FLAGS)
            builds.append(Build(command.command, command.flags, (packages, flags, cwd, target_dir, build_env),
                                command.unconditional and bash, command.after if bash else ()))
        yield step, run, used, builds
        for kind, entry in writes:
            if kind == 'GITHUB_PATH':
                env['PATH'] = entry + ':' + env.get('PATH', '$PATH')
            else:
                env.update([ASSIGNMENT.fullmatch(entry).groups()])


def owned_subject_violations(text, workflow_name):
    """Owned subjects must come from the workspace integration-test build, never a separate `cargo build`.

    `cargo build` drops dev-dependency features, so it recompiles refact-lsp next to the integration
    build. A provider step runs `cargo test --workspace --test ... --no-run` (a no-op once that build
    is fresh) and checks the binary with `test -x`. It must follow an earlier step on the same OS that
    builds the same key and `--test` selection, unless INITIAL_PROVIDERS names it and it is the job's
    first engine cargo step. Credit comes only from unconditional cargo commands.
    """
    import yaml
    workflow = yaml.safe_load(text)
    violations = []
    for job_name, job in workflow['jobs'].items():
        for os_name in job_oses(job):
            steps = list(build_steps(workflow, job, os_name))
            subjects = {name for _, _, used, _ in steps for name in used}
            provided, built, cargo_seen = set(), set(), False
            for step, run, used, builds in steps:
                label = f"{job_name}/{step.get('name', '?')} on {os_name}"
                for build in builds:
                    if build.command == 'build':
                        only_other_targets = any(build.flags.get(name) for name in ('--lib', '--example', '--test', '--bench'))
                        bins = set(build.flags.get('--bin', [])) or (
                            set() if only_other_targets and not build.flags.get('--bins') else subjects)
                        for name in sorted(bins & subjects):
                            violations.append(f'{label}: cargo build recompiles owned subject {name}')
                    elif (build.flags.get('--workspace') and build.flags.get('--test') and build.flags.get('--no-run')
                          and build.unconditional and re.search(r'(?m)^\s*test -x ', run)):
                        if (workflow_name, job_name, step.get('name')) in INITIAL_PROVIDERS:
                            if cargo_seen:
                                violations.append(f'{label}: initial provider is not the first engine cargo step of its job')
                        elif (build.key, tuple(sorted(build.flags['--test']))) not in built:
                            violations.append(f'{label}: reuse-only provider would compile the integration build '
                                              'itself; no earlier unconditional step on this OS builds the same key')
                        provided |= used
                built.update((build.key, tuple(sorted(build.flags['--test']))) for build in builds
                             if build.command == 'test' and build.flags.get('--test') and build.unconditional)
                cargo_seen |= bool(builds)
                for name in sorted(used - provided):
                    violations.append(f'{label}: uses {name} before a workspace integration-test build provides and checks it')
    for name, job_name, step_name in sorted(INITIAL_PROVIDERS):
        steps = workflow['jobs'].get(job_name, {}).get('steps', []) if name == workflow_name else None
        if steps is not None and not any(step.get('name') == step_name for step in steps):
            violations.append(f'{job_name}/{step_name}: allowlisted initial provider not found')
    return violations


def cargo_resolution_violations(text, workflow_name=None):
    """Every engine `cargo test` in a job must share one build key per package selection and OS.

    Without --workspace, Cargo unifies features for the root package only. Build scripts track env such as
    REFACT_GUI_DIR, OPENSSL_STATIC, PATH and GITHUB_SHA. A changed key recompiles refact-lsp.
    """
    import yaml
    workflow = yaml.safe_load(text)
    violations = []
    for job_name, job in workflow['jobs'].items():
        for os_name in job_oses(job):
            groups = {}
            for step, _, _, builds in build_steps(workflow, job, os_name):
                label = f"{job_name}/{step.get('name', '?')} on {os_name}"
                for build in builds:
                    if build.command != 'test':
                        continue
                    if not build.key[0] and not build.flags.get('--workspace'):
                        violations.append(f'{label}: engine cargo test without --workspace')
                    first = groups.setdefault(build.key[0], (build.key[1:], label))
                    if first[0] != build.key[1:]:
                        violations.append(f'{label}: cargo build key (flags, directories or env) differs from {first[1]}')
    return violations


def jobs_override(flag):
    """Whether a parsed cargo flag sets the job count (`--jobs N`, `--jobs=N`, `-j N`, `-jN`)."""
    return flag in ('--jobs', '-j') or flag.startswith(('--jobs=', '-j'))


def refact_app_tests():
    """refact-app's declared [[test]] targets. They link refact-app, so the plain refact-lsp library."""
    import tomllib
    manifest = tomllib.loads((ci.ROOT / 'refact-agent/engine/crates/refact-app/Cargo.toml').read_text())
    return {test['name'] for test in manifest.get('test', [])}


def library_build_order_violations(text, workflow_name=None):
    """A workspace library-test build must follow a same-OS workspace integration-test build of its key.

    Both builds compile the plain refact-lsp library, identically, and add their own test harnesses.
    Run first, the integration-test build compiles that library alone. A library-test build (`--lib`,
    `--tests`, `--all-targets` or no target selection) without that predecessor compiles the library
    next to refact-lsp's library-test harness, and together they exhaust a 16 GB runner. Credit comes
    only from a `cargo test --workspace` with the identical build key whose `--test` selection builds
    the library: `'*'` or one of refact_app_tests(). It must be unconditional in an earlier step or
    earlier in the same step, or precede the library-test build in its && chain.
    """
    import yaml
    workflow = yaml.safe_load(text)
    warming = {'*'} | refact_app_tests()

    def warms(build):
        return (build.command == 'test' and bool(build.flags.get('--workspace'))
                and bool(set(build.flags.get('--test', [])) & warming))

    violations = []
    for job_name, job in workflow['jobs'].items():
        for os_name in job_oses(job):
            built = set()
            for step, _, _, builds in build_steps(workflow, job, os_name):
                label = f"{job_name}/{step.get('name', '?')} on {os_name}"
                for build in builds:
                    if build.command != 'test' or not build.flags.get('--workspace'):
                        continue
                    selected = {name for name in CARGO_TARGET_SELECTION if build.flags.get(name)}
                    library_tests = not selected or bool(selected & {'--lib', '--tests', '--all-targets'})
                    chained = {builds[index].key for index in build.after if warms(builds[index])}
                    if library_tests and build.key not in built | chained:
                        violations.append(f'{label}: workspace library-test build with no earlier workspace '
                                          'integration-test build of the same key on this OS that builds refact-app '
                                          "tests compiles the plain library next to refact-lsp's library-test harness")
                    if warms(build) and build.unconditional:
                        built.add(build.key)
    return violations


def platform_smoke_order_violations(text, workflow_name='agent_engine_check.yml'):
    """The per-OS launcher smokes keep the platform job's suite order (see PLATFORM_SMOKE_ORDER)."""
    import yaml
    if workflow_name != 'agent_engine_check.yml':
        return []
    names = [step.get('name') for step in yaml.safe_load(text)['jobs'].get('platform-tests', {}).get('steps', [])]
    violations = []
    for first, then in PLATFORM_SMOKE_ORDER:
        missing = [name for name in (first, then) if name not in names]
        violations.extend(f'missing step: {name}' for name in missing)
        if not missing and names.index(first) > names.index(then):
            violations.append(f'{then} must follow {first}')
    return violations


def move_step(text, name, above):
    """Return workflow text with the step named `name` moved directly above the step named `above`."""
    blocks = re.split(r'(?m)^(?=      - )', text)
    block = blocks.pop(next(i for i, block in enumerate(blocks) if block.startswith(f'      - name: {name}\n')))
    blocks.insert(next(i for i, block in enumerate(blocks) if block.startswith(f'      - name: {above}\n')), block)
    return ''.join(blocks)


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

    def test_blocked_lanes_name_their_job_result(self):
        data = ci.load_inventory()
        needs = {lane: {'result': 'success'} for lane in data['required_jobs']}
        self.assertTrue(all('reason' not in r for r in ci.qualification(data, needs)))
        lane = 'engine'
        for result, reason in [('failure', "job result 'failure'"), ('cancelled', "job result 'cancelled'"),
                               (None, 'job reported no result')]:
            rows = {r['id']: r for r in ci.qualification(data, {**needs, lane: {'result': result}})}
            self.assertEqual(rows[lane], {'id': lane, 'status': 'BLOCKED', 'reason': reason})
        # A platform job no hosted runner acquired ends the engine lane 'abandoned' (runs 48081771042,
        # 48102665697): blocked, and the report says nothing ran there.
        rows = {r['id']: r for r in ci.qualification(data, {**needs, lane: {'result': 'abandoned'}})}
        self.assertEqual(rows[lane]['status'], 'BLOCKED')
        self.assertIn('without running it', rows[lane]['reason'])
        self.assertIn('all Tests jobs', rows[lane]['reason'])
        self.assertIn('same run attempt', rows[lane]['reason'])
        self.assertTrue(all(rows[other]['status'] == 'PASS' for other in needs if other != lane))

    def test_qualification_logs_abandoned_lane_and_other_failures(self):
        needs = {lane: {'result': 'success'} for lane in ci.load_inventory()['required_jobs']}
        needs['engine']['result'] = 'abandoned'
        needs['gui']['result'] = 'failure'
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'qualification.json'
            with unittest.mock.patch.object(subprocess, 'check_output', return_value='a' * 40), \
                    contextlib.redirect_stderr(io.StringIO()) as log:
                code = ci.main(['--source-sha', 'a' * 40, '--toolchain', '1.90.0', '--node-version', '22.23.4',
                                '--needs-json', json.dumps(needs), '--reports-dir', directory, '--report', str(path)])
            self.assertEqual(code, 1)
            report = json.loads(path.read_text())
            self.assertEqual(report['status'], 'BLOCKED')
            rows = {row['id']: row for row in report['results']}
            for lane in ('engine', 'gui'):
                self.assertIn(f"{lane}: {rows[lane]['reason']}", log.getvalue())
            self.assertNotIn('performance:', log.getvalue())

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

    @unittest.mock.patch.dict(os.environ, GITHUB_RUN_ID='123', GITHUB_RUN_ATTEMPT='2')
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
            for key, stale in [('run_id', '122'), ('run_attempt', '1')]:
                with self.subTest(key=key):
                    path.write_text(json.dumps({**report, key: stale}))
                    rows = ci.collect_results(data, needs, temporary, 'a' * 40, 'b' * 64, inputs)
                    self.assertEqual(rows[0]['status'], 'PASS')
                    self.assertEqual(rows[1]['status'], 'BLOCKED')

    def test_rust_output_requires_execution(self):
        self.assertTrue(ci.test_output_valid('test result: ok. 12 passed; 0 failed'))
        self.assertFalse(ci.test_output_valid('test result: ok. 0 passed; 0 failed'))
        self.assertFalse(ci.test_output_valid('skipped: set REFACT_BROWSER_E2E=1\ntest result: ok. 12 passed'))
        self.assertFalse(ci.test_output_valid('compilation finished'))

    def test_daemon_e2e_requires_exact_named_passes(self):
        count = len(ci.DAEMON_E2E_TESTS)
        lines = ['test daemon_e2e::' + name + ' ... ok' for name in ci.DAEMON_E2E_TESTS]
        summary = (f'test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 321 filtered out; '
                   'finished in 123.45s')
        complete = '\n'.join([f'running {count} tests', *lines, '', summary, ''])
        self.assertEqual(len(set(ci.DAEMON_E2E_TESTS)), count)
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
        passed = f'{count} passed'
        for before, after in [(passed, '0 passed'), (passed, f'{count - 1} passed'),
                              (passed, f'{count + 1} passed'), ('0 failed', '1 failed'),
                              ('0 ignored', '1 ignored')]:
            with self.subTest(after=after):
                self.assertFalse(ci.daemon_e2e_output_valid(complete.replace(before, after)))

    def test_daemon_e2e_registration_requires_owned_runner(self):
        import re
        directory = ci.ROOT / 'refact-agent/engine/crates/refact-app/tests/it'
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
        compile_step = next(step for step in steps if step.get('name') == 'Compile workspace integration tests')
        build = next(step for step in steps if step.get('name') == 'Build refact daemon binary')
        run = next(step for step in steps if step.get('name') == 'Run daemon E2E suite')
        self.assertLess(steps.index(compile_step), steps.index(build))
        self.assertLess(steps.index(build), steps.index(run))
        self.assertIn("cargo test --workspace --profile ci-test --test '*' --no-run", compile_step['run'])
        # The daemon binary is the integration build's own artifact: a no-op unless it is stale.
        self.assertEqual(build['run'], 'export GITHUB_SHA="$REFACT_SOURCE_SHA"\n'
                         "cargo test --locked --workspace --profile ci-test --test '*' --no-run\n"
                         'test -x target/ci-test/refact\n')
        self.assertIn('--workspace', daemon_command)
        self.assertIn('set -o pipefail', run['run'])
        self.assertIn('REFACT_DAEMON_E2E=1 PYTHON3=python3 cargo test --workspace --profile ci-test --test it -- '
                      'daemon_e2e:: --ignored --nocapture --test-threads=1 2>&1 | tee daemon-output.txt\n'
                      'python ../../tools/dev/ci_tests.py verify-daemon-e2e daemon-output.txt\n', run['run'])
        for step in [build, run]:
            self.assertNotIn('if', step)
            self.assertNotIn('continue-on-error', step)

    def test_workspace_doctests_serialize_live_chrome_without_filtering(self):
        import yaml
        entry = next(e for e in ci.load_inventory()['entries'] if e['id'] == 'engine-reusable')
        workflow = yaml.safe_load((ci.ROOT / entry['source']).read_text())
        step = next(s for s in workflow['jobs']['check']['steps']
                    if s.get('name') == 'Run workspace documentation tests')
        command = ['cargo', 'test', '--workspace', '--profile', 'ci-test', '--doc', '--', '--test-threads=1']
        self.assertNotIn('if', step)
        self.assertNotIn('continue-on-error', step)
        self.assertEqual(step['run'].splitlines()[-3:], [
            'set -o pipefail',
            ' '.join(command) + ' 2>&1 | tee doc-output.txt',
            'python ../../tools/dev/ci_tests.py verify-output doc-output.txt',
        ])
        self.assertEqual([cmd for cmd in entry['commands'] if '--doc' in cmd], [command])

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

    def test_owned_subjects_reuse_the_workspace_integration_build(self):
        for name in ENGINE_WORKFLOWS:
            with self.subTest(workflow=name):
                self.assertEqual(owned_subject_violations((ci.ROOT / '.github/workflows' / name).read_text(), name), [])

    def test_engine_cargo_tests_share_one_workspace_resolution_per_job(self):
        import yaml
        workflows = {}
        for name in ENGINE_WORKFLOWS:
            text = (ci.ROOT / '.github/workflows' / name).read_text()
            workflows[name] = yaml.safe_load(text)
            with self.subTest(workflow=name):
                self.assertEqual(cargo_resolution_violations(text, name), [])
        # Daemon and browser suites run the `it` integration test with the resolution that built their subjects.
        for name, job, step_name in [('agent_engine_check.yml', 'check', 'Run daemon E2E suite'),
                                     ('agent_browser_e2e.yml', 'browser-e2e', 'Build fresh owned browser benchmark subject (dev)'),
                                     ('agent_browser_e2e.yml', 'browser-e2e', 'Run browser E2E suite'),
                                     ('agent_browser_e2e.yml', 'browser-e2e', 'Run browser differentiators suite')]:
            step = next(s for s in workflows[name]['jobs'][job]['steps'] if s.get('name') == step_name)
            [invocation] = cargo_invocations(step['run'])
            self.assertEqual((invocation.command, invocation.flags.get('--test'), invocation.flags.get('--workspace')),
                             ('test', ['it'], [True]), step_name)

    def test_platform_cli_launcher_smoke_reuses_each_os_integration_build(self):
        import yaml
        text = (ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text()
        # macOS and Linux ARM compile their integration tests before their library tests, so the smoke
        # stays a bounded no-op on Linux ARM too, while the suites keep their order.
        self.assertEqual(platform_smoke_order_violations(text), [])
        job = yaml.safe_load(text)['jobs']['platform-tests']
        for os_name in job_oses(job):
            smokes = [step for step in job['steps'] if step.get('name', '').startswith('Smoke test the native CLI launcher')
                      and step_runs_on(step.get('if'), os_name)]
            self.assertEqual(len(smokes), 1, os_name)
            self.assertEqual(smokes[0]['timeout-minutes'], 45)
            self.assertNotIn('continue-on-error', smokes[0])
            self.assertTrue(smokes[0]['run'].endswith('test -x "$binary"\n'
                                                      'python tests/test_cli_launcher_smoke.py "$binary"\n'), os_name)

    def test_build_reuse_guards_reject_redundant_engine_rebuilds(self):
        texts = {name: (ci.ROOT / '.github/workflows' / name).read_text() for name in ENGINE_WORKFLOWS}
        check, browser = 'agent_engine_check.yml', 'agent_browser_e2e.yml'

        def replace(*pairs):
            def mutate(text):
                for before, after in pairs:
                    self.assertEqual(text.count(before), 1, before)
                    text = text.replace(before, after)
                return text
            return mutate

        arm_compile = 'Compile workspace integration tests (macOS and Linux ARM)'
        arm_line = "cargo test --workspace --profile ci-test --test '*' --target ${{ matrix.target }} --no-run\n"
        arm_if = "${{ !startsWith(matrix.os, 'windows') }}"
        arm_env = f"name: {arm_compile}\n        if: {arm_if}\n        timeout-minutes: 120\n        env:\n"
        windows_smoke = 'Smoke test the native CLI launcher (Windows)'
        windows_env = (f"name: {windows_smoke}\n        if: startsWith(matrix.os, 'windows')\n"
                       "        timeout-minutes: 45\n        env:\n")
        browser_e2e = ('export GITHUB_SHA="$REFACT_SOURCE_SHA"\n          set -o pipefail\n'
                       '          xvfb-run -a cargo test --workspace --test it -- browser_e2e::')
        differentiators = '          xvfb-run -a cargo test --workspace --test it -- browser_differentiators::'
        browser_job_env = '    env:\n      CARGO_BUILD_JOBS: "2"\n    steps:\n'
        benchmark = '          set -o pipefail\n          evidence="$GITHUB_WORKSPACE/.refact/verification/'
        unix_smoke = ("cargo test --locked --workspace --profile ci-test --test '*' --target ${{ matrix.target }} --no-run\n"
                      '          binary="target/${{ matrix.target }}/ci-test/refact"\n')
        check_test_line = "          cargo test --workspace --profile ci-test --test '*' --no-run\n"
        check_compile = ('      - name: Compile workspace integration tests\n        timeout-minutes: 120\n        shell: bash\n'
                         '        run: |\n          export GITHUB_SHA="$REFACT_SOURCE_SHA"\n' + check_test_line + '\n')
        check_lib_compile = '          cargo test --workspace --profile ci-test --lib --no-run\n'
        check_lib_compile_step = ('      - name: Compile workspace library tests\n        timeout-minutes: 120\n        shell: bash\n'
                                  '        run: |\n          export GITHUB_SHA="$REFACT_SOURCE_SHA"\n' + check_lib_compile + '\n')
        check_lib_run = '          cargo test --workspace --profile ci-test --lib 2>&1 | tee test-output.txt\n'
        mutations = [
            ('daemon binary from cargo build', owned_subject_violations, check, replace((
                "cargo test --locked --workspace --profile ci-test --test '*' --no-run\n          test -x target/ci-test/refact\n",
                'cargo build --bin refact --profile ci-test\n'))),
            ('tool-job subject from cargo build', owned_subject_violations, check, replace((
                "cargo test --locked --workspace --profile ci-test --test '*' --no-run\n          test -x target/ci-test/refact-lsp\n",
                'cargo build --locked --bin refact-lsp --profile ci-test\n'))),
            ('smoke without test -x', owned_subject_violations, check,
             replace(('ci-test/refact"\n          test -x "$binary"\n', 'ci-test/refact"\n'))),
            ('daemon binary provider only echoes cargo', owned_subject_violations, check, replace((
                "cargo test --locked --workspace --profile ci-test --test '*' --no-run\n          test -x target/ci-test/refact\n",
                "echo cargo test --locked --workspace --profile ci-test --test '*' --no-run\n          test -x target/ci-test/refact\n"))),
            ('benchmark subject from cargo build', owned_subject_violations, browser,
             replace(('cargo test --locked --workspace --test it --no-run\n', 'cargo build --locked --bin refact-lsp\n'))),
            # Reuse-only providers: the ARM smoke would compile the cold integration build under its timeout.
            ('ARM precompile runs on macOS only', owned_subject_violations, check,
             replace((arm_env, arm_env.replace(arm_if, "startsWith(matrix.os, 'macos')")))),
            ('ARM precompile deleted', owned_subject_violations, check,
             lambda text: re.sub(rf'(?ms)^      - name: {re.escape(arm_compile)}\n.*?(?=^      - )', '', text, count=1)),
            ('ARM precompile into another target dir', owned_subject_violations, check,
             replace((arm_line, arm_line.replace(' --no-run', ' --target-dir "$RUNNER_TEMP/x" --no-run')))),
            ('ARM precompile with CARGO_TARGET_DIR', owned_subject_violations, check,
             replace((arm_env, arm_env + '          CARGO_TARGET_DIR: target-arm\n'))),
            ('ARM precompile on another toolchain', owned_subject_violations, check,
             replace((arm_line, arm_line.replace('cargo test', 'cargo +nightly test')))),
            ('ARM precompile with --config', owned_subject_violations, check,
             replace((arm_line, arm_line.replace(' --no-run', " --config 'profile.ci-test.debug=1' --no-run")))),
            ('ARM precompile with -Z', owned_subject_violations, check,
             replace((arm_line, arm_line.replace('cargo test', 'cargo -Zunstable-options test')))),
            ('ARM precompile with --manifest-path', owned_subject_violations, check,
             replace((arm_line, arm_line.replace(' --no-run', ' --manifest-path crates/refact-app/Cargo.toml --no-run')))),
            ('ARM precompile only if the launcher is missing', owned_subject_violations, check, replace((
                arm_line, 'if [[ ! -x target/${{ matrix.target }}/ci-test/refact ]]; then ' + arm_line[:-1] + '; fi\n'))),
            ('ARM precompile inside a multi-line if', owned_subject_violations, check, replace((
                arm_line, 'if [[ -n "$CI" ]]; then\n            ' + arm_line + '          fi\n'))),
            ('ARM precompile behind &&', owned_subject_violations, check,
             replace((arm_line, '[[ -n "$CI" ]] && ' + arm_line))),
            ('ARM precompile failure ignored', owned_subject_violations, check,
             replace((arm_line, arm_line[:-1] + ' || true\n'))),
            ('Windows smoke above the Windows integration build', owned_subject_violations, check,
             lambda text: move_step(text, windows_smoke, 'Compile workspace integration tests (Windows)')),
            ('daemon binary above the integration build', owned_subject_violations, check,
             lambda text: move_step(text, 'Build refact daemon binary', 'Compile workspace integration tests')),
            ('initial provider renamed', owned_subject_violations, browser, replace((
                'name: Build fresh owned browser benchmark subject (dev)\n', 'name: Build owned browser benchmark subject\n'))),
            ('initial provider after another engine cargo step', owned_subject_violations, browser,
             lambda text: move_step(text, 'Run owned Chrome discovery and network tests',
                                    'Build fresh owned browser benchmark subject (dev)')),
            ('Windows smoke writes RUSTFLAGS through PowerShell', owned_subject_violations, check, replace((
                f'      - name: {windows_smoke}\n',
                "      - name: Inject RUSTFLAGS\n        if: startsWith(matrix.os, 'windows')\n        shell: pwsh\n"
                "        run: '\"RUSTFLAGS=-C debuginfo=1\" >> $env:GITHUB_ENV'\n\n" + f'      - name: {windows_smoke}\n'))),
            ('benchmark appends an env file to GITHUB_ENV', owned_subject_violations, browser,
             replace((benchmark, '          cat ci.env >> "$GITHUB_ENV"\n' + benchmark))),
            # Directly above the Windows run step the smoke is still a no-op after the Windows compile
            # step (like the ARM layout), but it would reorder the suites.
            ('Windows smoke above the Windows integration run', platform_smoke_order_violations, check,
             lambda text: move_step(text, windows_smoke, 'Run workspace integration tests (Windows)')),
            ('Linux ARM library tests after the smoke', platform_smoke_order_violations, check,
             lambda text: move_step(text, 'Run workspace library tests (Linux ARM)', 'Run workspace integration tests (Linux ARM)')),
            ('daemon E2E without --workspace', cargo_resolution_violations, check, replace((
                'PYTHON3=python3 cargo test --workspace --profile ci-test --test it',
                'PYTHON3=python3 cargo test --profile ci-test --test it'))),
            ('Windows smoke without REFACT_GUI_DIR', cargo_resolution_violations, check, replace((
                windows_env + '          REFACT_GUI_DIR: ${{ github.workspace }}\\refact-agent\\gui\n', windows_env))),
            ('Windows smoke with OPENSSL_STATIC', cargo_resolution_violations, check,
             replace((windows_env, windows_env + '          OPENSSL_STATIC: "1"\n'))),
            ('unix smoke unsets OPENSSL_STATIC', cargo_resolution_violations, check,
             replace((unix_smoke, 'unset OPENSSL_STATIC\n          ' + unix_smoke))),
            ('browser E2E without --workspace', cargo_resolution_violations, browser, replace((
                'cargo test --workspace --test it -- browser_e2e::', 'cargo test --test it -- browser_e2e::'))),
            ('browser differentiators on another profile', cargo_resolution_violations, browser, replace((
                'cargo test --workspace --test it -- browser_differentiators::',
                'cargo test --workspace --profile ci-test --test it -- browser_differentiators::'))),
            ('browser E2E exports RUSTFLAGS', cargo_resolution_violations, browser, replace((
                browser_e2e, browser_e2e.replace('set -o pipefail', 'export RUSTFLAGS="-C debuginfo=1"\n          set -o pipefail')))),
            ('browser E2E assigns RUSTFLAGS', cargo_resolution_violations, browser, replace((
                browser_e2e, browser_e2e.replace('set -o pipefail', 'RUSTFLAGS="-C debuginfo=1"\n          set -o pipefail')))),
            ('browser differentiators continue a RUSTFLAGS line', cargo_resolution_violations, browser, replace((
                differentiators, '          RUSTFLAGS="-C debuginfo=1" \\\n' + differentiators))),
            ('browser job RUSTFLAGS unset by one suite', cargo_resolution_violations, browser, replace(
                (browser_job_env, browser_job_env.replace('    steps:', '      RUSTFLAGS: "-C debuginfo=1"\n    steps:')),
                (browser_e2e, browser_e2e.replace('set -o pipefail', 'unset RUSTFLAGS\n          set -o pipefail')))),
            ('benchmark writes RUSTFLAGS to GITHUB_ENV', cargo_resolution_violations, browser,
             replace((benchmark, '          echo "RUSTFLAGS=-C debuginfo=1" >> "$GITHUB_ENV"\n' + benchmark))),
            ('benchmark printf writes RUSTFLAGS to GITHUB_ENV', cargo_resolution_violations, browser,
             replace((benchmark, '          printf \'RUSTFLAGS=%s\\n\' "-C debuginfo=1" >> "$GITHUB_ENV"\n' + benchmark))),
            ('benchmark prepends to GITHUB_PATH', cargo_resolution_violations, browser,
             replace((benchmark, '          echo "$HOME/.local/bin" >> "$GITHUB_PATH"\n' + benchmark))),
        ]
        guards = (owned_subject_violations, cargo_resolution_violations, platform_smoke_order_violations,
                  library_build_order_violations)
        for label, guard, name, mutate in mutations:
            with self.subTest(mutation=label):
                mutated = mutate(texts[name])
                self.assertNotEqual(mutated, texts[name])
                self.assertEqual(guard(texts[name], name), [])
                try:
                    found = guard(mutated, name)
                except ValueError as error:  # unsupported shapes fail loudly
                    found = [str(error)]
                self.assertNotEqual(found, [])
        # Diagnostics-only env, a `success() &&` condition and env every step shares are not rebuilds.
        accepted = [
            ('Windows smoke with diagnostics env', check, replace(
                (windows_env, windows_env + '          CARGO_TERM_COLOR: always\n          RUST_BACKTRACE: "1"\n'))),
            ('browser E2E with NO_COLOR', browser,
             replace((browser_e2e, browser_e2e.replace('xvfb-run -a cargo', 'NO_COLOR=1 xvfb-run -a cargo')))),
            ('ARM precompile after success()', check, replace((
                arm_env, arm_env.replace(arm_if, "${{ success() && !startsWith(matrix.os, 'windows') }}")))),
            ('integration build earlier in the library compile step', check,
             replace((check_compile, ''), (check_lib_compile, check_test_line + check_lib_compile))),
            # `A && B` runs B only after A succeeded, though A alone is not unconditional.
            ('library run chained after the integration build', check, replace(
                (check_compile + check_lib_compile_step, ''), (check_lib_run, check_test_line[:-1] + ' && ' + check_lib_run.lstrip()))),
            ('browser job RUSTFLAGS for every step', browser, replace(
                (browser_job_env, browser_job_env.replace('    steps:', '      RUSTFLAGS: "-C debuginfo=1"\n    steps:')))),
        ]
        for label, name, mutate in accepted:
            with self.subTest(accepted=label):
                mutated = mutate(texts[name])
                self.assertNotEqual(mutated, texts[name])
                for guard in guards:
                    self.assertEqual(guard(mutated, name), [], guard.__name__)

    def test_workspace_library_tests_follow_each_os_integration_build(self):
        import yaml
        texts = {name: (ci.ROOT / '.github/workflows' / name).read_text() for name in ENGINE_WORKFLOWS}
        for name, text in texts.items():
            with self.subTest(workflow=name):
                self.assertEqual(library_build_order_violations(text, name), [])
        check = texts['agent_engine_check.yml']
        jobs = yaml.safe_load(check)['jobs']
        precompile = 'Compile workspace integration tests (macOS and Linux ARM)'
        # Every compile step keeps its own budget, and its failure stops the job before later builds.
        # Windows compiles slowest: its integration build took up to 115 min and its one-job
        # library-test build passed 120 min (see the workflow comments).
        for job, name, minutes in [('check', 'Compile workspace integration tests', 120),
                                   ('check', 'Compile workspace library tests', 120),
                                   ('platform-tests', 'Compile workspace integration tests (Windows)', 150),
                                   ('platform-tests', 'Compile workspace library tests (Windows)', 180),
                                   ('platform-tests', precompile, 120)]:
            step = next(step for step in jobs[job]['steps'] if step.get('name') == name)
            self.assertEqual(step['timeout-minutes'], minutes, name)
            self.assertNotIn('continue-on-error', step)
        steps = {step.get('name'): step for step in jobs['platform-tests']['steps']}
        self.assertEqual(steps[precompile]['if'], "${{ !startsWith(matrix.os, 'windows') }}")
        # Windows compiles one crate at a time, for its library-test harness's memory, except in the
        # integration build, which compiles the plain library and needs codegen parallelism in time.
        self.assertEqual(jobs['platform-tests']['env']['CARGO_BUILD_JOBS'],
                         "${{ startsWith(matrix.os, 'windows') && '1' || '2' }}")
        self.assertIn(' --jobs 2 --no-run', steps['Compile workspace integration tests (Windows)']['run'])
        library_compile = steps['Compile workspace library tests (Windows)']['run']
        [library_invocation] = cargo_invocations(library_compile)
        self.assertEqual(sorted(flag for flag in library_invocation.flags if jobs_override(flag)), [], library_compile)
        for spelling in ['--jobs 2', '--jobs=2', '-j 2', '-j2']:
            mutated = library_compile.replace(' --no-run', f' {spelling} --no-run')
            self.assertNotEqual(mutated, library_compile)
            [invocation] = cargo_invocations(mutated)
            self.assertTrue(any(jobs_override(flag) for flag in invocation.flags), spelling)
        for name in ['Run workspace library tests (macOS)', 'Run workspace library tests (Linux ARM)',
                     'Run workspace integration tests (macOS)', 'Run workspace integration tests (Linux ARM)']:
            self.assertEqual(steps[name]['env'], steps[precompile]['env'], name)
        # Credit comes from builds of refact-app's tests, which link the plain refact-lsp library.
        import tomllib
        app = tomllib.loads((ci.ROOT / 'refact-agent/engine/crates/refact-app/Cargo.toml').read_text())
        self.assertIn('refact-lsp', app['dependencies'])
        self.assertTrue(refact_app_tests())

        def replace(before, after):
            def mutate(text):
                self.assertEqual(text.count(before), 1, before)
                return text.replace(before, after)
            return mutate

        precompile_if = f"name: {precompile}\n        if: ${{{{ !startsWith(matrix.os, 'windows') }}}}\n"
        precompile_line = "cargo test --workspace --profile ci-test --test '*' --target ${{ matrix.target }} --no-run\n"
        windows_compile = ("name: Compile workspace integration tests (Windows)\n        if: startsWith(matrix.os, 'windows')\n"
                           '        timeout-minutes: 150\n        env:\n          RUST_MIN_STACK: "67108864"\n'
                           '          REFACT_GUI_DIR: ${{ github.workspace }}\\refact-agent\\gui\n'
                           '          CMAKE_POLICY_DEFAULT_CMP0091: NEW\n          CMAKE_MSVC_RUNTIME_LIBRARY: MultiThreaded\n'
                           '        shell: bash\n        run: |\n          export GITHUB_SHA="$REFACT_SOURCE_SHA"\n'
                           "          cargo test --locked --workspace --profile ci-test --test '*' --target ${{ matrix.target }}"
                           " --jobs 2 --no-run\n")

        def windows_compile_with(before, after):
            return replace(windows_compile, windows_compile.replace(before, after))

        check_lib = ['check/Compile workspace library tests on ubuntu-22.04', 'check/Run workspace library tests on ubuntu-22.04']
        windows_lib = ['platform-tests/Compile workspace library tests (Windows) on windows-latest',
                       'platform-tests/Run workspace library tests (Windows) on windows-latest']
        macos_lib = ['platform-tests/Run workspace library tests (macOS) on macos-15']
        arm_lib = ['platform-tests/Run workspace library tests (Linux ARM) on ubuntu-24.04-arm']
        mutations = [
            # The orders this guard replaced: each library-test build compiled the plain library itself.
            ('old check-job order', check_lib,
             lambda text: move_step(text, 'Compile workspace integration tests', 'Run workspace integration tests')),
            ('old Windows order', windows_lib,
             lambda text: move_step(text, 'Compile workspace integration tests (Windows)', 'Run workspace integration tests (Windows)')),
            ('old Linux ARM order', arm_lib, lambda text: move_step(text, 'Run workspace library tests (Linux ARM)', precompile)),
            ('macOS library tests without the precompile', macos_lib,
             lambda text: move_step(text, 'Run workspace library tests (macOS)', precompile)),
            ('precompile dropped for macOS', macos_lib,
             replace(precompile_if, precompile_if.replace("${{ !startsWith(matrix.os, 'windows') }}", "startsWith(matrix.os, 'ubuntu')"))),
            ('precompile dropped for Linux ARM', arm_lib,
             replace(precompile_if, precompile_if.replace("${{ !startsWith(matrix.os, 'windows') }}", "startsWith(matrix.os, 'macos')"))),
            ('precompile deleted', macos_lib + arm_lib,
             lambda text: re.sub(rf'(?ms)^      - name: {re.escape(precompile)}\n.*?(?=^      - )', '', text, count=1)),
            ('precompile into another target dir', macos_lib + arm_lib,
             replace(precompile_line, precompile_line.replace(' --no-run', ' --target-dir "$RUNNER_TEMP/x" --no-run'))),
            ('precompile failure ignored', macos_lib + arm_lib, replace(precompile_line, precompile_line[:-1] + ' || true\n')),
            ('Windows integration build without REFACT_GUI_DIR', windows_lib,
             windows_compile_with('          REFACT_GUI_DIR: ${{ github.workspace }}\\refact-agent\\gui\n', '')),
            # The witness must build refact-app's tests; storage_hygiene is a refact-agents-core test.
            ("Windows integration build of another crate's test", windows_lib,
             windows_compile_with("--test '*'", '--test storage_hygiene')),
            ("macOS and Linux ARM integration build of another crate's test", macos_lib + arm_lib,
             replace(precompile_line, precompile_line.replace("--test '*'", '--test storage_hygiene'))),
            ('Windows integration build only echoed', windows_lib,
             windows_compile_with('          cargo test --locked', '          echo cargo test --locked')),
            ('check job builds every test target at once', ['check/Compile workspace integration tests on ubuntu-22.04'] + check_lib,
             replace("cargo test --workspace --profile ci-test --test '*' --no-run\n", 'cargo test --workspace --profile ci-test --no-run\n')),
        ]
        for label, expected, mutate in mutations:
            with self.subTest(mutation=label):
                mutated = mutate(check)
                self.assertNotEqual(mutated, check)
                found = library_build_order_violations(mutated, 'agent_engine_check.yml')
                self.assertEqual(sorted(violation.split(': ', 1)[0] for violation in found), sorted(expected))

    def test_cargo_invocations_take_cargo_only_as_a_command_word(self):
        recognised = {
            'cargo test --workspace': {},
            'FOO=1 cargo test': {'FOO': '1'},
            'xvfb-run -a cargo test --workspace --test it': {},
            'xvfb-run -a -s "-screen 0 1280x1024x24" cargo test': {},
            'NO_COLOR=1 xvfb-run --auto-servernum cargo test': {'NO_COLOR': '1'},
            'env FOO=1 cargo test': {'FOO': '1'},
            'env -u FOO BAR=2 cargo test': {'FOO': None, 'BAR': '2'},
            'env --unset=FOO cargo test': {'FOO': None},
            'time cargo test': {},
            'time -p cargo test': {},
            'nice -n 10 cargo test': {},
            'timeout --signal=KILL 2h cargo test': {},
            'nice timeout -k 5 30m xvfb-run -a cargo test': {},
            'sudo -E cargo test': {},
        }
        for run, env in recognised.items():
            with self.subTest(run=run):
                [invocation] = cargo_invocations(run)
                self.assertEqual((invocation.command, invocation.env), ('test', env))
        for run in ['echo cargo test --workspace --no-run', 'printf "%s\\n" cargo test', 'grep -c cargo test-output.txt',
                    'python3 tools/run.py cargo test', 'xvfb-run -a FOO=1 cargo test', 'env -i python3 build.py']:
            with self.subTest(ignored=run):
                self.assertEqual(cargo_invocations(run), [])
        with self.assertRaises(ValueError):
            cargo_invocations('env -i cargo test')
        # sudo resets the environment, so its build never shares a key with an unwrapped one.
        self.assertEqual([command.flags.get('sudo') for command in cargo_invocations('sudo cargo test\ncargo test')],
                         [[True], None])
        # A later member of an && chain runs only after the earlier ones succeeded.
        chains = {
            "cargo test --test '*' --no-run && cargo test --lib && cargo test --doc": [(), (0,), (0, 1)],
            "cargo test --test '*' --no-run &&\n  cargo test --lib": [(), (0,)],
            "cargo test --test '*' --no-run\ncargo test --lib": [(), ()],
            "cargo test --test '*' --no-run; cargo test --lib": [(), ()],
            "cargo test --test '*' --no-run || cargo test --test it && cargo test --lib": [(), (), ()],
            "! cargo test --test '*' --no-run && cargo test --lib": [(), ()],
            "cargo test --test '*' --no-run | tee log && cargo test --lib": [(), ()],
            "set -o pipefail\ncargo test --test '*' --no-run | tee log && cargo test --lib": [(), (0,)],
        }
        for run, after in chains.items():
            with self.subTest(chain=run):
                self.assertEqual([command.after for command in cargo_invocations(run)], after)
        # Neither is unconditional for later steps: when the first fails, bash skips the second and carries on.
        self.assertEqual([command.unconditional for command in cargo_invocations("cargo test --test '*' --no-run &&\n  cargo test --lib")],
                         [False, False])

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
            ['cargo', 'test', '--locked', '--workspace', '--test', 'it', '--no-run'],
            ['python3', '-m', 'pytest', '-q', 'tests/test_native_browser_benchmark.py']])
        workflow = (ci.ROOT / entry['source']).read_text()
        steps = re.split(r'(?m)^      - ', workflow)[1:]
        build = next(s for s in steps if s.startswith('name: Build fresh owned browser benchmark'))
        benchmark = next(s for s in steps if s.startswith('name: Run required owned browser benchmark'))
        # The subject is the binary of the browser E2E integration build that the suites reuse.
        self.assertIn('cargo test --locked --workspace --test it --no-run\n'
                      '          test -x target/debug/refact-lsp\n', build)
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
        self.assertEqual(build['run'], 'export GITHUB_SHA="$REFACT_SOURCE_SHA"\n'
                         "cargo test --locked --workspace --profile ci-test --test '*' --no-run\n"
                         'test -x target/ci-test/refact-lsp\n')
        self.assertEqual(entries['tool-jobs-owned-stub']['commands'][0],
                         ['cargo', 'test', '--locked', '--workspace', '--profile', 'ci-test', '--test', '*', '--no-run'])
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

    def test_bench_feature_brings_the_test_contexts_its_binary_drives(self):
        import tomllib
        engine = ci.ROOT / 'refact-agent/engine'
        core = tomllib.loads((engine / 'Cargo.toml').read_text())
        app = tomllib.loads((engine / 'crates/refact-app/Cargo.toml').read_text())
        # No CI job builds concurrent_chat_bench. It runs core through global_context::tests and the
        # perf harness, whose helpers are test-support code, so `--features bench` must enable it.
        self.assertIn('test-support', core['features']['bench'])
        bench = next(target for target in app['bin'] if target['name'] == 'concurrent_chat_bench')
        self.assertEqual(bench['required-features'], ['bench'])
        self.assertIn('refact-lsp/bench', app['features']['bench'])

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
            ('refact-agent/engine/crates/refact-app/src/daemon/runtime_coordinator.rs', False,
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
                base = Path('/project/crates/refact-app/src/daemon')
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

    def test_gui_job_covers_the_full_browser_run_and_report_upload(self):
        import yaml
        gui = yaml.safe_load((ci.ROOT / '.github/workflows/tests.yml').read_text())['jobs']['gui']
        entry = next(e for e in ci.load_inventory()['entries'] if e['id'] == 'gui-playwright')
        self.assertEqual(entry['lane'], 'gui')
        self.assertTrue(entry['required'])
        self.assertEqual(entry['command'], ['npx', '--no-install', 'playwright', 'test', '--reporter=list'])
        expired = Mock(side_effect=subprocess.TimeoutExpired(entry['command'], 5400))
        self.assertEqual(ci.execute(entry, expired)['status'], 'BLOCKED')
        browser_seconds = expired.call_args.kwargs['timeout']
        self.assertEqual(browser_seconds, 90 * 60)
        self.assertGreaterEqual(gui['timeout-minutes'] * 60, browser_seconds + 60 * 60)
        for code, output, expected in [(0, '741 passed', 'PASS'), (0, '740 passed 1 skipped', 'FAIL'),
                                       (1, '740 passed 1 failed', 'FAIL'), (0, '', 'FAIL')]:
            with self.subTest(output=output), contextlib.redirect_stdout(io.StringIO()):
                result = subprocess.CompletedProcess(entry['command'], code, output)
                self.assertEqual(ci.execute(entry, Mock(return_value=result))['status'], expected)

    def test_gui_runner_matches_locked_playwright_supported_platform(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/tests.yml').read_text())
        gui = workflow['jobs']['gui']
        self.assertEqual(gui['runs-on'], 'ubuntu-24.04')
        steps = gui['steps']
        command = 'npx --no-install playwright install --with-deps chromium'
        install = next(i for i, step in enumerate(steps) if command in step.get('run', '').splitlines())
        execute = next(i for i, step in enumerate(steps) if step.get('name') == 'Execute required gui inventory')
        self.assertLess(install, execute)
        step = steps[install]
        self.assertEqual(step['working-directory'], 'refact-agent/gui')
        self.assertNotIn('continue-on-error', step)
        self.assertNotIn('if', step)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            ubuntu = root / 'sources.list.d/ubuntu.sources'
            ubuntu.parent.mkdir()
            extra = ubuntu.with_name('microsoft-prod.list')
            extra.write_text('unrelated repository')
            parts = root / 'apt.conf.d'
            parts.mkdir()
            script = step['run'].replace('/etc/apt/', './')
            stubs = r"""
                sudo() { case "$1" in mktemp|tee|rm) "$@" ;; *) exit 99 ;; esac; }
                npx() {
                    echo "npx $*"
                    cat apt.conf.d/zz-refact-playwright-*
                    return "$INSTALL_STATUS"
                }
            """

            def run_install(status):
                return subprocess.run(['bash', '-eu', '-c', stubs + script], cwd=root,
                                      env={**os.environ, 'INSTALL_STATUS': str(status)},
                                      capture_output=True, text=True)

            ubuntu.write_text('Ubuntu mirror')
            for status in (0, 41):
                result = run_install(status)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(result.stdout.splitlines(), [
                    command, 'Dir::Etc::sourcelist "./sources.list.d/ubuntu.sources";',
                    'Dir::Etc::sourceparts "-";', 'APT::Update::Error-Mode "any";',
                    'APT::Get::List-Cleanup "false";',
                ])
                self.assertEqual(list(parts.iterdir()), [])
                self.assertEqual(ubuntu.read_text(), 'Ubuntu mirror')
                self.assertEqual(extra.read_text(), 'unrelated repository')
            ubuntu.unlink()
            missing = run_install(0)
            self.assertNotEqual(missing.returncode, 0)
            self.assertEqual(missing.stdout, '')
            self.assertEqual(list(parts.iterdir()), [])

    def test_performance_uses_the_engine_test_stack_without_skipping_fixtures(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/engine_perf.yml').read_text())
        self.assertEqual(str(workflow['env']['RUST_MIN_STACK']), '67108864')
        steps = workflow['jobs']['engine-perf']['steps']
        performance = next(step for step in steps if step.get('name') == 'Run engine performance benchmarks')
        coordination = next(step for step in steps if step.get('name') == 'Run all ignored coordination benchmarks')
        tool_pool = next(step for step in steps if step.get('name') == 'Run tool pool benchmark')
        full_soak = next(step for step in steps if step.get('name') == 'Run full soak benchmark')
        self.assertIn('chat::perf_harness --include-ignored --test-threads=1 --nocapture', performance['run'])
        self.assertIn('coordination:: --ignored --test-threads=1 --nocapture', coordination['run'])
        # The tool-pool fixture runs its catalog tools from `python` calls, whose runtime core's own
        # tests cannot install, so it runs from refact-app.
        self.assertIn('cargo test -p refact-app --features perf-tests --test tool_pool -- '
                      'chat::perf_harness --include-ignored --test-threads=1 --nocapture', tool_pool['run'])
        self.assertIn('verify-output tool-pool-output.txt', tool_pool['run'])
        # The full soak starts Buddy, which core's own tests cannot install, so it runs from refact-app.
        self.assertIn('cargo test -p refact-app --features perf-tests --test full_soak --test full_soak_without_buddy -- '
                      'chat::perf_harness --include-ignored --test-threads=1 --nocapture', full_soak['run'])
        self.assertIn('verify-output full-soak-output.txt', full_soak['run'])
        for step in [performance, tool_pool, coordination, full_soak]:
            self.assertNotIn('continue-on-error', step)
            self.assertNotIn('if', step)
        upload = next(step for step in steps if step.get('name') == 'Retain benchmark comparison evidence')
        for output in ['test-output.txt', 'tool-pool-output.txt', 'coordination-output.txt', 'full-soak-output.txt']:
            self.assertIn(f'refact-agent/engine/{output}', upload['with']['path'])

    def test_full_soak_fixture_runs_with_every_runtime_the_binary_installs(self):
        import tomllib
        engine = ci.ROOT / 'refact-agent/engine'
        app = tomllib.loads((engine / 'crates/refact-app/Cargo.toml').read_text())
        full_soak = next(target for target in app['test'] if target['name'] == 'full_soak')
        # `cargo test --workspace --test '*'` refuses a selected target whose required features are
        # off, so no refact-app test may declare any; the benchmark gates its own file instead.
        for target in app['test']:
            self.assertNotIn('required-features', target, target['name'])
        fixture = (engine / 'crates/refact-app' / full_soak['path']).read_text()
        self.assertIn('\n#![cfg(feature = "perf-tests")]\n', fixture)
        # perf-tests brings the perf harness, which `bench` compiles.
        self.assertIn('bench', app['features']['perf-tests'])
        self.assertIn('refact-lsp/perf-tests', app['features']['perf-tests'])
        # The runtimes the binaries install: the list in `refact_app::install_runtimes()`, which every
        # engine binary calls, and so does the full soak.
        lib = (engine / 'crates/refact-app/src/lib.rs').read_text()
        helper = re.search(r'\npub fn install_runtimes\(\) \{\n(.*?)\n\}\n', lib, re.S)
        self.assertIsNotNone(helper)
        installs = re.findall(r'\b(refact_\w+)::install\(\);', helper.group(1))
        self.assertIn('refact_buddy', installs)
        # Review, apps and the scheduler (refact-features) install between the background-agent
        # runtime and Buddy, as every binary does.
        self.assertIn('refact_features', installs)
        self.assertLess(installs.index('refact_agents_rt'), installs.index('refact_features'))
        self.assertLess(installs.index('refact_features'), installs.index('refact_buddy'))
        # The deliberate negative fixtures keep explicit install lists: every runtime the binaries
        # install, so each refuses only for the one it leaves out (installed late, or never).
        for fixture, left_out in (('tests/agents_runtime_required.rs', 'refact_agents_rt'),
                                  ('tests/server_runtime_required.rs', 'refact_server'),
                                  ('tests/features_not_installed.rs', 'refact_features')):
            source = (engine / 'crates/refact-app' / fixture).read_text()
            self.assertNotIn('install_runtimes', source, fixture)
            for runtime in installs:
                if runtime == left_out == 'refact_features':
                    self.assertNotIn(f'{runtime}::install();', source, fixture)
                else:
                    self.assertIn(f'{runtime}::install();', source, f'{fixture}: {runtime}')
        for source in ('src/main.rs', 'src/bin/refact.rs', 'src/bin/concurrent_chat_bench.rs', full_soak['path']):
            self.assertIn('refact_app::install_runtimes();', (engine / 'crates/refact-app' / source).read_text(), source)
        # Its Buddy-never-starts case runs in a process of its own (shutting the fixture down closes
        # the process-wide spawn admission), with every runtime the binary installs but Buddy.
        without_buddy = next(target for target in app['test'] if target['name'] == 'full_soak_without_buddy')
        negative = (engine / 'crates/refact-app' / without_buddy['path']).read_text()
        self.assertIn('\n#![cfg(feature = "perf-tests")]\n', negative)
        for runtime in installs:
            if runtime == 'refact_buddy':
                self.assertNotIn(f'{runtime}::install();', negative)
            else:
                self.assertIn(f'{runtime}::install();', negative)
        self.assertNotIn('fn full_soak_fixture_fails_without_measuring',
                         (engine / 'src/chat/perf_harness.rs').read_text())
        self.assertIn('cargo test -p refact-app --features perf-tests --test full_soak --test full_soak_without_buddy',
                      (ci.ROOT / 'tools/dev/perf.sh').read_text())

    def test_tool_pool_fixture_runs_its_python_calls_with_every_runtime_the_binary_installs(self):
        import tomllib
        engine = ci.ROOT / 'refact-agent/engine'
        app = tomllib.loads((engine / 'crates/refact-app/Cargo.toml').read_text())
        tool_pool = next(target for target in app['test'] if target['name'] == 'tool_pool')
        self.assertNotIn('required-features', tool_pool)
        fixture = (engine / 'crates/refact-app' / tool_pool['path']).read_text()
        self.assertIn('\n#![cfg(feature = "perf-tests")]\n', fixture)
        # The perf lane's chat::perf_harness filter selects it.
        self.assertIn('mod chat {\n    mod perf_harness {', fixture)
        self.assertIn('fn tool_pool_fixture_compares_real_legacy_and_pooled_operations()', fixture)
        # The runtimes the binaries install: the list in `refact_app::install_runtimes()`, which
        # the fixture calls like every engine binary does.
        lib = (engine / 'crates/refact-app/src/lib.rs').read_text()
        helper = re.search(r'\npub fn install_runtimes\(\) \{\n(.*?)\n\}\n', lib, re.S)
        self.assertIsNotNone(helper)
        self.assertIn('refact_python_tool', re.findall(r'\b(refact_\w+)::install\(\);', helper.group(1)))
        self.assertIn('refact_app::install_runtimes();', fixture)
        # Core cannot install the Python tool runtime, so the fixture's test left core's harness.
        self.assertNotIn('fn tool_pool_fixture_compares_real_legacy_and_pooled_operations',
                         (engine / 'src/chat/perf_harness.rs').read_text())
        perf = (ci.ROOT / 'tools/dev/perf.sh').read_text()
        self.assertRegex(perf, r'cargo test -p refact-app --features perf-tests( --test \w+)* --test tool_pool\b')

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
        # refact-lsp's library-test harness alone nearly fills the 16 GB Linux runners, so every Linux
        # engine test job adds the same swap before its first cargo command.
        for workflow, job, condition in [('agent_engine_check.yml', 'check', None),
                                         ('agent_engine_check.yml', 'platform-tests', "startsWith(matrix.os, 'ubuntu')"),
                                         ('engine_perf.yml', 'engine-perf', None)]:
            lane_steps = jobs(workflow)[job]['steps']
            swap = next((step for step in lane_steps if step.get('name', '').startswith('Add swap space')), None)
            self.assertIsNotNone(swap, job)
            self.assertEqual(swap.get('if'), condition, job)
            self.assertIn('sudo dd if=/dev/zero of=/swapfile bs=128M count=64\n', swap['run'], job)
            self.assertIn('sudo swapon /swapfile\n', swap['run'], job)
            first_cargo = next(index for index, step in enumerate(lane_steps) if 'cargo ' in step.get('run', ''))
            self.assertLess(lane_steps.index(swap), first_cargo, job)

        steps = jobs('agent_engine_build.yml')['dist']['steps']
        windows = next(step for step in steps if step.get('name') == 'Build artifact'
                       and "startsWith(matrix.os, 'windows')" in step.get('if', ''))
        cross = next(step for step in steps if step.get('name') == 'Build linux-like artifact')
        arm = next(step for step in steps if step.get('name') == 'Build native linux ARM artifact')
        self.assertEqual(windows['env']['CARGO_BUILD_JOBS'], '1')
        # The refact-lsp ci-release compile alone needs more than the 16 GB Linux runners have, and
        # with two jobs its dependents compile beside its codegen: both Linux builds run one job on swap.
        self.assertEqual(cross['env']['CARGO_BUILD_JOBS'], '1')
        self.assertEqual(arm['env']['CARGO_BUILD_JOBS'], '1')
        self.assertIn('-e CARGO_BUILD_JOBS ', arm['run'])
        swap = next(step for step in steps if step.get('name', '').startswith('Add swap space'))
        self.assertEqual(swap['if'], "runner.os == 'Linux'")
        self.assertIn('sudo dd if=/dev/zero of=/swapfile bs=128M count=64\n', swap['run'])
        self.assertIn('sudo swapon /swapfile\n', swap['run'])
        for build in [cross, arm]:
            self.assertLess(steps.index(swap), steps.index(build))
        # A container memory limit would hide the host swap from the build.
        self.assertNotIn('--memory', arm['run'] + cross['env']['CROSS_CONTAINER_OPTS'])

    def test_windows_integration_compilation_is_separate_from_execution(self):
        import yaml
        workflow = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text())
        steps = workflow['jobs']['platform-tests']['steps']
        compile_step = next(step for step in steps if step.get('name') == 'Compile workspace integration tests (Windows)')
        run_step = next(step for step in steps if step.get('name') == 'Run workspace integration tests (Windows)')
        self.assertLess(steps.index(compile_step), steps.index(run_step))
        self.assertEqual(compile_step['timeout-minutes'], 150)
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
        # Two jobs: see the step's comment (codegen of the plain refact-lsp library in time).
        self.assertEqual(compile_step['run'], prefix + command + ' --jobs 2 --no-run\n')
        self.assertEqual(run_step['run'], prefix + 'set -o pipefail\n' + command
                         + ' --no-fail-fast -- --nocapture --test-threads=1 2>&1 | tee test-output.txt\n'
                         + 'python ../../tools/dev/ci_tests.py verify-output test-output.txt\n')

    def test_platform_test_runs_report_every_failing_crate(self):
        import yaml
        steps = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text())['jobs']['platform-tests']['steps']
        runs = [step for step in steps if 'cargo test' in step.get('run', '') and '--no-run' not in step['run']]
        self.assertEqual(len(runs), 6)
        for step in runs:
            self.assertIn('--no-fail-fast', step['run'], step['name'])

    def test_windows_native_compilation_precedes_isolated_test_profiles(self):
        import yaml
        script = (ci.ROOT / 'tools/dev/browser_windows_roadmap_qualification.ps1').read_text()
        packages = "'-p','refact-integrations-rt','-p','refact-tools',"
        library = ("Run-Logged 'precompile-browser-lib-tests' 'cargo' @('test','--locked','--profile','ci-test',"
                   + packages + "'--lib','--no-run')")
        engine = "Run-Logged 'precompile-engine' 'cargo' @('build','--locked','--profile','ci-test','--bin','refact-lsp')"
        isolation = "$env:HOME = Join-Path $owned 'home'"
        self.assertLess(script.index('$env:LIBCLANG_PATH ='), script.index(library))
        self.assertLess(script.index(library), script.index(engine))
        self.assertLess(script.index(engine), script.index(isolation))
        for name in ['windows-profiles', 'named-sessions', 'named-live-chrome', 'tool-chrome']:
            self.assertLess(script.index(isolation), script.index(f"Run-Logged '{name}'"))
        self.assertNotIn('--no-default-features', script)
        crates = ci.ROOT / 'refact-agent/engine/crates'
        for name, test_filter, source, marker in [
                ('named-sessions', 'integrations::browser_runtime::named_sessions::tests',
                 'refact-integrations-rt/src/integrations/named_sessions.rs', 'mod tests'),
                ('named-live-chrome', 'live_named_children_are_isolated_and_generation_fenced',
                 'refact-integrations-rt/src/integrations/named_sessions.rs',
                 'fn live_named_children_are_isolated_and_generation_fenced()'),
                ('tool-chrome', 'tools::tool_chrome::tests', 'refact-tools/src/tools/tool_chrome.rs', 'mod tests')]:
            self.assertIn(f"Run-Logged '{name}' 'cargo' @('test','--locked','--profile','ci-test',{packages}"
                          f"'--lib','{test_filter}','--','--include-ignored','--nocapture','--test-threads=1') $true",
                          script)
            self.assertIn(marker, (crates / source).read_text())
        tests = [line for line in script.splitlines() if "'cargo' @('test'" in line]
        self.assertEqual(len(tests), 9)
        for line in tests:
            self.assertIn("'-p'", line)
        check = yaml.safe_load((ci.ROOT / '.github/workflows/agent_engine_check.yml').read_text())['jobs']
        self.assertEqual(check['browser-artifacts-windows']['timeout-minutes'], 240)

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
        self.assertIn("Run-Logged 'named-live-chrome' 'cargo' @('test','--locked','--profile','ci-test',"
                      "'-p','refact-integrations-rt','-p','refact-tools','--lib',"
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
