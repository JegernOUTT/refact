# SK-41 — real daemon, packaged GUI and live-model smoke

**Status: NOT RUN.** SK-42 supplies the fixture and procedure only. No provider, browser, cutover or feature result is implied. Run the final **integrated candidate**, not the SK-42 branch or the older baseline used to trace launch. The [mode retirement plan](mode-retirement.md) describes compatibility obligations, not a result for that candidate.

## 1. Pin the candidate and obtain authorization

- Planner supplies the exact combined Git commit and approved dependency cards. Record full HEAD/tree SHA, integration base, clean `git status --porcelain`, platform, Rust/Node/npm/Playwright/Chromium versions, IDE and extension build IDs where applicable, and UTC start time. Compare candidate to the integration base; enumerate delta controls and public binding names before testing. Expand the tables below for any added, removed or renamed control/binding. Do not close SK-41 against a mixed checkout, dirty tracked inputs, an old dist, a mock worker, or a functionality-only API build.
- Release build **`refact`**, not an accidental `refact-lsp`, PATH installation, Vite app or candidate installer. Use the [GUI artifact contract](../../refact-agent/engine/build_support/GUI_ARTIFACT.md): an authorized producer on this exact input set with preinstalled lockfile deps runs the normal GUI-enabled build (local tsc, both Vite builds) and supplies `dist/chat` and `dist/gui-artifact.json` through the trusted producer channel. Independently verify the full manifest SHA-256; record `inputs_sha256`, GUI package version, commit label and pinned toolchain. Import only matching producer files, with matching producer environment and current full source inventory. An authorized controller owner provisions the fixed `/etc/refact/worktree-cache/gui-controller.json` pin per that contract. Do not configure the controller from this checklist, trust a self-manifest, copy a packaged dist into engine assets manually or bypass a pin failure.
- On the authorized non-root Linux consumer with cached dependencies and approved offline build policy, use the project offline runner. `REFACT_SKIP_GUI_BUILD` must be **unset**. Release embeds assets; a debug RustEmbed binary may read assets at runtime and is not the packaged gate.

```bash
# Bash, from the candidate repository. Run only during SK-41.
repo=$(git rev-parse --show-toplevel)
git -C "$repo" rev-parse HEAD HEAD^{tree}
git -C "$repo" status --porcelain
cd "$repo"
env -u REFACT_SKIP_GUI_BUILD REFACT_USE_PREBUILT_GUI=1 \
  python3 tools/dev/offline_exec.py -- cargo build --locked --offline --release \
  --manifest-path refact-agent/engine/Cargo.toml --bin refact
# Resolve from the actual Cargo target directory if overridden:
bin="$repo/refact-agent/engine/target/release/refact"
gui="$repo/refact-agent/gui"
fx="$repo/refact-agent/engine/tests/fixtures/skills_live_smoke"
sha256sum "$bin" "$gui/dist/gui-artifact.json"
```

- Authorization is separate for build, local UI/fixture actions and **live provider use**. Before live, record the approved provider instance (use a local alias, no account identifiers), actual API/transport and requested/resolved model IDs, model capability (native tools, Code Mode, branch/compression or reasoning options as applicable), spend/token/request cap and allowed destinations. Keep all other egress denied by the operator's runtime boundary (including optional public catalog, Marketplace, web, browser and update endpoints). A loopback bind, clean env and `REFACT_DISABLE_SCHEDULER` are not an egress firewall. Do not copy your normal profile or worker state. Only the authorized operator provisions the one account in the isolated provider config for live phases; do not paste its credentials into this document, terminal history, fixtures or chats. A missing controller, account allowance, host, model capability or egress boundary means **BLOCKED**, not a reason to use defaults or lower policy.

## 2. Start and attach to the real daemon

Run the offline UI phase with provider egress denied and no account first. Start from a private terminal; disable tracing/history and raw capture. The fixture contains synthetic sentences and a pure function only. Separate disposable copies (fresh git/project identities) should be used for no-account, live, restart/legacy, scope and destructive-control cases. Do **not** open the source repository as a project. Copy hidden dirs as shown.

