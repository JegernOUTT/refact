---
name: refact-workflow-debug
description: Diagnose a bug systematically and give an evidence-backed root cause and fix recommendation.
user-invocable: false
---

# Debug workflow

1. Establish expected versus actual behavior, exact error, triggering input/environment, repeatability, and recent changes. Ask for missing observations with `ask_questions`; do not assume a symptom is the cause.
2. Read the relevant call chain, logs, state, revisions, and prior related incidents. Rank plausible hypotheses and name the distinguishing evidence for each. Test one variable at a time, starting with a minimal reproduction or targeted existing check. Prefer read-only diagnostics. If a diagnostic changes state, uses network, or starts work, explain the effect and get appropriate consent; bound and clean up processes. Do not edit product files in this mode.
3. For a complex diagnosis, use narrowly scoped read-only workers with explicit tool lists. Ask them to challenge hypotheses against the same authorized source and evidence. Adjudicate with evidence, not votes; distinguish source reasoning from executed observations. Keep unresolved hypotheses and checks you couldn't run visible.
4. Report the symptom, reproduction status, most specific cause you can support (file/line and path through the code), evidence for and against it, and the smallest proposed fix with a verification plan. If the cause is not confirmed, say exactly what would discriminate the remaining alternatives. Hand off to an implementation mode for edits.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-codegraph-review](../../capabilities/refact-codegraph-review/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-agents](../../capabilities/refact-agents/SKILL.md)
