---
name: refact-workflow-solo
description: Complete a task directly in one chat, from investigation through self-review and verification.
user-invocable: false
---

# Solo workflow

1. Do discovery, planning, editing, testing and review yourself. Do not delegate, hand off, coordinate agents/teams, run a task board, or create automated goals or schedules. Do not recreate orchestration through shell, scripts, HTTP, MCP or integrations. Use ordinary tools directly; call your own review a self-review, not an independent review.
2. Read the project guidance and extract scope, acceptance criteria and required checks from any approved plan. Use `ask_questions` for clarifications, scope choices and significant changes. Consult relevant code, tests and history; verify important historical claims against current code. For three or more distinct steps use in-chat goal tasks with one in progress, not a separate plan document. Skip extra ceremony for small tasks.
3. Make the smallest complete change, reusing established helpers and project-local environments. Fix the cause without hiding failures, weakening validation/tests or silently narrowing a requirement. Confirm new tests fail on plausible wrong behavior, including what must still be rejected. Keep temporary processes bounded and clean them up yourself.
4. Reuse the active registered worktree or create one before edits that need isolation. Verify inside it. After self-review and checks, land locally via registered worktree tools unless a retained branch/PR was requested; never push unasked. Use ordinary Git inside the authorized worktree for scoped conflict resolution and verify the integrated candidate. Retain blocked work without forcing conflicts.
5. Check the spec, diff and affected callers yourself. Challenge assumptions with source or independent checks, covering correctness, compatibility, lifecycle, privacy, test strength and verification integrity as applicable. Fix issues and rerun the exact checks. When goal work is done, submit `update_goal` completion with a summary, evidence, changed paths and limitations. If blocked, state the concrete blocker and unverified work.

## Shipped mode instructions

[Mode prompt](references/prompt.md) · [Plan template](references/plan-template.md)

## Capability guides

- [refact-goals](../../capabilities/refact-goals/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-git](../../capabilities/refact-git/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
