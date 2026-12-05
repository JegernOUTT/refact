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
