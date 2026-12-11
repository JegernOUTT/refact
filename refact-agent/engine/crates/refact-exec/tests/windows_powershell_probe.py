"""Reproduce Windows shell cmdlet discovery outside the engine, without a build.

Run with Python 3 on the same Windows runner and from the same Git Bash step
as the workspace library tests. Each case is a fresh Windows PowerShell 5.1
process with null stdin and separate stdout/stderr pipes. The variants are
controls, not proposed changes to normal shell startup. A failing scrubbed
baseline or qualified control exits nonzero; successful variants cannot mask
it. Never log the inherited environment or raw child output.
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile


# Mirror refact-exec/src/env.rs and types.rs for a build-free runner diagnostic.
ALLOWLIST = """PATH HOME USER LOGNAME SHELL TMPDIR LANG LC_ALL LC_CTYPE TZ
SSH_AUTH_SOCK XDG_RUNTIME_DIR DISPLAY WAYLAND_DISPLAY SystemRoot SystemDrive
ComSpec windir TEMP TMP USERPROFILE APPDATA LOCALAPPDATA ProgramFiles
ProgramFiles(x86) ProgramData PATHEXT NUMBER_OF_PROCESSORS OS""".split()
DEFAULTS = dict(
    NO_COLOR="1", TERM="dumb", LANG="C.UTF-8", LC_CTYPE="C.UTF-8",
    LC_ALL="C.UTF-8", COLORTERM="", PAGER="cat", GIT_PAGER="cat",
    GH_PAGER="cat", REFACT_EXEC="1",
)
TIMEOUT_SECONDS = 10
REAP_SECONDS = 2
PREFIX = b"refact-probe:"


def mark(name):
    return f"[Console]::Out.WriteLine('refact-probe:{name}'); "


START = mark("entered") + (
    "[Console]::Out.WriteLine(('refact-probe:ps=' + $PSVersionTable.PSVersion.ToString())); "
)
RESOLVE_ECHO = (
    mark("before-resolve")
    + "$resolved = $ExecutionContext.InvokeCommand.GetCommand('echo', "
    "[System.Management.Automation.CommandTypes]::All); "
    "if ($resolved.CommandType -eq [System.Management.Automation.CommandTypes]::Alias "
    "-and [string]::Equals($resolved.Definition,'Write-Output',[StringComparison]::Ordinal)) { "
    + mark("echo-alias") + "}; " + mark("resolved")
)


def assignment(command):
    return (
        START + RESOLVE_ECHO + f"$v = {command} approved; "
        + mark("assigned") + mark("before-format") + "$v | Out-Default; "
        + mark("formatted")
    )


ASSIGNMENT_PHASES = (
    "entered", "before-resolve", "echo-alias", "resolved", "assigned",
    "before-format", "formatted",
)
NESTED = (
    START + mark("before-sleep") + "Start-Sleep -Milliseconds 400; "
    + mark("after-sleep") + "Write-Output done; " + mark("after-output")
)
CASES = (
    ("echo", assignment("echo"), ASSIGNMENT_PHASES, b"approved"),
    ("unqualified-output", assignment("Write-Output"), ASSIGNMENT_PHASES, b"approved"),
    ("nested-workload", NESTED, ("entered", "before-sleep", "after-sleep", "after-output"), b"done"),
)
QUALIFIED = (
    "qualified-control", assignment(r"Microsoft.PowerShell.Utility\Write-Output"),
    ASSIGNMENT_PHASES, b"approved",
)
KNOWN_PHASES = {PREFIX + phase.encode(): phase for _, _, phases, _ in CASES for phase in phases}
VERSION = re.compile(rb"refact-probe:ps=([0-9]{1,5}(?:\.[0-9]{1,5}){1,3})")


def run_child(argv, cwd, env):
    child = subprocess.Popen(
        argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        stdout, stderr = child.communicate(timeout=TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait(timeout=REAP_SECONDS)
        stdout, stderr = child.communicate(timeout=REAP_SECONDS)
        return "timed-out", child.returncode, stdout, stderr
    return "exited", child.returncode, stdout, stderr


def run_case(exe, cwd, case, variant, env, flags=(), cache_path=None):
    name, script, expected_phases, expected_output = case
    try:
        state, code, stdout, stderr = run_child([exe, *flags, "-Command", script], cwd, env)
    except (OSError, subprocess.SubprocessError) as exc:
        # An infrastructure failure could leave a child alive. Do not run further cases.
        raise SystemExit(f"{name}/{variant}: launcher or reap failure ({type(exc).__name__})") from None
    lines = stdout.splitlines()
    phases = tuple(KNOWN_PHASES[line] for line in lines if line in KNOWN_PHASES)
    versions = [match[1].decode("ascii") for line in lines if (match := VERSION.fullmatch(line))]
    output_ok = expected_output in lines
    passed = (
        state == "exited" and code == 0 and phases == expected_phases
        and len(versions) == 1 and versions[0].startswith("5.1.") and output_ok
    )
    cache = "" if cache_path is None else f" cache-created={cache_path.is_file()}"
    print(
        f"{name}/{variant}: pass={passed} state={state} code={code} "
        f"ps={','.join(versions) or '-'} phases={','.join(phases) or '-'} "
        f"output-ok={output_ok} bytes={len(stdout)}/{len(stderr)}{cache}", flush=True,
    )
    return passed


def main():
    if sys.platform != "win32":
        raise SystemExit("Run this diagnostic on native Windows PowerShell 5.1.")
    exe = shutil.which("powershell.exe")
    if exe is None:
        raise SystemExit("powershell.exe not found on the runner PATH.")
    inherited = {**os.environ, **DEFAULTS}
    scrubbed = {name.upper(): os.environ[name] for name in ALLOWLIST if name in os.environ}
    scrubbed.update(DEFAULTS)
    parent_module_path = os.environ.get("PSMODULEPATH")
    print(f"parent-module-path-present={parent_module_path is not None}", flush=True)
    with tempfile.TemporaryDirectory(prefix="refact-shell-phase-'") as tmp:
        temp = Path(tmp)
        # The assignment probes select a temporary workspace; the nested tool uses the default cwd.
        cases = [(case, Path.cwd() if case[0] == "nested-workload" else temp) for case in CASES]
        # Before any control imports Utility, measure every cold unqualified baseline.
        baseline = [run_case(exe, cwd, case, "scrubbed", scrubbed) for case, cwd in cases]
        qualified = run_case(exe, temp, QUALIFIED, "scrubbed", scrubbed)
        for case, cwd in cases:
            cache = temp / f"fresh-cache-{case[0]}"
            variants = (
                ("inherit", inherited, (), None),
                ("system-module-path", {**scrubbed, "PSMODULEPATH": str(Path(exe).parent / "Modules")}, (), None),
                ("fresh-module-cache", {**scrubbed, "PSMODULEANALYSISCACHEPATH": str(cache)}, (), cache),
                ("no-profile", scrubbed, ("-NoProfile",), None),
            )
            if parent_module_path is not None:
                run_case(exe, cwd, case, "parent-module-path", {**scrubbed, "PSMODULEPATH": parent_module_path})
            for variant, env, flags, cache_path in variants:
                run_case(exe, cwd, case, variant, env, flags, cache_path)
    return 0 if all(baseline) and qualified else 1


if __name__ == "__main__":
    sys.exit(main())
