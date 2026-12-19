---
name: refact-python-code-mode
description: Compose Python calls, aggregate data, handle truncation and recover background runs.
user-invocable: false
---

# Python Code Mode

Use Python to summarize or join tool results. Decide first whether a bounded sample is sufficient or you need complete coverage.

## Pick the right surface

`available_tools()` shows the current inventory; `tools()` lists Python bindings only. Names depend on this run, mode and project. Use `help("name")` for the actual signature, output schema and limits. Python itself needs no guide. For specialized work, activate the best matching skill natively first; if none fits, try offline `await skill_search(query="release notes")` when offered.

- Await ordinary bindings with keyword arguments, e.g. `await glob(pattern="**/Cargo.toml", max_results=10)`. Special helpers have their own signatures: `read`, `grep` and `replace` are synchronous; `git`, `run` and `engine` are async where offered. Don't `await` a string or treat a pending call as its result.
- Call native-only controls like `wait`, `worktree_merge` and `get_goal` directly when offered. A Python binding missing from this run isn't proof that the native control exists or is absent. Neither surface grants authority to bypass a refusal.
- Monty has a restricted standard library, no direct network, subprocesses or third-party packages. Use authorized bindings for external effects. Paths refer to scoped files in the current checkout. Prefer approved editors for project changes; direct project writes are policy-gated. Generated deliverables go under `ARTIFACTS_DIR`. Reads and derived files carry privacy restrictions.

## Use an active skill's tools

When `skill_tool_search` is present, look for a relevant operation before writing a substitute. For example, `s = await skill_tool_search(query="notes")`. On a complete success inspect `s["data"]["tools"]` for the exact versioned `tool_name`, description, `input_schema` and `output_schema`. These IDs aren't Python bindings.

Select a fitting `row`, check its effects and build minimal `args`. If offered and in scope, use `r = await skill_tool_call(tool_name=row["tool_name"], args=args)` and verify the result. Activation and discovery grant nothing. Manifest grants and individual calls require separate approval. Don't run a pack script to bypass missing access.

## Worked example — inventory then inspect

With `glob` and `read` available, sample Rust manifests without returning the full tree. This deliberately reports a capped list rather than claiming a complete workspace count.

```python
found = await glob(pattern="**/Cargo.toml", max_results=12)
if not found["ok"]:
    print(found["error"])
elif found["truncated"] or found["data"] is None:
    print("Inspect or narrow the result", found["text"][:600])
else:
    listing = found["data"]
    print("Paths returned:", len(listing["paths"]), "more:", listing["truncated"])
    for path in listing["paths"][:3]:
        print(path, read(path, 1, 8))
```

A tool's own cap (`listing["truncated"]`) and a cut result envelope (`found["truncated"]`) are separate. Narrow to a package to investigate further. The first eight lines are a lead, not proof of package membership. Keep path/line evidence and inspect the relevant declarations before drawing a conclusion.

For independent, bounded reads use `import asyncio` and `await asyncio.gather(...)` with async calls. Inspect **each** returned envelope. Keep dependent steps sequential: read a file, inspect the exact old text, edit once, then read it back. Serialize writes to the same target and any calls dependent on approval or a revision.

## Diagnose at the right layer

| Signal | Next step |
| --- | --- |
| `TypeError` or invalid arguments | Compare the live signature with the call, including positional vs keyword arguments. |
| `PermissionError` or pending approval | Stop at that boundary. Don't replay through another tool. |
| `r["ok"]` is false | Report the nested `error` even if Python itself completed. |
| `ok` but little evidence | Check optional `data`, `text`, `files` and truncation. For command tools check the actual exit status and whether the intended test ran. |

The last expression is returned. Use `show` for a small user-facing table or chart; verify saved files before linking. Don't print whole result envelopes by default.

@include references/results.md

## Recover without duplicating effects

Only one Python run is active per chat. A detached run's receipt isn't its result. Wait for automatic delivery rather than polling or starting another run; use the native `tool_job` receipt for inspection when needed. Stop or cancellation doesn't undo writes or external actions.

Variables can survive between calls and even ordinary exceptions. Resource exhaustion may reset the session or restore earlier state. Check the run receipt and bound run directories for what persisted. Re-read actual files and inspect nested effects before resuming. Restart clears interpreter variables, not files; for a stuck worker request Python `action="hard_restart"` separately without code or other run options. It may require approval and keeps artifacts.
