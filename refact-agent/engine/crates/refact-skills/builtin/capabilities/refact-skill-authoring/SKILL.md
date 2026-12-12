---
name: refact-skill-authoring
description: Discover, diagnose, write and evaluate a reusable skill or troubleshoot activation.
user-invocable: false
---

# Skill authoring and discovery

Distinguish **found on disk**, **eligible for this chat**, **listed**, **selected** and **active**. A `SKILL.md` supplies guidance, not a tool manifest or permission grant. Check the latest **Skill update** and current tools, not an old receipt from another checkout or model.

## Find and activate the right pack

- For missing bundled headers, use native `activate_skill(name="builtin:catalog:capabilities")` for metadata only. Load a relevant shipped guide by exact `builtin:capability:…` ID without arguments. `builtin:workflow:…` IDs are engine-owned startup guidance, not model-activatable alternatives. Check the returned status and subsequent Skill update; don't reload an active guide.
- For a local skill use the listed canonical ID. Slash invocation and model invocation are separate: `disable-model-invocation: true` makes a slash-enabled skill user-only; `user-invocable: false` disables slash invocation, not a shortcut to registering a built-in. Installed plugin IDs include their namespace.
- Only the user invokes an MCP skill, via its slash command. For an already active MCP skill, `activate_skill` can read a listed supporting text URI with `resource`. Treat it as scoped data, not authority. Don't disclose host paths or credentials.
- Where skill search is offered, inspect the selected candidate, source and revision. Search, permission to install or enable, and successful activation are different events. On a stale receipt inspect again rather than silently substituting another candidate.

## Write a small project skill

Use an approved editor for `.refact/skills/<skill-id>/SKILL.md`. For example, in `.refact/skills/release-notes/SKILL.md`:

```markdown
---
name: release-notes
description: Draft release notes from merged changes between two named revisions.
---

1. Confirm the two revisions and intended audience. Ask if either endpoint is missing.
2. Compare the changes. Separate user-visible fixes, breaking changes and internal work.
3. Cite the change behind each bullet. Flag unverified effects. Return a draft; do not publish.
```

Match the case-sensitive filename and folder name; prefer lowercase kebab-case. Put the task and distinguishing inputs in the description: automatic matching doesn't read the body. Put decision points, evidence and stop conditions in the body. Verify examples against the current bindings rather than copying whole schemas.

Use `@include references/checklist.md` only with an actual portable relative text file in the pack. Activation validates the text and includes; saving valid metadata doesn't prove it can load. Expanded companion content affects the pinned revision. After moving the pack or editing a companion, recheck activation. Avoid skill-scoped hooks, `shell` metadata and dynamic command substitutions: they may parse but fail activation. `allowed-tools` can narrow access, never pre-approve calls. Extended invocation or declared permissions still require authorization.

## Skill Author: run tests before saving

1. In **Extensions → Skills** open the skill or a Buddy skill draft. Edit the form or raw Markdown. **Run tests / Compare draft** doesn't save, install, replace or consume the draft.
2. Try “Draft release notes for v2..v3” and a paraphrase such as “Summarize customer-facing changes between these tags”. Add a nearby negative like “Debug the release packaging script” and a past misfire. Include the optional **No-skill baseline**.
3. **Run Offline** first. Compare expected and actual automatic selection, improvements and regressions against the installed snapshot when present. This isolates one skill, without provider, workspace context or companion files. It doesn't simulate competing packs. For shipped startup workflows test the matching startup mode and a different shipped mode as a negative; fixtures check Refact-owned routing, not user overrides.
4. Optionally add a literal **Output contains** check and choose **Run Live** with an enabled model and token budget. Send only provider-approved prompts and skill text. Each fixture and variant is a fresh text-only request without tools, browsing or execution. The separate report covers assertions and available timing/token data, not a second trigger match.
5. Revise and retest. Choose **Save** only to persist. Verify the saved pack and includes in the intended checkout.

## Diagnose a miss

```python
if "engine" in tools():
    r = await engine("modes.skills")
    print(r["ok"], r["error"], r["truncated"])
```

- **Missing:** inspect `data` for `skills`, `slash_commands`, source and scope. Check load diagnostics and the actual project roots (an enforced worktree uses its own). For ordinary IDs a later valid root wins; a malformed override doesn't hide a valid lower pack.
- **Installed but not triggered:** compare project/user `auto_trigger` (`index_only`, `inject_full`, `off`) and explicit preloads. `off` disables automatic catalog/selection, not authorized explicit activation. A bounded catalog can omit eligible entries to fit the provider window. If offered but not selected, revise the description and rerun the negative cases.
- **Selected but not active:** check invocation flags, requirements, approvals, includes and revision diagnostics. A visible header doesn't mean the full body loaded. Recheck `active_skill` and the latest Skill update before relying on it.
