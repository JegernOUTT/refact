---
name: refact-task-board
description: Use for planning a multi-card task, coordinating task agents, or verifying and landing card worktrees.
user-invocable: false
---

# Task planning, board work and worktrees

- Inspect the task, `task_board_authority` and `board_get` before changing anything. In a planner chat, install a goal and nested plan, get user approval, then create small cards with acceptance criteria, dependencies, file scope and verification commands. `ready_cards` helps pick independent work; don't launch multiple editors on the same files. Discover a board with `board_discover`; visibility alone isn't ownership.
- Use `spawn_agent`/`check_agents` for board agents, not ordinary `subagent`/`agent_status`. Inspect card and worktree evidence with `agent_diff` and `task_verify_card`. `wait` on a `task_agents` target is a planner operation; a parked worker isn't finished. Task agents work in the assigned checkout, use `agent_ask_planner` for questions, and report once via native `agent_finish` (include checks and gaps). A finished agent isn't proof of a landed change.
- Verify in the source worktree, inspect the target and conflicts, then use the board's merge/finalization path if authorized. Ordinary chat checkouts instead use native `worktree_create`/`worktree_merge`; review target and dirty state first. A local merge doesn't push. Don't bypass the board's authority or review policy by merging its branches yourself.
- Keep task, card, agent and checkout IDs distinct. Use `tools()`/`help("board_get")` for bound tools and the direct schemas for native-only tools. If a mutation is refused, check the owning task, role, and required approval rather than switching surfaces.

Inspect the discovery signature before supplying a real task ID:

```python
help("board_discover") if "board_discover" in tools() else "Read the task in the board UI."
```

## Plan and deliver under task custody

1. Open or inspect the correct board and verify task/card identity, current ownership, dependencies, goal/plan and approved scope. Treat readiness as observed state; a copied plan or path supplies no authority. Give each card a bounded deliverable, evidence and a concrete acceptance test.
2. Launch through the board using its current card/worker and checkout binding. Prefer disjoint edit scopes and explicit dependencies. Use the board’s planner/worker channel (`agent_ask_planner` / `planner_reply`) to resolve ownership or blockers; generic agents and chat mail cannot transfer card custody. Resolve or park blocked work rather than silently broadening it.
3. Track the actual attempt and observed status. A worker can exit, report completion, or lose its checkout without the card being verified. Inspect current owner/lease, pending turns and verification evidence before reassigning or restarting; don't overwrite another attempt's effects. For workers, report changes and checks through the owning card's finish path, not as an ordinary chat merge.
4. Verify the exact handed-off candidate in its authorized execution scope. Capture source/root/target revisions, required commands, evidence and outcomes. Use board-authorized verification and merge, not a stale path or ordinary chat landing; check retained checkout and ownership after any refusal. Distinguish reported completion, accepted verified handoff, and landed/verified-on-target.
- Use `board_authority` to inspect owner and epoch; requesting a transfer does not change custody. A queued `spawn_agent` receipt can have no worktree yet; use `check_agents` and task-agent wait, not a second spawn. `task_verify_card` reruns verification. The dependency gate uses the `done` column, and `merge_agent` can return missing or failed verification as warnings; refuse to treat `done` or successful landing as proof of passed checks.
