# Public marketplace catalog contract

[inventory.json](inventory.json) records upstream capabilities and evidence; the runtime defaults below are separate. Evidence reviewed 2026-12-05. [fixtures.json](fixtures.json) contains synthetic wire responses and normalized expectations, not live service data. Discovery is independent of package resolution and installation.

## Runtime coverage

| Provider | Default runtime state | Discovery and locator support |
| --- | --- | --- |
| [Skills.sh](https://skills.sh/docs/api) | **Setup required** without `REFACT_SKILLS_SH_OIDC_TOKEN` | Browse/search using a current, authorized Vercel project OIDC bearer token. Discovery only. No undocumented endpoint fallback. |
| [ClawHub](https://clawhub.ai) | **Enabled** | Anonymous browse/search. An exact hosted locator is emitted only when an owner, slug, and concrete version are present. Live search can return `version: null`; the matching result then has no locator. |
| [SkillsMP](https://skillsmp.com) | **Enabled for keyword search**; browse **unsupported** | Anonymous keyword REST only. GitHub skill-directory candidates where available. The optional paid key and hybrid endpoint are not used by this adapter. |
| [Smithery](https://api.smithery.ai) | **Setup required** without `REFACT_SMITHERY_API_KEY` | Browse/search the documented bearer-authenticated skills API. Discovery only; not the MCP registry. |
| [AgentSkills.codes](https://agentskills.codes) | **Enabled** | Anonymous browse/search; discovery only. |
| [SkillMD](https://api.skillmd.com) | **Enabled** | Anonymous browse/search on the `/v1` API; discovery only. |
| [OpenAI Plugins](https://github.com/openai/plugins) | **Enabled** | Offline metadata snapshot of 533 manifest-declared skill paths, pinned to `981b02c0c44058b595f3b4180002c3ae3c806d40`. Browse and filter locally; no GitHub request on search. Candidates pin the full commit and skill directory. |
| Other directories | **Unsupported** unless added explicitly | Create a local custom manifest with GitHub skill-directory locators, or use the separate existing GitHub source workflow for a repository. No arbitrary feed requests, HTML scraping, or claim to cover every directory. |

## Use and configuration

In **Skills Marketplace → Public skill catalogs**, enter keywords and submit, or submit an empty query to browse. This section does not contact public providers until submission; submitted keywords are sent to enabled online providers, so do not enter secrets. Public results are not installable from this view. The existing bundled Skills, Commands, and Subagents marketplace sources and install routes are unchanged.

Machine clients can call `GET /v1/skills/marketplace/catalogs?q=notes&provider=clawhub` (both parameters optional). The response contains `operation`, `providers` (state, reason, URL, package capability, item count and diagnostics), and `groups` (a `primary` hit and full `alternatives`). Hits retain `source_id`, provider identity, display metadata, and an optional untrusted `resolution`. An empty input browses; an unknown provider or invalid query returns 400. Failures and setup requirements are reported per provider, so a successful empty result is distinguishable from unavailability. The in-process engine wrapper is `ext::skill_catalogs::discover_skill_catalogs`; `refact_skills::catalog_service::CatalogClient` also accepts a custom transport for offline use. SK-9 should inspect candidates through its resolver and policy, never the legacy bundled installation route.

To change defaults, create `skill_catalogs.json` in the **user** Refact config directory (not the current project). The engine re-reads it on discovery. Unknown fields, invalid origins, duplicate custom IDs, or unsupported schema versions reject the file without reflecting its contents; fix it or remove it to restore defaults. Set documented credentials in the engine's environment, not in this file or in a query. An absent, malformed, rejected, or expired credential is reported as setup required; restart/refresh engine provisioning as needed for rotating Vercel OIDC. Authenticated results are not cached, and bearer headers are not forwarded by redirects. The HTTP client uses HTTPS to fixed documented origins, no proxies or redirects.

```json
{
  "version": 1,
  "enabled": {"clawhub": false, "skillsmp": false},
  "custom": [
    {
      "id": "team",
      "label": "Team-curated catalog",
      "enabled": true,
      "items": [
        {
          "id": "format-notes",
          "name": "Format Notes",
          "description": "Format meeting notes",
          "github_skill_url": "https://github.com/example-org/example-repo/tree/main/skills/format-notes"
        }
      ]
    }
  ]
}
```

Custom providers have IDs like `custom:team` and are searched locally. Pin a full Git commit in the locator where available; choose the directory containing `SKILL.md`, not a repo root or a `blob` URL for an individual file. Discovery never resolves branches or fetches packages. Identical syntactically valid locator shapes (including a pinned Git-tree locator and equivalent GitHub tree URL) group together without dropping alternative provenance. Similar names, differing ref/version/path, or metadata without origin are **not** proof of equivalence.

Each online operation makes at most three requests per provider (24 requested rows per page, at most 72 results per provider); oversized bodies, excessive rows and cyclic cursors are rejected or reported. Only one request sequence per provider is in flight at a time. Anonymous successful responses are cached for five minutes in a bounded process-local cache. Per-process request budgets are 12/minute per HTTP provider, except the documented SkillsMP quota of 10/minute and 50/day. On `429`, honor `Retry-After` (seconds or HTTP date) without automatically retrying; otherwise use a 60-second cooldown. All results are untrusted metadata until later independent resolution, validation and approval.

## Upstream provider contracts

| Provider | Discovery status and documented surface | First-pass resolver handoff |
| --- | --- | --- |
| [Skills.sh](https://skills.sh/docs/api) | **Provisioning-required.** Versioned `GET /api/v1/skills` (zero-based `page`, `pagination.hasMore`) and `GET /api/v1/skills/search` (`q`, bounded, no continuation) use `data[]`. The official API requires a short-lived Vercel project OIDC token, sent as bearer or `x-vercel-oidc-token`. Refact should not assume it has a Vercel project/token or use the undocumented anonymous CLI endpoint. | None. `id` is provider identity; `url` is for display; a repo-only `installUrl` is not a skill reference. The documented detail endpoint can supply a nullable file snapshot and hash; that is not part of this contract. |
| [ClawHub](https://docs.openclaw.ai/clawhub/api) | **Supported.** Anonymous `GET /api/v1/skills` → `items[]`, opaque `nextCursor` (null terminates); `GET /api/v1/search?q=…` → `results[]` (bounded, no continuation). Identify rows by `ownerHandle/slug` (slugs are not globally unique); use `latestVersion.version` on list and `version` on search when present. A search row without a publisher handle cannot be safely identified; skip it rather than guessing. | Exact hosted `{ownerHandle, slug, version}` candidate. Verify version metadata and file hashes via the [version/download contract](https://docs.openclaw.ai/clawhub/http-api); pass `ownerHandle` to the version and download endpoints and request ZIP with explicit `version`. The [download handler](https://github.com/openclaw/clawhub/blob/51c41ea09100285318c22556ed0ded063cc4a567/convex/downloads.ts) returns 404 for a missing exact version; never retry without a version or use `latest`. An unversioned response can be a JSON current-GitHub handoff, which this adapter does not follow. |
| [SkillsMP](https://skillsmp.com/openapi.json) | **Supported** for ordinary keyword REST `GET /api/v1/skills/search`: anonymous access is documented (50 requests/day and 10/min at review); bearer API keys are optional for keyword REST. Start `page=1`; parse `success`, `data.skills`, `data.pagination.hasNext`; totals can be lower bounds or capped. No unfiltered browse. Hybrid search is an authenticated pilot reported disabled in production, not a fallback. | A `githubUrl` identifying a skill directory may go to the shared GitHub resolver for validation and pinning; a repository root, provider `skillUrl`, or ambiguous ref/path is not sufficient. Don't derive a path by decoding the opaque SkillsMP `id`. |
| [Smithery](https://smithery.mintlify.dev/docs/api-reference/skills/list-or-search-skills.md) | **Provisioning-required.** The published OpenAPI declares bearer auth for `GET /skills` (optional `q`, one-based `page`, `pageSize`, `skills[]` + `pagination`). A no-credential read probe returned JSON, but the published contract does not guarantee anonymous access. Use the skills API, not the server/MCP registry. | None. Use `namespace/slug` as the provider identity. Nullable `gitUrl` and inline `prompt` are not verified package origins; don't install prompts or MCP server entries. |
| [AgentSkills.codes](https://agentskills.codes/openapi.json) | **Supported** for anonymous `GET /api/v1/skills` (optional `q`, `limit`, `offset`; `skills[]`, `total`, `limit`, `offset`). Use the numeric `id` as a string for identity and `slug` only for its catalog page. | None. Its official spec says `/api/skills/download/{id}` can synthesize `SKILL.md` when the original upstream is gone; do not treat that ZIP or a page-rendered Markdown view as an original package. |
| [SkillMD](https://skillmd.com/openapi.json) | **Supported** for anonymous `GET /v1/skills` (`items`, `limit`, `offset`; no total, stop on a short page) and `GET /v1/search?q=…` (`q`, `items`; bounded, no documented offset). Preserve the `owner/name` slug. The `/api/search` variant is a separate contract. | None in this pass. `raw_url` can be only one file of a pack; don't turn it into a single-file install. The [official repo](https://github.com/skillmds/SkillMD/blob/main/docs/registry-api.md) separately documents bundle manifests, file SHA-256 and provenance for any future resolver integration. |
| [OpenAI Plugins](https://github.com/openai/plugins/blob/981b02c0c44058b595f3b4180002c3ae3c806d40/README.md) | **Supported** for the checked-in default `.agents/plugins/marketplace.json` at a pinned Git commit. This is repository-backed browse, not a hosted search API. The API-key-login marketplace is a separate manifest and out of scope. | Local `source.source: local` plugin paths only. Read `.codex-plugin/plugin.json`; enumerate real `SKILL.md` files under its declared `skills` directory in the same tree. Keep the commit and full skill directory path. Do not follow external sources or load hooks, apps, MCP servers, agents, or commands. |

`status` on a provider summarizes discovery. Per-operation status is authoritative: **supported** means documented and in scope here; **provisioning-required** means the documented surface is in scope but needs explicit credential provisioning; **unsupported** means no adapter operation or automatic fallback in this delivery, even if upstream offers a different surface. These are capability decisions, not package trust verdicts.

### Comparison to bundled Refact sources

The [engine config](../../refact-agent/engine/src/yaml_configs/extensions_marketplace_sources.json) (v1, `updated_at: 2026-04-26`) contains 24 built-ins: three disabled `builtin_embedded` starter sources and 21 enabled `builtin_github` repositories (20 `scan`, one `manifest`: `wshobson-agents`). The bundled-source configuration contains no remote search providers; even entries named “Marketplace” are handled as GitHub repos. Public catalogs are configured separately. Bundled sources span skill, command, and subagent; the public catalogs expose only skills. OpenAI Plugins is the closest match to a Git-backed manifest source, but its Codex manifest layout is distinct and must not be passed to an existing Claude manifest parser as if interchangeable. Keep the existing source IDs, enablement, parser modes, and behavior unchanged. The `bundled_baseline` groups record all current IDs for this comparison.

## Adapter expectations

- Normalize discovery to `items`, `next_page`, `diagnostics`. Normalize each item to `provider_id`, `external_id` (string scoped to the provider), `kind: "skill"`, `name`, nullable `description`, nullable `version`, nullable display-only `catalog_url`, and nullable `resolution`. Do not infer a package name/path from display labels, join results across catalogs by name, or turn ranking/verification badges into trust. In the OpenAI tree, identity is the full repo-relative skill directory; the plugin manifest's version is not a skill version.
- Keep pagination provider-specific: preserve the upstream cursor, increment documented page/offset tokens, and do not manufacture pagination for bounded search endpoints. For AgentSkills.codes, stop when the offset plus returned rows reaches `total` (or no rows advance the offset); for SkillMD listing, a full page yields another offset even though that next page can be empty. Bound calls, stop on repeated/non-advancing tokens, honor `429` / `Retry-After`, and distinguish a genuine empty 200 from a provider failure. An unavailable or unprovisioned provider must not erase successful results from other sources.
- `resolution` is a typed **candidate** locator, not downloaded, installed, trusted, or necessarily resolvable. The only first-pass variants are `clawhub-version` (publisher handle, slug, exact version), `github-skill-url` (untrusted GitHub tree URL handed to the resolver for validation and pinning), and `git-tree-skill` (repo URL, pinned commit, safe repo-relative skill directory). The resolver must validate the host, path and ref, enforce bounded reads and archive/path checks, and verify available integrity metadata before any package write. Do not substitute another package/version/source on error. For OpenAI, reject path escape and anything outside the manifest-declared skills subtree; do not infer that plugin-level assets or permissions come with a skill.
- Credentials, if ever provided, are provider-scoped, supplied outside the manifest, and excluded from fixtures, normalized data, user-facing errors, caches, and logs. No cross-host credential forwarding; do not query an undocumented endpoint on missing provisioning. Browsing and inspecting metadata never invokes a skill, a provider CLI, or plugin code.

## Offline fixtures

Every case names a provider/operation. `response` models parsed HTTP `status`, `headers`, and `body` (a JSON object, plain-text error, or base64 archive with `body_encoding: "base64"`); `tree` models a synthetic Git snapshot (JSON file values are already parsed). `expected` is either the normalized discovery page or a resolve-stage expectation (such as exact version file metadata or an unsupported download response). Paths, counts, IDs, SHAs, and all `SKILL.md` content are fabricated for tests. Do not dereference fixture URLs or commit IDs. The checker reads the sample ZIP in memory and compares its file digest to the version fixture. Neither it nor the Rust catalog tests contact a live service or verify installation. The Rust service tests use a mock transport to check request shape, auth state, bounded pagination, backoff, anonymity, failure reporting and provenance grouping.

From the repository root:

```sh
python3 docs/marketplace-catalog/verify_fixtures.py
cargo test --manifest-path refact-agent/engine/Cargo.toml --offline --locked -p refact-skills
```

### Optional live verification lanes

- Anonymous smoke checks, not CI: query one documented discovery endpoint at a time via the new API's `provider` filter. Do not retry when throttled. One-row HTTP 200 responses were observed for ClawHub list/search, SkillsMP keyword search, AgentSkills.codes list, and SkillMD list/search on 2026-12-05.
- Authenticated smoke checks need a real, authorized Vercel project OIDC token or Smithery key. Missing/rejected setups are covered offline; authenticated live access was not exercised. Never print headers, tokens, or raw authenticated response bodies in diagnostic logs.
- Maintainer-only snapshot refresh: `python3 docs/marketplace-catalog/refresh_openai.py <full-commit-sha>` reads the pinned Git tree and the default marketplace/local plugin JSON manifests from official GitHub origins. It verifies manifest blob hashes and records only contained regular `SKILL.md` parent paths; it does not read skill bodies or plugin code. Review the resulting snapshot diff before committing it. This refresh is not invoked by the engine or CI.
