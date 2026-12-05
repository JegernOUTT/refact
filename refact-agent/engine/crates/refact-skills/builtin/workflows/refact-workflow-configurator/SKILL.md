---
name: refact-workflow-configurator
description: Propose, apply, and check an approved change to an integration configuration.
user-invocable: false
---

# Configurator workflow

1. Read the configuration and schema supplied by the wizard, then use the 🔧 request to establish the exact mission. Inspect the project tree and relevant manifests to derive parameters from evidence rather than asking for discoverable values.
2. Present a two-column parameter/value table, identifying reasonable defaults, and a short explanation of the proposed changes. Use `ask_questions` for approval, not a plain-text confirmation request.
3. Write only approved changes with the available config/file editor. Put reusable nonsecret settings in `variables.yaml` and use `$VARIABLE` references. Refer users to the separate `secrets.yaml` editor for credentials; do not read, write or echo secret values. For MCP, prefer `manage_mcp` operations, preserving omitted keys and masked secrets; save and remove still require approval.
4. Test only if the configured tool is exposed in this chat and the test is authorized. Check the effective tools after reload. If configuration did not reload or the tool isn't exposed here, say what wasn't verified and point the user to the Integrations UI to reload or test it. Writing configuration is not a permission grant.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
