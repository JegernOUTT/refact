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