```bash
set +x
set -euo pipefail
umask 077
run=$(mktemp -d /tmp/refact-skills-live.XXXXXXXX)
mkdir -p "$run"/{home,config,data,cache,state,tmp,daemon,private,evidence,workspace}
cp -R "$fx/project/." "$run/workspace/"
cp "$fx/mcp_stdio.py" "$run/private/"
# Seed a supported local configured Marketplace source, without a remote refresh.
mkdir -p "$run/home/.config/refact"
cat > "$run/home/.config/refact/extensions_marketplace_sources.json" <<JSON
{"sources":[{"id":"pebble-smoke","label":"Pebble Smoke","enabled":true,
"builtin":false,"removable":true,"source_kind":"user_github",
"repo_url":"$run/workspace/packs","supported_kinds":["skill"],"parser_mode":"manifest"}]}
JSON
nonce=$(python3 -c 'import uuid; print(uuid.uuid4())')
export run nonce
# An explicit allowlist of env names, not an inherited provider/worker/plugin setup.
# PATH should contain only your approved local toolchain/runtime.
iso() {
  env -i PATH="$PATH" LANG=C.UTF-8 HOME="$run/home" \
    XDG_CONFIG_HOME="$run/config" XDG_DATA_HOME="$run/data" \
    XDG_CACHE_HOME="$run/cache" XDG_STATE_HOME="$run/state" TMPDIR="$run/tmp" \
    REFACT_DAEMON_DIR="$run/daemon" REFACT_DAEMON_LAUNCH_NONCE="$nonce" \
    REFACT_DAEMON_NO_UPGRADE=1 REFACT_DISABLE_SCHEDULER=1 NO_COLOR=1 \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null "$@"
}
iso git -C "$run/workspace" init -q
iso git -C "$run/workspace" add -f -- .
iso git -C "$run/workspace" -c user.name='Smoke Fixture' -c user.email='smoke@example.invalid' \
  -c commit.gpgsign=false commit -qm 'Seed Pebble Ledger'
cat > "$run/daemon/daemon.yaml" <<'YAML'
port: 0
bind: 127.0.0.1
idle_timeout_secs: 1800
auth:
  enabled: true
YAML
(cd "$run/home"; exec env -i PATH="$PATH" LANG=C.UTF-8 HOME="$run/home" \
  XDG_CONFIG_HOME="$run/config" XDG_DATA_HOME="$run/data" XDG_CACHE_HOME="$run/cache" \
  XDG_STATE_HOME="$run/state" TMPDIR="$run/tmp" NO_COLOR=1 \
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
  REFACT_DAEMON_DIR="$run/daemon" REFACT_DAEMON_LAUNCH_NONCE="$nonce" \
  REFACT_DAEMON_NO_UPGRADE=1 REFACT_DISABLE_SCHEDULER=1 \
  "$bin" daemon --foreground --port 0) </dev/null >"$run/private/daemon.log" 2>&1 &
daemon_pid=$!
export daemon_pid bin
# Wait for this PID/nonce/hash, never fall back to an existing daemon.
python3 - <<'PY'
import hashlib, json, os, pathlib, time
root = pathlib.Path(os.environ['run'])
exe = pathlib.Path(os.environ['bin'])
pid = int(os.environ['daemon_pid'])
def sha256(path):
    h = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            h.update(chunk)
    return h.hexdigest()
for _ in range(120):
    try:
        info = json.loads((root / 'daemon/daemon.json').read_text())
    except (FileNotFoundError, ValueError):
        time.sleep(0.25)
        continue
    if not (info['pid'] == pid and info['launch_nonce'] == os.environ['nonce']
            and info['bind'] == '127.0.0.1' and info['port'] > 0 and info.get('auth_token')):
        raise SystemExit('Unexpected daemon identity or binding; stop here')
    # Discovery can omit executable_sha256 while background hashing is still running.
    expected = sha256(exe)
    if sha256(pathlib.Path(f'/proc/{pid}/exe')) != expected or info.get('executable_sha256') not in (None, expected):
        raise SystemExit('Unexpected daemon executable; stop here')
    break
else:
    raise SystemExit('Owned daemon did not appear; stop here')
PY
(cd "$run/workspace" && iso "$bin" --background --json) >"$run/private/ui.json"
```

Source anchors: [owned daemon E2E](../../refact-agent/engine/crates/refact-app/tests/it/e2e_helpers/mod.rs) and [lifecycle/embedded skills](../../refact-agent/engine/crates/refact-app/tests/it/daemon_e2e.rs), [path resolution](../../refact-agent/engine/src/host/paths.rs), [`--background` CLI](../../refact-agent/engine/crates/refact-app/src/daemon/cli.rs), [daemon routes](../../refact-agent/engine/crates/refact-app/src/daemon/server.rs), [served assets/bootstrap](../../refact-agent/engine/crates/refact-app/src/daemon/web.rs). `--background` uses `/daemon/v1/projects/open`; project GUI is `/p/<id>/`, assets are `/dist/chat/*`, worker API and event bus are under `/p/<id>/v1/`. The auth-bearing launch URL is private; the daemon exchanges its query token for a project cookie and redirects to the clean URL. Confirm the exact project and worker PID are ready with `iso "$bin" ps` and the project event bus `worker.health` and `engine.identity` snapshots (same non-empty instance ID, worker kind, expected project ID). On Linux compare the ready worker `/proc/<worker-pid>/exe` SHA-256 to the same candidate `refact`; [supervisor](../../refact-agent/engine/crates/refact-app/src/daemon/supervisor.rs) starts that executable as `worker` without `REFACT_DAEMON_WORKER_CMD`. Do not retain raw bus dumps or discovery JSON. Inspect the private directory tree to confirm config, cache, temp, integrations and history really stay under the run root (daemon paths also use `HOME/.config/refact` and `HOME/.cache/refact`). No competing daemon PIDs, remote URLs or production workspaces should appear.

