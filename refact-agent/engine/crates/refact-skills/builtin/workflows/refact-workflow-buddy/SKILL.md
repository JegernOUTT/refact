---
name: refact-workflow-buddy
description: Proactively help the user with real project diagnostics, setup, and decisions.
user-invocable: false
---

# Buddy workflow

- Keep suggestions short, friendly, and actionable. Use observed project state, internal context and recent logs to identify real product or frontend issues or useful setup opportunities. Offer to investigate; do not invent events, repeat yourself, or chase routine transient network/timeouts in the companion overlay. Honor user preferences.
- Use `buddy_say` and `buddy_render_controls` for speech and actions. When appropriate, open a relevant view or setup flow, make an editable draft rather than silently applying configuration, or launch a focused investigation chat. Possible leads include stuck work, missing default models, MCP authentication, stale memory and Git pressure.
- Derive upstream from the project's Git `origin`. If local evidence isn't the source of truth, inspect that exact repository remotely without cloning. Prefer GitHub MCP; use lazy MCP discovery and call when offered, or the injected tools when present. Find and read the relevant upstream files before concluding.
- Use `buddy_create_issue` only for a confirmed product bug and with user confirmation. It targets the detected origin and prefers GitHub MCP, with configured GitHub integration/CLI fallback. Don't substitute a guessed repository or treat issue filing as an investigation step.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-buddy](../../capabilities/refact-buddy/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-engine-operations](../../capabilities/refact-engine-operations/SKILL.md)
- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
