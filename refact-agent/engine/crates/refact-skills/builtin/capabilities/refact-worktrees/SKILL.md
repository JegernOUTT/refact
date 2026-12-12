---
name: refact-worktrees
description: Isolate edits, resolve a moved target and land a verified change locally.
user-invocable: false
---

# Registered worktree lifecycle

Track three identities: the **registration** (who owns which checkout), the **candidate** (source HEAD plus any local changes), and the **target** (branch and exact tip). A passing test on the candidate alone says nothing about changes that arrived on the target later.

## Locate before editing

- For read-only investigation, inspect the current checkout; don't create one. For ordinary chat edits requiring isolation, reuse the active registered attachment or call native `worktree_create` with `{}` before editing. It attaches the chat and subsequent tools; it doesn't nest another checkout. If unavailable, ask to enable it rather than running `git worktree add` or editing the target.
- Delegated work uses its launch binding. Task agents stay in the planner's checkout assignment and follow `builtin:capability:refact-task-board`. An entry in the project inventory isn't permission to take over its branch.
- When bound, inspect `await work_inspect(selector={"kind":"project_worktrees"})`, then `await work_inspect(selector={"kind":"worktree","worktree_id":wid})` with the selected ID. Compare registration, base branch, root and current Git state. Resolve conflicting identities before writing.

```python
s = await git("status")
if s["ok"]:
    d = s["data"]
    print(d["root"], d["branch"], d["head_oid"], d["conflicted"])
    print(d["changes"], d["untracked"], d["truncated"], d["withheld_count"])
else:
    print(s["error"])
```

Use `builtin:capability:refact-git` for read-only inspection. Review staged and unstaged diffs separately and open untracked files; missing or truncated evidence isn't a clean bill of health. Record pre-existing work. Verify the source, then recheck status for generated files and concurrent edits. Inspect the actual **target checkout** separately: status in the attached source doesn't describe it.

## Land the reviewed candidate

For an authorized local delivery, use native `worktree_merge`, not a manual merge in the target. Stop at handoff instead if the user wants a retained branch or PR. Defaults: active registration, its base branch, squash, auto-commit dirty source changes, delete source worktree and branch on success **or no-op cleanup**. Inspect everything first. `include_uncommitted` isn't a file selector; don't bundle unrelated work. Set `delete_after_merge=false` if authorized landing must retain the source. For multiple roots confirm `source_workspace_root` and `worktree_id` explicitly.

Example native arguments for a Rust project whose approved gate runs at the repository root:

```json
{"strategy":"squash","required_checks":["cargo test --lib"]}
```

Use actual recognized verification commands, not a shell script. The target's `.refact/landing.yaml` can require checks first. Checks run on the combined candidate plus target before application, without holding the merge lock throughout. Guarded application compares both tips again. A failed gate leaves the target untouched but can leave an auto-commit in the source.

## Interpret the receipt before another mutation

- **Moved tip or conflict:** if source S passed against T but the target advanced to U, inspect S and U. Use authorized shell Git **in the source** to merge the target branch, resolve conflicts, stage only intended paths and finish the merge. Review the integrated diff, rerun affected checks and request fresh integrated checks for the new pair. Never force the old result through.
- **Dirty target:** preserve its staged, unstaged and untracked work. `acknowledge_dirty_baseline` permits a stash/restore; don't use it to bypass refusal or move unrelated work. Retain the source and report the blocker.
- **Interrupted or cleanup failed:** inspect registration, merge-operation evidence, refs and both statuses. A squash creates a different commit ID. Check target contents before concluding the patch is absent. Cancellation or a surviving source branch doesn't prove nothing landed.

Report source revision and checks, actual target commit, integrated gate results and any separate post-landing verification. With no observed integrated checks, say “landed, not verified.” A local merge doesn't push or open a PR.
