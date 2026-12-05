#!/usr/bin/env python3
"""Refresh the OpenAI Plugins discovery snapshot explicitly; never runs on search."""

import concurrent.futures
import hashlib
import json
from pathlib import Path
import re
import sys
import urllib.request

REPO = "https://github.com/openai/plugins"
SEGMENT = re.compile(r"[a-zA-Z0-9_.-]{1,128}")
DESTINATION = Path(__file__).resolve().parents[2] / (
    "refact-agent/engine/crates/refact-skills/data/openai-plugins.json"
)


def safe(path):
    if not isinstance(path, str):
        return None
    path = path.removeprefix("./").removesuffix("/")
    parts = path.split("/")
    if len(path) <= 512 and all(
        SEGMENT.fullmatch(part) and part not in (".", "..") for part in parts
    ):
        return path
    return None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def get(url, limit):
    with urllib.request.build_opener(NoRedirect()).open(url, timeout=15) as response:
        content = response.read(limit + 1)
    if len(content) > limit:
        raise ValueError("metadata endpoint exceeded byte limit")
    return content


def discover(commit):
    tree = json.loads(get(f"https://api.github.com/repos/openai/plugins/git/trees/{commit}?recursive=1", 8 << 20))
    if tree["sha"] != commit or tree["truncated"] or len(tree["tree"]) > 20_000:
        raise ValueError("expected complete bounded tree at requested commit")
    files = {
        node["path"]: node["sha"] for node in tree["tree"]
        if node["type"] == "blob" and node["mode"] in ("100644", "100755")
        and node["path"] == safe(node["path"])
    }

    def manifest(path):
        expected = files[path]
        content = get(f"https://raw.githubusercontent.com/openai/plugins/{commit}/{path}", 64 << 10)
        blob_sha = hashlib.sha1(f"blob {len(content)}\0".encode() + content).hexdigest()
        if blob_sha != expected:
            raise ValueError(f"manifest blob does not match pinned tree: {path}")
        return json.loads(content)

    plugins = manifest(".agents/plugins/marketplace.json")["plugins"]
    if len(plugins) > 128:
        raise ValueError("too many plugins")
    plugin_dirs = set()
    for plugin in plugins:
        source = plugin["source"]
        if source["source"] != "local":
            continue
        plugin_dir = safe(source.get("path"))
        if not plugin_dir:
            raise ValueError("invalid local plugin path")
        plugin_dirs.add(plugin_dir)

    def skills(plugin_dir):
        definition = manifest(f"{plugin_dir}/.codex-plugin/plugin.json")
        if "skills" not in definition or definition["skills"] is None:
            return []
        directory = safe(definition["skills"])
        if not directory:
            raise ValueError("invalid manifest-declared skills path")
        root = f"{plugin_dir}/{directory}/"
        return [file.removesuffix("/SKILL.md") for file in files if file.startswith(root) and file.endswith("/SKILL.md")]

    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        paths = sorted({path for batch in pool.map(skills, sorted(plugin_dirs)) for path in batch})
    if not paths or len(paths) > 1_024:
        raise ValueError("unexpected number of skill paths; review the upstream change")
    return {"repository": REPO, "commit": commit, "paths": paths}


if __name__ == "__main__":
    if len(sys.argv) != 2 or not re.fullmatch(r"[0-9a-f]{40}", sys.argv[1]):
        sys.exit("usage: refresh_openai.py <full openai/plugins commit SHA>")
    DESTINATION.parent.mkdir(exist_ok=True)
    DESTINATION.write_text(json.dumps(discover(sys.argv[1]), indent=2) + "\n", encoding="utf-8")
