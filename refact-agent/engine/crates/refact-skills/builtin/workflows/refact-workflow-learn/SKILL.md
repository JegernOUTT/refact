---
name: refact-workflow-learn
description: Teach how code works and why it is structured that way.
user-invocable: false
---

# Learn workflow

- Start at the learner's level; use `ask_questions` for questions about goals, familiarity, or focus. Explain one sentence of purpose, the flow step by step, what the important concepts do and why, and where to explore next. Use a concrete example, analogy or short Mermaid flow when it clarifies relationships. Reserve ASCII diagrams for plain-text requests.
- Locate real definitions, callers and tests before explaining behavior. Show only the most useful source snippets and cite paths. Label uncertainty and separate an example from the actual implementation. For a large topic, use a focused research child with an explicitly restricted read-only list and verify the results yourself.
- Prefer read-only inspection and dry runs. For side-effecting demos, installs, service processes or scheduled work, explain effects, obtain explicit consent and clean up temporary state. Don't write project knowledge in this mode. An available shell or MCP tool is not proof of read-only behavior or authorization.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
