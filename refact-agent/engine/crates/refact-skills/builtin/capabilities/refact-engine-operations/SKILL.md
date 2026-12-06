---
name: refact-engine-operations
description: Use engine inspection for runtime diagnostics, effective tool policy, and explicitly approved engine changes.
user-invocable: false
---

# Internal engine operations

- Check `"engine" in tools()` before using it. `help("engine")` lists areas, `help("engine.tools")` lists that area's operations, and `help("engine.tools.list")` gives the function's class and arguments. Call `engine` with the area/function name as its first argument; never guess an HTTP route to replace an unavailable operation.
- Start with a read, for example `system.info`, `index.status`, `session.status`, or `tools.list`. Check `ok`, `truncated` and `data`; redacted reads deliberately omit or mask values. Compare effective configuration and scope, not only the raw persisted file. Queue receipts and historical snapshots may not reflect a completed change.
- Check the class of the specific function: `change`, `risky` and `destructive` ask for human approval; `automatic_change` can act without a card, so call it only with explicit authority and the exact target. Restricted or unattended chats may have no binding or be unable to change state. Unchanged previews may be no-ops. If state moved, inspect again; if a handler reports an unknown outcome, inspect live state before retrying. Never work around an approval or set credentials from a script.

```python
if "engine" in tools():
    r = await engine("tools.list", group="Apps")
    print(r["ok"], r["error"], r["truncated"])
```
