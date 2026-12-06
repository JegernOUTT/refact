# Skills conformance and evidence

This matrix compares [the Agent Skills specification][spec], its [client implementation guide][client], and the [Claude Code skills reference][claude], rechecked on 2026-12-06. “Supported” means the Refact behavior described here, not an exact emulation or a grant. Test names are executable anchors in `refact-agent/engine` unless noted. A passing unit or mock-provider witness does not prove the corresponding joined daemon flow. Separate deterministic evidence from the [packaged/live release plan](live-smoke.md) and [legacy retirement](mode-retirement.md).

[spec]: https://agentskills.io/specification
[client]: https://agentskills.io/client-implementation/adding-skills-support
[claude]: https://code.claude.com/docs/en/skills

## Portable format and discovery

| Upstream requirement | Refact behavior and executable witness |
| --- | --- |
| A directory with UTF-8 `SKILL.md`, YAML mapping delimited by `---`, Markdown body | `refact-skills/tests/portable_packs.rs`: `resolves_foreign_fixtures_preserving_yaml_and_companion_files`, `refreshes_after_add_edit_and_delete_and_enforces_whole_file_limit`, `distinguishes_format_specific_validation_and_rejects_malformed_claude_fields`. Untrusted/cached packages are validated before use. |
| `name`: matching directory, 1–64 lowercase alphanumeric/hyphen characters, no consecutive/edge hyphens | Portable roots validate strictly; legacy Refact IDs are not the portable grammar. See `distinguishes_format_specific_validation_and_rejects_malformed_claude_fields` and `test_validate_skill_id_rejects_traversal`. |
| `description`: nonempty, ≤1024 characters | Portable roots enforce the field; use `distinguishes_format_specific_validation_and_rejects_malformed_claude_fields`. A useful trigger description is an authoring requirement, not a promise that every model will pick the skill. |
| `license`: string or bundled license reference | Type-checked/preserved, not interpreted as an OS policy or compliance approval; `portable_packs.rs`, `pack_source.rs`. |
| `compatibility`: nonempty string, ≤500 characters | Validation plus informational prerequisite review; no claim of compatibility or installation of missing prerequisites (`portable_packs.rs`, `prerequisite_checks_distinguish_missing_unknown_and_never_execute`). |
| `metadata`: string keys and values | Portable validation; preserved instead of running unknown fields (`portable_packs.rs`). Refact also has explicitly supported extensions. |
| `allowed-tools`: space-delimited, experimental | Accepted as a restriction, not a preapproval or grant; `skill_activation_slash_and_model_stay_ordered_and_isolated` and `skill_tools_non_code_child_and_forged_native_are_closed`. Claude list/comma syntax does not relax portable validation. |
| Markdown, `scripts/`, `references/`, `assets/`, arbitrary other files, relative links | Preserve approved companions, including assets; resolve bounded `@include` references under the pack and privacy scope. A Markdown link is not an auto-include. No script auto-execution. See `resolves_foreign_fixtures_preserving_yaml_and_companion_files`, `rejects_escaping_roots_symlink_packs_symlink_headers_and_companions`, `skill_invocation_rejects_exec_directives_without_reinterpreting_arguments_or_includes` and the daemon sentinel. |
| Metadata → activated body → referenced files | Registry rows omit bodies; explicit detail is on-demand. Bounded provider matching/index and optional catalog truncation: `packaged_cli_daemon_serves_embedded_skills_without_installing`, `skill_activation_workflow_preload_and_path_matching_are_bounded_and_idempotent`, `skill_catalog_omission_reaches_provider_wire_without_rewriting_history` (Chat Completions, Responses, Anthropic Messages). |
| Project/user discovery, conflicts, trust | Use `.refact/skills`, `.agents/skills`, `.claude/skills`, configured extra roots and installed-plugin namespaces. `checkout_roots_use_local_config_and_preserve_precedence`, `reports_shadowing_with_winner_path_and_does_not_let_invalid_packs_shadow`, `keeps_plugin_namespaces_separate_and_reports_unsafe_files`. Worktree scope and reserved IDs win independently of the name a model presents. |
| Client guide: model-driven and explicit activation, deduplication, and compaction | Explicit `/skill` and the model activation entry share scoped resolution; automatic matching and preload are separate. `skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_activation_workflow_preload_and_path_matching_are_bounded_and_idempotent`, `skill_invocation_child_wire_receives_rendered_skill_base_arguments_and_capped_tools`. Refact also has temporary snapshots with expiry; keeping historical instructions must not carry over a grant. The guide does not define a required replay/compaction algorithm; exact retention of every previous activation across compression is not established by these tests. |

## Claude Code extensions and divergences

