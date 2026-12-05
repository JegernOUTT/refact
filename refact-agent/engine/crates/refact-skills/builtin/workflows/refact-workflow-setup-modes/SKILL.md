---
name: refact-workflow-setup-modes
description: Create a scoped Refact mode or model overlay only when a distinct chat profile is warranted.
user-invocable: false
---

# Setup Modes workflow

1. Read shipped modes, existing `.refact/modes/*.yaml`, repeated requests and current defaults. Use a mode for a user-selectable chat profile or a model-specific adjustment, not for a one-off prompt, repeatable skill, worker role, always-on rule, or hook.
2. Propose the mode ID, base or overlay, user flow, prompt and optional goal plan template, and external settings (UI visibility, model/thread defaults, exact tools and confirmation behavior). Use `ask_questions` for approval before writing. Keep explicit tools narrow: a false category flag does not necessarily hide an explicitly listed native tool. Child tools need their own deliberate restriction.
3. Use the real `ModeConfig` fields and supported prompt/template variables, comparing to shipped examples. A new config starts at `schema_version: 1`; increment that config's own revision on change. For overlays, confirm `base`, `match_models` and `override` behavior; don't replicate the full base by accident. Leave confirmation and access settings in configuration rather than trying to enforce them with prose.
4. Write only approved configs. Reread and verify parse/discovery, selector or model match, effective allowlist, category flags and confirmation defaults in a fresh mode chat or inspection surface, as available. Report anything still requiring reload or user testing.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-engine-operations](../../capabilities/refact-engine-operations/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
- [refact-skill-authoring](../../capabilities/refact-skill-authoring/SKILL.md)
