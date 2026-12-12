---
name: refact-scheduling
description: Plan requested reminders or automation and verify triggers, scope and delivery.
user-invocable: false
---

# Schedule only the requested work

A wait observes a current target; a schedule starts **future** work. Use a process for a running service and a job receipt for an already-started operation. A reminder is not permission to run a command. A one-time check is not permission to create recurring automation.

## Decide and inspect

- Capture what should happen, when, time zone, recurrence or end condition, project, delivery destination and whether the job must outlive the session. Clarify meaningful ambiguity, especially “every morning”, local daylight-saving changes and external delivery. Avoid scheduling an elapsed absolute time by mistake.
- Check `help("schedule")` and list existing work before creating a duplicate. For example, when bound:

```python
jobs = await schedule(action="list", scope="all")
print(jobs["ok"], jobs["error"], jobs["truncated"])
if jobs["ok"]:
    print(jobs["text"][:1000])
```

- Choose one trigger: `at` for an absolute RFC3339 timestamp or relative one-shot, `every` for an elapsed interval, `cron` for a calendar rule with an explicit IANA `tz`, or a supported webhook trigger for incoming events. “Every 24 hours” need not mean “09:00 local time every day”.
- Choose one payload: a `prompt` for a future agent turn, or a command for direct execution. Prefer `command_argv` for literal arguments; don't assume shell operators or environment expansion. Specify a valid project working directory. Check whether a new isolated chat or the current chat should receive the work. A future turn may not have your Python variables or today's checkout.

## Example: one reminder in this session

For “in 30 minutes remind me here to check the build, only in this session”, the relevant fields are `action="create"`, `at="in 30m"`, `prompt="Remind me to check the build."`, `durable=False`, `delivery="chat"`. Do not add a command, immediate run or recurrence. Check the return status and recorded trigger before promising a reminder; a session-only job isn't a durable alarm.

## Verify and maintain

Registration, approval, execution, and delivery are separate outcomes. Report the job ID, effective next time and zone, scope and destination. For a failed delivery inspect job status and the destination before replaying a successful action. For changes, re-read the existing ID, ownership and revision, preserve unrelated fields and use the correct lifecycle operation. Don't delete and recreate to bypass a conflict. Durable definitions, endpoint access and file access can require distinct human approvals. Never put credentials or approval flags in prompts or definitions, assume approval from configuration, or silently redirect a notification.