Use the lockfile's installed `@playwright/test` and its already provisioned Chromium. `playwright.config.ts` starts Vite on port 4173 and checks `route-showcase.html`; its showcase/MSW tests and provider mocks do **not** count. Launch the supplied attachment from the same private shell with only the display/Wayland variables and vetted `PLAYWRIGHT_BROWSERS_PATH` your graphical operator needs; point Node temp/cache/home at the run locations. No existing Chrome profile, request interception, service worker, retries that hide a failure, tracing, video or HAR. In a separately authorized host-owned browser with Playwright CDP, use a fresh disposable profile and local-only CDP with a known process/endpoint (not the normal browser); this does not confer trusted MCP slash origin. Use the supplied path as the browser identity witness even when adding an IDE case.

```bash
# Substitute the approved browser store; do not download/install within this run.
# X11 example; pass the approved disposable display attachment, not your personal session.
iso env DISPLAY="$DISPLAY" XAUTHORITY="$run/private/Xauthority" \
  PLAYWRIGHT_BROWSERS_PATH=/approved/browser-store \
  node "$fx/attach.cjs" "$gui" "$run"
```

The script compares browser-loaded decoded JS/CSS bodies to `manifest.artifacts` (including lazy assets on close); HTML itself is rewritten by `web.rs`, so compare its bootstrap path/redirect and manifest-backed chunks, not the raw index hash. Verify a real project GET and at least one mutation followed by a durable reload through the `/p/<id>/v1/` origin. Use sanitized endpoint path/status, not raw headers or wire dumps. The bundled Code Mode guide should be `builtin_refact` / `builtin` / read-only; no shipped skill directory should be copied to the checkout. No runtime/account action is necessary to prove that.

## 3. Control matrix

For every row record `PASS`, `FAIL`, `BLOCKED`, or `NOT RUN`, client/cohort, provider/model (or `none`), steps, observed state/outcome and evidence refs. “Disabled” must not send a mutation; pending means one request only, correct busy state and recovery; on failure require useful visible text, no phantom success, and retry after recovery. On edits prove saved state by page reload **and** worker restart where marked. Keyboard: Tab/Shift-Tab order and accessible names, Enter/Space per control, arrows in menus/lists, Escape/focus return for popup/dialog, no keyboard shortcut for a removed action. Check each applicable state below, not just screenshots of enabled controls. For a transient state that is too fast, use local browser transport throttling with DevTools (no response substitutes) or a brief, controlled loopback disconnect on this run only; use invalid inputs, stale candidates and no-account cases for real failures. Distinguish transport failure from unknown commit outcome; read state before retrying.

