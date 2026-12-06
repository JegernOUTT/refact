---
description: Explain code with diagrams and analogies.
when_to_use: When a reader asks what a piece of code does.
argument-hint: "[filename]"
arguments: [filename]
disable-model-invocation: true
user-invocable: true
allowed-tools: 'Read, Bash(git log:*), Grep(foo, bar)'
disallowed-tools: [AskUserQuestion, "Bash(git push:*)"]
model: inherit
context: fork
agent: Explore
background: false
effort: low
paths: ["src/**/*.rs"]
shell: bash
hooks:
  PreToolUse: []
metadata:
  catalog:
    group: docs
    rank: 2
---
Open $filename, compare its behavior to an everyday analogy, and draw a diagram.
