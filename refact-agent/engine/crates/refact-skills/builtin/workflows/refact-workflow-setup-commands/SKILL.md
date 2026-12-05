---
name: refact-workflow-setup-commands
description: Choose and validate the correct command surface for recurring checks, services or prompts.
user-invocable: false
---

# Setup Commands workflow

1. Inspect scripts, CI, history and existing commands. Separate recurring one-shot build/test/lint tasks (`.refact/integrations.d/cmdline_*.yaml`) from long-running services (`service_*.yaml`). Use `.refact/commands/**/*.md` for user-triggered chat prompts and `.refact/toolbox_commands/*.yaml` for selected-text/code prompt actions, not shell execution.
2. Read Refact's shipped or existing config for the exact artifact format. Verify the actual working directory, command and arguments, prerequisites, and service readiness behavior where applicable, using authorized local checks. Document only what you can support. Use `$VARIABLE` references for secrets and no literal credentials.
3. Present a catalog: name and type, path, user invocation, purpose, args/env, side effects and evidence. Use `ask_questions` for approval before writing or replacing any command config.
4. Write just the approved commands. Reread them, validate the format and check reload/discovery where available. Summarize how to invoke them, prerequisites and any validation that remains.

Example: A project-local formatting *check* is a one-shot command; a reusable prompt to explain a selected function is a toolbox action.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-skill-authoring](../../capabilities/refact-skill-authoring/SKILL.md)
