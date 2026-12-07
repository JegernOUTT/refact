---
name: refact-worktrees
description: Use registered Refact worktrees for isolated edits, target integration, checks, and local landing.
user-invocable: false
---

# Registered worktree lifecycle

1. Inspect the attached checkout and `git("status")`. Use `work_inspect(selector={kind:"project_worktrees"})` to inventory registered worktrees and `work_inspect(selector={kind:"worktree", worktree_id:…})` to inspect a specific one. Record the checkout, target branch and candidate revision; do not infer the checkout from a branch name or reuse an unrelated dirty checkout.
2. For ordinary chat code changes needing isolation, call native `worktree_create()` before editing. Reuse an existing attachment; this tool never creates a nested worktree. Task/card and delegated contexts use their owning launch or task lifecycle instead. Do not create an unregistered substitute or leave the attached scope to edit the target directly.
3. Edit and verify in the source checkout. If the target moves or conflicts, inspect both revisions, integrate target changes with authorized Git in the source checkout, resolve and stage only intended paths, then rerun the checks for the integrated candidate. Keep source and target worktree paths distinct.
4. Land with native `worktree_merge` for an authorized ordinary chat delivery, unless the user requested a retained branch or PR. It normally squash-merges locally and cleans up the source after success; use explicit options if retention is part of the task. It can auto-commit source changes before validation, so inspect all dirty files first. It refuses a dirty target by default; never acknowledge unrelated dirty work or request stashing as a way around a refusal.
5. Supply recognized `required_checks` when the integrated candidate needs to pass them. Protected targets can add their own checks. Integrated checks run against candidate plus target; landing refuses a moved source or target and a failed check leaves the target untouched. Reverify for the new revisions; never force through. Source auto-commits can remain after a refused landing. On interruption, inspect registration, refs, status, and merge-operation evidence before repeating a mutation; cancellation alone does not prove no effects occurred.
6. Report the candidate, target revision and checks actually run. Distinguish verified source, landed commit, and verification on target. If blocked, retain the worktree and say what remains. Local merge does not push or create a PR. Use `builtin:capability:refact-task-board` for planner-owned cards and `builtin:capability:refact-git` for read-only Git evidence.
- For an ordinary landing use `required_checks` against the combined candidate, not just the earlier source checkout. A landing with no observed integrated checks can be reported as “landed, not verified.” Resolve dirty-target or moved-head blockers explicitly; a successful source auto-commit is not permission to retry a potentially applied merge.
