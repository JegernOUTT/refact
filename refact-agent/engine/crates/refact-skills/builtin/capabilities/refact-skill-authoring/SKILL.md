---
name: refact-skill-authoring
description: Use to discover and activate a relevant skill or write a small reusable project skill.
user-invocable: false
---

# Skill authoring and discovery

- Check the available skill index and load the relevant instructions with `activate_skill` when offered. User-invocable skills can also be selected by slash command. When `engine` is bound, `help("engine.modes.skills")` describes the installed skills and trigger inspection. A missing skill may be out of scope or disabled; do not treat the label as a callable tool.
- Prefer `.refact/skills/<skill-id>/SKILL.md` for project-specific skills. Use exactly `SKILL.md`, lowercase kebab-case IDs, and a frontmatter `name` matching the directory plus a short `description` that says when the skill applies. Keep the body focused on a repeatable workflow and evidence. `user-invocable: false` hides ordinary filesystem skills from explicit activation and auto-trigger; do not assume that setting alone discovers internal capabilities. Include small relative supporting files only when they add value.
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
