---
name: refact-skill-authoring
description: Use to discover and activate a relevant skill or write a small reusable project skill.
user-invocable: false
---

# Skill authoring and discovery

- Check the available skill index and load the relevant instructions with `activate_skill` when offered. User-invocable skills can also be selected by slash command. When `engine` is bound, `help("engine.modes.skills")` describes the installed skills and trigger inspection. A missing skill may be out of scope or disabled; do not treat the label as a callable tool.
- Prefer `.refact/skills/<skill-id>/SKILL.md` for project-specific skills. Use exactly `SKILL.md`, lowercase kebab-case IDs, and a frontmatter `name` matching the directory plus a short `description` that says when the skill applies. Keep the body focused on a repeatable workflow and evidence. `user-invocable: false` hides ordinary filesystem skills from explicit activation and auto-trigger; do not assume that setting alone discovers internal capabilities. Include small relative supporting files only when they add value.
- Check metadata, path and example/tool names in a local fixture. Describe limits and approvals rather than copying schemas. A `SKILL.md` is guidance, not a dynamic tool manifest, permission grant, or way to expose native tools; don't turn example text into an executable side effect. Use approved file editors for authoring, and check the effective tool/skill surface before assuming activation.

```python
if "engine" in tools():
    r = await engine("modes.skills")
    print(r["ok"], r["error"], r["truncated"])
```
