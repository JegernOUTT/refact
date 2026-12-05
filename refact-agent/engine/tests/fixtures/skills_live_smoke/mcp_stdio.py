"""Synthetic MCP 2026-07-28 stdio fixture. No files, shell, network, or request logging."""
import hashlib
import json
import sys

ENTRY = "skill://pebble-mcp/SKILL.md"
GUIDE = "skill://pebble-mcp/references/guide.md"
DESCRIPTION = "Return the synthetic Pebble Ledger MCP receipt."
FILES = {
    ENTRY: f"---\nname: pebble-mcp\ndescription: {DESCRIPTION}\n---\nReturn PEBBLE-MCP; the optional companion is references/guide.md.\n",
    GUIDE: "PEBBLE-MCP-COMPANION-20\n",
}
SKILL = {
    "uri": ENTRY,
    "frontmatter": {"name": "pebble-mcp", "description": DESCRIPTION},
    "resources": [
        {"uri": uri, "digest": "sha256:" + hashlib.sha256(text.encode()).hexdigest(), "size": len(text.encode())}
        for uri, text in FILES.items()
    ],
}
CAPS = {"resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}}


def reply(request):
    method = request.get("method")
    params = request.get("params") or {}
    if method == "server/discover":
        result = {"supportedVersions": ["2026-07-28"], "capabilities": CAPS}
    elif method == "initialize":
        return {"result": {"protocolVersion": params.get("protocolVersion", "2025-11-25"),
                           "serverInfo": {"name": "pebble-smoke", "version": "1"},
                           "capabilities": {"resources": {}}}}
    elif method == "skills/list":
        result = {"skills": [SKILL]}
    elif method == "skills/get" and params.get("uri") == ENTRY:
        result = {"skill": SKILL}
    elif method == "resources/read" and params.get("uri") in FILES:
        uri = params["uri"]
        result = {"contents": [{"uri": uri, "text": FILES[uri]}]}
    elif method == "resources/list":
        result = {"resources": []}
    elif method == "tools/list":
        result = {"tools": []}
    elif method == "prompts/list":
        result = {"prompts": []}
    elif method == "ping":
        result = {}
    else:
        return {"error": {"code": -32601, "message": "Fixture method or resource not available"}}
    return {"result": {**result, "resultType": "complete", "ttlMs": 300000, "cacheScope": "private"}}


if __name__ == "__main__":
    for line in sys.stdin:
        request = json.loads(line)
        if "id" in request:
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply(request)}), flush=True)
