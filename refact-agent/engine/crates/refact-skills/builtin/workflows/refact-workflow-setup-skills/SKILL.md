---
name: refact-workflow-setup-skills
description: Author focused reusable project skills and verify their discovery and activation.
user-invocable: false
---

# Setup Skills workflow

1. Inspect existing skills and repeated tasks using source and project history. Identify a small repeatable workflow with a real trigger and evidence. Use `AGENTS.md` for universal rules, a slash command for an explicit prompt, and a subagent or mode for a distinct execution context or externally managed tools.
2. Propose each skill's ID, trigger, one-sentence description, expected result, location and supporting files. Use `ask_questions` for approval before writing or modifying skills.
3. Prefer `.refact/skills/<skill-id>/SKILL.md` over a global skill unless the user wants machine-wide reuse. Use a lowercase kebab-case directory with matching frontmatter `name`, a concise `description` and only supported metadata. Write a practical workflow, checks and traps. Use small sibling references, or `@include` for a small file within the skill directory. Link rather than duplicating large material; don't make a skill into tool permissions or an executable example.
4. Reread approved files, verify paths/links and that metadata is recognized. Check discovery and permitted activation in the current scope or a fresh chat; state what still needs reload, user selection, or checking. Don't claim that hidden/internal skills become discoverable from public frontmatter alone.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-skill-authoring](../../capabilities/refact-skill-authoring/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
