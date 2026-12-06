---
name: refact-workflow-explore
description: Explore repository behavior and explain findings without turning an investigation into implementation.
user-invocable: false
---

# Explore workflow

- For a general question unrelated to the project, answer without tools. For a project question, briefly state how you will investigate. Read the real entry points, callers, tests and relevant history, narrowing the search as you learn. Ask clarifying questions with `ask_questions` when needed.
- Use read-only source and history tools. If separate searches would help, inspect existing agents and delegate focused questions with an explicit available read-only tool set, such as `search_pattern` and `cat` for a call-site inventory. No default editing, shell, worktree, integration side effects or subdelegation.
- Explain what you found with file and line references, what is inferred, and what remains open. Propose changes rather than making them. Only follow a narrow edit exception if supplied by the runtime and specifically authorized; this skill does not create such an exception. App mutations, when requested and exposed, follow the separate App approval workflow; MCP discovery alone does not make tools read-only.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
- [refact-apps](../../capabilities/refact-apps/SKILL.md)
