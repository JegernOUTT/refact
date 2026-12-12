---
name: refact-git
description: Read Git status, staged and unstaged diffs, revision ranges and file history.
user-invocable: false
---

# Git inspection and delivery

Start by identifying **which two states** you want to compare. HEAD names a commit; the index holds staged content; the working tree holds files on disk. A path can have three different versions. Untracked files are separate, and unsaved editor changes need not appear in Git.

The Python `git` helper reads the repository containing `PROJECT_ROOT`, limited to the chat's workspace folders. It does not invoke shell Git, fetch, mutate, or refresh the index. Check `tools()` and `help("git")` for availability and current limits.

```python
if "git" in tools():
    r = await git("status")
    if r["ok"]:
        s = r["data"]
        print(s["root"], s["branch"], s["head_oid"], s["repo_state"])
        for f in s["changes"][:20]:
            print(f["path"], "staged", f["staged"], "unstaged", f["unstaged"])
        print("untracked", s["untracked"][:10], "conflicts", s["conflicted"][:10])
        print("withheld", s["withheld_count"], "truncated", s["truncated"] or r["truncated"])
    else:
        print(r["error"])
```

Inspect `head_detached` and `unborn` before assuming a branch or parent commit exists. Resolve unexpected roots, conflicts or in-progress operations before changing anything. The sample limits displayed rows; inspect the rest before claiming a full inventory.

## Choose the comparison

| Question | Python call | From → to |
|---|---|---|
| What is not staged? | `await git("diff")` | index → working tree |
| What would the index commit? | `await git("diff", staged=True)` | HEAD → index |
| What is the net tracked change? | `await git("diff", rev="HEAD")` | HEAD → working tree |
| How do these tips differ? | `await git("diff", rev="A..B")` | tree A → tree B |
| What did B change since divergence? | `await git("diff", rev="A...B")` | merge base of A and B → B |

**Why check both layers?** If a timeout was staged from 30 to 60 and then edited back to 30, the net HEAD comparison can be empty while the index still proposes 60. Inspect both patches before staging; adding the entire path could discard the intended split. Read untracked files separately. Helper diffs also omit submodules.

For a branch review, resolve local refs with `await git("branches")` and record commit IDs. A three-dot diff excludes uncommitted work and changes unique to A. Remote-tracking refs and ahead/behind are local observations, not a live remote check. Do not use `git_risk` or `code_why` as repository state.

## Trace a change through history

- `await git("log", n=10, path="src/options.rs")` bounds file history. In **log**, `rev="A..B"` selects commits reachable from B but not A, not a tree diff. Check `shallow`, `scan_truncated` and each commit's `files_truncated`; follow `old_path` across renames when available.
- `await git("show", rev)` shows a commit's first-parent patch. `await git("show", rev, path)` reads a committed file; inspect `exists`, `binary`, `link` and `truncated` before relying on `text`. Use literal repo-relative paths, not globs or `rev:path`. A missing revision can reflect shallow or absent local history.
- Check `data.files`, `patch_truncated`, `truncated` and `withheld_count`. Narrow a large diff with `path=`. A missing patch can be binary, oversized or a symlink. Withheld paths are not clean paths; commit messages, authors and ref names are not redacted by this count. Respect privacy refusals.

## Verify delivery

Before an authorized write, recheck the target checkout and branch, preserve unrelated hunks and verify the exact candidate in the source checkout. Use authorized shell Git for necessary staging or conflict resolution, the board workflow for card landings, and registered worktree tools for ordinary chat landings. Do not reset, delete, rewrite history or publish just to clean up. Report a local commit, a local merge, a push and CI as separate facts. Tie remote check evidence to the actual run, ref and job; inspection does not authorize dispatch.
