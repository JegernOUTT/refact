---
name: refact-shell-processes
description: Run checks, manage service lifecycles and recover logs or process exit status.
user-invocable: false
---

# Shell, processes and scheduling

Choose by lifetime. Use foreground execution when you need the result before continuing. Use a managed process for work that genuinely overlaps another task or must stay alive. A schedule defines future work; it is not a way to wait for today's command.

Confirm the checkout, working directory, exact command and expected side effects. Check `tools()` and `help()` for current bindings. Python `run` uses the shell's approval rules. Do not switch directories, command spelling, permissions or sandbox mode to evade a refusal. Shell is not a file privacy sandbox.

## Run one check to completion

For a focused Rust check in this repository, when authorized:

```python
if "run" in tools():
    check = await run("cargo test -p refact-skills --lib",
                      cwd="refact-agent/engine", timeout=300, tail=30)
    print(check["status"], check["exit_code"], check["error"])
    print(check["problems"][:3], check["tail"])
    print("truncated:", check["truncated"], "log:", check["log"])
```

`run` returns a flat result, not a nested tool `data` object. Its `ok` requires exit code zero. Confirm the intended suite actually ran: zero tests, a skipped target or the wrong package is not verification. `problems` is a heuristic, not the full diagnostic. If a retained `log` exists, inspect the first failure with `grep` or `read`; a truncated log may still omit earlier output. `withheld` means output was restricted, not empty. A timeout, kill or failure is not a pass.

Direct `shell` takes `command`, a concise `description`, optional `workdir` and a foreground `timeout` in **seconds**. Set a deadline for checks that might prompt or hang. Prefer an output limit over piping to a command that masks the exit status. Inspect `status`, `exit_code`, `stdout` and `stderr` even if the tool call succeeded. If it returns `detached`, follow that **same process ID**. Do not start a second copy.

## Follow a managed process

1. Use `process_start` with `command`, `description` and the intended `workdir`. Omit `mode` for background work; `mode="service"` needs a nonblank `service_name`. Set `tty=False` for separate pipe streams. A PTY combines streams and supports interactive input via `process_write_stdin`. Send input only to an identified process you own.
2. Save `process_id` and initial `next_seq`. A startup port could belong to another server; a keyword can precede a crash. Check the expected response and the process's continued status. Startup readiness is not successful termination.
3. For output, use `await process_read(process_id=pid, since_seq=cursor)` with the saved ID and cursor. Use `0` for the first read if you still need initial output. Check `data.chunks`, `status`, `exit_code` and truncation. Advance to `data.next_seq`, not a line count. If the buffer rolled over, `from_disk=True` can read a bounded persisted tail when available, only with combined or all streams. Consider a bounded subscription for long runs.
4. For completion use native `wait` with `target={"kind":"process","process_id":"…"}`. Its `timeout_ms` bounds observation, not execution. An interrupted wait also leaves the target alone. A `tool_job` receipt uses a job ID, not a process ID; request its result, not just status.

Lost the receipt? Check the chat's processes, including completed ones, and match the command before acting:

```python
if "process_list" in tools():
    r = await process_list(scope="chat", status="all")
    if r["ok"] and r["data"]:
        for p in r["data"]["processes"][:10]:
            print(p["process_id"], p["description"], p["status"], p["exit_code"])
    else:
        print(r["error"])
```

Use `process_kill` only for a specific authorized target. After stopping or timing out, verify terminal state and inspect side effects already produced. Do not clean up unrelated processes across the project.

## Future runs

Use `schedule` only for requested future work. List existing jobs and check owner, ID, session or durable scope, timezone, recurrence and delivery. Prefer `command_argv`; do not assume shell pipes or redirection. Changing or cancelling future triggers does not establish that an active execution stopped. Approval for one local run does not cover recurring work or external delivery.
