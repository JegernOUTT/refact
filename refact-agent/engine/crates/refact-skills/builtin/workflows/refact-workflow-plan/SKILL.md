---
name: refact-workflow-plan
description: Turn clear requirements or an approved design into an independently verifiable implementation plan.
user-invocable: false
---

# Plan workflow

1. Start from an approved design or clear requirements. If the problem is still a rough idea, use `ask_questions` to clarify or suggest Brainstorming. Research the current code, conventions and tests without editing project files. Requested App changes follow the separate App approval policy. For delegated research, inspect active agents and pass an explicit restricted read-only tool list.
2. Separate independent subsystems into independently testable plans. Map exact files and their responsibilities, stable interfaces, dependencies, test fixtures, and scope boundaries before decomposing work. Resolve material uncertainties with `ask_questions`; normal answers stay in chat.
3. Write a standalone plan a fresh agent can execute: goal, architecture, decisions, non-goals, file map, ordered tasks, and verification. Each task names exact paths, observable outcomes, a test-first step where appropriate, exact commands and expected fail/pass signals, or an explicit reason no command applies. Include final checks, rollout/rollback risks and user decisions. Review for requirement coverage, placeholders, scope creep and missing dependencies.
4. Use the canonical goal for a Task Planner handoff; store the approved plan with `set_goal` or `update_goal` before the user switches mode, rather than duplicating plan authority in a project file, document, or memory. The user can switch modes from the picker with the nested goal plan; there is no separate initial-plan argument. Include a card-oriented summary with dependencies, files, tests and acceptance criteria. User approval of the plan authorizes its scope, not automatic goal pursuit or a board-policy change. Offer direct Agent execution or Task Planner for card-based execution only after the plan is ready.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-goals](../../capabilities/refact-goals/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
- [refact-task-board](../../capabilities/refact-task-board/SKILL.md)
