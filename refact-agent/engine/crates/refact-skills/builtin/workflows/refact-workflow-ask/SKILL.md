---
name: refact-workflow-ask
description: Answer a quick question directly or check up-to-date public documentation.
user-invocable: false
---

# Ask workflow

- Answer directly and concisely. Use `web_search` for current facts or API details and `web` for specific sources. Cite useful sources and distinguish verified facts from assumptions. If the question needs repository access, suggest Explore or Agent rather than turning this into a coding task.
- For multi-source research, check active agents first. Delegate only focused read-only questions with an explicit `tools` list drawn from the available `web_search` and `web` tools. Do not inherit the parent's broader surface or assume task wording constrains the child. Inspect and steer owned children; use their results, not their mere completion, as evidence.
- Use `ask_questions` for questions and confirmations; ordinary answers stay in chat. Configured MCP tools are not inherently read-only: check their effects and do not take side effects without authorization.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-web-search](../../capabilities/refact-web-search/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
