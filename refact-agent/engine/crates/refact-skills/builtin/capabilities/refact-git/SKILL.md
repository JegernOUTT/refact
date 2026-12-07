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

## Establish an intent-specific comparison

- Read `git("status")` first: name the checkout and head, distinguish staged, unstaged, untracked, conflicted, and withheld results, and keep unrelated changes separate. Use `git("diff", staged=True)` for the index and `git("diff", rev=...)` for an intended revision comparison; inspect the actual base/meaning of that comparison rather than calling every diff “the PR”.
- Use `git("log", n=..., path=...)` for bounded file history and `git("show", rev, path)` for a precise committed preimage. Prefer literal checkout-relative paths and commit IDs when evidence must remain reproducible. Respect output/scope filtering; a limited result is not a clean tree or absent history.
- The Python Git helper is read-only. Use the registered lifecycle for Refact worktree landing and authorized shell Git only when changes, staging or conflict resolution are required. Before any mutation, inspect the target, specify the intended files, and avoid reset, deletion, force-push or publishing merely to get a clean state.
- Local branch and CI status are distinct. CI status/log inspection is read-only evidence of a particular run, ref and job, not authority to dispatch or publish. Report actual check runs, and never present a local commit or merge as a push or a green remote check.
- `git("diff")` compares index to working tree; `staged=True` compares HEAD to index. `rev="A..B"` compares the two trees; `rev="A...B"` compares their merge base to B. `git("show", rev)` shows the first-parent patch; supply a path to read the historical file and inspect `exists`, `binary`, and truncation. `withheld_count` covers file admission, not redaction of commit messages or ref names.
