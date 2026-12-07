---
name: refact-artifacts
description: Create, verify, and link downloadable or previewable chat artifacts without modifying the project.
user-invocable: false
---

# Chat artifacts

Use inline Markdown for a short answer, inline Mermaid or SVG for a small diagram, and an artifact for a file the user needs to open, keep, or download. Use `builtin:capability:refact-apps` instead for reusable interactive project panels with saved state or managed data. Source, tests, configuration, and repository docs remain in the project.

- Use the current chat’s `ARTIFACTS_DIR`, either an absolute path passed to a permitted file tool or a `Path(ARTIFACTS_DIR)` child in Python. Create missing parents in Python. Keep related files in one subfolder and use short descriptive filenames; never use an absolute path or `file://` link in the answer. A read-only or unavailable artifact surface is not permission to write via another surface; use inline output instead.
- Link all user-facing outputs as `[Title](refact://artifact/<chat-id>/<relative-path>)`. Put the link on its own line for a preview card or embed it in a sentence for a compact chip. Preserve links from subagents or tools as returned: the producing chat owns the file, and rewriting the chat ID does not copy it.
- Write self-contained HTML with inline CSS/JS and embedded images; the preview blocks network requests and does not load sibling assets. Keep temporary build pieces out of the deliverable. Verify the actual file exists, is nonempty, and parses or renders where practical; merely printing a path is not verification. Do not include secrets or unnecessary private data in a deliverable.
- Update a previously delivered file in place unless the user asks to keep both versions. Keep files the user has seen; clean up only your own intermediates. Chat artifacts do not belong to the Git worktree, and deleting the owning chat removes them.
- Where the optional engine chat functions are bound, `chats.artifacts` and `chats.read_artifact` can inspect permitted same-project files. `chats.import_artifact` is a copy into the current chat, with scoped policy; use the returned link only after the copy succeeds. Prefer preserving the original link when no copy is needed.

## Save and link a small report

```python
out = Path(ARTIFACTS_DIR) / "reports" / "summary.md"
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text("# Summary\n\nSee the chat for the verification evidence.\n", encoding="utf-8")
assert out.is_file() and out.stat().st_size > 0
print(f"refact://artifact/{CHAT_ID}/reports/summary.md")
```

Use the printed URL in a Markdown link. Prefer simple names for interoperability; preview limits and supported extensions differ from file-open capability. `PARENT_ARTIFACTS_DIR` may be available for immediate-parent reads, not writes. Restarting Python keeps artifacts; moving files or deleting the owning chat can break already shared links.
