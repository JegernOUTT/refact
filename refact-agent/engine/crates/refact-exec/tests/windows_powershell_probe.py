"""Reproduce Windows shell cmdlet discovery outside the engine, without a build.

Run with Python 3 on the same Windows runner and from the same Git Bash step
as the workspace library tests. Each case is a fresh Windows PowerShell 5.1
process with null stdin and separate stdout/stderr pipes. The variants are
controls, not proposed changes to normal shell startup. A failing scrubbed
baseline or qualified control exits nonzero; successful variants cannot mask
it. Never log the inherited environment or raw child output.
Pass --isolate to bisect add-backs of known Windows names (no full environment
inheritance) and verify that one name explains all three workloads.
Pass --cache to check the runner image's module-analysis cache setting.
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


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
# Only conventional Windows/PowerShell locations, platform and session metadata.
# Do not enumerate or copy arbitrary additional runner environment variables.
OS_CANDIDATES = """ALLUSERSPROFILE COMMONPROGRAMFILES COMMONPROGRAMFILES(X86)
COMMONPROGRAMW6432 COMPUTERNAME HOMEDRIVE HOMEPATH LOGONSERVER
PROCESSOR_ARCHITECTURE PROCESSOR_ARCHITEW6432 PROCESSOR_IDENTIFIER
PROCESSOR_LEVEL PROCESSOR_REVISION PROGRAMW6432 PSMODULEPATH PUBLIC
SESSIONNAME USERDOMAIN USERDOMAIN_ROAMINGPROFILE USERNAME""".split()
TIMEOUT_SECONDS = 10
REAP_SECONDS = 2
COLD_MEASUREMENT_SECONDS = 45  # Observation only; does not replace the 10 s acceptance controls.
CACHE_NAME = "PSMODULEANALYSISCACHEPATH"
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


def run_child(argv, cwd, env, timeout=None):
    child = subprocess.Popen(
        argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        stdout, stderr = child.communicate(timeout=TIMEOUT_SECONDS if timeout is None else timeout)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait(timeout=REAP_SECONDS)
        stdout, stderr = child.communicate(timeout=REAP_SECONDS)
        return "timed-out", child.returncode, stdout, stderr
    return "exited", child.returncode, stdout, stderr


def run_case(exe, cwd, case, variant, env, flags=(), cache_path=None, expect_timeout=False, timeout=None):
    name, script, expected_phases, expected_output = case
    start = time.monotonic()
    try:
        state, code, stdout, stderr = run_child([exe, *flags, "-Command", script], cwd, env, timeout)
    except (OSError, subprocess.SubprocessError) as exc:
        # An infrastructure failure could leave a child alive. Do not run further cases.
        raise SystemExit(f"{name}/{variant}: launcher or reap failure ({type(exc).__name__})") from None
    lines = stdout.splitlines()
    phases = tuple(KNOWN_PHASES[line] for line in lines if line in KNOWN_PHASES)
    versions = [match[1].decode("ascii") for line in lines if (match := VERSION.fullmatch(line))]
    output_ok = expected_output in lines
    is_windows_powershell = len(versions) == 1 and versions[0].startswith("5.1.")
    if expect_timeout:
        stuck_before = "after-sleep" if name == "nested-workload" else "assigned"
        passed = (
            state == "timed-out" and phases == expected_phases[:expected_phases.index(stuck_before)]
            and is_windows_powershell and not output_ok
        )
    else:
        passed = state == "exited" and code == 0 and phases == expected_phases and is_windows_powershell and output_ok
    cache = "" if cache_path is None else f" cache-created={cache_path.is_file()}"
    elapsed = round((time.monotonic() - start) * 1000)
    print(
        f"{name}/{variant}: pass={passed} state={state} code={code} "
        f"ps={','.join(versions) or '-'} phases={','.join(phases) or '-'} "
        f"output-ok={output_ok} bytes={len(stdout)}/{len(stderr)} "
        f"expected={'timed-out' if expect_timeout else 'exited'} elapsed-ms={elapsed}{cache}", flush=True,
    )
    return passed


def isolate(exe, temp, cases, scrubbed):
    candidates = [name for name in OS_CANDIDATES if name in os.environ]
    print(f"present-standard-names={','.join(candidates) or '-'}", flush=True)

    def env_with(names):
        return {**scrubbed, **{name: os.environ[name] for name in names}}

    echo, cwd = cases[0]
    if not run_case(exe, cwd, echo, "scrubbed", scrubbed, expect_timeout=True):
        raise SystemExit("Cannot isolate: scrubbed baseline no longer stops at the known phase.")
    if not run_case(exe, temp, QUALIFIED, "scrubbed", scrubbed):
        raise SystemExit("Cannot isolate: qualified control failed.")
    if not run_case(exe, cwd, echo, "all-standard-names", env_with(candidates)):
        raise SystemExit("Cannot isolate: the fixed set of standard Windows names did not restore echo.")

    remaining = candidates
    while len(remaining) > 1:
        middle = len(remaining) // 2
        for group in (remaining[:middle], remaining[middle:]):
            if run_case(exe, cwd, echo, "+".join(group), env_with(group)):
                remaining = group
                break
        else:
            raise SystemExit("Cannot isolate one variable: neither half of the last working group restores echo.")
    candidate = remaining[0]
    print(f"candidate-name={candidate}", flush=True)
    only = env_with([candidate])
    without = env_with(name for name in candidates if name != candidate)
    added = [run_case(exe, cwd, case, f"only-{candidate}", only) for case, cwd in cases]
    subtracted = [
        run_case(exe, cwd, case, f"standard-minus-{candidate}", without, expect_timeout=True)
        for case, cwd in cases
    ]
    return 0 if all(added) and all(subtracted) else 1


def probe_cache(exe, temp, cases, scrubbed):
    configured = os.environ.get(CACHE_NAME)
    if not configured:
        raise SystemExit("The runner did not configure a PowerShell module analysis cache path.")
    source = Path(configured)
    print(f"configured-cache-exists={source.is_file()}", flush=True)
    if not source.is_file():
        raise SystemExit("The configured cache file is missing.")
    copied = temp / "copied-cache"
    # Never print the path or contents or modify the source from Python. The shell
    # uses its normal cache behavior in the original-path control.
    try:
        with source.open("rb") as stream:
            data = stream.read(32 * 1024 * 1024 + 1)
        if len(data) > 32 * 1024 * 1024:
            raise SystemExit("The configured cache exceeds the diagnostic copy bound.")
        copied.write_bytes(data)
    except OSError:
        raise SystemExit("Failed to copy the configured cache for a local control.") from None
    print(f"copied-cache-bytes={len(data)}", flush=True)
    inherited_minus = {**os.environ, **DEFAULTS}
    inherited_minus.pop(CACHE_NAME)
    added = [
        run_case(exe, cwd, case, "scrubbed-plus-configured-cache", {**scrubbed, CACHE_NAME: configured})
        for case, cwd in cases
    ]
    removed = [
        run_case(exe, cwd, case, "inherited-minus-configured-cache", inherited_minus, expect_timeout=True)
        for case, cwd in cases
    ]
    copied_result = [
        run_case(exe, cwd, case, "scrubbed-plus-copied-cache", {**scrubbed, CACHE_NAME: str(copied)})
        for case, cwd in cases
    ]
    echo, cwd = cases[0]
    fresh = temp / "generated-cache"
    run_case(
        exe, cwd, echo, "scrubbed-fresh-cache-measurement", {**scrubbed, CACHE_NAME: str(fresh)},
        cache_path=fresh, timeout=COLD_MEASUREMENT_SECONDS,
    )
    if fresh.is_file():
        run_case(exe, cwd, echo, "scrubbed-plus-generated-cache", {**scrubbed, CACHE_NAME: str(fresh)})
    return 0 if all(added) and all(removed) and all(copied_result) else 1


def main():
    if sys.platform != "win32":
        raise SystemExit("Run this diagnostic on native Windows PowerShell 5.1.")
    exe = shutil.which("powershell.exe")
    if exe is None:
        raise SystemExit("powershell.exe not found on the runner PATH.")
    if sys.argv[1:] not in ([], ["--isolate"], ["--cache"]):
        raise SystemExit("Usage: python windows_powershell_probe.py [--isolate | --cache]")
    scrubbed = {name.upper(): os.environ[name] for name in ALLOWLIST if name in os.environ}
    scrubbed.update(DEFAULTS)
    with tempfile.TemporaryDirectory(prefix="refact-shell-phase-'") as tmp:
        temp = Path(tmp)
        # The assignment probes select a temporary workspace; the nested tool uses the default cwd.
        cases = [(case, Path.cwd() if case[0] == "nested-workload" else temp) for case in CASES]
        if sys.argv[1:] == ["--isolate"]:
            return isolate(exe, temp, cases, scrubbed)
        if sys.argv[1:] == ["--cache"]:
            return probe_cache(exe, temp, cases, scrubbed)
        inherited = {**os.environ, **DEFAULTS}
        parent_module_path = os.environ.get("PSMODULEPATH")
        print(f"parent-module-path-present={parent_module_path is not None}", flush=True)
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
