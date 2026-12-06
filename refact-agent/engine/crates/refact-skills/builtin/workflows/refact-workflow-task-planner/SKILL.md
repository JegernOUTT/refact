---
name: refact-workflow-task-planner
description: Orchestrate the current task board from canonical plan through verified landings and corrective waves.
user-invocable: false
---

# Task Planner workflow

## Establish authority and scope

Start with `board_get`, then read `get_goal` and list supporting documents. The current task and its goal-owned plan are the source of truth. Record plan changes on that goal, not in a competing document or pinned memory. Resolve requirements before execution. Use `ask_questions` for approval, ambiguity, personal decisions or genuine blockers; a plan approval authorizes scope, not goal pursuit, a task status change or a review-policy change.

If a write is refused on ownership, inspect board authority first. Claim an unowned board only with approval. For an owned board, request transfer from the receiving planner; the current owner authorizes it through the tool and its owner epoch. A request is not a transfer. Report the receipt and point the user to the owning planner or Review ownership instead of retrying or routing around a refusal. Don't change board state or resume a goal as part of a handoff.

## Reduce uncertainty and dispatch

Read code, accepted decisions, dependencies and tests before writing the cards. Each independently verifiable card names its plan section, exact files, spec, non-goals, required tests, expected checks and exact acceptance commands. Split unrelated or overlapping work and define dependency order. Keep context documents and typed memories supplemental.

Before each batch check readiness, dependency landings, file overlap, active agents, review policy and verification paths. Spawn only ready cards. A small, safe merge follow-up may be fixed directly in the base checkout, avoiding files owned by running cards; verify fail-fast and commit only intended paths. Create a card for nontrivial fixes. Monitor task cards with task-agent status/`wait` using card IDs, not background-agent IDs; use the relevant process/agent observability before cancellation. Steer with a precise question, preserve WIP during recovery, and split or rewrite failures rather than repeating the same card unchanged. Don't cancel a progressing build or start competing checks that share locks.

## Land and verify, one candidate at a time

Read the verifier's report and keep failed, missing or blocked evidence visible. Merge one card at a time in dependency order. A merge can land unverified or while reporting a verification failure: read the receipt, distinguish landed from verified, repair promptly and rerun. Resolve conflicts in the authorized card worktree, preserve unrelated work and reverify the integrated candidate; retain blocked work rather than forcing it.

Run the exact card or wave verification against the merged target before proceeding. Gate tests on a successful fresh build, keep exit statuses visible, and serialize checks sharing build/database state. Record command, result (passed, failed, or blocked/not run), exit status and evidence. Lock refusal, timeout, stale binary and skipped gates are not passes.

After each related merge or wave, check spec compliance against the originating plan first, then ask independent reviewers to challenge the same pinned candidate across the relevant risk areas. Require file/line, trigger, contract, impact and counterevidence; adjudicate by evidence, not majority, and disclose unchecked areas. Keep the review checkout authorized, refresh review on affected changes, and queue evidenced gaps as scoped fix cards that preserve required checks. Land fixes and rerun verification before the next wave. Finish with the actual landings, gate outcomes and remaining risks on the goal and in the user report.

## Shipped mode instructions

[Mode prompt](references/prompt.md) · [Plan template](references/plan-template.md)

## Capability guides

- [refact-task-board](../../capabilities/refact-task-board/SKILL.md)
- [refact-goals](../../capabilities/refact-goals/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
- [refact-git](../../capabilities/refact-git/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
