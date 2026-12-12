---
name: refact-integrations-models
description: Explain model routing, unavailable providers and configured integration access.
user-invocable: false
---

# MCP, integrations, models and settings

A configured server can be disconnected. A connected server can expose tools this model or role cannot use. A listed tool still needs permission for the specific action. Diagnose the first missing link rather than changing providers or reconnecting by default.

## Discover and dispatch on the offered surface

Check `available_tools()` for native vs Python tools and `help()` for current Python signatures. For directly offered bindings use their own schemas. In lazy mode search **before** dispatch: Python `mcp_search`, or native `mcp_tool_search`. Search is a case-insensitive regex over names and descriptions, not a natural-language ranking. For “look up ticket 42”, start with the operation, not private ticket text:

```python
if "mcp_search" in tools():
    r = await mcp_search(query="get_issue|read_ticket")
    if r["ok"] and not r["truncated"]:
        print(r["text"])
    else:
        print(r["ok"], r["error"], r["truncated"])
```

- Read the returned text. A successful search can say **no matches**. Broaden to `issue|ticket` or narrow a truncated result by server. An invalid regex is a query error, not a connection failure. Check any unavailable-server hints.
- Use the exact returned tool name and current input schema, not a display title, short server name or remembered prefix. For example, **only if** the schema requires just an integer `number` and the read is authorized, Python dispatch is `await mcp_call(tool_name=discovered_name, args={"number": 42})`. Native `mcp_call` likewise takes `tool_name` and an `args` object. Search again after inventory, scope or model changes.
- Discovery does not contact the tool to perform the task. Distinguish a policy block, declined consent, invalid arguments, server error and successful invocation. Check the returned content for the requested record or effect. Don't resend a write after an ambiguous timeout without reconciling its outcome.

## “I configured it, but it isn't here”

1. If `engine` is bound, inspect `help("engine.integrations")`. `await engine("integrations.list", kind="mcp", limit=10)` reads config metadata. Check `ok`, `error` and `truncated`, then `data` for `errors`, `total`, list truncation, scope and confirmation rules. Servers disallowed for this model may be omitted. Check project vs global and laptop vs isolated availability before concluding it's absent.
2. If offered, `await manage_mcp(action="list")` shows short names, status, tool count, auth and privacy destination. For a server listed as `tracker`, use `await manage_mcp(action="status", name="tracker")` and, if needed, `await manage_mcp(action="logs", name="tracker", lines=10)`. Don't pass the transport prefix. Status lists at most 100 tool names; logs are redacted, not safe to forward wholesale.
3. `await engine("integrations.mcp_get", server="tracker", scope="project")` disambiguates same-name servers and shows transport, status and schemas. For expired sign-in check `integrations.mcp_oauth_status` with the same identifiers; direct the user to Settings. If connected but absent from search, compare enabled tools, chat mode, provider access and child restrictions. Server schemas alone don't establish chat access.
4. `manage_mcp` reconnect reruns existing configuration and can proceed without a prompt. Use only with explicit authority. For approved edits target the exact entry and scope; `save` merges supplied keys and `***` preserves existing secrets. Enter secrets in Settings, never in chat or scripts. Re-read status and rediscover tools on the next turn. Don't send private files as a connectivity test.

## “I changed the default, but this chat still uses X”

- Compare `chat.get` (`model`, `mode`) to `models.defaults`: `global` and `project` are inputs, `effective` includes overrides, `resolved` names models by slot. `chat`, `chat_light` and `chat_buddy` can differ. Changing a slot does not switch this chat; an approved `chat.set_model` is queued until after this turn.
- Use `models.list` and `models.get` with `model` set to the concrete ID. `in_caps=false` with registry features describes a known model that didn't resolve here. Check `features.supports_tools` separately from mode and role limits. `providers.list` and `providers.get` (argument `provider`) show enabled state and masked configuration, not working access. `providers.status` can contact the provider and refresh tokens.
- Engine configuration changes require approval. A provider change can redirect future data; never route around privacy or provider restrictions. See `builtin:capability:refact-engine-operations` for settings and `builtin:capability:refact-skill-authoring` for user-invoked MCP skills, distinct from tool dispatch.
