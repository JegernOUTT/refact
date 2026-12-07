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

## Run, observe, and stop the right process

- Prefer a scoped foreground verification command or `await run(...)` when available. Check actual exit status, timeout/termination state, relevant output, and any observed checks; a command receipt is not proof. Do not change permissions, sandbox mode, checkout, or command spelling merely to evade approval.
- Use `process_start` for genuinely independent background work or a needed service. Keep the exact returned process ID and output cursor; choose PTY only when interactive input is needed or appropriate, and use pipes if separate streams matter. Startup keyword or port readiness is different from successful termination. Use `process_read` or a bounded subscription, and native `wait` if appropriate; avoid repeatedly dumping the same output. Check retained/truncated output and find the actual terminal exit code.
- Send input or stop only an identified process you own and intend to affect. Wait interruption does not stop the process. After stop or timeout, confirm terminal state and account for files or service state already changed. Do not kill project-wide processes to clean up one check.
- Use scheduling only for requested future or repeated work. Inspect the schedule, ID, timing, owner and scope before changing or cancelling it; a job definition is not a completed run. Keep approvals and review evidence tied to the command that actually ran.
- A direct foreground shell call can detach and return the same process ID: do not rerun it. A process-targeted wait timeout leaves the process running; an execution timeout is different. Startup port or log probes are preliminary, not proof of process identity or health. Check terminal `exit_code` even when the tool does not flag failure. Prefer `command_argv` for scheduled commands; do not assume a shell will interpret pipes or redirection.
