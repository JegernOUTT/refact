"""Validate the catalog handoff data offline; not a runtime provider implementation."""

import base64
import hashlib
import io
import json
import re
import zipfile
from pathlib import Path, PurePosixPath
from urllib.parse import parse_qs, urlsplit
from unittest.mock import patch

import refresh_openai


HERE = Path(__file__).resolve().parent
STATUSES = {"supported", "provisioning-required", "unsupported"}


def unique_object(pairs):
    obj = dict(pairs)
    assert len(obj) == len(pairs), f"duplicate JSON key: {pairs}"
    return obj


def load(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_object)


def verify_openai_refresh(snapshot, expected_path):
    # Build a synthetic Git tree. The refresh must only retrieve the two regular
    # manifests, not skill files, symlinks, or anything from the external plugin.
    files = snapshot["files"]
    marketplace = ".agents/plugins/marketplace.json"
    plugin = "plugins/notes/.codex-plugin/plugin.json"
    blobs = {path: json.dumps(files[path]).encode() for path in (marketplace, plugin)}
    fake_files = {**blobs, f"{expected_path}/SKILL.md": b"not read"}
    tree = [
        {"path": path, "type": "blob", "mode": "100644", "sha": hashlib.sha1(
            f"blob {len(content)}\0".encode() + content
        ).hexdigest()}
        for path, content in fake_files.items()
    ]
    tree += [
        {"path": "plugins/notes/skills/symlink/SKILL.md", "type": "blob", "mode": "120000", "sha": "0" * 40},
        {"path": "plugins/notes/skills/../outside/SKILL.md", "type": "blob", "mode": "100644", "sha": "0" * 40},
        {"path": "plugins/notes/elsewhere/SKILL.md", "type": "blob", "mode": "100644", "sha": "0" * 40},
    ]
    commit = snapshot["commit"]
    urls = {
        f"https://api.github.com/repos/openai/plugins/git/trees/{commit}?recursive=1":
            json.dumps({"sha": commit, "truncated": False, "tree": tree}).encode(),
        **{f"https://raw.githubusercontent.com/openai/plugins/{commit}/{path}": body
           for path, body in blobs.items()},
    }
    with patch.object(refresh_openai, "get", side_effect=lambda url, _limit: urls[url]) as get:
        assert refresh_openai.discover(commit) == {
            "commit": commit, "repository": snapshot["repository"], "paths": [expected_path],
        }
        assert get.call_count == 3

    official = load(refresh_openai.DESTINATION)
    assert official["repository"] == refresh_openai.REPO
    assert re.fullmatch(r"[0-9a-f]{40}", official["commit"])
    paths = official["paths"]
    assert 0 < len(paths) <= 1024 and paths == sorted(set(paths))
    assert all(path == refresh_openai.safe(path) for path in paths)


