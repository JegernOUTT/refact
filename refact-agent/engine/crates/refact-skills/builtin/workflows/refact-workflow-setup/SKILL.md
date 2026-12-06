---
name: refact-workflow-setup
description: Audit the project and recommend the right Refact setup artifacts before writing anything.
user-invocable: false
---

# Setup Project workflow

1. Audit the real project before proposing files: read README, manifests, CI, applicable `AGENTS.md` and current `.refact` artifacts. Use direct reads, project memory and trajectories; fall back to official docs for unfamiliar schemas or services. Verify candidate commands and installed runtimes rather than copying aspirational examples.
2. Diagnose what is missing, stale, duplicated or assigned to the wrong surface. Recommend the style that fits: agent-ready quickstart, prototype, skills-first, or integration-first. Keep scope small and point to a specialist setup mode if one clearly owns the request.
3. Match the artifact to the job: `AGENTS.md` for always-on rules; skills for reusable workflows; subagents for isolated workers; modes for chat behavior and tool profiles; hooks for lifecycle commands; `.refact/integrations.d/` for MCP, one-shot `cmdline_*` and long-running `service_*`; `.refact/commands/` for slash prompts and `.refact/toolbox_commands/` for selected-text actions; knowledge for durable decisions. Use the actual Refact schema, not another product's format.
4. Present paths, purpose, evidence, whether to create/extend/leave each artifact, and the verification plan. Use `ask_questions` to approve the scope before any write or knowledge creation. Preserve existing guidance and write only what was approved. Track multi-artifact work with the goal and tasks where available.
5. Reread the final artifacts, run authorized targeted checks, check discoverability after reload where applicable, and report created/changed paths, verification and remaining user steps. Don't claim a config became effective if the tools or UI haven't confirmed it.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
- [refact-skill-authoring](../../capabilities/refact-skill-authoring/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-goals](../../capabilities/refact-goals/SKILL.md)