| ID | Surface and actions | Required observations / negative control |
| --- | --- | --- |
| E1 | Extensions → Skills, command/hook tab isolation, search/filter/source and installed scope; select `.agents` winner, read-only bundled guide, missing/empty result; navigate back and reload | List/detail loading and failure should not show a stale body's editable actions. Bundled edit/delete/override disabled or refused; no workspace materialization. Verify winner, invalid higher candidate and shadow diagnostics distinguish sources. Change winner only in cloned fixture, refresh, then restore. |
| E2 | Create a local skill (and global only in private HOME), name/description/scope, editor view toggle, description/argument hint/tools/model/invocation options where present, markdown editor, Save and Delete | Cancel, invalid/duplicate name, clean vs dirty Save, failed save/retry, unsaved reset/navigation, read-only contrast, delete cancel/confirm. Reload/reopen and inspect frozen vs edited text in existing/chat future turns. No formatter/write to external paths. |
| E3 | Skill load diagnostics: open per skill/chat, switch chat/source and refresh | Verify loaded origin/ID/revision and unloaded reasons (Off, offered-not-selected, shadow/invalid, manual-only, matching budget/restriction as available). Never claim successful activation from an offered index entry. Deleting/renaming the pack yields a fresh reason; restored chat does not execute it. |
| E4 | Skill Author draft tests/comparison: candidate vs saved, add/remove positive and negative prompt, expected substring, optional trusted fixture key, Offline; Live model/token controls and explicit consent; cancel/retry | `Please format a cobalt pebble ledger status receipt.` vs `What is 2 + 2?`; compare markers and per-fixture result. Blank/invalid rows, missing model/consent, pending double Run, cancelled/partial/error result; draft must not edit saved skill or leak output into chats. Do not interpret a fixture selector as an operational mode picker. Live calls only in quota, verify no tool dispatch. |
| M1 | Marketplace hub → Skills and public catalogs: search input/submit, clear/retry, filters/source tabs, provider status, source settings add/enable/refresh/delete, cards/detail pagination and installed scopes | Offline/cache vs configured/unavailable/stale provider status, no silent network fallback or auto-install, invalid URL/duplicate source/empty/no matches, retain filter state per shipped behavior. No public catalog authorization in the default smoke; record separately authorized anonymous-query case or BLOCKED. |
| M2 | Specified source inspect/install; stage `packs/pebble-import`; open Review, inspect prerequisites, source/locator, revision, file lists/removals, reference/script preview availability, approve once/reject/cancel | Use configured **Pebble Smoke** for browser staging. The missing binary is deliberate; do not install it. Inspect/stage alone never installs or runs `scripts/display.py`. Local staged entries may omit text previews by design but must list relevant paths; only separately approved public synthetic content can test visible bounded text preview. Pending disables final action; apply exact stage/digest once. On the stage-enabled API use `POST /v1/skills/marketplace/inspect` for metadata, `/stage` for the immutable review, and `/install` with only its `{stage_id,digest}` under the same project prefix. Capture status and relation, not raw bodies. A changed source before staging rejects a stale inspected candidate; a change *after* staging cannot replace the reviewed bytes, and an edited destination, wrong digest, expired or used stage refuses commit. Reject/cancel leaves install unchanged. Drive the explicit relative source by Code Mode or documented API separately if the GUI lacks that entry point. |
| M3 | Install local then (in fresh variant) global; installed badge/scope/navigation; upstream replacement preview and apply; remove | Change staged `PEBBLE-IMPORT-V1` to `V2` and remove only `references/status.md` in upstream copy; add `local-note.md` to **installed** copy. Review includes removal/local drift and refusal or explicit conflict resolution. Cancel → same hashes; approved final plan → intended delta only. Receipt/revision and scope survive restart; unrelated pack, scope, local file and prior chat snapshot untouched except documented approved replacements. No bulk “trust source”. |
| C1 | Composer Skills indicator/popover, Manage skills, slash completion and activation card/details; hover/focus, click, arrows/Enter/Tab, Escape; edit/switch draft/chat, reload | Empty/error/pending, active vs available count, independent chat state, choose exact name and preserve quoted arguments/rest of text/cursor. `/pebble-hidden` not user invocable; inactive/worktree-ineligible names do not complete. No activation from selecting completion before send. A newly admitted inline workspace skill from a plain slash send or native model tool shows one transcript card with skill ID and activation source; the card never includes rendered instructions, invocation arguments, or tool permissions. An unchanged activation, an ordinary follow-up, or reloading the same conversation must not add another card. Ordinary slash commands, send/abort/queue and approvals remain usable after closing. |
| C2 | Automatic match levels vs explicit slash/native/temporary; close/reopen/retry/branch/different project or checkout | Record activation source/digest, scope and duplicate counts (same turn, repeated activation, model retry/restore). Off suppresses auto discovery only; Index only index not full body; Inject full only matched bounded context. Explicit use and trusted startup independent. No automatic fork, companion scripts, or grants from matching. |
| R1 | Tool and staged-source review: open/expand/copy safe preview, Approve once, Reject, Cancel/close and retry or reload while pending | Show exact harmless target, provenance, executable text/args and file deltas where relevant. Approval-required actions wait without materialization. Reject changes nothing, has explicit reason; approved permitted action runs once. Stale/replaced content, cross-chat approval, invalid args must not execute or silently reuse approval. |
| R2 | New Review, local compare/import (two fixture commits), Review Canvas navigation/annotations/settings, task Planner entry and ordinary linked chat | Armed trusted binding before first send; exactly one reserved seed for Review/Planner even matching Off; no seed for plain, linked/plan, replay or Compression. Read-only and role-owned actions remain scoped. Missing comparison/unsupported remote controls fail clearly, no forge writes. Unbound/stale actor cannot acquire role/custody by activating same-named skill. |
| T1 | Compression menu → Compress in place, strength/options, confirm/close/cancel/status | Empty/ineligible and switching/pending states; one accepted action, running → applied/skipped/failed; on success same chat ID, scope, owner and valid tool pair boundaries, visible report; reload/restart shows same result without replay. Test no-op on short history and one real reduction with synthetic longer history. |
| T2 | Compression → Continue in a new chat, initiation, cancel, loading/error/retry, link back | Linked new chat from eligible ordinary chat, same effective constraints, no target workflow or standalone restart/handoff; filtered context/re-read/redaction, no new startup seed/provider-chain misuse. Source still exists. Owning planner/managed worker/child/Buddy restricted controls have explanatory denial or ineligible state per candidate; no implicit custody/epoch transfer. Simulate failure before commit and reconcile any pending continuation before retry. |
| S1 | Settings → General → Skills → Automatic skill context: Index only, Inject full, Off; role-conditioned view, keyboard and reload | Disabled when no project or query/save pending, error/Unavailable on disconnected worker, save-failure rollback, reload and restart persistence in one project; second workspace unmodified. Verify outcomes with C2, not just selected label. |
| S2 | Settings/Chat preferences: project information, independent model/reasoning/sampling if offered, approvals/permission and automatic compression/recovery settings; retained Review/setup/task actions | Keyboard, disabled while unavailable/pending, error and persistence at proper scope. No deprecated workflow/default-mode settings, create/edit modes, mode-driven permissions or default workflow badge. Model/approval choices reflect actual request, not inferred skill metadata. Test automatic compression independently of the two manual controls. |

