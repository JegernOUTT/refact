---
name: refact-workspace-files
description: Use for scoped file reads, precise edits, and reviewing changes without disturbing unrelated work.
user-invocable: false
---

# Workspace reading and editing

- Confirm the active workspace/worktree, then use `cat`/`read` for narrow ranges. Use `create_textdoc` for new files, `update_textdoc` variants for precise changes, and `apply_patch` for grouped hunks. Read again after a stale match; do not replace a whole document just to avoid finding an anchor.
- Inspect returned diffs and check the intended change on disk. Use `rm`/`mv` only against an explicit target; dry-run removal when available. `undo_textdoc` is tool-specific, not a general rollback for shell, Python or user changes. Don't revert another worker's edits.
- Use `tools()`/`help()` for current editing signatures and approval requirements. `read`/`replace` access disk, not unsaved editor buffers. Direct project writes need the equivalent file-tool auto-approval and still obey privacy/worktree scope; use approved file editors rather than trying another write surface. Even `add_workspace_folder` changes scope and is not a workaround for denied access.

Read just the header of this repository's engine instructions:

```python
read("refact-agent/engine/AGENTS.md", 1, 3)
```

## Edit from the current preimage

- Identify the active checkout and whether an unsaved editor buffer is involved. Resolve the exact path through the permitted workspace surface; an absolute path, symlink, or tool's availability does not grant authority outside the checkout. Distinguish worktree source from chat artifacts.
- Choose an exact preimage edit for a small change, an anchored or line-based operation for an explicitly bounded range, and a patch for related hunks. A literal match must be unambiguous unless an all-occurrences edit is deliberate. Re-read when the preimage is stale; do not broaden the match or overwrite an unsaved change to make a tool succeed.
- Multi-file patches should not be assumed to roll back atomically. On any partial failure, inspect the checkout before retrying, preserve successfully applied and unrelated changes, and repair only the failed part. Review both staged and unstaged Git state plus new files where relevant.
- Before moving, replacing, deleting, or recursively touching paths, inspect the source and destination and obtain any required permission. Use a dry run when supported. Undo only an identified operation you own; do not use it to erase later user edits. A successful tool response is not a substitute for the resulting diff and behavioral tests.
- `create_textdoc` can replace an existing file; check existence before choosing it. For a repeated regex update, use `expected_matches` when available. A gone worktree is a hard stop, not a reason to write to the source checkout. Undo may be unavailable after restart or after another change; do not rely on it for recovery from a move or deletion.
