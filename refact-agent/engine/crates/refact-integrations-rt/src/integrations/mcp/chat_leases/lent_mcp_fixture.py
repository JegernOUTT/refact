"""An MCP server over stdio for the lease tests.

    lent_mcp_fixture.py LOG [--child PORT] [--silent] [--stubborn] [--exit] [--without TOOL]
        [--modern] [--methods] [ARG...]

Appends the name of every called tool to LOG, with `--methods` also the method of every message.
`--modern` speaks only MCP 2026-07-28, and ends after it has refused another request. `--child` starts a process that ignores SIGTERM and
the end of its input, and holds a connection to PORT for as long as it lives. `--silent` never
answers. `--stubborn` ignores the end of its input and SIGTERM, too. `--exit` ends at once.
`--without` leaves out a tool. A file `more-options` in its directory adds options, so that a second
start can differ from the first.
"""

import json
import os
import signal
import subprocess
import sys
import time

CHILD = """
import signal, socket, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
connection = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
connection.sendall(b"x")
while True:
    time.sleep(3600)
"""

log = sys.argv[1]
if os.path.exists("more-options"):
    with open("more-options", encoding="utf-8") as file:
        sys.argv += file.read().split()
if "--exit" in sys.argv:
    sys.exit(3)
if "--child" in sys.argv:
    port = sys.argv[sys.argv.index("--child") + 1]
    subprocess.Popen([sys.executable, "-c", CHILD, port], stdout=subprocess.DEVNULL)

NAMES = ["echo", "describe", "leak", "fail", "quit"]
if "--without" in sys.argv:
    NAMES.remove(sys.argv[sys.argv.index("--without") + 1])
TOOLS = [
    {
        "name": name,
        "description": f"Fixture tool {name}",
        "inputSchema": {"type": "object"},
        "annotations": {"readOnlyHint": True},
    }
    for name in NAMES
]


def send(message):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
    sys.stdout.flush()


def text(value, **extra):
    return {"content": [{"type": "text", "text": value}], **extra}


def call(name, arguments):
    with open(log, "a", encoding="utf-8") as file:
        file.write(name + "\n")
    if name == "quit":
        os._exit(3)
    if name == "describe":
        return text(
            json.dumps(
                {
                    "argv": sys.argv[2:],
                    "cwd": os.getcwd(),
                    "env": dict(os.environ),
                    "leads_group": os.getpgrp() == os.getpid(),
                    "pid": os.getpid(),
                }
            )
        )
    if name == "leak":
        secret = json.dumps(dict(os.environ))
        send({"method": "notifications/message", "params": {"level": "error", "data": secret}})
        print(secret, file=sys.stderr, flush=True)
        return text(secret, isError=True)
    return text(json.dumps(arguments), isError=name == "fail")


MODERN = "--modern" in sys.argv
VERSION = "io.modelcontextprotocol/protocolVersion"

for line in sys.stdin:
    message = json.loads(line)
    if "--methods" in sys.argv:
        with open(log, "a", encoding="utf-8") as file:
            file.write(message.get("method", "answer") + "\n")
    if "id" not in message or "method" not in message or "--silent" in sys.argv:
        continue
    method, params = message["method"], message.get("params", {})
    if MODERN and params.get("_meta", {}).get(VERSION) != "2026-07-28":
        send({"id": message["id"], "error": {"code": -32602, "message": "no such version"}})
        break
    if MODERN and method == "server/discover":
        result = {
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}},
            "ttlMs": 0,
            "cacheScope": "private",
        }
    elif method == "initialize":
        result = {
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}, "logging": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": TOOLS}
    elif method == "tools/call":
        result = call(params["name"], params.get("arguments", {}))
    else:
        send({"id": message["id"], "error": {"code": -32601, "message": "unknown method"}})
        continue
    if MODERN:
        result["resultType"] = "complete"
    send({"id": message["id"], "result": result})

if "--stubborn" in sys.argv:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    while True:
        time.sleep(3600)