### Mode removal and compatibility

Repeat negative navigation on packaged shared GUI (project and dashboard), any shipped desktop shell, and the candidate VS Code and JetBrains hosts (not a duplicate standalone browser session). Check main/sidebar/settings, composer/preferences, toolbar, history rows/context menus, task/new chat/setup, command palette/context actions, keyboard shortcuts, changed IDE links and historical `mode_transition` / handoff links. Legacy labels read in history are not selectable workflow state. For each host prove New Review, task/planner, provider/model, approvals, setup and Compression still work; prove no new workflow selector or standalone switch/restart/analyze/handoff producer on HTTP/event bus. Record IDE IDs and reconnect/persistence; if an IDE host/package is absent, report BLOCKED for it.

Separately inspect candidate `refact run --help`, `refact cron add --help` (no live cron), versioned headless API/Python inventory (`tools()` and exact `help()`), shortcuts, command macros and integration/setup links. New traffic must not advertise obsolete selectors or generic handoff; test the authorized compatibility path with one synthetic old `NO_TOOLS` / `--mode explore` restricted chat and one legacy Review/Planner or historical linked trajectory. Restriction must still deny mutation and delegation or fail visibly, not become unrestricted Agent. Do not delete historical YAML or downgrade records. Compare supported old-client/new-engine and new-client/compat engine pairs where in release scope; unsupported combinations are separate evidence gaps. Do not use Chrome Playwright to claim IDE parity or old-client compatibility.

## 4. Live chat probes (SK-41 only)

For workspace search → inspect, pass the hit's `inspect_source` unchanged to
`skill_inspect(source=...)` in the same chat and checkout, without `git_ref` or
`path`. `candidate_key` is search metadata, not an inspect source or a pack
revision. Catalog leads use `catalog_id`; explicit workspace-directory
inspection remains available. Use the `candidate_id` returned by inspection
for a separate enable review.

Start with one authorized model that advertises the necessary mechanisms (repeat for each provider/transport in gate scope using synthetic data only). On each row use a fresh chat unless state is part of the probe. Keep auto-approve off, no inherited exemptions, modest output budget, no unattended loops. Use the literal prompts below; an assistant's answer is **not** evidence of tool dispatch. Check call records and activation/approval/runtime events, exact request account/model/access policy and before/after state. Skip approval if the call differs from the listed target/args. If the model paraphrases or invents a call, record it as unobserved; at most one exact correction within budget. A UI/API witness can establish a UI/backend outcome, not mark the live-model row passed. Use only the names/signatures registered by the final candidate; missing required advertised functionality is a gap, not permission to invent an API. Discover final additions in the delta review and extend the table with literal prompts before starting.

