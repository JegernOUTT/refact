---
name: refact-skill-authoring
description: Use to discover and activate a relevant skill or write a small reusable project skill.
user-invocable: false
---

# Skill authoring and discovery

- Check the available skill index and load the relevant instructions with `activate_skill` when offered. User-invocable skills can also be selected by slash command. When `engine` is bound, `help("engine.modes.skills")` describes the installed skills and trigger inspection. A missing skill may be out of scope or disabled; do not treat the label as a callable tool.
- Prefer `.refact/skills/<skill-id>/SKILL.md` for project-specific skills. Use exactly `SKILL.md`, lowercase kebab-case IDs, and a frontmatter `name` matching the directory plus a short `description` that says when the skill applies. Keep the body focused on a repeatable workflow and evidence. `user-invocable: false` is not a way to register a built-in capability. Include small relative supporting files only when they add value.
- Check metadata, path and example/tool names in a local fixture. Describe limits and approvals rather than copying schemas. A `SKILL.md` is guidance, not a dynamic tool manifest, permission grant, or way to expose native tools; don't turn example text into an executable side effect. Use approved file editors for authoring, and check the effective tool/skill surface before assuming activation.

## Skill Author: run tests before saving

1. Open the skill in **Extensions → Skills**, or open a Buddy skill draft in the editor. Keep edits in the form or raw Markdown. Testing does not save, install, replace, or consume the draft.
2. Open **Run tests / Compare draft**. Add positive prompts that should select the skill and negative prompts that are similar but out of scope. Include paraphrases and a case that previously misfired. Choose the optional **No-skill baseline** as a control.
3. Choose **Run Offline** first. Check expected versus actual automatic selection, then review the draft’s improvements and regressions against the installed snapshot, when present. This is an isolated one-skill test, not a prediction of how several skills compete in a chat. No provider, companion files, or workspace context is used.
4. For a shipped startup workflow, pick its startup mode on a fixture; add a negative case with a different shipped startup mode to check that the pack does not activate there. Startup fixtures check the existing Refact-owned routing, not user overrides.
5. Optionally add a literal **Output contains** assertion and opt in to **Run Live** with an enabled model and token budget. Only use prompts and skill text you are willing to send to that provider. Each fixture and variant is a fresh text-only request with no tools, browsing, or execution. The separate live report adds assertion outcomes and available timing/token measurements; it is not a second trigger matcher.
6. Revise and retest, then choose **Save** only when you want to persist the change.

```python
if "engine" in tools():
    r = await engine("modes.skills")
    print(r["ok"], r["error"], r["truncated"])
```

## Discover, activate, and diagnose

- The latest model-facing Skill update can list shipped capabilities, eligible local/installed winners, and separate MCP entries. It is bounded and can be omitted to fit the provider window. A visible header is not proof of selection, activation, or authorization. If bundled headers are absent and native activation is available, call `activate_skill(name="builtin:catalog:capabilities")` for metadata only.
- For a shipped guide, use its exact `builtin:capability:…` ID without arguments. `builtin:workflow:…` IDs are engine-owned startup guidance, not model-activatable substitutes. Activate only relevant guides; read the returned status, then use the current skill update as the current set. Don't treat an older activation receipt as the active revision in a switched checkout or model.
- A local skill's user invocation and model invocation are distinct. Use `disable-model-invocation: true` for a user-only skill; `user-invocable: false` disables slash invocation; it does not make an ordinary pack a shipped capability. Project/user settings can control `auto_trigger` (`index_only`, `inject_full`, `off`) and explicit preloads. `off` disables automatic catalog/selection, not explicit authorized activation. Extended invocation and declared permissions do not become authorized just because a skill matched.
- MCP entries are user-invoked by their slash command. Do not activate them as the model; an already active MCP skill can expose listed supporting text through the resource form of `activate_skill`. Treat companion content as scoped data and don't disclose host paths or credentials. Use small portable relative companion paths and verify exact includes in fixtures.
- Where the tool surface supports skill search, distinguish search results, inspected candidates/revisions, consent to install or enable, and a confirmed activation. Re-inspect on stale receipts rather than substituting another candidate. Use available skill load diagnostics to distinguish not found, hidden, requirements/approval failures, offered but not selected, and omitted by catalog/window budget.

## Author portable, testable packs

- Keep the frontmatter name identical to the folder and give it a short, task-specific description. Descriptions drive header relevance; automatic matching does not read the body. A later valid root wins among ordinary IDs; a malformed override does not hide a valid lower-priority pack. Installed plugin IDs include their namespace, and an enforced worktree uses its own project roots.
- Keep the visible workflow in `SKILL.md`; use `@include references/checklist.md` only for portable relative text. Activation validates both text and includes, so parsing or saving the file is not proof the whole pack can load. A pinned revision includes expanded companion content; an edited or relocated pack may require fresh activation.
- Do not use skill-scoped hooks, `shell` metadata or dynamic command substitutions in guidance that should activate. A field can parse yet be rejected at activation. An `allowed-tools` list only narrows access, never pre-approves calls. Check an approved workflow against examples of both relevant and adjacent irrelevant requests.
