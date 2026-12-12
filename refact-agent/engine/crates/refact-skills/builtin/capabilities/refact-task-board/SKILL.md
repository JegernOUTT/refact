---
name: refact-task-board
description: Plan cards, coordinate task workers and verify and land board-owned changes.
user-invocable: false
---

# Task planning, board work and worktrees

The task owns a board and a goal with a plan. A card describes the result; an agent attempt and its registered checkout are how that result is produced. Don't substitute an agent ID for a card ID or treat a finished chat as proof that a change landed.

## Find the decision maker

In task context read `board_get()`, native `get_goal` and the supporting task documents. If finding a task, `board_discover()` gives a partial project view; `board_discover(task_id=...)` reports visible roles and claims, not authority. Check `tools()` and `help("board_discover")` for available bindings.

- Inspect `task_board_authority(action="get")` before mutation. Check owner, epoch, review policy and actual role. Claim an unowned board only with approval. For an owned board the receiving planner's `request_transfer` posts a notice; it neither starts a turn nor transfers custody. The owner uses `transfer_owner` with `target_chat_id` and the observed `expected_owner_epoch`. On mismatch reread authority. Don't modify cards or resume pursuit as part of transfer.
- Planners install the goal and nested plan if absent. Get user approval before dispatch; plan agreement doesn't itself activate a paused goal, change task status or relax independent review. Update the canonical plan, not a competing copy in task memory.

## Planner recipe — make the dependency observable

Suppose T-1 adds a loader and T-2 wires it into the CLI. Pin the interface and the rejection case. In an approved, bound task, after checking the ID is free:

```python
r = await board_create(
    card_id="T-2", title="Load saved jobs from CLI", priority="P1",
    depends_on="T-1", target_files="src/cli.rs, tests/cli.rs",
    instructions="Plan §2. Use the new loader; don't change its defaults. Test omitted timeout and zero through CLI. Run cargo test --test cli. Omitted loads; zero fails.",
)
print(r["ok"], r["error"], r["text"])
```

`depends_on` and `target_files` here are comma-separated strings. Confirm with `board_get(card_id="T-2", verbosity="full")`. `ready_cards()` checks dependencies by the `done` column. T-1 may be done while its loader is still absent from the target. Check the actual landing and target tests before launching T-2. Dispatch independent, disjoint cards in parallel; serialize overlapping files and checks sharing build or database locks.

Use `spawn_agent(card_id="T-2")`, not ordinary `subagent`. Verify base and checkout binding. Queued may mean **no checkout yet**. Inspect `check_agents` and use native `wait` with `{"target":{"kind":"task_agents","card_ids":["T-2"]},"timeout_ms":60000}`. A parked worker isn't finished. Before restarting, inspect current attempt, owner/lease, pending turns, live processes and WIP. Resolve the specific blocker rather than spawning a second editor.

## Worker recipe — preserve the attempt

Read the assigned card and plan, confirm dependency revisions and stay in the registered checkout. For a missing loader, use `agent_ask_planner(question="T-1 loader absent at this base. Should this checkout be refreshed?", urgency="block")`. This requests a wake, not an automatic pause. Avoid dependent edits. The planner answers via `planner_reply` with `card_id`, `question_id` and `answer`. Ordinary chat mail can't transfer card custody.

Run the specified checks literally. Call native `agent_finish` **exactly once**, including on failure. Set `success` only if criteria are met. Include a structured `report` with summary, changed paths, tests added or updated, verification commands, exit codes, outcomes, assumptions and remaining gaps. Don't merge your own card.

## Planner gate — verify, land, verify again

1. Compare the handoff against `agent_diff(card_id="T-2")`, source/root/target revisions and stored verifier report. `task_verify_card(card_id="T-2")` **reruns** verification and stores a report; it isn't a read. Require current evidence and applicable reviewer attestations.
2. Merge one verified candidate at a time in dependency order via authorized `merge_agent`. Resolve conflicts in the card checkout, preserve unrelated work and reverify. On refusal check ownership and retained checkout; don't substitute ordinary `worktree_merge` or direct branch landing.
3. Read the receipt. Missing or failed verification can be warnings even on a successful landing; the checkout can be cleaned up. Run exact gates against the merged target after a successful fresh build. Record failures, blocked and unrun checks separately. Review the pinned result, assign scoped repairs and rerun before advancing. Report actual target revisions and evidence on the goal. Local landing doesn't push.
