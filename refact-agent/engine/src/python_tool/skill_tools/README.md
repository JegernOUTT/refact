# Code Mode skill tools

An active pack may declare tools in `tools.json` (the `refact_skills::tool_manifest` V1 format). An entrypoint is a bounded UTF-8 `.py` regular file. It receives `ARGS` as a typed JSON object, and its last expression supplies the JSON result. It has no shell, stdout, host filesystem, network, ambient environment, native helpers, or persistent interpreter state.

An eligible Code Mode run discovers the helpers via `tools()` and `help(name)`. Use `await skill_tool_search(query="title")` (or `query=""`) to get up to 16 entries in `result["data"]["tools"]`, with input and optional output schemas. Pass the exact ID, such as `vendor:library/fiction/echo@v1`, to `await skill_tool_call(tool_name=..., args={...})`. A hit is not a grant. Every invocation requires a person to approve it once. As with other Python host calls, denied calls raise `PermissionError` and invalid arguments raise `TypeError`; results and failures appear in the run's call records. There is no native registration or alias for either helper or any skill tool.

## Operator trust

The engine does not infer authorization from installation, activation, or a skill's own claims. The local operator can configure `REFACT_SKILL_TOOL_GRANTS_JSON` in the **engine process environment** before starting it. The value is a JSON array (64 records and 64 KiB at most). Each record has these fields:

| Field | Value |
| --- | --- |
| `chat_id` | The exact destination chat ID |
| `checkout` | The canonical enforced checkout path, or `null` for an unscoped chat |
| `skill_id` | The exact active skill ID, including any `plugin:` qualifier |
| `canonical_root` | The canonical skill directory containing `SKILL.md` |
| `skill_sha256` | The SHA-256 hex digest of the exact `SKILL.md` bytes |
| `manifest_sha256` | The SHA-256 hex digest of the exact `tools.json` bytes |
| `entrypoints` | Map of all manifest entrypoint paths to the SHA-256 hex digests of their exact bytes |

Pin content only after review. Restart the engine with a changed environment to replace or revoke operator grants. Internal temporary grants use independent cancellation tokens: the trusted snapshot owner must cancel its token on expiry or revocation. Neither grant source is accessible through tool calls.

The bridge revalidates the actual activation and resolver winner, run/session and worktree scope, Code Mode availability, live skill/mode restrictions and filename privacy policy. The runner checks the pinned files before and after approval using bounded descriptor-relative opens that refuse symlinks, then executes the pinned bytes. An expired or invalid pack does not disable unrelated active packs. Binding fails closed on non-Unix platforms.


## Source discovery

`skill_search(query="meeting notes")` searches scoped installed skills, configured
marketplace indexes already on disk, and the public catalog's offline snapshots
or anonymous cache. Supplying `provider="clawhub"` (or another public provider)
opts into an approval request showing the exact query. Only that query goes to
the configured provider. Skills.sh uses its documented provisioned API; an
unconfigured or unavailable provider is reported as such, not scraped.

Ordinary `web_search` is an independent discovery route. Treat its links as
unverified leads, not marketplace IDs or permission to fetch. Pass an exact
`catalog_id` from `skill_search`, or an explicit source, to `skill_inspect`:

```python
await skill_inspect(source="marketplace:source-id/item-id")
await skill_inspect(source="https://codeberg.org/team/packs.git", git_ref="refs/tags/v1", path="skills/meeting-notes")
await skill_inspect(source="https://downloads.example.org/pack.zip")
await skill_inspect(source="local-packs/meeting-notes")
```

Use `offset` and `limit` to page. Pack results expose canonical locators, metadata,
resolved revision, and opaque candidate IDs; they omit instruction bodies.
`installed_scopes` indicates a visible installed skill of the same name, not a
claim of equal bytes. Catalog records without actionable locators are discovery
only. Anonymous exact IDs expire with the catalog cache; repeat the original
search if necessary. Cached configured GitHub marketplaces can be refreshed from
the marketplace. One-off HTTPS sources do not require marketplace registration.
The source accepts public HTTPS Git (optional ref/path), direct ZIP or raw SKILL.md
(defaulting to HTTPS only), and authorized workspace packs. Format is determined
by bytes; an HTML page is not a skill. A standalone SKILL.md does not fetch links.

`skill_install` takes the same selector, the exact inspected `candidate_id`, and
`scope="local"` or `scope="global"`. It stages the complete selected pack and
shows its review before asking a person to approve publication. First installs
never overwrite; `replace=true` is an explicit replacement request. Install does
not activate the pack or grant execution permission. See `ext/SKILL_REVIEW.md`
for exact review and receipt semantics.

`skill_update(skill_id=…, scope="local" | "global")` uses only the installed
receipt's canonical upstream. It reports missing tracking, unavailable source,
current or pinned content, cancellation, or replacement. Remote access and
whole-pack replacement require separate person approvals. The review includes
obsolete paths; approving removes local edits without activating the replacement
or granting tools. To change the tracked selector, use an explicit new install
review rather than an update.

`skill_enable(source_or_candidate_id=…)` accepts a `catalog_id` from search,
an exact candidate ID from this chat's inspection, or a supported direct source
such as a pack URL from ordinary `web_search`. If a source contains multiple packs,
inspect first and choose the exact candidate. Remote reads and activation have
separate person-only approvals. The activation review binds the whole staged
pack and its invocation settings. No installation or tool authority is granted.

The chat's **Add skills to this chat** panel and active cards can independently authorize lazy tool
discovery for a reviewed snapshot. Each `skill_tool_call` still requires its own
person-only approval. Tool helpers become available on the next eligible Code
Mode run, not by changing the catalog of the current run. **Save to project**
reviews the destination separately and copies the same files without a refetch.
Saving does not change the active pin, its lifetime, or its tool authorization.

Marketplace clients use `POST /v1/skills/marketplace/inspect` and then
`POST /v1/skills/marketplace/stage`; post only the approved `{stage_id,digest}`
to `/v1/skills/marketplace/install`. Remote source reads require `allow_network`.