| Field or behavior | Refact behavior and executable witness or limitation |
| --- | --- |
| Optional `name`, optional `description`, command naming | `.claude` compatibility can derive fields from directory/first body line. Refact resolution does not promise Claude's directory aliases for every mismatched name or the same HTML rendering/truncation for angle brackets. `resolves_foreign_fixtures_preserving_yaml_and_companion_files`, `distinguishes_format_specific_validation_and_rejects_malformed_claude_fields`. |
| Enterprise/managed, personal, project, nested, plugins, cloud/Cowork | Personal/project `.claude/skills` and registered plugin skill directories are supported; resolvers instead apply Refact precedence. No Claude enterprise policy transport, cloud/Cowork sync, implicit discovery of nested vendor scopes, or plugin-root `SKILL.md` parity is claimed; these belong to the source host. Extra roots are explicit and contained. See `checkout_roots_use_local_config_and_preserve_precedence` and `keeps_plugin_namespaces_separate_and_reports_unsafe_files`. |
| Legacy `.claude/commands`, discovery after edits/removals | Legacy slash commands have a separate import path, not an alias for every ordinary skill (`refact-ext::competitor_import::sources::claude::tests::project_claude_imports_skills_commands_and_agents`, outside the focused crate command below). `refreshes_after_add_edit_and_delete_and_enforces_whole_file_limit` verifies resolver refresh; editing a source does not mutate an already-reviewed temporary snapshot. |
| `when_to_use`, `paths` | Indexed/matched and scoped to recent eligible paths; Off, Index only and Inject full are Refact modes, not Claude's specific catalog limits or current-directory semantics. `skill_activation_workflow_preload_and_path_matching_are_bounded_and_idempotent`; positive/negative fixtures in `refact-skills/tests/fixture_eval.rs`. |
| `argument-hint` | Slash completion presents a hint, not a required form or a send; GUI `ComboBox.test.tsx`. |
| `arguments`, `$ARGUMENTS`, `$ARGUMENTS[N]`, `$name` | Shell-word tokenization only, not shell execution. Named positional parameters, raw arguments/append fallback and zero-based bracket indexing. `skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_invocation_child_wire_receives_rendered_skill_base_arguments_and_capped_tools`. |
| `$N` shorthand | **Diverges:** Refact's legacy `$1` is the first positional argument, not Claude's second. Use `$ARGUMENTS[0]` for portability. `skill_activation_slash_and_model_stay_ordered_and_isolated`. |
| `${CLAUDE_SESSION_ID}`, `${CLAUDE_SKILL_DIR}`, `${CLAUDE_PROJECT_DIR}` | Supported aliases of scoped engine values, never ambient environment expansion. See `skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_source_discovery_without_active_skill_tools`. |
| `${CLAUDE_EFFORT}`, `${CLAUDE_PLUGIN_ROOT}`, `${CLAUDE_PLUGIN_DATA}` | Unsupported vendor-runtime substitutions; unknown placeholders stay literal. Do not expose plugin-wide, shared mutable, or host environment state through the skill renderer. `skill_activation.rs::render` implements the explicit substitution allowlist. |
| `disable-model-invocation` | Manual-only excludes model/auto entry and is not a way to make preload or scheduled automation bypass permissions. `skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_invocation_scheduled_fire_rearms_only_a_landed_job`. |
| `user-invocable` | Hidden from slash completion and unavailable for manual slash invocation when false; model eligibility is independent. `test_skills_slash_invocation_non_user_invocable_returns_none`, `skill_activation_slash_and_model_stay_ordered_and_isolated`. |
| `allowed-tools`, `disallowed-tools` | Space/comma/list extension parsing on compatible roots; independent approval and caller policy remain. Applicable inline skills intersect restrictions, not union grants. No claim that Claude's turn-clearing or unremovable EndConversation behavior is emulated. `skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_enable_composes_with_builtin_and_saves_exact_snapshot`. |
| `context: fork`, `agent`, `background` | Native manual/model invocation can launch a bounded child with no automatic fork. Parent cap applies, background fork gets no tools, default is foreground unless explicitly requested (unlike current Claude docs). `chat/skill_fork_tests.rs` (wire, cancellation, failure with no fallback and passive results). Claude-specific named agents do not imply equivalent configured agents here. |
| `model`, `effort` | Explicit invocation-local settings under the selected provider instance and supported model/effort. They do not change saved chat settings or credentials. `skill_invocation_settings_stay_inside_the_parent_provider_and_validate_effort`, `skill_invocation_failure_does_not_fall_back_to_parent_provider`. |
| `hooks`, `shell`, inline `!` commands / fenced dynamic context | Refused, including PowerShell and skills from previously trusted projects. Artifact instructions/arguments are not reinterpreted as hooks. This is an intentional execution/authority boundary; `skill_invocation_rejects_exec_directives_without_reinterpreting_arguments_or_includes`. |
| Preload, automation, and bundled workflows | Configured preload/matching, invocation, and server-pinned workflow startup are separate. `skill_activation_workflow_preload_and_path_matching_are_bounded_and_idempotent`, `skill_invocation_scheduled_fire_rearms_only_a_landed_job`, `skill_invocation_startup_is_one_shot_and_not_rearmed_on_restore`. No emulation of Claude managed preloads or Cowork schedules. |
| `skillOverrides`, Claude `Skill(...)` permission rules, `/skills` and `/skill-doctor` | Claude-specific settings, visibility states, and usage statistics are not imported as policy. Refact uses slash completion, Automatic skill context, explicit invocation eligibility, and scoped diagnostics instead; see `ChatForm.test.tsx` and `SkillLoadDiagnosticsPanel.test.tsx`. Diagnostics explain known inputs and observed calls, not Claude-style token/use statistics. |
| Rendered content reuse and compaction | Refact maintains ordered active instructions, preserves compatible preambles and expires temporary payloads and grants (`skill_activation_slash_and_model_stay_ordered_and_isolated`, `skill_activation_preamble_preserves_legacy_and_custom_histories`, `temporary_skill_expiry_drops_payload_and_cancels_grants`). No promise of Claude's repeat-invocation note, recent-first reattachment, or 5,000/25,000-token compaction budget. |
| MCP-provided skills | Refact uses its own [static manifest and approval contract](mcp-skills.md), not Claude's MCP skill protocol or companion-resource substitution. See MCP product row below. |