def verify():
    manifest = load(HERE / "inventory.json")
    fixtures = load(HERE / "fixtures.json")
    assert manifest["version"] == fixtures["version"] == 1
    providers = {p["id"]: p for p in manifest["providers"]}
    assert len(providers) == len(manifest["providers"]) == 7
    for p in providers.values():
        assert {op["status"] for op in p["operations"].values()} <= STATUSES
        assert p["status"] == next(
            state for state in ("supported", "provisioning-required", "unsupported")
            if any(p["operations"][k]["status"] == state for k in ("browse", "search"))
        ), p["id"]
        assert p["evidence"] and all(url.startswith("https://") for url in p["evidence"])

    baseline = manifest["bundled_baseline"]
    bundled = load(HERE.parents[1] / baseline["path"])
    assert (baseline["version"], baseline["updated_at"]) == (
        bundled["version"], bundled["updated_at"]
    )
    source_fields = ("source_kind", "enabled", "parser_mode")
    grouped = [dict(id=source_id, **{k: g[k] for k in source_fields})
               for g in baseline["groups"] for source_id in g["ids"]]
    assert len({s["id"] for s in grouped}) == len(grouped)
    assert {tuple(s[k] for k in ("id", *source_fields)) for s in grouped} == {
        tuple(s[k] for k in ("id", *source_fields)) for s in bundled["sources"]
    }

    by_id = {c["id"]: c for c in fixtures["cases"]}
    assert len(by_id) == len(fixtures["cases"])
    assert {c["provider_id"] for c in by_id.values()} == providers.keys()
    for c in by_id.values():
        pid = c["provider_id"]
        p = providers[pid]
        assert p["operations"][c["operation"]]["status"] != "unsupported", c["id"]
        assert ("tree" in c) != ("response" in c), c["id"]
        expected = c["expected"]
        if "response" in c:
            response = c["response"]
            assert c["request"].startswith("GET /")
            assert {"authorization", "cookie", "x-vercel-oidc-token"}.isdisjoint(
                h.lower() for h in response["headers"]
            )
            if response["headers"]["Content-Type"] == "application/json":
                assert isinstance(response["body"], dict), c["id"]
            else:
                assert isinstance(response["body"], str), c["id"]
        seen = set()
        for row in expected.get("items", []):
            assert row.keys() == {"provider_id", "external_id", "kind", "name",
                                  "description", "version", "catalog_url", "resolution"}
            assert row["provider_id"] == pid and row["kind"] == "skill"
            assert isinstance(row["external_id"], str) and row["external_id"] not in seen
            seen.add(row["external_id"])
            if row["resolution"] is not None:
                assert p["operations"]["resolve"]["status"] == "supported", c["id"]

    # Verify edge cases using the raw provider fields, not only the expected values.
    def pair(case_id):
        c = by_id[case_id]
        return c["response"]["body"], c["expected"]

    raw, expect = pair("skills-sh-list")
    assert raw["pagination"]["hasMore"]
    assert expect["next_page"] == {"page": raw["pagination"]["page"] + 1}
    assert by_id["skills-sh-oidc-rejected"]["response"]["status"] == 401
    assert by_id["skills-sh-oidc-rejected"]["expected"]["diagnostics"] == [
        {"code": "provisioning-required"}
    ]
    for case_id in ("clawhub-list", "clawhub-list-terminal"):
        raw, expect = pair(case_id)
        item, = raw["items"]
        row, = expect["items"]
        assert row["external_id"] == f'{item["ownerHandle"]}/{item["slug"]}'
        assert expect["next_page"] == ({"cursor": raw["nextCursor"]} if raw["nextCursor"] else None)
        if item["latestVersion"] is None:
            assert row["resolution"] is None
        else:
            assert row["resolution"] == {
                "kind": "clawhub-version", "owner_handle": item["ownerHandle"],
                "slug": item["slug"], "version": item["latestVersion"]["version"],
            }
    raw, expect = pair("clawhub-current-github-not-hosted")
    assert raw["sourceRef"] == "public-github" and expect["resolution"] is None
    c = by_id["clawhub-exact-version-missing"]
    assert parse_qs(urlsplit(c["request"].split()[1]).query)["version"] == ["1.2.3"]
    assert c["response"]["status"] == 404 and c["expected"]["resolution"] is None

    raw, expect = pair("skillsmp-search-inexact")
    pagination = raw["data"]["pagination"]
    assert raw["success"] and pagination["hasNext"] and not pagination["totalIsExact"]
    assert expect["next_page"] == {"page": pagination["page"] + 1}
    first, second = expect["items"]
    assert first["resolution"]["url"] == raw["data"]["skills"][0]["githubUrl"]
    assert second["resolution"] is None
    c = by_id["skillsmp-rate-limit"]
    assert c["response"]["status"] == 429
    assert c["expected"]["diagnostics"][0]["retry_after_seconds"] == int(
        c["response"]["headers"]["Retry-After"]
    )
    raw, expect = pair("smithery-search")
    item, = raw["skills"]
    row, = expect["items"]
    assert item["gitUrl"] is None and row["resolution"] is None
    assert row["external_id"] == f'{item["namespace"]}/{item["slug"]}'
    raw, expect = pair("agentskills-codes-search")
    assert expect["items"][0]["external_id"] == str(raw["skills"][0]["id"])
    assert expect["next_page"] == {"offset": raw["offset"] + len(raw["skills"])}
    raw, expect = pair("skillmd-search-pack-discovery-only")
    assert raw["items"][0]["type"] == "pack" and expect["items"][0]["resolution"] is None
    assert expect["next_page"] is None

    c = by_id["openai-plugins-pinned-local-skill"]
    snapshot, expect = c["tree"], c["expected"]
    assert re.fullmatch(r"[0-9a-f]{40}", snapshot["commit"])
    files = snapshot["files"]
    local, external = files[".agents/plugins/marketplace.json"]["plugins"]
    assert local["source"]["source"] == "local" and external["source"]["source"] == "url"
    directory = PurePosixPath(local["source"]["path"])
    plugin = files[str(directory / ".codex-plugin/plugin.json")]
    row, = expect["items"]
    ref = row["resolution"]
    assert ref["repository"] == snapshot["repository"] and ref["commit"] == snapshot["commit"]
    assert PurePosixPath(ref["path"]).parent == directory / plugin["skills"]
    assert ".." not in PurePosixPath(ref["path"]).parts
    assert expect["diagnostics"] == [{"code": "unsupported", "external_id": external["name"]}]
    verify_openai_refresh(snapshot, ref["path"])
    content = files[f'{ref["path"]}/SKILL.md'].encode("utf-8")
    raw, expect = pair("clawhub-version")
    file, = raw["version"]["files"]
    assert file["size"] == len(content) and file["sha256"] == hashlib.sha256(content).hexdigest()
    assert expect["files"] == [{k: file[k] for k in ("path", "size", "sha256")}]
    c = by_id["clawhub-hosted-zip"]
    response = c["response"]
    assert response["status"] == 200 and response["headers"]["Content-Type"] == "application/zip"
    assert response["body_encoding"] == "base64" and c["expected"] == expect
    with zipfile.ZipFile(io.BytesIO(base64.b64decode(response["body"], validate=True))) as archive:
        assert archive.namelist() == [file["path"], "_meta.json"]
        assert hashlib.sha256(archive.read(file["path"])).hexdigest() == file["sha256"]
        meta = json.loads(archive.read("_meta.json"))
        assert (meta["slug"], meta["version"]) == (
            expect["resolution"]["slug"], expect["resolution"]["version"]
        )
    print(f"Verified {len(by_id)} mock cases, {len(providers)} providers, and {len(grouped)} bundled IDs")


if __name__ == "__main__":
    verify()
