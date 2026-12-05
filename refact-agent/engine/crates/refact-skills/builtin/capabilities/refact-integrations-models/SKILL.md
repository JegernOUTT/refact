---
name: refact-integrations-models
description: Use to discover allowed integrations and inspect effective provider, model and runtime configuration.
user-invocable: false
---

# MCP, integrations, models and settings

- Check `tools()` and `help()` for configured integration bindings and their arguments. In lazy Python MCP mode, use `mcp_search` for a narrow task and `mcp_call` only with the returned tool name and current schema. In native mode, use offered MCP tools or `mcp_tool_search`/`mcp_call` if provided. A search result is discovery, not permission to run the action.
- Use `manage_mcp` if available for MCP diagnostics, or inspect `help("engine.integrations")`, `help("engine.models")`, `help("engine.providers")` and `help("engine.settings")` when `engine` is bound. Check effective scope, access, current value and errors before proposing a change. Model defaults may move work to another provider; provider and privacy restrictions still apply with an alternate model or transport.
- Use the smallest approved configuration change and re-read after it. Engine configuration changes ask for human approval; direct integration actions may have their own confirmation. Masked values aren't recoverable credentials. Set secrets in the approved Settings interface, not in prompts, scripts or logs. Don't disclose private files to test a server.

Read configuration metadata without contacting tools on the servers:

```python
if "engine" in tools():
    r = await engine("integrations.list", kind="mcp", limit=10)
    print(r["ok"], r["error"], r["truncated"])
```