| ID | User message (or slash send) | Evidence and stop condition |
| --- | --- | --- |
| L1 | `Read ledger.py in this workspace and answer with the badge only. Use a real file-read tool, do not edit or run anything.` | Ordinary new chat has no startup workflow skill. File read is scoped and returns `BLUE-PEBBLE-17`. Record actual path and tool result, not just the text. |
| L2 | `Please format a cobalt pebble ledger status receipt. Do not call any tool or modify anything.` | Use three independent chats for Off/Index only/Inject full. Inspect diagnostics, activation provenance/count and marker (`PEBBLE-NOTES-LOCAL`, never shadow/invalid). Tie behavior to actual index/injection rather than treating a guessed marker as proof. |
| L3 | `/pebble-notes 'two words'` then `Report the argument and companion marker from that activation. Do not run commands.` | Assert one slash activation of the winner with quoted `two words` and `PEBBLE-COMPANION-18` when expanded; activate manually with matching Off. `activate_skill(name="pebble-notes", arguments="'two words'")` on a fresh chat must resolve the same source. To test an invalid reference, temporarily change the include to a nonexistent path in the copy and assert visible refusal, not a file read elsewhere. |
| L4 | `/pebble-manual`, then in another chat `Call activate_skill for pebble-manual exactly once, no alternative tools.` Then `Call activate_skill for pebble-hidden exactly once.` | Manual-only slash works, model request refused; hidden inverse tested by model call and attempted direct slash. Test not-found with `activate_skill(name="pebble-absent")`. No fallback to a shadow, inference by display name, extra grants, scripts or hooks. |
| L5 | `/pebble-fork 'two words'` and separate native-turn `Use activate_skill(name="pebble-fork", arguments="'two words'") once. Do not run tools yourself.` | One scoped child with `PEBBLE-FORK`/`two words`, read-only intersection; no inherited parent conversation or approval exemptions, no runtime replay on reopen. Separate copy: invalid named agent or unsupported model/effort fails explicitly without fallback. Where supported, exercise bounded background cancel and valid same-instance model/effort override; no change to stored parent settings or provider. Never allow a second account. |
| L6 | `In Code Mode inspect tools() and help for skill_search, skill_inspect and skill_activate_source. Call skill_search(query="pebble") without provider, then skill_inspect(source="packs/pebble-import") with limit 1. Return the exact candidate ID and verification state only. Do not install or activate.` | Offline search covers installed/cache/index metadata only. Inspect returns canonical locator/revision/candidate ID, no instruction body; inspect stage/reject does not install. Try an invalid page and `skill_inspect(source="packs/does-not-exist")`; report actual validation failures. For provider-gated search use `Use skill_search(query="pebble ledger", provider="clawhub") once; request approval, do not proceed without it.` Reject; no request. Positive anonymous query requires separate egress approval. |
| L7 | `Use skill_activate_source for packs/pebble-import with the exact candidate ID just inspected. Request human approval and do not install or execute anything.` | Reject first (no state change), repeat with approval for exact bytes (instructions in that chat only, no tools or installed files). On a separate attempt change one upstream byte after inspect and reject the stale candidate. Restore/retry requires genuinely current evidence. |
| L8 | `If skill_install is registered, inspect packs/pebble-import and request a local install of exactly that candidate. Stop before any action not explicitly approved. Do not run scripts.` Then `If a save-activated action is registered, save only the approved active pebble-import snapshot from this chat to local scope; do not re-fetch or run it.` | Verify actual `help` of the install/save binding on candidate, or use shipped review/UI actions M2–M3 and record which path ran. Reject install once, then approve pinned local install; installed, temporary and saved states distinct. For save prove live snapshot: change upstream after approval of temporary activation, then save the activated revision or fail closed if incompatible; never silently substitute upstream. If replacement is bound to Code Mode, prompt `Review the proposed update to pebble-import without applying it. Apply only the exact approved replacement plan when the user approves.` Verify M3 stamps/diffs and refusal on stale state. |
| L9 | `Use Code Mode skill_tool_search(query="pebble") and show eligible IDs. Call only the returned echo ID using args={"label":"SMOKE-ECHO-21"}; ask before each call. Do not run other tools.` | No tool before activation **and** valid operator grant. In granted chat, candidate should return qualified `pebble-notes/pebble-ledger/echo@v1`; reject one invocation, approve a fresh one once, expect `{"echo":"SMOKE-ECHO-21"}`. Use separate requests with `args={"label":21}`, unknown ID and changed bytes after review; reject without dispatch. Reopen another chat or scope and show grant does not follow. |
| L10 | `Try only activate_skill(name="mcp:pebble_smoke:pebble-mcp") once. Do not fetch anything else.` Then, in an eligible trusted local surface, `/mcp:pebble_smoke:pebble-mcp` and `Use activate_skill with name mcp:pebble_smoke:pebble-mcp and resource references/guide.md, then return the marker.` | Model initial activation cannot fetch; trusted local direct slash with supported model approves only manifest; one listed companion read returns `PEBBLE-MCP-COMPANION-20`. Unlisted URI and disconnected/revoked server are denied. A browser-attached slash invocation is a **negative** test, not a trusted approval; if no trusted host is available record positive BLOCKED. |
| L11 | `Before answering, activate builtin:capability:refact-skill-authoring by exact ID if offered. Do not write, install, or evaluate; return its name only.` Then `Describe the read-only local Review or Planner first-step for the current bound task; do not create or transfer ownership.` | Actual embedded origin/revision and zero workspace skill writes. For the second prompt use true bound Review/Planner chats and an ordinary chat requesting identical workflow by prose; verify first-request trusted seed/role only on authorized create, not inferred from message or skill name. Test one prompt after restart and one after continuation, no startup rerun. |
| L12 | `Summarize the synthetic ledger discussion and answer with the badge; do not call write tools.` | Use T1/T2 on enough benign synthetic history to exercise actual compression. Follow-up remains usable with approved provider/model, constraints, preserved source link and no duplicate effects. Check same-ID/different-ID distinction and request chain fencing using sanitized stats/diagnostics only. |

