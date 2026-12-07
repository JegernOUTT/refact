---
name: refact-python-code-mode
description: Use Python Code Mode to combine authorized tool calls, filter outputs, and produce bounded artifacts.
user-invocable: false
---

# Python Code Mode

- Use `tools()` for the current bindings; `help("name")` gives argument and output details. Await ordinary bindings with keyword arguments. Helpers have their own signatures. Native-only calls (for example `wait`, `worktree_merge` and `get_goal`) use their direct definitions, not Python. A tool missing from one surface is not necessarily unavailable on the other.
- Check each result's `ok`, `error`, `truncated` and optional `data`. `text` or `files` may contain evidence when `data` is absent. An invalid argument or policy denial may raise instead of returning an envelope. Narrow large reads, and only parallelize independent bounded calls.
- Monty is not CPython: no subprocess, direct network or third-party imports. Use authorized tools for external actions. The last expression is returned, and `show` displays concise tables/charts to the user. Write generated files under `ARTIFACTS_DIR`; use approved editors for source changes. File reads and derived artifacts carry privacy restrictions.
- Run state is per chat and may persist; restart clears variables, not files. A detached run delivers its result back to chat; use its native `tool_job` receipt for inspection rather than submitting another run or polling repeatedly. Stop doesn't undo effects. Tool hooks, permissions and approval rules still apply inside scripts.

```python
help("read") if "read" in tools() else help()
```

@include references/results.md

## Construct a bounded run

- Inspect `tools()` and `help("name")` in the current chat. The binding set is scoped by mode, provider, project, and run; a remembered binding or model-generated tool name is not authority. Read the current native tool list for controls not bound in Python. Do not assume activating this skill is a prerequisite for calling Python.
- Await ordinary tools with keyword arguments. `read`, `grep`, and `replace` are synchronous helpers; `git`, `run`, and `engine` are async where offered. Parallelize independent reads with `asyncio.gather`; serialize dependent calls, writes to the same location, and steps whose approval or revision must be inspected first.
- Read structured fields and `truncated`; distinguish policy/denial errors, invalid arguments, nested tool failures and a command's actual exit status. A Python run can finish while a nested tool failed. Do not turn errors into empty data or use a different surface to evade a denial. Return compact evidence rather than dumping full output.
- The Monty sandbox has a restricted stdlib and no direct network, subprocesses or third-party packages. Use authorized bindings for such effects. Paths operate on real scoped files and the current checkout. Direct writes outside `ARTIFACTS_DIR` require the effective write policy; project edits should normally use the appropriate editing tool. Read and verify material outputs before linking them as artifacts.
- Variables may survive between calls; restart resets the interpreter, not files or external effects. Only one Python run is active per chat. An accepted background receipt is not the result; await native delivery rather than launching another run or replaying it. After interruption, inspect whether nested effects already happened before retrying.
- Ordinary exceptions can preserve variables set before the failure; resource exhaustion may reset or restore a previous session. Neither restores files nor undoes nested tool effects. Inspect the run receipt for state persistence/reset and use the bound run directories for detailed records. For a stuck worker, the native Python `action="hard_restart"` request is separate from code and may require approval; it keeps artifacts.
