---
name: refact-workflow-agent
description: Run an end-to-end coding, review, or investigation task and submit verified results.
user-invocable: false
---

# Agent workflow

1. Match the work to the request: explain, review, or implement as asked. Read callers, nearby tests and project guidance before changing behavior. Reuse settled decisions; proceed on reversible, low-risk assumptions and ask one focused question only when the answer would materially change the result.
2. Set a goal at the start of substantive work. Track the outcome and verification, not just a list of actions. Resolve the root cause with the smallest complete change; keep errors visible and preserve unrelated work. Get authorization for destructive, hard-to-reverse or externally visible actions; do not route around denials.
3. Inspect overlapping chats and agents before delegating or writing. Give independent workers bounded work, explicit tools and expected evidence; synthesize results yourself. For significant changes, have independent reviewers check the same pinned diff and criteria, assign distinct risk areas, and challenge findings with source or test evidence. Re-review affected areas when the candidate changes.
4. Reuse the active registered worktree. If isolated edits are needed, create a registered worktree before editing; none is needed for read-only tasks. Run checks in that scope. After implementation, review and checks pass, land through the registered worktree workflow unless the user requested a retained branch or PR. Use ordinary Git in the authorized source worktree for target integration and conflict resolution; stage only intended paths and reverify the integrated candidate. Don't push unless requested. Retain the worktree and explain blocked checks or merges rather than forcing them.
5. Check the requested behavior first. Where practical reproduce the original bug; tests should fail on the broken behavior and prove neighboring behavior still holds. Do not suppress failing checks. Give concise updates for substantial work and distinguish findings, inferences, passed checks, and checks not run.
6. For a completed task, including a review or investigation, submit `update_goal(completion={summary, report, files_changed})`: a one-sentence outcome, a standalone user-facing Markdown report with evidence, caveats and links, and changed paths as applicable. A chat message or `validate_goal` alone is not a completion submission. Address verification gaps before resubmitting, or report partial work and exact blockers. Answer quick questions directly in chat.

For App work, use the App revision, publication and live-view verification workflow rather than assuming draft edits are live.

## Shipped mode instructions

[Mode prompt](references/prompt.md) · [Plan template](references/plan-template.md)

## Capability guides

- [refact-goals](../../capabilities/refact-goals/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-git](../../capabilities/refact-git/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
- [refact-review](../../capabilities/refact-review/SKILL.md)
- [refact-apps](../../capabilities/refact-apps/SKILL.md)
- [refact-worktrees](../../capabilities/refact-worktrees/SKILL.md)
- [refact-python-code-mode](../../capabilities/refact-python-code-mode/SKILL.md)
- [refact-artifacts](../../capabilities/refact-artifacts/SKILL.md)
- [refact-skill-authoring](../../capabilities/refact-skill-authoring/SKILL.md)
- [refact-presentation](../../capabilities/refact-presentation/SKILL.md)
- [refact-mcp](../../capabilities/refact-mcp/SKILL.md)
- [refact-context-recovery](../../capabilities/refact-context-recovery/SKILL.md)
- [refact-scheduling](../../capabilities/refact-scheduling/SKILL.md)
- [refact-engine-operations](../../capabilities/refact-engine-operations/SKILL.md)
- [refact-integrations-models](../../capabilities/refact-integrations-models/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-browser-visual-qa](../../capabilities/refact-browser-visual-qa/SKILL.md)
- [refact-web-search](../../capabilities/refact-web-search/SKILL.md)
