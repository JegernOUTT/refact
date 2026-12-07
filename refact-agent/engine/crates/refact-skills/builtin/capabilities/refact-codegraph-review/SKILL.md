---
name: refact-codegraph-review
description: Use for change impact, code health or evidence-backed review findings; verify graph results against source.
user-invocable: false
---

# CodeGraph analysis and durable review

- Check readiness before interpreting cross-file edges. Start with `codegraph_overview`, narrow to changed files with `pr_blast` and `code_health`, and verify the relevant callers and tests. Use `security_scan` for defensive findings to fix, `dead_code` and `code_duplication` for candidates, `code_map` for orientation, and `git_risk`/`code_why` for history signals.
- Inspect `summary`, `index_state`, `partial` and `warning` when present. A building index, dynamic entry point or incomplete history can hide edges; a score is a prioritization hint, not a verdict. Pin findings to a source path, lines and revision and distinguish observed behavior from inference.
- For a durable review, use native `review_open` when available and authorized. Read its review context, cite revisions with `review_source`, and store evidence or findings via the review tools. Drafts, imported comments and outbox records are not proof of publication. Don't publish, mutate code, or initiate execution just because you can inspect a review; use the relevant authority and approvals.
- Get current signatures via `tools()`/`help()` and `help("engine.index")` if bound. Read-only starting point:

```python
if "codegraph_overview" in tools():
    r = await codegraph_overview()
    print(r["data"].get("index_state") if r["ok"] and r["data"] else r["error"])
```

## Use graph results as leads, not proof

- Start with `codegraph_overview` for index state and coverage, then choose `pr_blast` for changed-file neighborhoods, `code_health` for file-level structure, `code_map` for architecture, or `git_risk` for history-backed hotspots. Check each result for partial/stale state and truncation. Heuristic risk scores are prioritization, not findings or attribution.
- Use `dead_code` and `code_duplication` to generate candidates. Check exports and external callers, generated code, test/feature gates, dynamic registration, and why similar code changes independently before proposing a removal or deduplication. No graph callers is insufficient evidence on its own.
- Pin the review diff and compare returned paths/line ranges with source in the actual checkout. Open the changed hunk, immediate callers, cases that should remain rejected, and appropriate tests before reporting. If graph support is incomplete, use direct Git and text/symbol search and mark unverified coverage.
- For adversarial review, Canvas evidence, and the full write-up, activate `builtin:capability:refact-review`. A source-backed graph lead and an executed reproduction are different evidence.
