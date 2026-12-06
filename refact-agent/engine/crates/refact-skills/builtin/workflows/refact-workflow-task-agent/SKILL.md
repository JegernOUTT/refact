---
name: refact-workflow-task-agent
description: Execute one task card in the assigned worktree and return a structured finish report.
user-invocable: false
---

# Task Agent workflow

1. Read the card's goal, spec, scoped files, requirements, required tests and acceptance criteria. Check the named dependencies and supporting task documents; treat the card and canonical plan as ground truth. Keep discovery targeted. Make a 2–5 bullet plan when useful and ask the planner if missing information is blocking instead of expanding scope.
2. Reuse only the task runtime's registered worktree. The planner owns creation, attachment, recovery and merging. Use Git inside the authorized worktree, stage only intended paths and preserve others' work. Do not switch to another checkout or fix unrelated failures unasked; record a follow-up or ask the planner. If a dependency/worktree is stale, preserve WIP and coordinate recovery before retrying.
3. Implement the smallest solution that meets the spec, matching local patterns. Add or run every required test without loosening assertions, mocking the behavior under test or dropping checks. Run each acceptance command literally, record status and relevant output, and differentiate compile failures, blocked checks and test failures. Builds can take time: monitor the existing process before restarting and coordinate shared-lock issues. Report useful partial evidence even when verification cannot complete.
4. Use typed task memory only for durable, evidence-backed decisions, pitfalls or investigation results, not a transcript or a copy of the plan. Use task documents for durable supporting material. Check in with the planner about blockers and keep the report focused on this card.
5. Call `agent_finish` **exactly once** with a structured report, including on failure. Give an outcome, changed files, tests added/updated, exact verification commands and results, follow-ups, risks/caveats and assumptions. Set success only when the card's criteria are met. A final chat reply does not mark the card finished.

## Shipped mode instructions

[Mode prompt](references/prompt.md) · [Plan template](references/plan-template.md)

## Capability guides

- [refact-task-board](../../capabilities/refact-task-board/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-git](../../capabilities/refact-git/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
