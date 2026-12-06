---
name: refact-browser-visual-qa
description: Use for live UI inspection, reproducible visual evidence, or checking an existing screenshot baseline.
user-invocable: false
---

# Browser and visual QA

- Use `chrome` for live interactions and page state; use `ui_probe` for layout evidence, `mark_elements` for annotated screenshots, and `contrast_audit` for rendered contrast. For image artifacts use `image_region` to crop and `visual_diff` to compare. `design_system` inspects source conventions; it does not test the rendered UI. `design_review` and `visual_qa` are optional configured workflows, not alternate browser transports.
- Start on an authorized local test page with a known viewport, theme and state. Inspect a fresh accessibility snapshot, use roles/names or fresh element refs, then capture evidence. Use a dedicated session or specifically identified tab if offered; don't replace the user's active page. After navigation or a reported session reset, take a new snapshot before reusing locators. Follow the returned recovery instructions; interrupted actions are not replayed.
- Compare the same viewport, theme, state and capture region against an existing baseline. Record screenshot/artifact references, per-step failures, and any skipped checks. Don't rewrite a baseline to make a test pass. Report whether the setup actually exercised the scenario.
- Browser actions can send data or change remote state. Stay within authorized fixtures/accounts and applicable approvals; don't accept dialogs, submit forms, upload, or download just to inspect. Redact sensitive evidence. Test only the controls and states in scope.

Inspect the current batch contract without opening a browser:

```python
help("chrome") if "chrome" in tools() else "Use the native browser tool description, if available."
```
