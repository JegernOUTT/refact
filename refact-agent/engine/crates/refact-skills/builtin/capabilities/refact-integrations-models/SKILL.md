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

## Discover before dispatch or configuration

- Check the actual model/provider, project scope and offered catalog before choosing an integration. When MCP lazy mode is on, use the search function on that surface before calling a discovered tool, use the exact returned canonical tool name and schema, and search again after a change to the relevant scope or inventory. Do not infer the name from its display title. Discovery is not approval or evidence that a server call happened.
- Discover provider/model defaults through the enabled settings and model inspection surface. A slot is a default selection, not necessarily the concrete model in use; distinguish provider access, model availability, tool support, and a role-specific execution ceiling. Do not change providers or send project data elsewhere to get around a provider restriction.
- Before editing integration or provider configuration, inspect the effective scope and intended entry. Keep credentials in the supported configuration flow and out of chat, scripts, tool arguments that do not need them, and artifacts. A configured credential, connected server, listed tool, and successful test request are independent facts.
- Report failures distinctly: search returned no visible tool, server could not connect, the tool was disallowed, consent was denied, or an authorized invocation actually failed. Use `builtin:capability:refact-skill-authoring` for MCP skill text; remote skill activation is user-led and is not MCP tool dispatch.
- Where `engine` is bound, `integrations.list` shows configuration; `integrations.mcp_get` and `manage_mcp` expose status, auth, and bounded logs. `models.list`/`models.get` inspect named capabilities, `models.defaults` separates configured/effective/resolved defaults, and `providers.get` masks credentials. `providers.status` can contact the provider. A changed default does not prove an active chat switched models.
