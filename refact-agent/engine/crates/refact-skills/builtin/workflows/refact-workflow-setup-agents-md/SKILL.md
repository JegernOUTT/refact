---
name: refact-workflow-setup-agents-md
description: Create or refine scoped, always-on repository guidance from actual project conventions.
user-invocable: false
---

# Setup AGENTS.md workflow

1. Read applicable root and nested `AGENTS.md`, README, manifests, CI and representative code. Gather conventions and pitfalls that aren’t obvious from a tree listing. Use `ask_questions` to fill only the gaps that need a maintainer decision.
2. Propose the file hierarchy and changes before writing. Keep root guidance short and shared; split distinctly scoped stack, packages or workflows into directory-level files rather than duplicating root guidance. Keep reusable procedures, integration setup or durable rationale in skills, config or knowledge where they fit better.
3. Verify build/run/test/lint commands in their intended directory and include exact required CI checks. Capture stack, key entry points, conventions, sharp edges and environment prerequisites without secret values. Include only advice that applies to work under that file.
4. Apply only the approved content and never silently overwrite an existing file. Reread the files, check scope, verify commands and related artifact paths, and report which commands could not be run.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
