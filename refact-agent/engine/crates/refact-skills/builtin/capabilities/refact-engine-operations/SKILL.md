---
name: refact-engine-operations
description: Diagnose the live Refact engine, inspect effective settings and verify authorized changes.
user-invocable: false
---

# Internal engine operations

Check `"engine" in tools()` in Python. `help("engine")` lists areas, `help("engine.tools")` operations, and `help("engine.tools.list")` the class, inputs and output. Pass the dotted operation first. Respect unavailable bindings and read-only limits; don't guess an HTTP route.

## Why is a tool missing or asking for approval?

Separate **registered**, **enabled**, **offered to this chat** and **allowed for these arguments**. Start with a narrow inventory read:

```python
if "engine" in tools():
    r = await engine("tools.list", group="Apps")
    if r["ok"] and not r["truncated"]:
        for group in r["data"]["groups"]:
            for tool in group["tools"]:
                print(tool["name"], tool["enabled"], tool["in_this_chat"])
    else:
        print(r["ok"], r["error"], r["truncated"])
```

- A group filter matches its exact name. For an empty group, compare the unfiltered inventory and look for the tool's `gated` reason and enablement hint. An enabled tool outside this chat can reflect mode or role constraints; toggling it engine-wide isn't a fix. For MCP use `builtin:capability:refact-integrations-models`.
- For an offered tool, e.g. `await engine("tools.check", tool="shell", args={"command": "git status --short"})`, inspect `decision` (`auto`, `ask`, `deny`), `rule` and `layers`. This executes nothing. `tools.shell_test` breaks a command into policy segments; neither dry run simulates LLM validation. Compare `tools.shell_audit` for a past decision. A simulation isn't approval.

## Why didn't a skill load?

Inspect `r = await engine("modes.skills")`. On complete success read `r["data"]`:

- `skills` and `slash_commands` describe inventory. `skills_available` counts skills actually offered, not files or free slots. Check `auto_trigger` and the latest Skill update.
- `active_skills` lists ID strings; legacy `active_skill` isn't the full set. Check `skills_free_slots` against `skills_slot_limit` before activating a new ID. Don't evict unrelated guidance.
- For one missing ID, use `await skill_diagnose(name="release-notes")` when offered. Check the winning scope, invocation flags and requirements. If eligible and needed, use native `activate_skill(name="release-notes")`, then verify the active set. Don't change settings to diagnose a miss.

## Choose a read that can distinguish causes

- **Slow engine or stalled turn:** `system.info` identifies the build and process. Compare `system.resources` with `system.perf` queue diagnostics and `system.errors` counts before requesting a short `system.logs` tail. Redaction is pattern-based and privacy filtering can omit lines. Quote just the relevant symptom, never credentials or unrelated paths.
- **Missing CodeGraph results:** compare two `index.status` snapshots. A shrinking `queued` count with `cross_file_ready` false suggests work in progress. For persistent gaps check parse failures and `index.settings` with `scope="project"` (first workspace folder) and `scope="global"` for exclusions. An approved `index.rescan` walks all workspace folders; `files_enqueued` is not proof of indexing. Recheck readiness and the original query.
- **Python lost state or hit a limit:** `session.status` reports the last reset and variables saved after the previous run, not current locals. Compare `session.runs` with `session.limits` and this run's `session.budget`. A background receipt, persistent tool job and live OS process have different IDs and lifetimes. Use `builtin:capability:refact-shell-processes` for owned processes.

## Change the right layer

For example, read `await engine("settings.get", keys=["python_max_run_ms"], scope="effective")`. Inspect the key's `value`, `source` and `default`; compare `global` and, if supported, `project`. `settings.diff` omits effective values equal to defaults, even if explicitly set. Check `settings.schema` for bounds, `global_only` and treatment. Locked or restart-only keys need the operator in Settings. `settings.reset` restores defaults; `settings.clear_project_override` restores inheritance. If the user wants future global edits to propagate, these are not interchangeable.

1. Name the exact target, scope and expected effect. Await other calls first. `change`, `risky` and `destructive` require human approval for a change; config, system and recovery approvals are one-shot and state-bound in eligible user-origin turns. `automatic_change` can act without a card; it still requires explicit authority. Never set secrets from scripts.
2. A no-op may return success without a card. A stale preview needs a new read and approval. On failure check `data` for partial effects. For unknown outcomes or cancellation inspect the original ID and live state before considering another attempt. Read back both the changed scope and the effective result.
3. For degraded configuration compare `recovery.status` (committed state) with `recovery.validate` (on-disk inputs, no apply). An approved `recovery.refresh` queues publication; in a later call use `await engine("recovery.observe", publication_receipt=receipt["data"]["publication_receipt"])` with its successful receipt. Publication does not resend work. `recovery.retry`/`recovery.rebind` are unavailable without native recovery; never infer known-unsent delivery from a timeout.
