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
