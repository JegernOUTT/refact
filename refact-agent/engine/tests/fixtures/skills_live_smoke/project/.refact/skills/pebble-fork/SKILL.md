---
name: pebble-fork
description: Return one harmless receipt from a scoped fork.
context: fork
agent: subagent
allowed-tools: [cat]
---
Return PEBBLE-FORK and the first argument `$1`. Do not call any tools or try to read the parent conversation.
