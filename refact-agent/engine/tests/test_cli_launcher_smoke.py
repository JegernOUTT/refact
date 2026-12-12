"""Smoke the native launcher with isolated state and real project workers."""

import argparse
import http.client
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlsplit


def request(url, route, method="GET", body=None, headers=None):
    parsed = urlsplit(url)
    assert parsed.hostname in {"127.0.0.1", "::1"}
    connection = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=10)
    try:
        connection.request(method, route, body=body, headers=headers or {})
        response = connection.getresponse()
        response.read()
        return response.status
    finally:
        connection.close()


def captured_cli(command, *, env, cwd, timeout=150):
    process = subprocess.Popen(command, env=env, cwd=cwd, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace")
    try:
        stdout, stderr = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired as error:
        # On Windows subprocess.run drains the pipes again without a timeout, even
        # if the launcher exited and a detached descendant holds a writer.
        status = process.poll()
        reason = "still running" if status is None else f"exited {status} but captured pipes stayed open"
        raise AssertionError(f"{command[1:]}: launcher {reason} after {timeout}s") from error
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=10)
    return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)


def smoke(binary, root, require_gui):
    paths = {name: root / name for name in ("home", "daemon", "foreground", "one", "two")}
    for path in paths.values():
        path.mkdir(mode=0o700)
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("REFACT_")}
    env.update(HOME=str(paths["home"]), USERPROFILE=str(paths["home"]),
               REFACT_DAEMON_DIR=str(paths["daemon"]))
    config = paths["daemon"] / "daemon.yaml"
    initial = "port: 0\nbind: 127.0.0.1\nmdns:\n  enabled: false\n"
    config.write_text(initial, encoding="utf-8")
    discovery = paths["daemon"] / "daemon.json"

    def cli(*args, cwd=None, code=0):
        result = captured_cli([binary, *args], env=env, cwd=cwd or paths["one"])
        assert result.returncode == code, (args, result.returncode, result.stderr[-2000:])
        return result

    def stop_daemon():
        if discovery.exists():
            cli("stop", "--daemon")
            deadline = time.monotonic() + 35
            while discovery.exists() and time.monotonic() < deadline:
                time.sleep(0.1)
            assert not discovery.exists(), "owned daemon failed to stop"

    assert "--background" in cli("--help").stdout
    assert "unknown subcommand" in cli("ui", code=2).stderr
    assert "IPv4 or IPv6" in cli("--set-host=bad-address", code=2).stderr
    assert json.loads(cli("--status", "--json", code=1).stdout)["reachable"] is False
    assert not discovery.exists()

    stdout = root / "foreground.out"
    stderr = root / "foreground.err"
    with stdout.open("wb") as output, stderr.open("wb") as errors:
        foreground = subprocess.Popen([binary], env=env, cwd=paths["foreground"], stdout=output, stderr=errors)
        try:
            deadline = time.monotonic() + 90
            match = None
            while time.monotonic() < deadline and foreground.poll() is None:
                match = re.search(r"^UI: (http://127\.0\.0\.1:[1-9][0-9]*/)$", stdout.read_text(errors="replace"), re.M)
                if match:
                    break
                time.sleep(0.1)
            assert match, stderr.read_text(errors="replace")[-2000:]
            url = match[1]
            assert foreground.poll() is None and not discovery.exists()
            assert request(url, "/build_info") == 200
            if require_gui:
                assert request(url, "/") == 200
            assert request(url, "/v1/graceful-shutdown", "POST") == 200
            assert foreground.wait(timeout=30) == 0
        finally:
            if foreground.poll() is None:
                foreground.kill()
                foreground.wait(timeout=10)
    print("Foreground: actual loopback endpoint, no daemon, clean shutdown", flush=True)

    try:
        first = json.loads(cli("--background", "--json", cwd=paths["one"]).stdout)
        assert first["background"] is True and first["project_id"] in first["url"]
        daemon_pid = json.loads(discovery.read_text(encoding="utf-8"))["pid"]
        print("Background: captured both streams through EOF", flush=True)
        assert json.loads(cli("--background", "--json", cwd=paths["one"]).stdout)["project_id"] == first["project_id"]
        second = json.loads(cli("--background", "--json", cwd=paths["two"]).stdout)
        assert second["project_id"] != first["project_id"]
        before = json.loads(cli("--status", "--json").stdout)
        assert before["status"]["pid"] == daemon_pid
        original_pids = {row["project_id"]: row["pid"] for row in before["workers"]}
        assert set(original_pids) == {first["project_id"], second["project_id"]} and all(original_pids.values())
        assert before["bind"] == "127.0.0.1" and before["mdns"] is None
        assert request(
            before["ui"], "/daemon/v1/host", "POST", '{"host":"0.0.0.0"}',
            {"Content-Type": "application/json", "Origin": "http://127.0.0.1:1"},
        ) in {401, 403}
        assert not cli("--set-host=127.0.0.1", "--json").stderr
        unchanged = json.loads(cli("--status", "--json").stdout)
        assert unchanged["status"]["pid"] == before["status"]["pid"]
        assert {row["project_id"]: row["pid"] for row in unchanged["workers"]} == original_pids
        refused = cli("--set-host=0.0.0.0", code=1)
        assert "authentication" in refused.stderr and config.read_text() == initial
        if require_gui:
            assert request(first["url"], urlsplit(first["url"]).path) == 200
        stop_daemon()
        print("Background: two real workers, reuse, and unauthenticated LAN refused", flush=True)

        config.write_text(initial + 'auth:\n  enabled: true\n  token: "smoke-secret-token"\n'
                          '  username: "smoke"\n  password: "smoke-password"\n', encoding="utf-8")
        for name in ("one", "two"):
            cli("--background", "--json", cwd=paths[name])
        previous = json.loads(cli("--status", "--json").stdout)
        changed = json.loads(cli("--set-host=0.0.0.0", "--json").stdout)
        assert changed["bind"] == "0.0.0.0" and changed["status"]["pid"] != previous["status"]["pid"]
        assert changed["restart_errors"] == [] and changed["mdns"] is None
        assert all(row["state"] == "ready" for row in changed["workers"])
        assert {row["project_id"] for row in changed["workers"]} == set(original_pids)
        assert {row["pid"] for row in changed["workers"]}.isdisjoint({row["pid"] for row in previous["workers"]})
        assert len(changed["engine_hosts"]) == 2 and all(row["bind"] == "127.0.0.1" for row in changed["engine_hosts"])
        text = cli("--status").stdout
        assert "HTTP bind: 0.0.0.0" in text and "mDNS: unavailable" in text and "smoke-secret-token" not in text
        assert "smoke-secret-token" not in json.dumps(changed)
        before_invalid_host = config.read_bytes()
        unavailable = cli("--set-host=203.0.113.1", code=1)
        assert "cannot bind daemon" in unavailable.stderr
        assert config.read_bytes() == before_invalid_host
        assert json.loads(cli("--status", "--json").stdout)["status"]["pid"] == changed["status"]["pid"]
        try:
            with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as probe:
                probe.bind(("::1", 0))
        except OSError:
            print("IPv6 loopback unavailable on this host", flush=True)
        else:
            ipv6 = json.loads(cli("--set-host=::1", "--json").stdout)
            assert ipv6["bind"] == "::1" and ipv6["ui"].startswith("http://[::1]:")
            assert all(row["state"] == "ready" for row in ipv6["workers"])
            assert len(ipv6["engine_hosts"]) == 2
            if require_gui:
                assert request(ipv6["ui"], "/") == 200
            print("IPv6: authenticated daemon host switch and both worker callbacks", flush=True)
        restored = json.loads(cli("--set-host=127.0.0.1", "--json").stdout)
        assert restored["bind"] == "127.0.0.1" and len(restored["engine_hosts"]) == 2
    finally:
        stop_daemon()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--require-gui", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="refact-launch-smoke-") as directory:
        root = Path(directory).resolve()
        root.chmod(0o700)
        smoke(args.binary.resolve(strict=True), root, args.require_gui)
    print("Launcher smoke passed (foreground, background, status, host restart, and cleanup).")
