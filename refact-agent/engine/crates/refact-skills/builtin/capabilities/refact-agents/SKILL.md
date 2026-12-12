---
name: refact-agents
description: Delegate independent work, coordinate children and verify their actual results.
user-invocable: false
---

# Background agents and coordination

## Choose the right owner

Use `subagent` for a question or change that a separate, stateful child can finish independently. A single lookup is usually faster here. Task cards belong to `spawn_agent` and the planner, not this channel. For ordinary same-project chat peers, use attributed chat mail: a note does not start a turn; requests and assignments can, with their own receipts and replies. A cross-root peer needs a directional, expiring grant for agent mail. A receipt is neither consent nor proof of action.

Use `work_overview` / `work_inspect` to find possible overlap and `claim_list` / `disagreement_list` to locate recorded positions. Visibility grants no control. Compare the revisions behind two claims before asking another agent to resolve a disagreement.

## Make the brief executable

By default a child gets the task and allowed preamble, not the parent conversation. Supply the decision to make, revision, paths, constraints, non-goals and expected evidence. For more context use `launch_spec` with explicit entries or an intentional completed-history fork. Resolve skipped entries in preview before dispatch. Copying a goal doesn't transfer ownership.

Example: check whether a parser change needs a migration. Substitute a real pinned revision and paths. Inspect `tools()` and `help("subagent")` first; use only permitted bindings.

```python
brief = dict(
    task="On inherited HEAD a18c4de, trace saved jobs through src/load.rs into src/parse.rs. Does an omitted timeout still load? Read only; flag revision drift.",
    expected_result="Call path with file:line, old/new behavior, counterexample or guard, checks not run.",
    tools=["cat", "search_pattern"], worktree="inherit",
)
r = await subagent(action="preview", **brief)
print(r["ok"], r["error"], r["truncated"], r["text"])
```

Preview starts nothing. Inspect the resolved model, authority, checkout and context; only then dispatch once with `await subagent(action="run", **brief)`. Set concrete `model_name` when provider/model matters; it wins over `model_type`. A profile supplies defaults that can only be narrowed. Omitted tools inherit; “read only” in prose doesn't restrict anything. An allowlist is not OS confinement: Python and child coordination remain. Exclude execution, mutation, review and further delegation unless needed and authorized.

- **Shared snapshot:** `inherit` sees the parent's live checkout. Freeze edits while reviewing, include any local diff in the brief, and recheck for drift before using the result.
- **Independent edits:** declare disjoint `target_files` and the checks and integration owner. Targets are collision hints unless a strict scope guard enforces them. With `worktree="isolated"`, automatic squash merging defaults on; set `auto_merge=False` for parent review before landing. Confirm the actual starting revision; don't assume uncommitted inputs followed the child.

## Track one attempt through handoff

1. Save the full returned **agent ID**, not `child_chat_id` or a short label. Queued is not running. Recover the roster with `agents_overview` / `agent_list`; inspect `agent_status(agent_id=...)`. Review the exact action and permissions before approving a request.
2. Steer with `agent_message(to=agent_id, text=...)`. Children can use `progress_report(status_line=...)` and ask `agent_message(to="parent", text=..., expects_reply=True)`. Give a concrete unblock decision, not a second assignment to the same paths.
3. Use native `wait` with `{"target":{"kind":"agents","agent_ids":["<full agent ID>"]}}`. An interrupted wait doesn't cancel work. Read `agent_result(agent_id=...)` on termination. Verify the actual files, revision and check outcomes; a structurally complete report can be wrong. Record keep/land decisions and preserve child artifact links unchanged.
4. Hold, cancellation and recovery are distinct. Before retrying inspect process, checkout and external effects. For a direct child use `agent_lifecycle(agent_id=..., action="inspect")`; `continue` asks a completed child another question, `recover` restarts stopped/closed work. Both require the observed `change_seq` as `expected_change_seq`. If stale, inspect again. Reconciliation acknowledges unknown outcomes, never replays them. A queued continuation can still show the previous generation's result.
