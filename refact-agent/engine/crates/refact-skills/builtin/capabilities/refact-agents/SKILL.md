---
name: refact-agents
description: Use for bounded parallel delegation, owned-child coordination, and evidence-based handoffs.
user-invocable: false
---

# Background agents and coordination

- Use `subagent` for an ordinary background child; use board `spawn_agent` for task cards. Give a bounded task, file targets, an explicit tool ceiling, and a checkable deliverable. For research, grant only approved read tools; prompt wording is not an authority boundary. Use isolated worktrees for independent edits when appropriate and confirm whether they auto-merge.
- Track the full returned agent ID (not the chat ID or a short label). Inspect with `agents_overview`/`agent_status`, steer with `agent_message`, and use native `wait` on `agents` when a result is needed. Use `agent_result` for terminal output and then independently verify the artifact; structural deliverable status is not verification. Children use `progress_report` if bound and `agent_message` to their parent.
- Use `work_overview`/`work_inspect` to find scoped work and `claim_list`/`disagreement_list` to review recorded positions. Discovery does not grant mail, edit or approval authority. Keep reports tied to concrete revisions and evidence. Review permissions before approving a child action; cooperative hold, cancel and lifecycle recovery are distinct and may leave effects behind.
- Check `tools()`/`help("subagent")` or the direct schema for `wait`. Before authorized recovery, inspect the saved run generation and reconcile partial output rather than restarting blindly.

```python
if "agents_overview" in tools():
    r = await agents_overview()
    print(r["ok"], r["error"], r["truncated"])
```

## Choose the owner and wait for evidence

- Use `subagent` for a separate stateful child of the current chat, not for a single mechanical read. `action="preview"` resolves launch settings without dispatch. For a real launch specify the task and expected result, a concrete model when provider/model matters, and an explicit tool allowlist. Unset settings inherit; a profile supplies defaults and can only be narrowed. `target_files` is a collision hint unless a strict scope guard enforces it, and a tool allowlist is not OS confinement. Child coordination tools are added separately.
- Select `worktree="inherit"` for a read-only audit of the exact candidate or an isolated checkout for independent edits. Isolated children can auto-merge by default; set `auto_merge=false` when the parent must review before integration. Specify safe checkout custody and do not assign overlapping editable files without a coordination plan.
- The launch receipt can be queued. Track the returned **agent ID**, not the child chat ID, with `agent_status`/`agent_list`, `agent_message`, native `wait`, and `agent_result`. Terminal result delivery is distinct from passing checks. Wait interruption is not cancellation. After cancellation or restart, inspect actual process/worktree effects and any retained result before starting replacement work.
- Use attributed ordinary chat mail for same-project chat peers: notes do not start a turn; requests or assignments can, and have their own reply/receipt lifecycle. Parent-to-child messaging does not imply peer-root authority; a peer root needs an expiring directional grant. Planner/card communication stays on the task board. Never treat a coordination receipt as user consent or as proof an action happened.
- Request one checkable handoff: scope/revision, conclusions and source locations, executed checks versus unrun checks, changed paths, and any keep/land decision. Verify material claims and relay child artifact links unchanged.
- A child starts with its task and allowed preamble, not the parent’s conversation history. Use `launch_spec` for bounded explicit context or an intentional completed-history fork; preview complex launches and resolve skipped entries before dispatch. A copied parent goal is context, not ownership. Inspect `agent_lifecycle` before continuing or recovering a terminal child; its generation/change sequence prevents stale actions.
