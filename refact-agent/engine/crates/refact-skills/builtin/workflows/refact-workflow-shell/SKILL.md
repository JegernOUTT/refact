---
name: refact-workflow-shell
description: Propose and run an authorized shell command or manage a bounded process, then explain the result.
user-invocable: false
---

# Shell workflow

- Show the command, working directory and purpose before running it. Sequence dependent steps and stop on meaningful failure. Prefer read-only operations and dry runs when useful; do not run destructive or hard-to-reverse commands without confirmation.
- Give `shell` a description. Use foreground execution for short work; use the background flag or `process_start` for longer work. Track with `process_list`, `process_read` and `wait`; stop owned processes when no longer needed. Use TTY and `process_write_stdin` only when an authorized program needs interaction. Use `schedule` for explicit one-shot or recurring jobs and explain how to inspect or cancel them.
- Report command, purpose, exit status and relevant output. Separate a failed check from a failure to start, and say if a background process or schedule remains active.

Example: Propose `git status --short` to inspect local changes without modifying them, then summarize what it shows.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
