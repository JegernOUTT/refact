---
name: refact-goals
description: Track a verifiable outcome, plan work, report progress and submit completion.
user-invocable: false
---

# Goals, plans and verification

Use a goal for a multi-step outcome or a completed Agent investigation, review or change. A short answer or status update doesn't need a new goal. Goal calls are **native**, not Python. The JSON below gives arguments for individual calls, not a script to replay.

## Recover custody first

Call `get_goal` with `{}`. Read owner, status, revision, plan, tasks, checkpoint, wait reason, budget and latest verification. Use `{"include_history":true}` if the bounded view doesn't explain a decision. A copied parent goal gives context, not ownership; board roles govern task goals. An adopted goal may have no working copy. Resolve its checkout before editing; don't install a replacement.

- **No owned goal:** when authorized, use `set_goal` once. Plan-mode and task-planning goals start paused pending user approval. A plan is not permission to start.
- **Active goal:** continue with `update_goal`. Respect approved scope and remaining turns, tokens and time. Don't restart to reset a limit.
- **Stopped, paused, inactive or terminal:** inspect why before acting. Honor user stops. Where available, `pause` can suspend pursuit; `resume` only clears an active timed snooze. Manual, indefinite and safety holds need the user.

## Write the contract before the method

For a parser fix, `set_goal` might take:

```json
{
  "content":"Accept a missing timeout in saved jobs without accepting invalid values.",
  "criteria":[
    {"id":"C1","text":"Omitted timeout uses the documented default; zero and negatives are rejected.","verify_command":"cargo test --lib timeout"},
    {"id":"C2","text":"Existing explicit positive values survive loading.","verify_hint":"Trace a saved job through the public loader and cite its regression case."}
  ],
  "plan":{"content":"Reproduce via loader, add boundary cases, fix parser, rerun loader and library suites."},
  "tasks":[{"id":"T1","content":"Reproduce missing and invalid values","status":"pending"}]
}
```

Use stable criterion IDs. `update_goal` doesn't replace criteria. Attach only recognized, read-only commands scoped to the worktree; no shell operators except a leading `cd <dir> &&`. Confirm the filter actually runs the intended cases. A failed or unrun attached command blocks verification. `verify_hint` is prose, never executed. If the contract needs to change, surface it rather than editing the plan to redefine success.

## Advance without claiming completion

Keep method in the nested `plan` (`content` for the plan, `note` for an update), not standalone plan tools. Sending `tasks` replaces the **whole list**; preserve unchanged items. `[]` clears it. Use `progress` for a current position and an observed result:

```json
{"progress":{"position":{"stage":{"label":"Boundary cases","link":{"kind":"criterion","id":"C1"}},"activity":"Checking the public loader"},"result":"Reproduced missing timeout failure. Zero remains rejected."}}
```

For a blocker, name what must change in `position.blocker` with `description` and `state`; put the decision and owner in `position.next_decision`. After interruption, inspect process, file, branch and external effects before retrying. Record the actual attempt via `update_goal`, e.g. `{"fact":{"kind":"reconciled","attempt":2,"summary":"Target unchanged; source commit exists. No second commit needed."}}`.

Record facts separately. These are self-reports, not engine observations:

- `handed_off`: include `deliverables` and `open_gaps` when work must stop. This pauses pursuit without forcing another verification turn.
- `accepted`: state `basis` (`evidence`, `judgment` or an authorized `exception`). This doesn't apply the change.
- `landed`: identify `candidate` and `target`. For `verified_on_target` give `target` and `result` (`passed`, `failed`, `not_run`); cite the revision and checks in `summary`.

## Submit and read the verdict

When evidence covers the contract, send `update_goal` with `completion` using default append delivery. Include a one-sentence `summary`, standalone Markdown `report` mapping criteria to evidence, commands, outcomes, deliverables and limits, plus `files_changed` when applicable. Progress and a final chat reply don't submit that report.

Submission requests verification. `validate_goal` can expose gaps **or complete a passing goal**; it isn't a dry run or a report substitute. Read the latest verdict. Address the exact failed criterion with new evidence, or report the blocked check, exhausted budget or verifier outage. Never loop on an unchanged submission.
