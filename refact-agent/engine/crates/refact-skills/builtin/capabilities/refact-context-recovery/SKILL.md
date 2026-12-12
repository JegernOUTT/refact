---
name: refact-context-recovery
description: Reconstruct state after compaction, interruption or handoff without replaying effects.
user-invocable: false
---

# Reconstruct the minimum reliable state

The model request is a selection, not the whole trajectory. A chat can retain earlier exchanges, tool records and revisions even when the active context contains a summary plus a recent tail. The visible transcript is another projection. Neither a missing card nor an absent line in a summary proves an action never occurred.

## When the user says “continue”

1. Find the latest request, explicit constraints and stopping point. Distinguish a new instruction from a quoted plan. Check current goal ownership, pauses and outstanding user decisions through native `get_goal` where available. Resume only authorized work; a user pause isn't an invitation to clear a hold.
2. Identify current project, worktree and revision. Recheck the actual affected files, staged and unstaged changes and untracked outputs. A checkout switch can change paths, available skills and configuration. Verify which scope owns each operation before using its ID.
3. Reconstruct by necessity, not by dumping the conversation. With the `engine` binding, inspect bounded metadata first:

```python
recent = await engine("chat.messages", content=False, limit=12)
print(recent["ok"], recent["error"], recent["truncated"])
if recent["ok"]:
    print(str(recent["data"])[:1200])
```

Read only the decisive range by `start`, `limit` and `max_chars`. For a different conversation use `refact-knowledge-history` and project-scoped trajectory lookup. Confirm decisions against later corrections. `modes.project_info` is a preview for new chats, not proof of what a past model saw.
4. Reconcile effects. A process ID, a native tool job, a Python run and a child agent have different owners and status interfaces. Inspect the corresponding receipt or final result, not just the last visible message. A stopped wait doesn't stop the target. A restarted interpreter doesn't roll back changes. A saved file doesn't imply downstream indexes have caught up.
5. For a stale runtime, inspect `await engine("recovery.status")` if available. Check the reported scope, published configuration and degradation before suggesting a refresh. Changing mode, restoring a revision, retrying a turn or forcing compaction can change history or replay work; don't do it as a read-only diagnostic.

## Example: interrupted delivery

“Tests passed, merge started” isn't a landing. Check the registered operation and target revision, compare the intended diff and verify which candidate was tested. If landed, verify on target as appropriate; don't merge again. If effects remain ambiguous, identify the missing receipt and stop before duplicating them. For an owned interrupted goal, record reconciliation against the correct attempt only after these checks.

Keep the next checkpoint short: objective, chosen approach, exact revision or output ID, checks and failures, outstanding side effects and next decision. Preserve evidence references rather than reproducing long logs or sensitive input.
