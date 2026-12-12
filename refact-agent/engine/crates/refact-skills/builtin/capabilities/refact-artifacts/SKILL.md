---
name: refact-artifacts
description: Create, verify and link downloadable files or self-contained previews in chat.
user-invocable: false
---

# Chat artifacts

Choose the delivery surface by what the user will do next:

- **Read it here** → inline Markdown, Mermaid or a small SVG. Avoid a download for a short answer.
- **Open, keep or reuse a file** → a chat artifact. Pick Markdown for a report, CSV/TSV for sortable data, JSON for interchange, PNG/SVG for a figure or self-contained HTML for a richer one-off view.
- **Keep using a panel with saved state or managed data** → `builtin:capability:refact-apps`. Source, tests, configuration and repository docs belong in the project, not an artifact copy.

## Write once, inspect the actual output

Use the current chat's `ARTIFACTS_DIR` via a permitted file tool with the absolute path, or `Path(ARTIFACTS_DIR)` in Python. Keep filenames short and stable, e.g. `reports/checks.json`. Use a subfolder only when several outputs belong together. Exclude secrets, unnecessary private data and intermediate files. If writes are unavailable or denied, give an inline result and explain the limit; don't switch surfaces to bypass it.

For a machine-readable check summary, start from verified observations. Here the rows are **sample data** illustrating how to preserve a check that wasn't run. Inspect any existing destination before replacing it.

```python
import json
from pathlib import Path
rows = [{"check":"layout", "status":"passed"},
        {"check":"contrast", "status":"not_run", "reason":"no live page"}]
out = Path(ARTIFACTS_DIR) / "reports" / "checks.json"
out.parent.mkdir(parents=True, exist_ok=True)
assert not out.exists(), "Inspect existing output first"
out.write_text(json.dumps(rows), encoding="utf-8")
saved = json.loads(out.read_text(encoding="utf-8"))
assert saved == rows and len(saved) == 2
print(f"[Check results](refact://artifact/{CHAT_ID}/reports/checks.json)")
```

Use the resulting Markdown in the reply. A path, successful write or plausible thumbnail alone doesn't prove correctness. For tables verify headers, row counts, units, quoting and totals. For images check dimensions and inspect the rendered labels and crop when possible. For HTML check the main interaction and narrow layout if a renderer is available. Say which checks actually ran.

## Design for the preview

HTML runs in a sandboxed frame. Inline CSS and scripts; use inline SVG or embedded data images and system fonts. Network fetches, forms, CDN imports and sibling assets won't supply missing content. A chart depending on `./checks.json` can be blank even if both files exist. Embed the minimal data in the HTML itself, safely escape untrusted values and use `textContent` rather than injecting markup. Provide a useful initial view before interaction.

A missing preview and a missing file are different problems. Check the owner, exact relative path, extension and byte size first. Current card preview budgets are 1 MiB for HTML, 2 MiB for text including SVG, and 10 MiB for supported raster images. Table cards show only a sample. Larger or unsupported files can still be useful downloads; don't silently drop rows to fit the card. Offer a small summary alongside the full export if useful.

## Link and maintain the deliverable

- Link **every** user-facing file as `[Title](refact://artifact/<chat-id>/<relative-path>)`. A standalone link shows a preview card; a link inside a sentence is a compact chip. Never use host paths or `file://` in the answer.
- Preserve links returned by tools and subagents. Changing the chat ID does not copy bytes. Where `engine` is bound, `await engine("chats.artifacts", chat_id=owner)` lists permitted same-project files. `await engine("chats.read_artifact", link=url)` reads up to 1 MiB and reports a digest. `PARENT_ARTIFACTS_DIR`, if provided, is for immediate-parent reads only.
- Only if a separate copy is needed, use `await engine("chats.import_artifact", link=url, to="reports/checks.json")` under the applicable policy. Inspect success, digest and returned link before sharing the copy.
- Update a delivered file in place unless versions were requested. Keep files the user has seen; clean up only your intermediates. Restarting Python keeps files, but moving them breaks links and deleting the owning chat removes its artifacts.
