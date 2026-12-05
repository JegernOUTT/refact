---
name: refact-goals
description: Use for an owned outcome, a nested execution plan, progress reporting and explicit verification.
user-invocable: false
---

# Goals, plans and verification

- Check native `get_goal` for ownership, status and criteria. Install a new outcome with native `set_goal` only when there is no owned goal; give concrete criteria, a bounded verification plan, and any needed tasks. Planning-only goals start paused pending user approval. A copied goal is not authority to pursue it.
- Use native `update_goal` for progress, plans and evidence, not another goal install. Distinguish self-reported handoff, acceptance, landing and on-target verification; include the target revision and checks actually run. Before resuming interrupted work, inspect and reconcile external effects. Honor the user’s pause, stop, and budget decisions; do not widen the approved scope.
- Submit completion only with evidence, or use `validate_goal` to obtain gaps. Progress ≠ completion; handed off ≠ verified. Report a failed check, verifier outage, or pending approval as such. `pause`/`resume` are scoped off-ramps; indefinite/manual/safety holds require user action. Standalone plan tools are retired; use the plan nested in the goal.
- Goal calls are native-only. Inspect the direct tool descriptions for current fields; don't put `get_goal()` inside a Python script. A deterministic, read-only native request is `get_goal` with `{}`; a no-goal result means there is no current goal to update.