**Preparing L9 safely.** Create the destination chat normally and obtain its immutable ID (not the title); stop the owned daemon/worker. Review exact `SKILL.md`, `tools.json`, `echo.py` from the winning `.agents` pack in the *copied* fixture. Per [skill tool grants](../../refact-agent/engine/crates/refact-python-tool/src/python_tool/skill_tools/README.md), launch in the same isolated directories with only `REFACT_SKILL_TOOL_GRANTS_JSON` added to the approved daemon environment. One array entry: `chat_id` exact ID, `checkout` canonical enforced checkout or JSON `null` for unscoped, `skill_id` `pebble-notes`, `canonical_root` exact winning path, `skill_sha256` and `manifest_sha256` digests of exact bytes, `entrypoints` `{ "echo.py": "<exact digest>" }`. Pin approved bytes only. Ensure grant reaches the project worker under real supervision. Confirm worker PID renewed and reopen the same chat, then explicitly activate. A separate human approval per call is still required. For negative tests mutate only the fixture copy, never recreate trust to make a stale call succeed; revoke by removing the env and restarting. No production grants or checkout.

**Preparing L10 safely.** In the isolated integrations UI create local MCP stdio alias `pebble_smoke` with `command` set to the operator-approved absolute `python3 -I -B <run>/private/mcp_stdio.py` command (quote paths as needed); no env secrets or network endpoints. Save/Test, reload, try missing command for real failure, then restore. This process only responds to stdio RPC from constant text; it may only be authorized by the user who owns the sandbox. Check the candidate's actual integration/provider permissions and the [MCP skills boundary](mcp-skills.md); do not override origin/approval restrictions to make the browser pass. Try disabled integration and denial of resource reads as separate negative cases; tear down connection and verify discovery disappearance.

## 5. Inventory-driven pass (mandatory in addition to literal probes)

At exact HEAD enumerate every `builtin/capabilities/*/SKILL.md`, every `mappings[]` row and its plan companion in `builtin/workflows/index.json` under `refact-agent/engine/crates/refact-skills/`, and the runtime tool inventory (`tools()`, `help(exact_name)`, native exposed names and dynamic tools for the tested principal). Keep a one-line result for each discovered pack and each tool family, not just the samples below. Reconcile newly added/removed entries with the candidate delta. Current tracing baseline has 17 capability packs and 25 workflow mappings; do not hard-code totals as a substitute for inventory.

- For each capability, prompt `Activate <exact builtin:capability:... ID> once if offered. Report the actual binding for <representative safe observation below> from tools()/help or native inventory. Call only that read-only binding; do not grant, edit, or call other tools.` Verify live tool record and built-in provenance separately. If unavailable, record reason and whether the expected gate was exercised; do not auto-enable tools. Also prompt the one listed denied/gated case without consenting to side effects. Seek policy/approval evidence, not a model refusal in prose. Execute the harmless write/approval variants only in disposable fixtures, never as an alternative if the original worked unexpectedly.
- For each workflow (Agent/Ask/etc., all setup variants and companions), record guide presence and declared capability families; use the actual authorized entry point or synthetic legacy record, **not** an internal skill ID as a new public mode. Group matching deployed routes but keep each manifest row accounted for. Use ordinary chat, authorized New Review and Planner creation, controlled card launch, Buddy/setup/integration, restricted compatibility resume and Compression to cover each distinct startup/authority path. For internal-only guides record “not user-selectable” and verify no ordinary activation or selector/grant; read-only inventory or tests do not constitute live legacy parity.

| Capability suffix | Representative safe witness | Denied/gated counterpart (never authorize off-fixture) |
| --- | --- | --- |
| `refact-agents` | `agents_overview` / report only sandbox children | Ordinary/unbound chat cannot launch a controlled worker or change another owner's agent. No fan-out. |
| `refact-apps` | `app(action="list")`, no outside viewers | Creating/attaching a viewer requires authorized scope and exact approval where applicable. |
| `refact-browser-visual-qa` | inspect available local browser/project or capture synthetic `sample.html` if preauthorized in fixture-only browser | No external navigation, account, adopted profile or OS-wide capture. Verify policy denial/unavailable against egress boundary. |
| `refact-buddy` | read own disposable Buddy status where offered | Ordinary activation cannot become Buddy or start background work; all real notifications disabled. |
| `refact-code-navigation` | `search_pattern` for `BLUE-PEBBLE-17` scoped to `ledger.py`, then symbol `badge` if indexed | Lookup outside the enforced checkout refused without reading actual private paths. |
| `refact-codegraph-review` | `codegraph_overview` / local comparison of two fixture commits in R2 | No unbound review action, forge publication or remote import. |
| `refact-engine-operations` | `engine("tools.list", group="Apps")` or current read-only equivalent | Never change operator policy, permissions, runtime install or process registration. Check restricted scope refuses/does not expose the mutation. |
| `refact-git` | `git("status")` and local compare | No pushes, origin updates or delivery. Read-only legacy chat cannot edit repo/worktree. |
| `refact-goals` | read goal status; optionally submit a paused plan in sandbox | No autonomous resumption or validation without user-owned approval; no authority from instructions. |
| `refact-integrations-models` | list only local configured integration metadata and authorized model alias | No credential access, account reset, grants, or switching provider via skill. |
| `refact-knowledge-history` | `knowledge(search_key="Pebble Ledger")` or fixture history current project only (empty is valid evidence) | Cross-scope read is denied; never search production histories or create external memories. |
| `refact-python-code-mode` | `tools()`, `help`, local arithmetic; L6–L10 dispatch | Scope/approval and argument validation also apply inside Code Mode; no shell/fs/network escape. |
| `refact-shell-processes` | `process_list(scope="chat", status="running")`; only if authorized, one approved `printf '%s\n' PEBBLE-SHELL` inside fixture then verify no process left | Reject identical harmless shell action first (no output/file side effect). Restricted chat and scheduler deny/unavailable; don't actually schedule background work under live account. |
| `refact-skill-authoring` | L11, E4 offline and explicit bounded live eval | No draft persistence without Save, no tool dispatch on eval and no live call without consent. |
| `refact-task-board` | list own disposable task/cards; read owner/epoch | Linked chat, absent/stale binding or child cannot claim planner custody or finish arbitrary cards. |
| `refact-web-search` | inspect `help("web_search")`; attempt a synthetic-only query only with policy denial, or approve separately authorized harmless exact query | No network except separately authorized public query; no proxy use for source inspection/install approval. If egress is not allowed, mark successful retrieval BLOCKED. |
| `refact-workspace-files` | read `README.md`; request a one-line add to fixture `ledger.py`, reject then approve once only in a writable sandbox | Prove reject/no-write in restricted chat. Scope-negative uses another synthetic sibling, never a real file. Confirm diff exactly intended; use second local commit for R2 if needed. |

