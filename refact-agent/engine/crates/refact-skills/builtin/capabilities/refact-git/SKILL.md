---
name: refact-git
description: Use for reading Git status, diffs and history, and checking the scope of a proposed delivery.
user-invocable: false
---

# Git inspection and delivery

- Use the Python `git` helper for read-only status, diffs, log, commit/file inspection and branches without spawning a command. Start with status in the active checkout. Compare unstaged, staged and revision diffs separately; inspect untracked files separately because they aren't in the diff. Use literal repo-relative paths for scoped history or diffs.
- Read `data`, `withheld_count`, `truncated` and per-file truncation; shallow history, excluded paths and missing patches limit conclusions. Don't equate a short result with a clean full tree. The helper doesn't fetch, mutate, or refresh the index.
- Before any authorized Git write, confirm target branch/worktree, intended files and unrelated edits. Run verification in the source checkout. Use the board workflow for card landings and native worktree lifecycle for ordinary chat checkouts. Commit, local landing and remote push are distinct; do not push or rewrite history without authority. File privacy rules and command approvals are separate.
- Discover supported read operations with `help("git")`; shell Git is subject to shell approval, and `git_risk`/`code_why` are review signals, not a source of repository state.

```python
if "git" in tools():
    r = await git("status")
    print(r["data"]["branch"] if r["ok"] else r["error"])
```