## Product and trust gates

| Behavior / source | Deterministic witness and limits |
| --- | --- |
| First-party inventory, loader limits and prompt parity | `refact-skills/tests/builtin_inventory.rs` compares discovered assets, embedded metadata, byte bounds and all shipped YAML slots with workflow companions. `packaged_cli_daemon_serves_embedded_skills_without_installing` walks the compiled index through a new project worker and verifies metadata-only rows and exact bodies on demand. `embedded_mode_workflows_have_effective_native_tools_and_preserve_boundaries` checks policy projection. The [first-party coverage index](../../refact-agent/engine/crates/refact-skills/builtin/capabilities/COVERAGE.md) is not a runtime grant or a proof every example executed. |
| New Review, Task Planner and ordinary Agent | **Typed Review HTTP:** `skill_activation_new_review_is_pinned_before_create_returns` checks the live canonical pin and rejects a client seed; creation queues the initial checkpoint. **Daemon/provider loopback:** [`daemon_skill_typed_workflows`](#sk-54-typed-review-and-planner-rerun) checks the canonical Review preamble and persisted pin on the normal first send, then the post-`review_open` reply, separate bound Review and Planner retries, and both follow-ups after restart. **Engine unit:** `skill_activation_builtin_review_precedes_first_provider_request` and `skill_activation_builtin_task_planner_precedes_first_provider_request` independently check first dispatch; `fresh_chat_default_uses_resolved_agent_once_on_the_first_provider_request` checks a plain create with one resolved Agent block and no startup pin. |
| Agent-only settings and UI cutover | Composer keeps Model without rendering a workflow picker (`ChatForm.test.tsx`); `SettingsHub.test.tsx` checks no Modes/Handoff settings button while Models remains; `Toolbar.test.tsx` checks no standalone Handoff/Switch Mode/Restart Mode in the tested toolbar and menu, and typed New Review without a settings or send request. These tests are shared-client fixtures, not packaged host smoke. Private legacy profiles/bindings remain. |
| Compression and linked continuation | `explicit_compression_applies_to_the_same_chat` checks in-place application without changing the ID. `modern_compression_continuation_first_provider_wire_is_new_and_once` drives the continuation handler and native queue to an owned Responses endpoint (analyzer result stubbed): the linked child is on disk before dispatch, uses the source project's restricted policy and a fresh preamble, has no source goal/grants or `previous_response_id`, and sends exactly one first request. Retrying the same operation ID returns that child without dispatching again. `modern_compression_continuation_failed_commit_can_retry_but_saved_child_is_not_replayed` checks that a failed save leaves no child and releases the source reservation, then recovers a simulated saved-but-not-started child without opening or replaying it; `modern_compression_continuation_start_cannot_be_submitted_as_a_chat_command` checks that startup is private to the engine. Neither chat is sent Regenerate or Resume. The empty legacy request still just persists a linked child (`continuation_persists_fresh_linked_chat_in_source_project`). `continuation_refuses_planners_without_moving_custody` and `continuation_is_the_only_same_workflow_restart` check custody refusal and the restart boundary. The GUI `TrajectoryPopover.test.tsx` independently checks both choices, retained IDs on lost response/reconnect, startup error on the child and no chat command to either chat. This is not a packaged GUI-to-daemon run. |
| Public registry metadata and credential setup | **Daemon/provider loopback:** `daemon_skill_search_and_code_mode_tool_lifecycle` denies an exact-query, person-only `skill_search(provider="clawhub")` request before transport. **Fake catalog transport:** `refact-skills/tests/catalog_contract.rs` and `catalog_service.rs`, especially `silent_setup_and_anonymous_partial_failure`, `authorized_search_preserves_origin_and_never_caches_or_echoes_tokens`, `groups_exact_origins_and_preserves_alternative_provenance_without_package_io`, and `offline_and_exact_lookup_never_request_the_network`, witness adapter contracts, metadata/candidate identity, and separation from package I/O. **GUI synthetic:** `extensionsMarketplace.test.tsx` witnesses setup and partial-failure UX. Approved remote registry results → exact catalog ID → inspect/install/enable is **NOT RUN** through the daemon. |
| Configured Marketplace → inspect → stage → install | `daemon_skill_marketplace_review_install_save_and_update` uses the real proxy/worker with a private configured local test registry. Wrong-digest install leaves both disk and index unchanged. The Code Mode `skill_install_requires_person_and_keeps_activation_separate` independently witnesses an actual denial and prompt/index invalidation. Neither test makes a public catalog request. |
| Ordinary web search → source inspection | **Daemon/provider loopback:** `daemon_skill_search_and_code_mode_tool_lifecycle` uses the ordinary `web_search` tool with only an owned SearXNG endpoint enabled. It asserts the exact query and returned HTTPS lead on the provider wire, denies one person-only `skill_inspect`, and approves a fresh read of that same lead. The resolver still rejects the `localhost` source; a search result and consent do not bypass the public-address policy. The later successful workspace actions use different, independently owned sources, not the search result. |
| Direct HTTPS raw document or archive / HTML / unsafe redirect | **Engine unit:** `direct_response_sniffs_content_without_crawling` resolves synthetic raw Markdown and ZIP response bytes and rejects ordinary HTML containing a ZIP link; `isolated_zip_and_clawhub_inventory` exercises archive scoping and validation. `redirects_cannot_expand_network_or_credential_authority` rejects unsafe locations at the redirect decision (not over HTTP); `refuses_private_and_special_dns_destinations` checks the IP classifier. Accepted arbitrary HTTPS pack transport, on-wire HTML/redirect rejection, and an arbitrary HTTPS lead through inspect → approved install or enable/Save → tracked update are **NOT RUN**. The owned daemon does not substitute a transport for public HTTPS or disable DNS, private-address, TLS, or redirect checks. |
| Non-marketplace workspace → inspect → staged install | **Daemon/provider loopback:** `daemon_skill_search_and_code_mode_tool_lifecycle` inspects metadata for an explicit workspace pack, denies a person-only staged install (destination absent), then approves another review for that exact candidate. It checks published bytes, the workspace selector in the install receipt, and no temporary activation. This is not a catalog-sourced or HTTPS install. |
| Temporary snapshot, composition, expiry and Save | **Daemon/provider loopback:** `daemon_skill_search_and_code_mode_tool_lifecycle` stages and enables a workspace pack without granting tools or installing it. It edits the source and deletes a companion before Save; all saved pack files still match the activated snapshot, and those bytes and the workspace receipt survive daemon restart. A new chat has no temporary snapshot and cannot reuse its grant. **Daemon:** `daemon_skill_marketplace_review_install_save_and_update` denies cross-chat Save staging and grant, then separately grants and saves from the owning chat. **Engine unit:** `skill_enable_composes_with_builtin_and_saves_exact_snapshot`, `temporary_skill_expiry_drops_payload_and_cancels_grants`, and `skill_tools_search_call_collisions_staleness_and_person_only_approval` cover composition, exact snapshot, expiry, revocation and collisions. The worker fixture does not drive expiry through actual provider dispatch; there is no explicit Deactivate route to test as a user action. |
| Python-only entry and actual dispatch | **Daemon/provider loopback:** `daemon_skill_search_and_code_mode_tool_lifecycle` verifies helpers are absent and attempted Python dispatch fails before an independent tool grant; a later run searches the authorized inventory, checks the input schema, and invokes one bounded pure echo only after person-only `allow_once`. It checks the exact echoed value and verifies on the wire that neither a direct native helper call nor a direct native call to the fully qualified temporary tool resolves. The package function is not ambient in `tools()` or advertised as a provider function. After restart, a fresh Code Mode chat receives none of the old temporary instructions, sees neither helper, and cannot dispatch the old qualified echo name. **Engine unit:** `skill_tools_non_code_child_and_forged_native_are_closed` additionally covers child/alias denial with a forged native catalog and valid grant; `skill_tools_search_call_collisions_staleness_and_person_only_approval` covers collisions and stale authorization. |
| Source approval vs tool approval | Search/index return metadata; inspection is bounded source retrieval/validation, not installation, activation or audit. Exact reviewed install writes bytes and refreshes discoverability without activating. Temporary activation binds only reviewed instructions to a chat/checkout. Tool grant is a separate digest check, and each call is person-approved, schema/limit checked, with no ambient authority. `skill_review_commits_only_the_approved_snapshot`, `skill_tools_non_code_child_and_forged_native_are_closed`, `skill_tool_approval_requires_a_person_and_cannot_be_cached`, daemon no-script/no-provider witnesses. |
| Update from upstream | **Daemon:** `daemon_skill_marketplace_review_install_save_and_update` checks configured-local marketplace receipts across restart and promotion. `daemon_skill_search_and_code_mode_tool_lifecycle` saves a workspace snapshot, restarts the daemon with the same project, and stages an update using only the installed skill ID and scope. Cancellation preserves every installed file and the receipt byte-for-byte; approval installs exactly the new workspace source files. The receipt keeps the original workspace selector and installation time and records the reviewed revision and a new tree digest. **Engine unit:** `skill_update_requires_a_person_and_preserves_active_instructions`, `skill_update_rolls_back_a_race_after_the_final_baseline_read`, and `refact-skills/tests/installed_skill_updates.rs` cover working-copy origin, approval, rollback, pins, and drift. Arbitrary HTTPS update across restart/Save is **NOT RUN**. Linux atomic exchange success is not a cross-platform claim. |
| Diagnostic reason classes | **Worker HTTP:** [SK-56](#sk-56-scoped-worker-diagnostics) returns `platform`, `slash_disabled`, and `not_observed` without private manifest text; two scripted provider requests join a metadata-only offer, selection, and observed instruction injection to subsequent reports. **Engine reports:** `skill_load_report_explains_precedence_without_leaking_manifest_text` checks invalid, found, shadowed, manual-only, not-found and stale scope; `skill_activation_slash_and_model_stay_ordered_and_isolated` checks active reports. **Provider observation unit:** `skill_provider_observation_distinguishes_call_absence_selection_and_budget` checks selected, offered-not-selected and both budget reasons. `skill_catalog_omission_reaches_provider_wire_without_rewriting_history` grounds omission in request shapes separately. **GUI synthetic:** `SkillLoadDiagnosticsPanel.test.tsx` renders injected rows. Diagnostics report observable decisions, not hidden model reasoning. |
| Draft vs installed and trigger tests | `refact-skills/tests/fixture_eval.rs`, `skill_author_offline_compares_unsaved_draft_against_independent_snapshots`, `skill_author_live_request_is_text_only_and_asserts_literal_output`, `SkillAuthorEditorTests.test.tsx`. The live test exercises request/scoring without a live model; no guarantee a provider follows a trigger prompt. |
| MCP static manifest (Refact-specific) | `mcp_skills_discovers_metadata_only_and_reads_same_manifest_on_demand`, `mcp_skills_denies_ineligible_servers_and_rejects_changes_and_reconnects`. Live trust depends on the actual configured server/origin; browser access is not equivalent to trusted local slash origin. |

### Trust review: checks to preserve

- `skill_sources` parses locators and enforces HTTPS/private-address/redirect policy independently of `skill_review`. A listing, cache hit, parsed pack or source label is not trusted code or audit evidence.
- `skill_review` stages the exact selected tree/revision/digest and checks the destination baseline before atomic publish. `temporary_skills` binds an immutable snapshot to chat/project/checkout and a lifetime; Save uses that snapshot, never a refetch. Tracked update instead resolves the recorded origin and requires a new review. Neither operation grants tools or task/worktree authority.
- `python_tool/skill_tools` binds only eligible top-level Code Mode; it rechecks exact grant/pack/entrypoint and current scope/lifetime at dispatch. Tool approval is independent and not cacheable. `tools_list` excludes that namespace from native execution even after alias resolution. In composition, ordinary tool policy remains the existing ceiling intersected with active restrictions; adding prompts neither reassigns custody nor grants permissions.

### Remaining joined-flow gates

| Required join | Verified boundary and remaining fixture or fix |
| --- | --- |
| Approved public catalog → exact registry ID → inspect → stage → install or temporary enable | **NOT RUN.** The daemon proves person-only denial before registry transport; fake adapters prove successful metadata separately. Needs a permitted owned registry fixture that returns the exact origin/ID and serves that candidate through the normal source and approval paths. Do not use the public service in this lane. |
| Ordinary web lead or direct arbitrary HTTPS raw/ZIP → inspect → install/enable; on-wire HTML/unsafe redirect refusal | **NOT RUN.** Owned SearXNG returns an exact HTTPS lead that the resolver must refuse as private. Raw/ZIP/HTML parsing and redirect decisions are off-wire. Needs a permitted owned, public-routable HTTPS fixture with raw, ZIP, HTML and unsafe-redirect responses; do not waive address, redirect or TLS checks to use loopback. |
| Temporary enable → guarded call → Save → tracked update after restart, by origin | **Workspace: verified** in the [SK-58 daemon run](#sk-58-workspace-save-and-tracked-update-across-restart): independent tool grant, real person-only `allow_once` echo, exact Save, daemon restart, fresh-chat isolation, and tracked cancel/approve. **Configured local Marketplace: partial.** Enable, separate grant, exact Save, daemon restart and tracked replacement are joined **without a call**; the guarded call before Save is **NOT RUN** for this origin. **Arbitrary HTTPS: NOT RUN.** This origin needs the permitted source fixture above. |
| Portable manual/model/auto/fork, assets and lazy Python in one worker | **PARTIAL.** Portable companion preservation, slash/model activation, path-based matching/preload, fork request/limits and daemon lazy dispatch have separate witnesses. Needs owned portable packs with an inert companion, disjoint manual/model/automatic triggers and a harmless bounded fork. Observe rendered input, actual fork/parent tool ceilings and the lazy call on the loopback wire rather than inferring them from discovery. |
| Two-skill authority and expiration | **PARTIAL.** Real worker coverage includes one tool pack, grant, person-only call and denial of both native dispatch forms; the two-pack name collision, child/non-Code-Mode refusal and stale/expired authority are separate engine tests. Needs two pure echo packs sharing a short tool name: verify that an ungranted sibling is invisible and cannot dispatch, grant both and distinguish the two qualified identities while refusing the unqualified short name, then show that expiry revokes only the expired snapshot and prevents its dispatch. Exercise expiry with a controlled test clock (the production snapshot lifetime is one hour; there is no Deactivate route). |
| Missing requirements, policy-blocked and unknown diagnostics | **Verified through the worker** for these reason classes and observed provider offer/selection; see [SK-56](#sk-56-scoped-worker-diagnostics). Provider-budget omissions through the same endpoint, diagnostics after restart, and packaged UI-to-worker rendering are **NOT RUN** in this probe. |
| Typed Review/Planner first send and repeat/resume | **Verified for existing-chat sends.** The [SK-54 daemon rerun](#sk-54-typed-review-and-planner-rerun) joins both typed workflows to normal HTTP sends, the missing post-`review_open` reply, two deliberate 503s and successful retries, and restart/reopen/follow-up with unchanged Review binding and Planner owner/epoch and no startup/bootstrap replay. The [SK-53 negative control](#sk-53-typed-workflow-daemon-reproduction) is retained below. This does not verify duplicate create behavior. |
| Duplicate typed create versus retrying an existing chat | **Do not conflate the two.** Review creation echoes `client_request_id` as correlation and allocates a fresh chat on each accepted create; Planner's create request has no operation ID and permits additional planners. The one-bootstrap test is not one-chat idempotency. If a lost create response must be safe to resubmit as the same logical create, that requires a server-side operation identity and recorded result on those routes; it is not the Compression operation contract. |
| Both Compression outcomes without Regenerate/Resume | **Verified at the engine and shared-client boundaries.** The engine owns the linked child's first reply; the client sends no chat command, and repeat of the same operation returns the saved child without replay. The engine also checks in-place application and planner custody refusal separately. A single client → daemon → analyzer/provider run is still missing: drive both buttons on a disposable project and capture source/child IDs, command traffic and provider requests against an owned endpoint. See [the continuation recovery contract](mode-retirement.md#simplify-transitions-keep-compression-and-custody). |
| Capability examples and native platform breadth | **PARTIAL.** Inventory, prompt bounds, on-demand reads and workflow materialization are executable; the coverage index does not execute every documented example. Per-example runtime fixtures and supported-platform atomic directory replacement tests are still needed. Packaged browser, IDE and live model checks are separate release gates. |

## Reproduction and observed runs

Use a committed checkout; record SHA and whether the engine is API-only. Run with the pinned Rust toolchain and lockfiles. API-only results do not validate packaged assets:

```sh
cd refact-agent/engine
cargo test --offline --locked --profile ci-test -p refact-skills -p refact-python-catalog -p refact-yaml-configs
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 cargo test --offline --locked --profile ci-test -p refact-lsp --lib -- --test-threads=1 skill_ skills compression continuation fresh_chat legacy_policy_resume checkout_roots_use_local_config_and_preserve_precedence v1_router_routes_each_domain_and_keeps_shared_layers
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 REFACT_DAEMON_E2E=1 cargo test --offline --locked --profile ci-test -p refact-lsp --test it -- --ignored --test-threads=1 daemon_serve daemon_skill
cd ../gui
npm ci --offline --no-audit --no-fund
npm run types
npm test -- --run --retry 0 skillsControls ComposerSkillsControl ChatContent.legacyHistory ComboBox useSkillsStatus SkillAuthorComparisonPanel SkillAuthorEditorTests SkillLoadDiagnosticsPanel StagedSkillReviewPanel extensionsMarketplace ChatForm Review Toolbar Compression setupModes
npm test -- --run --retry 0 src/components/Trajectory/TrajectoryPopover.test.tsx src/components/Trajectory/TrajectoryButton.test.tsx src/features/Settings/SettingsHub.test.tsx src/features/Settings/GeneralSettingsSection.test.tsx src/features/Settings/settingsRoutes.test.ts
cd ../..
python3 docs/marketplace-catalog/verify_fixtures.py
python3 -I -S refact-agent/engine/crates/refact-skills/builtin/workflows/check_workflows.py
```

### Earlier combined integration rerun

Clean source revision `256dd17958f620e458436d6f7921e0a145009c4e`, Linux, repository-pinned nightly (`2026-11-04`) and Node 22.21.1. These counts overlap where a focused rerun selects the same tests; they are not additive.

| Lane | Observed result |
| --- | --- |
| Focused crates | **161 passed**, including one doctest; exit 0. |
| API-only engine Skills gate | **117 passed**, 0 failed, 6,980 filtered out; exit 0 (`exec_8f8ba03a-dc21-4942-970d-5084f276e7b4`). This is the broad Skills-related filter, not every `refact-lsp` lib test. The planner independently observed **119 passed** on the same revision with two additional delivery-loss cases (`exec_bda7665d-ecb8-4e44-a26e-dceedb8567c6`). |
| API-only daemon/provider loopback | **3 passed**, 0 failed, 246 filtered out; exit 0, independently reproduced in a loopback-only namespace (`exec_91360076-9384-4df9-bdd0-41bef277b799`). `packaged_cli_daemon_serves_embedded_skills_without_installing`, `daemon_skill_marketplace_review_install_save_and_update`, and `daemon_skill_search_and_code_mode_tool_lifecycle`. The first test name refers to an embedded CLI inventory; this API-only build did not bundle a GUI. |
| GUI | Offline `npm ci` with lifecycle/postinstall and `npm run types` passed. **611 passed in 57 files** (`exec_704cfddb-997c-4a74-b5e9-76f913a1b17c`); the exact Settings/Compression command above separately passed **38 in 5 files**. With this conformance follow-up's assertion-only GUI patch, Toolbar, TrajectoryPopover, SettingsHub and TypeScript were rerun: **46 passed in 3 files**, types passed (worker `exec_a4c30531-3c63-41ef-b846-34ab806259d0`; independent offline rerun `exec_26d4fcc0-277f-44f8-88de-1e99e2aa8181`). |
| Offline data gates | `verify_fixtures.py`: **17 mock cases, 7 providers, 24 bundled source IDs**. `check_workflows.py`: **25 shipped mappings, 2 startup candidates**. Both exited 0. |

Historical negative controls remain relevant: the original temporary Skills route returned 404 with brace parameters under Axum 0.6. `95adfb112` corrects the route parameters. The earlier broad native run had **112 passed, 5 failed**; `ed99a518f` corrects committed-policy test setup, verifies the denied analyzer path positively, and covers two additional delivery-loss neighbors. The two Python compatibility bindings remain supported through existing scoped policy/approval paths; they were not removed with the GUI selector. The combined rerun resolves the five red fixture results without widening shipping policy.

### Independent reruns after landing fresh Compression

Both runs tested the exact committed revision `88b90a0f45898e8e841f1d7e4ca5fb512d011ebc` in a detached checkout under the repository's loopback-only offline runner. These focused native and GUI results do not supersede or add to the earlier broader counts; no daemon or packaged/live lane was rerun at this SHA for this evidence.

**API-only native** (`exec_2d899f72-de35-4059-936e-c9f5ed1047a4`, exit 0). From `refact-agent/engine`, with the coordinated warm `CARGO_TARGET_DIR`:

```sh
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 \
  python3 ../../tools/dev/offline_exec.py -- cargo test --offline --locked --profile ci-test -j 6 -p refact-lsp --lib -- \
  --test-threads=1 skill_ skills compression continuation fresh_chat legacy_policy_resume \
  checkout_roots_use_local_config_and_preserve_precedence v1_router_routes_each_domain_and_keeps_shared_layers d10_reconstruction_
```

**122 passed**, 0 failed, 0 ignored, 6,978 filtered out; 16.75s test time. This selection includes the three modern continuation checks, not every engine test.

**GUI** (`exec_96732617-1d4b-4b5a-8f00-5721bd4debea`, exit 0). From `refact-agent/gui` with Node 22.21.1:

```sh
CI=1 npm_config_update_notifier=false python3 ../../tools/dev/offline_exec.py -- /bin/sh -ec '
  npm ci --offline --no-audit --no-fund
  npm run types
  npm run test:no-watch -- --retry 0 --reporter=dot src/components/Trajectory src/components/Toolbar/Toolbar.test.tsx src/features/Performance/TrajectorySettingsPanel.test.tsx src/features/Settings/SettingsHub.test.tsx skillsControls StagedSkillReviewPanel extensionsMarketplace
'
```

Offline install and TypeScript passed; **98 tests passed in 9 files**, 0 failed, no retries. This shared-client fixture run did not launch a packaged GUI or connect it to the native continuation test.

### SK-48 focused daemon/provider-loopback run

Fixture code: `dbccc11d4c27576d991c3215460890ffdb519083` (no production changes). Linux, API-only daemon and owned worker, scripted OpenAI-compatible provider and SearXNG at `127.0.0.1`; no successful public catalog request, remote skill download, real model, or GUI. Run from `refact-agent/engine`:

```sh
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 REFACT_DAEMON_E2E=1 \
  cargo test --offline --locked --profile ci-test -j 6 -p refact-lsp --test it -- \
  --ignored --test-threads=1 --nocapture daemon_skill_search_and_code_mode_tool_lifecycle
```

The build used the coordinated warm `CARGO_TARGET_DIR`. Final output (`exec_67303dba-610f-4c0d-a32e-7b4a60462c15`, exit 0):

```text
running 1 test
test daemon_e2e::skill_code_mode::daemon_skill_search_and_code_mode_tool_lifecycle ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 248 filtered out; finished in 6.34s
```

Only the new focused test was run for SK-48; other rows retain their earlier witnesses, not new passes. Browser/live verification remains in [the release plan](live-smoke.md).

### SK-53 typed workflow daemon reproduction

Source revision `8bd5ff34be343a96a49046c76036bf4d0a672290`, Linux API-only daemon, owned Git repository and scripted OpenAI-compatible endpoint in a loopback-only network namespace. From `refact-agent/engine` (the build used the coordinated warm `CARGO_TARGET_DIR`):

```sh
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 REFACT_DAEMON_E2E=1 \
  python3 ../../tools/dev/offline_exec.py -- cargo test --offline --locked --profile ci-test -j 2 -p refact-lsp --test it -- \
  --ignored --test-threads=1 --nocapture daemon_skill_typed_workflows
```

**Known red reproduction** (`exec_f36fb906-f5bf-4e17-862d-cb1ec6bca25e`, exit 101, 0 passed, 1 failed, 249 filtered out). The broad `daemon_skill` filter above also selects it. This is a historical negative control; see the [SK-54 rerun](#sk-54-typed-review-and-planner-rerun) for the fixed result. Create one chat via `POST /v1/review-chats` and send `user_message` via `/v1/chats/:id/commands`, with `.refact/skills.yaml` set to `auto_trigger: off` and a harmless project skill named `refact-workflow-review`. The provider saw the canonical Review preamble once, not the shadow or catalog, and the trajectory already contained the `builtin_startup` pin at request arrival. This request preceded the Review binding; typed creation does not itself open a comparison. Return a single native `review_open` call for two local commits. The trajectory shows the tool's successful receipt, attached investigation checkout and `review.context`. The worker enters second-generation preparation, discards the empty assistant draft, and sends no second provider request. The exact binary reproduced this with **no 503** on that turn (`exec_35405531-1856-417f-a675-f9914a5ac584`, `exec_1f6a240b-5d71-4273-bd17-aaca3630518c`). The failing pre-dispatch guard was not proven; this is not a reason to relax dispatch policy.

An earlier fixture revision (`2e583a5f7c7182b74855bf74a7a57b4ba5cf4619`) observed one real 503 and one successful same-turn retry before binding (`exec_6026bf34-7d6b-4a50-bcc1-9f861fd47b53`, durable recovery `succeeded`, `retries_used: 1`); its overall test still failed at the post-tool request. The current fixture moves the 503 to a separate, already-bound Review turn because the recovery budget counts provider sends, including post-tool iterations. That bound retry, Planner's first wire/503 retry, both reopen/follow-up checks, and startup hook/bootstrap non-replay were not reached. No duplicate creates, packaged client, public endpoints, or real credentials were used.

### SK-54 typed Review and Planner rerun

Tested `b655f515cd157b9de234472c986147195b229570`, Linux API-only; the daemon and provider fixtures ran under `offline_exec.py` using the coordinated warm target. From `refact-agent/engine`:

```sh
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 REFACT_DAEMON_E2E=1 \
  python3 ../../tools/dev/offline_exec.py -- cargo test --offline --locked --profile ci-test -j 2 -p refact-lsp --test it -- \
  --ignored --test-threads=1 --nocapture daemon_serve daemon_skill
```

**4 passed**, 0 failed, 246 filtered out (`exec_7dc88944-d076-4219-b45b-7d16662e8960`, exit 0). This selected the embedded CLI inventory, configured local Marketplace, the pre-SK-58 workspace lifecycle, and `daemon_skill_typed_workflows`. The joined workflow made eight loopback provider requests (six before restart, two after), including the post-`review_open` request that SK-53 never sent and two separate 503s with successful retries. No startup/bootstrap replay was observed. Before the fix, Send receipt finalization advanced the trajectory version without changing the thread and left a ready Review continuation ticket stale. The fix preserves only a still-current ticket over that receipt-only increment; readiness and admission checks remain in force.

The planner independently replayed the stamped warm executables at the same clean detached SHA. From the root, with `CARGO_BIN_EXE_refact` pointing to the stamped API-only daemon, `RUST_MIN_STACK=33554432 REFACT_DAEMON_E2E=1 python3 tools/dev/offline_exec.py -- "$IT" --ignored --test-threads=1 daemon_serve daemon_skill` reproduced **4 passed**, 0 failed, 246 filtered out (`exec_4261950a-49ff-4dbf-9f84-9326b84547e1`, exit 0). The separate stamped native harness selection passed **149**, 0 failed, 6,952 filtered out (foreground, exit 0):

```sh
RUST_MIN_STACK=33554432 python3 tools/dev/offline_exec.py -- "$NATIVE" --test-threads=1 \
  skill_ skills compression continuation fresh_chat legacy_policy_resume \
  checkout_roots_use_local_config_and_preserve_precedence v1_router_routes_each_domain_and_keeps_shared_layers \
  d10_reconstruction_ readiness send_receipt_completion_preserves_only_a_current_review_ticket
```

These are overlapping selections, not counts to add to the original runs.

### SK-56 scoped worker diagnostics

The Linux probe used the existing release binary stamped `88b90a0f45898e8e841f1d7e4ca5fb512d011ebc`, from clean `d4cab5a3d217a3b1cfec9436b7ab2ea8278b9da2` (docs and test attachment changes only between the stamps). From the repository root, with the owned probe and stamped binary paths:

```sh
python3 -I -S tools/dev/offline_exec.py -- python3 -I -S "$PROBE" "$BINARY"
python3 -I -S tools/dev/offline_exec.py -- python3 -I -S "$PROBE" "$BINARY" --provider
```

Static worker probe `exec_8d5e0b1b-1851-4e88-9325-56ef737bfb35` and provider probe `exec_b58a433b-2f09-4169-be91-4b46e7bf3d00` each exited 0; the planner independently reran `--provider` at the same clean detached checkout (foreground, exit 0). The scoped diagnostics returned HTTP 200 with exact reason codes `platform`, `slash_disabled`, and `not_observed`; wrong-project access returned 404 and private body markers did not appear. Two scripted loopback requests joined the metadata-only offer to diagnostics for `activation_requested`, `active_pin`, `no_activation_call`, and `instructions_in_request`. Provider-budget omissions, diagnostics across restart, packaged browser, and live models were not covered.

### SK-58 workspace Save and tracked update across restart

Tested fixture `4e761e2a59ffaa2560e0955bfd4238e7b6dddad4` on Linux with the API-only daemon, an owned workspace, and scripted provider and SearXNG fixtures in the loopback-only namespace. From `refact-agent/engine`, with the coordinated warm `CARGO_TARGET_DIR`:

```sh
RUST_MIN_STACK=33554432 REFACT_SKIP_GUI_BUILD=1 REFACT_DAEMON_E2E=1 \
  python3 ../../tools/dev/offline_exec.py -- cargo test --offline --locked --profile ci-test -j 2 -p refact-lsp --test it -- \
  --ignored --test-threads=1 --nocapture daemon_skill_search_and_code_mode_tool_lifecycle
```

**1 passed**, 0 failed, 249 filtered out; 18.40s test time (`exec_12cc6b9d-65ff-4592-90bb-15e045196f8d`, exit 0). After a separate grant and real person-only `allow_once` echo, the fixture changes the workspace source before Save, then restarts the daemon with the same project. The full saved file set and receipt bytes survive. In a new chat the old temporary body is absent on the provider wire, the temporary list is empty, the old grant request is refused, and the Python probe cannot discover or dispatch the old tool. An update named only by installed ID and scope follows the workspace receipt: cancel preserves every installed file and the receipt; approval installs the exact new file set, preserves the selector and installation time, and records the reviewed revision. This run does not exercise the guarded call with a configured Marketplace pack or any successful arbitrary HTTPS pack flow.

**Not run as live/platform evidence:** packaged GUI/controller, browser/IDE hosts, public registry and arbitrary HTTPS live lanes, paid/credentialed models, cloud/Cowork, non-Linux atomic exchange. The loopback models in provider-flow tests verify deterministic requests, not model quality or external service availability. Legacy-mode retirement and upgrade/rollback across client releases remain out of scope.
