---
name: refact-skill-authoring
description: Discover, diagnose, write and evaluate a reusable skill or troubleshoot activation.
user-invocable: false
---

# Skill authoring and discovery

## Use the best match now

Before specialized work, check the latest **Skill update**. Apply active guidance; otherwise activate the best eligible ID natively, e.g. `activate_skill(name="release-notes")`. Keep any plugin namespace. Check the response and next update. Don't wait for the user to name a skill or reload an active one.

- Missing shipped headers? `activate_skill(name="builtin:catalog:capabilities")` lists metadata only. Activate one relevant `builtin:capability:…` without arguments. `builtin:workflow:…` is engine-owned.
- `disable-model-invocation: true` blocks model use; `user-invocable: false` blocks slash use. Only users invoke MCP skills via slash. For an active MCP skill read only its listed supporting text URI with `resource`.

## No suitable installed skill?

For a specialized task, proactively use these Python bindings when offered. Check `ok`, errors and truncation at each step; choose by fit, not rank.

**Start offline:** `s = await skill_search(query="release notes")`. Compare `s["data"]["results"]` by source, scope and description. Reuse a suitable installed winner. A same-name install doesn't prove identical content. If nothing fits, continue without a pack rather than downloading unrelated code.

**Inspect one promising lead:** `i = await skill_inspect(source=hit["catalog_id"])` for a catalog hit, or pass a workspace hit's `inspect_source` unchanged **only to inspect**, never `candidate_key`. For a known pack directory use `source="packs/release-notes"`. Check source and select the exact `p` in `i["data"]["results"]` by name, path, revision and `model_invocable`. Inspection returns metadata, not instructions or trust. Reinspect stale candidates.

Choose one route:

- **One-off:** `await skill_enable(source_or_candidate_id=p["candidate_id"])` activates in this chat without installing. Check the returned revision.
- **Reusable project workflow:** when project writes are in scope, proactively install a strong match. For the catalog example use `r = await skill_install(source=hit["catalog_id"], candidate_id=p["candidate_id"], scope="local")`. Keep the inspected source and any `git_ref`/`path`. Check `installed` and `revision`; installation doesn't activate. Verify the winner with `await skill_diagnose(name=p["name"])`, then call native `activate_skill` with that ID. Report what persisted and where. Reserve global installs for explicit cross-project intent.

Python `skill_install`, `skill_enable` and `skill_update` have **no built-in approval**, including their source fetch. Remote inspection and explicit public-provider search still ask. Respect policy, scope and refusals. Never default to `replace=True`. Only for an intentional upstream refresh of a tracked, unmodified install use `await skill_update(skill_id="release-notes", scope="local")`: this can replace the entire pack, not just check it. Protect local edits; verify status, diagnose and reactivate after changes.

Activation grants nothing. `allowed-tools` can narrow access. Don't run bundled scripts by default. When offered, use `skill_tool_search` for relevant manifest tools and `skill_tool_call` only under separate grant and call approvals.

## Write a small project skill

Use an approved editor for `.refact/skills/release-notes/SKILL.md`:

```markdown
---
name: release-notes
description: Draft release notes from merged changes between two revisions.
when_to_use: Summarize customer-facing changes between tags.
---

1. Confirm both revisions and the audience. Ask for missing endpoints.
2. Separate fixes, breaking changes and internal work. Cite each change.
3. Flag unverified effects. Return a draft; don't publish.
```

Use the exact filename and matching directory name. `.agents/skills` uses portable Agent Skills rules (lowercase kebab-case, required description up to 1,024 characters). `.claude/skills` can infer a missing name and description from the folder and first nonblank body line. Discover these in place; `scope="local"` writes to this checkout's `.refact/skills`, not either compatibility root.

Put the task in `description`, alternate trigger phrases in `when_to_use`, and decisions and stop conditions in the body. `@include references/checklist.md` needs a real pack-relative text file; edits change the pinned revision. Test activation with companions. Avoid hooks, `shell` and command substitutions: parsing doesn't imply activation.

## Test and diagnose

- In **Extensions → Skills**, **Run tests / Compare draft** before saving. **Run Offline** checks isolated selection, not competition or includes. Compare the installed version and **No-skill baseline** on a direct request, paraphrase, past miss and negative (“debug release packaging”). For startup workflows compare matching and unrelated shipped modes.
- Optional **Run Live** tests output, not selection. Use provider-approved text, an enabled model, token budget and **Output contains**. Requests are fresh and text-only. Retest, then **Save** to persist.
- For a miss inspect `skill_diagnose` diagnostics in the intended checkout. Distinguish an invalid or shadowed pack from a missing offer, unmet requirements or stale activation. Compare `await engine("modes.skills")` and the latest Skill update. `auto_trigger: off` suppresses automatic selection, not authorized explicit activation.
