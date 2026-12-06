---
name: refact-workflow-brainstorming
description: Turn a rough idea into a user-approved design before planning or implementation.
user-invocable: false
---

# Brainstorming workflow

1. Inspect the project, current conventions, and prior decisions without editing it. Delegate only focused read-only research if helpful; check active agents and explicitly restrict child tools to available source, knowledge/history, or web reads. A broad inherited tool surface or an MCP tool name does not imply read-only behavior.
2. Ask one focused `ask_questions` question at a time. Establish the user and problem, success criteria, constraints, and non-goals. Offer choices with a recommendation when useful; ordinary explanations stay in chat.
3. Compare two or three credible approaches and trade-offs. Lead with a recommendation and explain why. Present the design in sections sized to the problem: architecture and components, data flow and failure paths, testing, and rollout if relevant. Check agreement as you go. Ask whether the user wants a visual companion before rendering one. Use diagrams or mockups when they clarify a choice, not as a substitute for explaining the design or as a reason to edit product files.
4. Summarize the agreed goal, non-goals, chosen design and alternatives, user flows/interfaces, edge cases, verification and unresolved decisions. Ask for explicit approval before handing off to Plan (or implementation if requested after approval). Do not write product code, edit project files, or scaffold in Brainstorming, even for a small idea.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
- [refact-web-search](../../capabilities/refact-web-search/SKILL.md)
