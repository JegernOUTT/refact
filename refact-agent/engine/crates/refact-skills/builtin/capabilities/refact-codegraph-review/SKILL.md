---
name: refact-codegraph-review
description: Assess change impact, code health and graph findings against source evidence.
user-invocable: false
---

# CodeGraph analysis and durable review

Use the graph to decide **where to read next**. It describes indexed relationships, not which branch executed or what a patch changed. Pin the base and candidate, read the diff, and name the contract at risk before asking for impact. Make sure the indexed paths correspond to that checkout. A ready index is not proof that it represents a particular commit or unsaved buffer.

## Check coverage before following edges

Inspect `tools()` and `help()` for bound tools; `help("engine.index")` may also be available. Start read-only:

```python
if "codegraph_overview" in tools():
    r = await codegraph_overview()
    if r["ok"] and r["data"]:
        d = r["data"]
        print(d["summary"], d["index_state"], d["partial"], d.get("warning"))
        print("truncated:", r["truncated"])
    else:
        print(r["error"], r["text"][:300])
```

Look for `index_state.cross_file_ready`, queued work and cross-file edges. Check `partial`, `warning` and truncation on each subsequent result too. A building graph can have many nodes but few resolved callers. If coverage is partial, stale or unavailable, inspect the actual diff and search directly for identifiers, imports, registrations and serialized names. State what was not covered.

## Trace a change outward

1. Supply **paths**, not a revision or diff text. For example, `await pr_blast(changed_files=["src/options.rs"], max_depth=1)` starts at symbols in that file and walks reverse dependencies. Deleted paths are accepted, but if their nodes disappeared, inspect the old source and uses at the base. Include both sides of a rename in the investigation.
2. Read `directly_impacted` first. Check each `path`, `symbol`, `distance` and `via` against source. Seeds are **whole files**, not changed lines; a caller may depend on a different symbol. Other changed files are seeds too, so inspect calls between them separately. A structural dependency need not imply a runtime call.
3. Widen `max_depth` to 2 or 3 when a wrapper passes the value on. `transitively_impacted` is a list of leads, not complete call stacks. Each list exposes at most 30 impacts; `impacted_file_count` counts distinct files, not symbols. Split a large change by subsystem rather than treating short lists as exhaustive.

**Worked example:** a parser now maps a missing timeout to zero. A graph hit points to a worker constructor. Read whether it passes zero to a timer, treats it as disabled, or substitutes a default first. Compare the old parser and worker, then inspect tests for omitted, explicit zero and invalid input. If the worker normalizes both cases identically, discard that regression claim. If it now starts an immediate timer, cite both branches and identify the smallest reproducing check.

## Choose secondary evidence by question

- Use `code_map` for architecture and `code_health(file_path=...)` for complexity, nesting and file-level findings. Only interpret optional `coverage_file` data when the report corresponds to the candidate. A grade or changed score alone is not a defect.
- For `dead_code`, check public exports, generated bindings, feature gates, tests and dynamic entry points. For `code_duplication`, check whether the copies must evolve together. Neither result justifies automatic deletion or extraction.
- `git_risk`, `code_why` and suggested reviewers are history signals, not ownership or blame. History can be shallow. Keep any `security_scan` findings tied to verified defensive fixes rather than reporting a score as a finding.

For adversarial review and Canvas evidence, activate `builtin:capability:refact-review`. When authorized, use native `review_open`, read its context, cite revisions with `review_source` and store findings through the review tools. Separate source inference from executed reproduction. A draft, imported comment or outbox entry does not establish publication; inspection alone does not authorize execution, edits or posting.