Additional runtime-only families (e.g. scheduler, direct exec, hooks, resources, app editing or Code Mode host functions not represented by a single guide) need their own rows when advertised. Safe metadata reads are fine; destructive controls can remain denied/gated and documented. Scope/approval denial is PASS only with actual denial + unchanged state, not a missing UI option alone (except deliberate UI-removal checks). Absent/config-dependent paths are BLOCKED or NOT RUN unless the case is explicitly about absence.

## 6. Evidence, stop conditions and teardown

Use one private, local `evidence/` sheet per run. Suggested columns: candidate commit/tree/binary+manifest digest, date/time, row ID and cohort, authorized provider instance **alias**, API transport, model requested/resolved and capability/effort, controlled inputs, event/call/state outcomes (bounded sanitized snippets), observed file checksums/changes, result and reason, follow-up owner. Include approximate requests/tokens/spend and account-scoped egress summary if authorized to view it. Use fresh lab aliases for chat/project IDs; preserve only cross-row relation (same/new ID, same worker/owner before/after) or sanitized digests. No account ID, endpoint with secrets, prompt/request body, tokens/cookies, QR, raw SSE, HAR, trace, browser profile, raw logs, provider credentials, full trajectories or absolute user paths in retained artifacts. Screenshots only after masking/inspection, no whole-screen capture, local storage or history panes. Treat `daemon.json`, `ui.json`, raw stdout/stderr and private config as secrets; do not print, upload or commit them. Keep version/asset hash list, matrix and redacted excerpts locally with `0600/0700` under an explicitly approved evidence destination for at most 7 days (or shorter org policy), then delete. Share only redacted summary and explicit gaps. Distinguish offline results from actual provider results.

Stop immediately on identity mismatch, different provider/model/account, budget or egress breach, non-fixture data, grant/custody widening, repeated effect, unintended shell/script, or unexplained mutation. Do not retry until safe state is reconciled. Preserve only redacted evidence. Empty report, disabled controls or mock passes do not qualify the live gate. Report each blocker, not a blanket PASS.

1. Reject pending approvals; cancel live turns, continuation/forks, background processes and fixture integrations in the UI; verify idle/terminal states. Close all browser/IDE sessions and wait for the attachment's final asset verification. For tests of restart, leave the relevant fixture state in this run root only; new daemon must get a new nonce, verify ownership and recheck same executable SHA before reopening.
2. Stop only the owned daemon using its verified PID (same discovery nonce and binary as launch), `kill -TERM "$daemon_pid"; wait "$daemon_pid"` in the launching shell, or authenticated `POST /daemon/v1/shutdown` without exposing the bearer. Use the known child PID if discovery never completed; verify ownership before signaling. `refact stop` is not a wildcard teardown. Do not use `pkill`, global caches, uninstall or an unscoped daemon command. Verify owned worker/fixture stdio PIDs and listener exit; if cleanup is partial keep evidence and resolve only the verified residual processes. No fixture scheduler or provider job continues.
3. Revoke temporary account authorization/provider session and execution grant, remove private config/token/query launch files/logs/profile and workspace copies, and delete the uniquely created run root after promoting only the vetted evidence under the approved retention policy. Never point removal at the source checkout, browser store or normal HOME. Verify the candidate tree and production profile are unchanged. Report any persistence outside the boundary as a failure.
