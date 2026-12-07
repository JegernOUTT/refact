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

## Own an outcome, not a transcript

- Check `get_goal` before `set_goal`. A goal defines measurable acceptance and ongoing custody; a plan describes method; task items are progress records. Put commands on criteria only when recognized, read-only and scoped to the worktree. An attached criterion that failed or did not run blocks verification; a prose `verify_hint` never runs.
- Use `update_goal` for stage, evidence, next decision and blocker; explain who needs to act instead of repeatedly resubmitting an unchanged completion. Respect paused, inactive and terminal states and inspect any configured turn/token/time limits. If resuming an interrupted attempt, inspect external effects first, then record reconciliation with the attempt number.
- Record `handed_off` with deliverables and open gaps when work must stop; it pauses pursuit without asserting verification. `accepted`, `landed`, and `verified_on_target` answer different questions; self-reported facts do not replace observed worktree landings or checks.
- In `update_goal(completion=...)`, include a one-sentence `summary`, a standalone Markdown `report` with the actual result, evidence/commands and limits, and `files_changed` when applicable. Submission requests verification; only a passing verifier completes the goal. `validate_goal` can expose gaps but does not submit the user's report. A planner's goal requires user approval to start, and task/worker goal ownership is governed by the board rather than the presence of copied text.
- Criteria are set at install time; `update_goal` does not replace them. Use append delivery for completion. `get_goal` exposes budgets, wait reasons, verifier gaps, and adopted work without a working copy; do not substitute a new goal for an adopted one. Agents can clear their active timed snooze, not manual or safety pauses: those require the user.
