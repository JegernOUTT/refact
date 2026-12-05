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

Each pack links to its canonical `references/prompt.md` and, where applicable,
`references/plan-template.md`. On export, Refact fills the corresponding slots
in the embedded YAML. Installed YAML remains plain YAML, including for legacy
clients and custom overrides. Local YAML does not resolve slots. Edit the
Markdown for instruction changes and follow the shipped-default version/checksum
process for changes to the exported YAML.

**Review** and **Task Planner** are the only startup candidates. The normal
preamble renders the shipped prompt with its existing per-chat substitutions and
records the workflow on that system message. The generation boundary projects the
built-in activation before the first model/tool round, independently of Automatic
skill context. Supplemental skills have a separate update; the startup workflow
is not sent again. A custom effective prompt or older unmarked conversation
keeps its existing instructions and does not get retroactively activated. A fork
that retains the preamble keeps its context; a mode transition builds the target
preamble. Saved skill pins are projections, not activation authority.

| Entry point | Startup behavior |
| --- | --- |
| New chat / GUI mode selection / API preamble | Review and Task Planner use the engine's existing mode IDs and tagged shipped preamble. `plan` uses its own pack, not Task Planner. |
| Review Canvas and review-bound worktree | Review context binding and read-only workers still use the existing review flow. Only a Review chat gets the startup projection. |
| Task board planner creation or handoff | The Task Planner chat gets its workflow. Task agent startup stays with its dedicated worker runner and card context; never add planner instructions there. |
| Setup variants and Configurator | Keep wizard/context injection and consent on their current entry points; they already consume the shared prompt. No separate startup activation. |
| Buddy, handoffs, and subagents | Keep per-job and child-runner launch contracts. Buddy automations keep their separate configured skills. |
| Other modes | Consume the shared prompt via the compatibility path; no explicit startup pin. |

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
| Per-chat context | Existing prompt assembly still expands project/configuration context, code mode and conditional instructions (for example, Explore edit guidance). The pack does not expand them independently. |
| Goal planning | Plan template text lives in the pack. Expansion and goal/board ownership remain in the engine. |

The index is a mapping, not a policy source. Runtime parity must be checked
against the effective mode configuration, not inferred from the presence of a
workflow or a passing asset check.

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
frontmatter, a nonempty workflow, matching companion and capability links, and
the designated startup candidates. It reads only the relevant top-level fields of the shipped YAMLs;
it does not parse arbitrary user configs or test prompt parity, activation or
runtime access.

When a shipped mode changes, review its `workflow_coverage` against the new prompt,
update the skill and index as necessary, and rerun this check. Treat effective
prompt assembly, tool/confirmation parity and startup activation as separate
runtime checks.
