# Apps and agent supervision

## Try the workflow

1. Open **Apps → New app**, choose **Test Explorer**, name it and create the draft. This does not publish anything. Open **Studio** on the tile to return to a draft.
2. In **Preview**, try a narrow width and the opposite theme. **Checks** validates the draft. A smoke run exercises a disposable scripts-only preview, without credentials, network access, production data or live host actions. **Publish** requires a current validation, change review and explicit confirmation. Read the permission changes before accepting them.
3. Open the published App and expand **Import results**. Paste a JSON array such as the illustrative data below. Save a baseline, change the first status to `failed`, import again and choose **Compare with latest → Select regressions**. Baselines hold bounded summaries, not a permanent archive of every run.

```json
[
  {"id":"cart::pay","name":"pay","suite":"cart","status":"passed","duration_ms":80},
  {"id":"cart::tax","name":"tax","suite":"cart","status":"failed","message":"Unexpected rounding"}
]
```

4. For collaboration, attach the App to a chat before recording results there. A standalone App and each chat binding have **separate** datasets and view state. Reopen the same binding to see that binding’s records. Use **Stage review** on selected tests to prepare a request; inspect it and send it yourself. Agent suggestions are optional: apply or ignore them without changing the App’s code.
5. Open **Agents → Attention** to see what needs your input. The queue ranks unresolved decisions and shows what they block. A link goes to the original pending question or approval, not a free-text substitute. If the route is absent, expired or settled, check the owning chat. The native prompt is where decisions are submitted.
6. In **Project work**, search and filter the loaded page. **Files** distinguishes intent from observed reads and writes; overlapping paths are not proof of a Git conflict. **Relations** shows parentage and can load current waits. **Timeline** and **Investigate** expose recorded events, causal links and the evidence ladder. Load board or merge evidence explicitly. Missing evidence is not success, and a completed run does not prove the target branch passed.

**Agents** shows outcomes, blockers, reported progress, and observed facts. Use **Timeline** to jump back to an agent. Its **Messages** section shows assignments, questions, answers and results in the loaded chat, matched to the current agent roster. It does not fetch other conversations. A queued message is not a delivery confirmation. **Mark read** advances a local cursor for this chat, not a synchronized account inbox. The digest uses known timestamps, so late events with older timestamps may be absent. Unresolved decisions remain important even after marking read. **Display → Focus** folds quiet completed tool groups; **Detailed** opens them. Neither mode deletes history or changes execution.

In a supported browser, open **Attention** and choose **Turn on desktop alerts**. This is opt-in for the open Attention view on that device. While the tab is in the background, alerts show counts for new decisions, not message text or agent names. Clicking returns to Attention; it does not answer anything. Other connected clients can follow the same live queue, but closing the view stops local alerts. A stale snapshot is not a live queue.

## Reuse an App

Open **Apps → Browse packages** to search this project and the built-ins. **Review and clone** shows the declared permissions, sources, actions, tools, datasets and proposed recipes. Confirm the review to create a separate, unpublished draft. The source keeps its identity and data. Because export reads the draft, cloning is available only if the draft revision matches the publication. The copy gets a fresh ID and no grants, bindings or saved data. To transfer a package between projects, use **Studio → Package** and inspect all files before import.

## Use Apps from an agent

The `app` tool has actions, not a new tool family for every App. `templates` lists the three built-ins: `test-explorer`, `work-monitor` and `notebook`. `create` returns a draft. `scaffold` populates it; `batch` applies a revision-checked array of writes/deletes. `validate`, `preview`, `diff`, `export_package` and `import_package` operate on drafts. The package is a local JSON resource bundle, **not** a registry installation. Import replaces the target draft while retaining its identity. No local state, dataset or grant is packaged. Inspect resources for secrets and untrusted code before sharing, even if the credential checks pass.

After separate publication and binding, use `app(action="tool_search", query="test")` to discover tools in the current chat. Discovery returns untrusted metadata, not permission to act. For a returned entry `hit`, a call without an open viewer looks like this:

```python
result = await app(action="capability", app_id=hit["app_id"],
                   binding_id=hit["binding_id"], expected_revision=hit["expected_revision"],
                   op="call", params={"tool":"list_tests","arguments":{"status":"failed"}})
```

