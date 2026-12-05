---
name: refact-workflow-setup-knowledge
description: Capture durable project knowledge that users can retrieve without duplicating always-on guidance.
user-invocable: false
---

# Seed Knowledge workflow

1. Search existing `knowledge` first. Inspect authoritative source, architecture docs, CI and relevant trajectory excerpts. Look for non-obvious stable decisions, rationale, recurring solutions or architecture facts that are useful across chats.
2. Propose narrow entries with title, fact, rationale, source references and useful tags. Verify facts and extend rather than duplicate existing entries. Reject secrets, personal data, volatile status, obvious code and instructions that must run on every chat (use scoped `AGENTS.md` for those).
3. Use `ask_questions` for approval before saving. Use the available `create_knowledge` workflow for approved entries and include evidence and tags instead of writing an unrecognized file format.
4. Re-query `knowledge` to verify retrieval where available. Report what was saved, what was deliberately excluded and how to find it. If retrieval is not yet visible, distinguish that from a successful save receipt.

## Shipped mode instructions

[Mode prompt](references/prompt.md)

## Capability guides

- [refact-knowledge-history](../../capabilities/refact-knowledge-history/SKILL.md)
- [refact-code-navigation](../../capabilities/refact-code-navigation/SKILL.md)
