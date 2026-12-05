# First-party mode workflows

These are plain, internal `SKILL.md` documents: one workflow per shipped mode.
They are separate from [capability guides](../capabilities/COVERAGE.md), which
explain how to use a tool family. The links in each workflow point to relevant
capabilities, not to tools the mode necessarily exposes.

[`index.json`](index.json) is a maintenance and parity handoff, not a runtime
registry. Each mapping uses the exact `mode_id` in its
[shipped mode YAML](../../../refact-yaml-configs/src/defaults/modes); underscores
in mode IDs are retained. `mode_source` is relative to `refact-yaml-configs/src/defaults/`;
`skill_path` is relative to this directory. `capabilities` lists the linked
internal skill IDs. `workflow_coverage` lists the distinctive workflow behavior
the skill is intended to preserve, and `has_plan_template` records whether the
source mode defines a plan template.

`startup_candidate` identifies **Review** and **Task Planner**. Refact's chat
runner seeds their `builtin:workflow:…` IDs at the provider boundary, even when
Automatic skill context is off. The server selects the seed from the already
chosen mode, not from a user message, a local pack, or a saved activation pin.
The other workflows remain read-only inventory entries. This mapping does not
select a mode or grant permissions.

When the existing `activate_skill` tool is authorized, use
`builtin:catalog:capabilities` to list compact capability metadata. Activate a
relevant `builtin:capability:…` ID to load its guide; workflow links do not expand
capability bodies automatically. Python's own tool help remains available
without activating a guide.

## What stays outside Markdown

| Concern | Authority and parity expectation |
| --- | --- |
| Identity and lifecycle | Keep `id`, `schema_version`, `title`, `description`, `specific`, `ui` and overlay selection (`base`, `match_models`, `override`) in the mode config/registry. Skill names and descriptions do not affect mode routing or picker visibility. |
| Effective tools | Keep `tools`, `allow_integrations`, `allow_mcp`, `allow_subagents` and runtime tool binding/filtering external. Category flags are not a substitute for checking explicitly listed native tools. Tool references and links in a workflow are guidance only. |
| Approvals and defaults | Keep `tool_confirm`, `thread_defaults` (including project info and auto-approval) and `model_defaults` in config. The workflow can describe when to ask for consent; it cannot change approval policy, worktree authority, or tool availability. |
| Per-chat context | Keep the existing prompt assembly, variables and conditional instructions in the runtime (for example, project/configuration context, code mode, skill discovery, and Explore's conditional edit guidance). Markdown does not expand these snippets. |
| Goal planning | Keep `plan_template`, its placeholder expansion, and goal/board ownership outside the asset. Workflow handoffs explain how to use the existing plan, not how to create a second source of truth. |

The YAML remains authoritative for these fields; this index does not duplicate
tool lists, confirmation patterns, defaults or prompt snippets. Runtime parity
must be checked against the effective mode configuration, not inferred from the
presence of a workflow or a passing asset check.

For modes that currently include the shared Apps overview, keep the same scope
and approval boundaries. The [Apps guide](../capabilities/refact-apps/SKILL.md)
covers revision-checked drafts, publication, and live verification without
repeating that procedure in every workflow.

## Validate offline

From the repository root (or invoke the script by absolute path):

```sh
python3 refact-agent/engine/crates/refact-skills/builtin/workflows/check_workflows.py
```

The checker uses only Python 3's standard library and local files; no build,
service, installed skill, or user's Refact configuration is needed. It checks
one-to-one coverage using IDs from the shipped YAMLs, stable asset paths, plain
frontmatter, a nonempty workflow, matching capability links, and the two startup
candidates. It reads only the relevant top-level fields of the shipped YAMLs;
it does not parse arbitrary user configs or test prompt parity, activation or
runtime access.

When a shipped mode changes, review its `workflow_coverage` against the new prompt,
update the skill and index as necessary, and rerun this check. Treat effective
prompt assembly, tool/confirmation parity and startup activation as separate
runtime checks.
