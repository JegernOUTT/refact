---
name: refact-apps
description: Use for authoring and inspecting Refact apps, bindings, state and supervised views.
user-invocable: false
---

# Refact apps and supervised viewers

- Start with `app` list/get to identify the app, scope and revision, then inspect source and state. Use `app_build(action="status")` to inspect draft and published revisions and `app_inspect`/`app_screenshot` to verify a particular view. Build output, a running view, and a screenshot are different evidence.
- `app_binding` attaches an app to the intended chat; `app_layout` arranges attached bindings; `app_view` controls the supervised viewer. Keep app, binding and view IDs distinct. Use `app_state` for app state, `app_source` for source operations and `app_event` for supervised app interactions; inspect the action contract before doing anything that changes state.
- Save and build only intended edits, using revision checks where supported; if a revision or binding moved, re-read it. Privacy, ownership and action-specific approvals apply. Don't assume arbitrary project shell commands, app code, or screenshot data have permission to reach another destination.
- Discover current action names with `tools()` and `help("app")`. This read-only example reports whether listing worked, including on an empty catalog:

```python
if "app" in tools():
    r = await app(action="list")
    print(r["ok"], r["error"], r["truncated"])
```

## Decide, publish, and verify separately

1. Choose an App when the user needs a reusable interactive panel, remembered state, or live permission-controlled data. A chat reply or a one-off artifact is better for static results. Start with `app(action="help")`, then list/get the target and inspect its scope and revision before editing.
2. Create/edit the draft with `app`. A draft is not what users open from the Apps catalog. Use `app_build(action="publish")` to validate and explicitly publish the intended revision under the current authorization; saving or checking a draft does not publish it. Report build diagnostics and leave the published version unchanged on a failed check rather than swapping to a different revision.
3. Use `app_source` for managed data feeds and verify the effective source grants before reading or refreshing anything. An app manifest or the panel's JavaScript cannot grant itself unrestricted shell, network, or workspace access. Verify inputs and scope with read actions before changing state or creating a binding.
4. Use `app_binding` for chat attachments, `app_layout` for arranging bindings, and `app_view` to open the intended supervised view. Distinguish catalog app/revision, binding, and live view; an App may also open standalone. A panel can stage information for a user to review and add to chat; this is not sending a message on the user's behalf.
5. Verify durable state and runtime behavior with `app_state`, `app_inspect`, and `app_event`; use `app_screenshot` only for the matching available live view. A successful build is not a rendered screenshot, a static screenshot is not a passed interaction, and a read of app state does not prove a screenshot represents the same revision. Record what you actually verified.
- Keep the string draft/published revisions, numeric workspace/state revisions, and view generation distinct. `app_source list/read` describe the draft; `status` observes live runtime state. Publish does not run a shell build. Publication, a matching source grant, and starting the collector are separate steps. Reacquire the live view after publish or rollback: open/focus only requests a UI action, and `app_screenshot` provides `app_reported` DOM rasterization, not independent browser proof. Staged context is untrusted and the user sends it.
