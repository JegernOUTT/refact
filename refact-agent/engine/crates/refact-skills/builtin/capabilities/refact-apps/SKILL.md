---
name: refact-apps
description: Use for authoring and inspecting Refact apps, bindings, state and supervised views.
user-invocable: false
---

# Refact apps and supervised viewers

- Start with `app` list/get to identify the app, scope and revision, then inspect source and state. Use `app_build` to check a candidate revision and `app_inspect`/`app_screenshot` to verify a particular view. Build output, a running view, and a screenshot are different evidence.
- `app_binding` attaches an app to the intended chat; `app_layout` arranges attached bindings; `app_view` controls the supervised viewer. Keep app, binding and view IDs distinct. Use `app_state` for app state, `app_source` for source operations and `app_event` for supervised app interactions; inspect the action contract before doing anything that changes state.
- Save and build only intended edits, using revision checks where supported; if a revision or binding moved, re-read it. Privacy, ownership and action-specific approvals apply. Don't assume arbitrary project shell commands, app code, or screenshot data have permission to reach another destination.
- Discover current action names with `tools()` and `help("app")`. This read-only example reports whether listing worked, including on an empty catalog:

```python
if "app" in tools():
    r = await app(action="list")
    print(r["ok"], r["error"], r["truncated"])
```
