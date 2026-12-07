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

## Diagnose first; mutate only the intended resource

1. Check `help("engine")`, then the relevant area and exact operation. Inspect current chat/project scope, model, runtime state, tool policy or index health before proposing configuration changes. Treat unbound areas and blocked operations as unavailable, not as invitations to call a backdoor route.
2. Obtain the current value and scope (project, user, or live chat), identify the smallest required change, and follow any operation-specific approval. Use the returned revision or receipt where available. After a write, read back the affected scope or inspect its status; permission to inspect a setting is not permission to modify it. Never display secret or raw credential material.
3. Distinguish a degraded component, queued action, live process, persistent tool job and completed result. Recovery, restart, or cancellation can leave effects; inspect the original ID, persisted state, and known targets before retrying. Preserve logs or diagnostics narrowly without copying unrelated private data.
4. For model/provider or MCP setup follow `builtin:capability:refact-integrations-models`; for owned background process control use `builtin:capability:refact-shell-processes`. Keep checks in the current project authority.
- For settings, compare `settings.schema` and `settings.get` at the intended and effective scopes. A locked/restart-only setting requires the operator; `reset` differs from removing a project override. Config/system/recovery changes use a one-shot, state-bound approval in eligible user-origin turns (some chat/agent coordination operations have a different class). A stale preview needs a fresh approved plan. For recovery use `recovery.status`, `recovery.validate`, and authorized `recovery.refresh`/`recovery.observe`; publications are not retry permits and `recovery.retry`/`recovery.rebind` do not replay the request.
