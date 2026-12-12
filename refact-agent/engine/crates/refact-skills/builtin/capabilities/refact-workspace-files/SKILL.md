---
name: refact-workspace-files
description: Read and edit precise file ranges without disturbing unrelated or unsaved changes.
user-invocable: false
---

# Workspace reading and editing

## Establish the version you intend to change

Confirm the active checkout and exact path, especially with repeated filenames or multiple roots. Check existing diffs and read the surrounding function, callers and tests before choosing an edit. A gone worktree is a hard stop, not permission to write to the source checkout. Keep project files in the project and chat deliverables in `ARTIFACTS_DIR`.

Workspace tools such as `cat` may see editor content. Python `read` and `replace` operate on disk, not unsaved buffers. If versions differ, reconcile them with the user before writing; a later save could overwrite your change. Use `tools()` and `help()` for current signatures. Direct project writes require the equivalent file-tool auto-approval. Neither a symlink, an absolute path nor `add_workspace_folder` is a workaround for scope, privacy or approval restrictions.

For example, inspect the header of this repository's engine instructions:

```python
read("refact-agent/engine/AGENTS.md", 1, 3)
```

`read` is synchronous. Its range is one-based and inclusive. Default output adds line numbers for inspection; `numbered=False` returns exact text with line endings for matching. Do not paste numbered output into a replacement.

## Choose what must stay stable

| What you can identify reliably | Operation |
|---|---|
| Unique old text | `update_textdoc` with `path`, `old_str` and `replacement`; include enough adjacent context to identify one site. |
| A stable neighbor or two delimiters | `update_textdoc_anchored` with `mode="insert_before"` or `"insert_after"` and `anchor`, or `"replace_between"` with `anchor_before` and `anchor_after`. Supply `content`, including necessary newlines. |
| A freshly inspected line interval | `update_textdoc_by_lines` with `ranges="40:50"` and `content`. Ranges are inclusive; multiple ranges must not overlap. Recheck line numbers after any edit. |
| A deliberate pattern across several sites | Preview every match, then use `update_textdoc_regex` with `multiple` and `expected_matches` where available. Check all changed contexts, not just the first. |
| Several related hunks | `apply_patch` with distinct surrounding context per hunk. Do not assume a multi-file patch rolls back atomically. |
| A new file | Confirm the destination is absent and in scope before `create_textdoc`; it can replace an existing file. |

## Worked edit: two identical defaults

Suppose two sections contain `timeout = 30`, but only `[worker]` should change. After confirming disk is authoritative and the edit is authorized, match the section as well as the value:

```python
p = "config/defaults.toml"
old = "[worker]\ntimeout = 30\n"
new = "[worker]\ntimeout = 60\n"
print(replace(p, old, new, count=1))
print(grep(r"^timeout = ", p, context=1))
```

For Python `replace`, `count=1` is an assertion, not “change the first match.” Zero or two matches raise `ValueError` without writing. `count=0` means **all** matches and still needs one. A concurrent disk change can raise `RuntimeError`. Re-read the actual text, including whitespace and CRLF, and check for another writer. Do not switch to a broader match, a whole-file overwrite or an alternate write surface to force success.

## Verify and recover

Inspect returned diffs and errors, then re-read the modified region. Review staged and unstaged changes and new files; a short diff preview can omit hunks. Confirm the other section stayed at 30 and run the test exercising both defaults. If a grouped edit failed midway, inventory what landed first and repair only missing hunks against fresh text.

Before `mv`, `rm` or recursive operations inspect the exact source, destination and affected children. Obtain required permission and dry-run removal when supported. `undo_textdoc` only covers supported edits, not Python `replace`, shell writes or general recovery from moves or deletion. It may be unavailable after restart or further changes. Undo only a known operation you own without erasing later work.
