---
name: refact-buddy
description: Inspect Buddy activity, manage scoped preferences or handle explicit escalation.
user-invocable: false
---

# Buddy interaction and user context

First identify which Buddy is answering. A **source-bound conversation companion** is read-only: it sees bounded public excerpts from one project, not a live mirror of the source chat or Buddy's operational toolbox. Cite the excerpt that supports an answer. If stale or missing, say what you couldn't verify and direct the user back to the source. Don't infer that a job finished just because no later message is visible.

An **operational Buddy** may offer diagnostics, UI actions, profile changes and handoffs. Check `available_tools()` for native controls and `tools()` / `help()` for Python bindings. A regular Agent, Buddy and a launched workflow need not share tools, authority or state. If a binding is absent, explain the next step in chat instead of calling it indirectly.

## Match the action to the user's intent

- **“Which setup do I need?”** Read only the relevant setup state. Use native `ask_questions` if a decision is missing. A skipped question isn't a default or consent. `buddy_render_controls` can present options when offered; showing a control doesn't record a choice.
- **“Show me where to change the model.”** If requested and bound, `await buddy_open_view(page={"type": "default_models"})` navigates to the defaults page. Use `providers` for account setup or `integrations` for server settings. `task_workspace` needs a `task_id` inside `page`. Report navigation, not a changed setting.
- **“Walk me through setup.”** Inspect `help("buddy_open_setup_flow")` and pick a listed `flow`. This opens a new guided project setup chat, unlike opening a settings page. Check the actual setup status afterward before reporting completion.

## Diagnose a symptom without exporting context

For “Buddy says setup is incomplete”, check the selected project and setup signals before collecting logs:

```python
if "buddy_get_internal_context" in tools():
    r = await buddy_get_internal_context(sections=["project_info", "setup_status"])
    print(r["ok"], r["error"], r["truncated"])
```

Inspect only the relevant result fields. For a server issue request `sections=["mcp_servers"]` instead. Omitting `sections` asks for all sections. If the state doesn't explain the symptom, `await buddy_get_logs(lines=20, errors_only=True)` requests recent warnings and errors; `filter` takes a regex. An empty filtered tail says nothing about earlier events or info-level messages. Redaction isn't permission to copy paths, logs or private context elsewhere.

For a Refact implementation question, `refact_engine_search` and `refact_engine_cat` examine Buddy's **Refact source checkout**, not the user's project. Report a missing checkout or version mismatch; cloning is a separate action, not a diagnostic read.

## Should Buddy remember this?

“Keep this answer short” applies now. “Remember that I prefer short weekly summaries” is a candidate durable preference. Neither overrides the user's next explicit instruction.

1. Inspect `await buddy_user_pref_list(top_k=10)` for profile statements (default 5, maximum 20). For Buddy-managed notes use `await buddy_memory_search(query="weekly summaries", limit=5)`; optional `tags` is an array. A limited result isn't proof of absence. Verify operational settings at their source, not from a remembered preference.
2. Only for an authorized durable change, use `buddy_user_pref_upsert` with a narrowly scoped `statement`, `confidence` from 0 to 1 and brief `evidence`. A match can replace existing evidence; inspect the returned result and list again. `buddy_user_pref_remove` matches a case-insensitive substring, potentially several entries. Clarify ambiguous targets before removal.
3. `buddy_memory_create` writes immediately and records an audit operation. Keep useful context and provenance, not raw transcripts, secrets or temporary incidents. Don't duplicate one preference across several stores.

## Hand off without overstating progress

`buddy_create_issue` / `buddy_open_issue`, drafts, reports, speech and investigation launches have distinct side effects. Confirm the requested destination and content, follow approval prompts, and don't turn a draft request into publication.

For an explicitly requested investigation, `buddy_launch_investigation` requires `initial_user_message`. Include the symptom, what was checked and one unresolved question. Add only relevant `fact_keys`, `diagnostic_ids` or a minimal sanitized `log_excerpt` if authorized. Preserve the returned chat ID: **the chat was saved, not started**. Ask the user to open it to begin work. On an uncertain result check for an existing handoff before creating another.
