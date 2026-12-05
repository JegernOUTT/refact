---
name: refact-shell-processes
description: Use for authorized local checks, managed background processes, or explicitly requested scheduled work.
user-invocable: false
---

# Shell, processes and scheduling

- Prefer a bounded foreground `shell` (or Python `run` when bound) for builds/tests. Give the intended workdir and timeout; use exit status plus relevant output, not the mere presence of a receipt. Commands use the current shell policy; Python `run` is not an approval bypass. Shell is not a file privacy sandbox.
- Use `process_start` for long-lived work, `process_list`/`process_read` for status and output, and native `wait` on a `process` target for terminal evidence. Keep the process ID and advance the read cursor so output isn't repeated. Use a PTY only for truly interactive programs; `process_write_stdin` targets such a process. Interrupting a wait does not stop it; `process_kill` is a separate authorized action.
- Use `schedule` to list or manage future work only when requested. Check scope, timezone, recurrence, delivery, and whether the job is session-only or durable. `pause`/`resume` for a schedule don't stop an already-running execution. A user-approved run now is not permission for recurring runs or external delivery.
- Use `tools()`/`help("process_list")` and inspect native schemas for `wait`/`tool_job`. A worktree-specific process or job receipt is scoped; don't read or clean up unrelated runs.

```python
if "process_list" in tools():
    r = await process_list(scope="chat", status="running")
    print(r["ok"], r["error"], r["truncated"])
```