`op="describe"` returns tool input schemas and dataset definitions. `query` supports typed filters, sort, field projection, aggregation and cursor paging. `upsert` and `delete` require the **numeric dataset revision** inside `params`; the outer **string published revision** is still required. Re-read after a conflict. A tool may transform input records using declared mappings. Queries omit nonconforming records and count them; changing a schema is not a migration. `present` takes `app_id`, `binding_id` and `data` (selection, filters, view or annotation). It does not prove a human saw anything.

## Live resources and runners

`window.refactApp` SDK 1.1 is supplied locally. Await `ready()`. Use `data.query`, `data.upsert`, `data.delete`, `tools.list`, `tools.call`, `onPresent` and `agent.request`. `ui` includes tables with sorting and paging, tabs, filters, status, buttons, bar and line charts, heatmaps, timelines, literal diffs, forms and inspectors. Render untrusted values as text. Keep approvals, run receipts and permission decisions outside the frame.

**Work Monitor** requires a chat binding. Its `work` source declares internal topic `refact.agents` with the matching permission. Check the exact published source and grant it through the existing `app_source` control flow only if intended. Then use **Review chat access → Allow agents** in the native view. Both levels are required. A source grant can survive republishing with an unchanged source configuration. View approval does not survive viewer replacement or a source revoke/regrant. Pause is not revocation. Revoke access in the view to end further reads; copies already made cannot be recalled. Do not grant an App access to sensitive free text unless you trust it.

Supported native resources: `status`, `goal`, `tasks`, `questions`, `verification`, `agents`, `worktree`, `usage`. Each requires its own `refact.<resource>` declaration and permission. `query` returns a bounded snapshot. `subscribe` uses host-managed polling while visible, not arbitrary event-bus access. Handle `data`, `error` and `end`, clean up subscriptions and clear stale data on loss of access. Use `data:access` to restart after an explicit grant. A public link or preview never receives the live host credentials.

**Request test run** proposes the fixed project automation `tests.run`. Configure and approve it separately using the trusted scheduler workflow. The App cannot supply a command or substitute parameters. Review the definition and deliveries in the native dialog and choose **Run once**. The receipt identifies the matching run and outcome, not the number of tests that passed. Acceptance of an agent turn is not completion. A model-only call returns a proposal, not a scheduled run.

To offer incoming results, configure the authorized automation to deliver to `tests.results` and separately authorize Test Explorer’s `results` internal source. The App recognizes project automation events from `tests.run` with an array of rows, or a command result whose `stdout` is such a JSON array. Keep output within the runner’s limit; incomplete or invalid JSON is not a report. Choose **Record results** to apply a report. A known nonzero exit is shown with its run ID, not the raw error stream. Failed commands do not deliver reports. Check Automations before another attempt: the scheduler can hold a run for review. Reports are not verified test receipts.

## Test a draft

For a Session Notebook draft, put this in **Checks → Interaction script**:

```text
fill #note "Review this draft"
click #save
expect text "Saved" within 2000ms
expect count #note 1
```

The sandbox stops at the first failing step. Limits: 40 steps, 5 seconds per step, 30 seconds of waits in total. Review console errors, accessibility and layout findings. These diagnostics run inside the App and can be affected by its scripts; use an independent browser test against the published revision for evidence.

## Browser verification

Use an isolated, locally built engine with its embedded GUI. From `refact-agent/gui`, set `REFACT_TEST_BINARY` to the absolute executable path, `REFACT_TEST_BINARY_SHA256` to its digest, and `REFACT_TEST_GUI_SHA256` to the digest of the matching `dist/chat/index.umd.cjs`. Run `./node_modules/.bin/playwright test -c playwright.planner.config.ts apps-live --workers=1`. The harness creates a disposable workspace per scenario, checks listener ownership and served bundle identity, and uses deterministic loopback model responses for agent turns. It does not connect to a running personal workspace.

## Boundaries

This is a project-local package browser with portable packages, not a hosted marketplace or remote push service. App backends are declarative, not arbitrary Python, HTTP, shell or MCP execution. Use existing supervised sources and approved project automations for external work. Chat staging never creates an agent or task automatically. Resource access does not expose an unrestricted Git, terminal, file, or cross-chat API.
