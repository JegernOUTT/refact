---
name: refact-workflow-setup-hooks
description: Design minimal lifecycle hooks, verify their behavior and explain explicit project trust.
user-invocable: false
---

# Setup Hooks workflow

1. Inspect existing hooks and real repeated lifecycle needs. Prefer an ordinary command or checklist when it need not run automatically. Read the shipped schema/examples for exact event names and the Claude-compatible event → matcher → command shape of `.refact/hooks.yaml`.
2. For each proposed hook, state the event, matcher, command, stdin assumptions, side effects and failure behavior. Prefer narrow matchers, local commands and bounded runtime. Use `ask_questions` before writing or replacing hooks.
3. Validate commands independently using harmless representative inputs. For `PreToolUse`, test that a blocking hook exits 2 with a clear stderr reason only in the intended case and exits 0 on allowed input. Don't mistake an informational hook or a failed test command for a verified gate.
4. Reread the merged config after writing only the approved hooks. Explain that project hooks require explicit trust in the UI before running; making the file does not grant trust. Give a safe observation that would confirm the hook fires and state whether live verification was done.

Example: On a local test project, write a harmless diagnostic log line when a matching tool completes; verify one matching event and one non-matching event.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-shell-processes](../../capabilities/refact-shell-processes/SKILL.md)
- [refact-workspace-files](../../capabilities/refact-workspace-files/SKILL.md)
