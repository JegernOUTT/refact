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
