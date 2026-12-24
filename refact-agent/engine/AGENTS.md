# Refact Agent Engine

Binary: `refact-lsp` — AI coding agent, HTTP + LSP server. Rust 2021 edition, async/tokio.

## Stack

Axum (HTTP), tower-lsp (LSP), tree-sitter extraction, SQLite + FTS5 (CodeGraph), lexical KnowledgeIndex, refact-codegraph, refact-codegraph-parsers, refact-codehealth, refact-codewiki, refact-git-intel, refact-python-catalog, refact-python-kernel (Monty), git2, headless_chrome, rmcp (MCP).

## Build

```bash
cargo build --release                    # binary at target/release/refact-lsp
cargo test --lib && cargo test --doc
bash tools/compile_bench.sh               # compile-time before/after benchmark
```

Release profile: `opt-level = "z"`, `lto = true`, `strip = true`. It does not configure `codegen-units`; the separate `ci-release` profile inherits release settings, then overrides `strip = false`, `lto = "thin"`, and `codegen-units = 16`.

The `ci-test` profile inherits `dev` with debug info and incremental compilation disabled for CI tests.

Dev profile keeps workspace crates debuggable but optimizes CodeGraph's parser and SQLite dependencies with `[profile.dev.package.*] opt-level = 3`: tree-sitter core, every tree-sitter grammar crate, `tree-sitter-language`, `rusqlite`, `tokio-rusqlite`, and `libsqlite3-sys`. This makes `target/debug/refact-lsp` indexing close to release speed for parse-dominated cold indexes; the first dev build is slower because these dependencies compile optimized, and the shared sccache setup mitigates repeated work across worktrees.

`cargo build` and `cargo run` rebuild and embed GUI assets when Cargo runs the build script; unchanged ordinary dev builds use conventional Cargo freshness, not per-invocation GUI integrity validation. Release and `REFACT_USE_PREBUILT_GUI=1` builds retain forced validation on every invocation. `REFACT_GUI_ALWAYS_BUILD=1` forces a dev refresh (unsetting it triggers another rebuild); use it for newly created root GUI config files, new VITE_* environment names or mtime-preserving changes. `REFACT_SKIP_GUI_BUILD=1` takes priority and skips GUI refresh/validation only for API-only developer builds. See `build_support/GUI_ARTIFACT.md` for prerequisites and freshness limits.

Run `python3 tools/fn_size_report.py` to list the largest non-test Rust functions. This report is advisory only, not a check or CI gate. Splitting the largest async functions cut cold root-crate compile time by only 1.6%; incremental checks were usually 13–22 s, with the clearest win editing inside a 677-line `#[async_trait]` method (21.7 s → 14.2 s).

### Worktree delivery

Run checks in the worktree before landing its changes. `merge_worktree` squash-merges a worktree into the local `main` branch; it does not publish anything. Push separately afterward with `git push origin main`.

The chat worktree tools are `worktree_create` and `worktree_merge`. Use shell Git in the source worktree to merge target changes, resolve and stage conflicts, and commit before verification and landing. The optional native synchronization panel is not required and its journal does not gate ordinary Git or worktree landing. Ordinary same-project chats need not be the checkout's original creator.

## Architecture

`GlobalContext` (`Arc<ARwLock<GlobalContext>>`) is the central shared state. HTTP server (Axum) and LSP server (tower-lsp) both hold a reference. Background tasks (workspace file watcher, CodeGraph indexer, git shadow cleanup, knowledge graph, trajectory memos, agent monitor, OAuth refresh) are spawned via `start_background_tasks()`. Workspace indexing is routed through `indexing_routing.rs`: source-code files go to CodeGraph, while memory-plane paths are excluded from the source index. Knowledge and trajectory retrieval operate locally over persisted data.

### Source Layout

```
crates/
  refact-codegraph/          — SQLite graph store, FTS retrieval, graph analytics, security scan helpers
  refact-codegraph-parsers/  — tree-sitter extractors and framework detection
  refact-codehealth/         — deterministic code health, biomarkers, duplication, coverage trends
  refact-codewiki/           — code-map/wiki selection and link graph helpers
  refact-git-intel/          — churn, coupling, blame, provenance, change-risk signals
  refact-python-catalog/     — effective tool catalog to Python bindings and type descriptions
  refact-python-kernel/      — Monty worker, framed protocol, HostFs, client and snapshots
  refact-agents-rt/          — background-agent runtime: launching, resuming, monitoring and closing agents (`agents::{spawn, monitor, progress_monitor, lifecycle}`), the agent and task-board tools built on it (merging and restarting task agents, A/B variants, background-agent controls, peer messaging, waiting for task agents) and their tests; re-exports core's `agents` and `tools` so the crates above use one path; depends on refact-lsp, which keeps the agents' state, the runtime pieces its own code calls and the LLM sub-call engine (`subchat`) and reaches the runtime through `src/wiring/agents.rs`; installed by `refact_agents_rt::install()`
  refact-integrations-rt/    — integrations: MCP (clients, OAuth, prompts, skills, interactions, marketplace, config sharing, LiteLLM MCP gateway), the browser runtime, controller and project shell, cmdline tools and services, notifiers, buddy operator MCP resources, their HTTP routes and the browser event-bus topics; depends on refact-lsp, which reaches it through `src/wiring/integrations.rs`; installed by `refact_integrations_rt::install()`
  refact-buddy/              — Buddy (actor, jobs, observers, chat reactions, supervision mandates, operator store), organization, trajectory memos, Buddy's tools, HTTP routes and event-bus topics; depends on refact-lsp, refact-integrations-rt and refact-buddy-core, reached from core only through `src/wiring/buddy.rs`, installed by `refact_buddy::install()`
  refact-features/           — review (workspace, readiness preflight, launch rules), supervised apps and the cron/automation scheduler, with their HTTP routes, event-bus topics and tools; depends on refact-lsp (its tests also on refact-integrations-rt and refact-agents-rt); core reaches it through `src/wiring/features.rs` (state in `src/wiring/slots.rs`), its routes register through `wiring::http` and its topics are validated and started through `wiring::features`; registered by `refact_features::install()`
  refact-tools/              — builtin tool implementations (tree/search/AST, web/browser/design, subagent, knowledge and trajectory search, task board, agent inspection, team, metrics and disagreements, MCP management) and the builtin tool factory (it builds the review, app and schedule tools from refact-features); depends on refact-lsp, refact-agents-rt, refact-integrations-rt, refact-features and refact-buddy, registered by `refact_tools::install()`
  refact-server/             — the engine's HTTP server and entry points: the HTTP API handlers (`http/routers/v1/*`) and their routes, server start and mDNS, the event-bus topic producers and broker endpoints (`event_bus/`), the LSP server (`lsp.rs`) and `run_engine`/`run_with_cmdline`/`run_foreground_workspace`; above refact-tools, registered by `refact_server::install()` (routes through `wiring::http`, event bus through `wiring::server`)
  refact-app/                — binaries (refact-lsp, refact, mcp_echo_server, concurrent_chat_bench), daemon, CLI dispatch and the Rust `tests/it` harness; depends on refact-lsp, refact-agents-rt, refact-integrations-rt, refact-features, refact-buddy, refact-python-tool, refact-server and refact-tools
src/
  lib.rs               — refact-lsp library root (the worker's entry points live in refact-server)
  host/                — host utilities shared by the worker and the daemon (locks, paths, logging, auth tokens, worker-forward headers)
  global_context.rs    — SharedGlobalContext, command-line flags, shared CodeGraph handles
  http/                — the router assembly (`make_refact_http_server`, `make_v1_router`), GUI/build-info handlers, and the route sets whose handlers live in core (chat, trajectories, tool jobs, task chats, providers, browser settings); refact-server, refact-features (review, apps, scheduler) and refact-integrations-rt register the rest
  workspace_roots.rs   — the workspace-root set edits the LSP, the HTTP folder handlers and the workspace-folder tool share
  chat/                — 22+ files, ~15K LOC (session, queue, generation, tools, trajectories, linearize, stream_core, etc.)
  llm/                 — LLM adapters (OpenAI, Anthropic wire formats), streaming
  tools/               — 50+ tools (file_edit/, search, codegraph analysis, web, shell, subagent, knowledge, tasks)
  codegraph/           — CodeGraph startup, persistent DB path, background queue drain, status
  codegraph/code_intel_api.rs — shared code-intel response structs + ToolJson envelope (HTTP + agent tools)
  indexing_routing.rs  — excludes memory roots and routes source files to CodeGraph
  providers/           — 15+ LLM providers (Anthropic, OpenAI, Codex, DeepSeek, Gemini, Groq, LM Studio, Ollama, OpenRouter, vLLM, xAI, Claude Code, custom)
  wiring/              — seams for the crates above refact-lsp (HTTP routes, Python tool, builtin tools, integrations runtime); `wiring/integrations/` also holds the integration config, MCP naming and MCP skill policy core reads directly
  knowledge_graph/     — petgraph DiGraph, builder/cleanup/staleness/query
  scratchpads/         — chat context and multimodality
  tasks/               — Kanban task board (planning/active/paused/completed/abandoned)
  caps/                — model capabilities resolution
  git/                 — Git operations and commit metadata
  yaml_configs/        — defaults for modes, providers, toolbox commands, prompts
  postprocessing/      — token-aware truncation and context-file prioritization
  agentic/             — commit messages, agentic edit flows
  wiring/              — registration seams for the crates above core (python, tools, integrations, agents, features, buddy, http routes, server) and the typed state slots of those crates (`slots.rs`); `run_engine` (refact-server) refuses to start while one is missing
  event_bus_core/      — event-bus hub, topic keys, change signals, the publish helpers core calls, chat admission and the task-bus access cache
  event_bus/           — project-key validation and the guarded `start` (refact-server's producers through `wiring::server`, review/apps/scheduler topics through `wiring::features`, Buddy's through `wiring::buddy`)
  client_state/        — client-state hub, caps/modes/indexing projections and their refresh workers (the unmounted SSE route is test-only in refact-server)
  supervision/         — live supervision authority: mandate grants guarding supervised chats, native jobs and edit scopes
  exec/                — unified exec runtime (PTY, spawn, registry, spill)
  ext/                 — extensions marketplace, hooks runner, competitor import
  at_commands/         — `@`-prefixed IDE commands (file, search, ast_definition, knowledge)
```

See [the staged crate-split plan](docs/crate-split-plan.md) for the target engine DAG, port boundaries, and migration sequence.

### Daemon upgrade safety

Daemon clients automatically replace a running daemon when its version is older. An equal-version executable-SHA mismatch is replaced only by a release build and only when `REFACT_DAEMON_NO_UPGRADE` is unset or empty; set `REFACT_DAEMON_NO_UPGRADE=1` to keep that daemon. Debug builds always keep equal-version hash mismatches, preventing local binaries from replacing an active developer daemon. Every actual replacement writes a warning naming the running daemon PID and address before shutdown.

`daemon_needs_upgrade_same_version_different_hash_upgrades` was inverted for debug builds because independently compiled local binaries commonly share a package version while having different executable hashes. The test continues to protect release hash replacement, opt-out behavior, and genuine version upgrades.

## Project browser shell

Only project runtimes start shell services. `refact-browser/src/shell/events.rs` owns the bounded event history and snapshots on `RuntimeOwnership`; callbacks publish with their captured connection epoch and never take the browser runtime mutex. `shell/mod.rs` pumps the existing browser-level CDP transport; `v1_browser_project/adoption.rs` owns single-flight tab setup, and `shell/journal.rs` holds only human action kinds and timestamps. Tab gates still serialize input and agent dispatch. Prompt responses bypass the gate: armed agent responses take priority; a viewer handles eligible prompts outside an agent batch, with the shell's prompt-specific fallback and timeout otherwise.

`v1_browser_project/shell/guard.rs` (in `crates/refact-integrations-rt`) guards project-browser routes; on the worker event bus (`/v1/event-bus`, `/control`, `/ack`) the same check only decides whether a caller may use browser topics (`browser.frame`, `browser.status`, `browser.selection`), while multi-user mode independently checks the caller and the scope of each topic. `shell/events.rs` in that router serves the shell SSE stream at `events/subscribe`. Browser status and frames are event-bus topics (`browser.status`, `browser.frame`); a `browser.frame` interest may carry `credits` (1..=4), and the hub serving the client then holds at most that many unacknowledged frame records until `POST <bus>/ack`, so slow links get the newest frame instead of a backlog. Frame payloads carry `owner_viewer_id`/`owner_epoch` for pane ownership; viewers announce themselves through `resize`/`input` and leave with `viewer/release`. Feature routing lives next to it: favicon; dialogs/auth; chooser/uploads; downloads; find/context menu/clipboard; and history. Matching modules in `refact-browser/src/shell/` own CDP hooks, activity and key support. `integrations/browser_shell/history.rs` owns the project history store; core tab, navigation, zoom and input routes remain in `v1_browser_project.rs`.

## Chat System

### Session State Machine

`SessionState` enum: `Idle`, `Generating`, `ExecutingTools`, `Paused`, `WaitingIde`, `WaitingUserInput`, `Completed`, `Error`.

### Modes

| Mode | Purpose |
|------|---------|
| `NO_TOOLS` | Plain chat |
| `EXPLORE` | Context gathering with quick tools |
| `AGENT` | Autonomous task execution, full toolset |
| `TASK_PLANNER` | Kanban board management |
| `TASK_AGENT` | Execute task cards |

### Event bus and multi-user access

`GET /v1/event-bus` opens an SSE stream. After `_bus.hello`, send desired interests to
`POST /v1/event-bus/control` with that connection ID; `POST /v1/event-bus/ack` returns
credits for topics such as browser frames. The daemon serves the project bus at
`/p/{project_id}/v1/event-bus`. A cursor is `(epoch, seq)` for one `TopicKey`. Recover
from a gap with a reset and snapshot for that key, not a global sequence increment.
`chat.thread` carries the chat snapshot and events; `history.list` is a separate projection.

`http::multiuser` resolves `RequestIdentity` once per request, including requests to
routes contributed by higher crates. Use the verified identity for creation, attribution
and access. Do not trust client-supplied author, owner, delivery or project fields. Carry
trusted attribution across asynchronous queues; task-local request state ends at the
handler. Keep provider signatures and unstamped history byte-stable.

- `refact-auth-core` owns the locked account store beside daemon configuration. Read
  mode and session together. Tests use temporary roots, not a developer's running server.
- Register method/template pairs in `refact-runtime-api::route_access` and topics in
  `event_bus::topic_access`. Enforce chat roots and tasks via `http::resource_guard` for
  path, query, body and source IDs. Per-member lists must filter before paging and must
  not reuse unfiltered deltas. Check identity and access again before delivery.
- Keep project grants (`.refact/access.json`) separate from trajectories. A public share
  is not a grant. Only the dedicated viewer route returns its bounded projection; never
  log link codes or session material. See [operator procedures](../../docs/multiuser.md).

Background process completion is represented by a hidden `event(process_completed)` message delivered through `MessageAdded`. If a future dedicated `ProcessCompleted` envelope is reintroduced, keep it additive to `MessageAdded` and document it in both engine and GUI AGENTS before clients depend on it.

### Commands

`POST /v1/chats/{chat_id}/commands` — queued processing.

Variants (Rust enum names; on the wire they are flattened JSON objects with `type` in snake_case): `UserMessage` (`user_message`; optional opaque `client_message_id` is bounded to 256 characters and echoed on the server message for optimistic-client reconciliation, while the server owns `message_id`), `SetParams` (`set_params`, payload under `patch`; `autonomous_no_confirm` bypasses confirmation gating and `auto_compact_enabled` controls automatic compaction), `SetGoal` (`set_goal`, `content` plus optional user-set `budget`; omitted/absent means unlimited), `SetGoalBudget` (`set_goal_budget`, `budget`, user command path only), `UpdateGoal` (`update_goal`, `note`), `GoalControl` (`goal_control`, `action: pause|resume|stop`), `UpdateMessage`, `RemoveMessage`, `TruncateMessages`, `RetryFromIndex`, `Abort` (`abort`), `ApproveTools` / `RejectTools` (combined as `tool_decisions` with `decisions: [{tool_call_id, accepted}]`), `RestoreMessages`, `BranchFromChat`, `RestoreFromTrajectory`, `ClearDraft`, `SetDraft`, `Regenerate`. All carry `client_request_id`; optional `priority` is accepted. Goal command types are shared in `refact-chat-api`; do not import similarly named Buddy conductor goal types.

### Delta Operations

`AppendContent`, `AppendReasoning`, `SetReasoning`, `SetToolCalls`, `SetThinkingBlocks`, `AddCitation`, `AddServerContentBlock`, `SetUsage`, `MergeExtra`.

### Message Flow

```
UserMessage → queue → prepare (system prompt, knowledge RAG, history limit) → linearize → LLM stream → StreamCollector → tool calls → loop
```

- **`linearize.rs`**: merges consecutive user messages, strips thinking blocks for LLM cache compatibility.
- **`stream_core.rs`**: `merge_thinking_blocks()` — deduplicates by (type,index) → (type,id) → (type,signature); signatures are opaque, latest-wins replacement.
- **`history_limit.rs`**: tool-call repair + history validation (`fix_and_limit_messages_history`) plus shared helpers: `compute_context_budget` (counts every message including plan roles, tool-call arguments, thinking blocks, ~1K tokens per image), `pressure_for_used_tokens` (70/85/95% → Low/Medium/High/Critical), `compress_duplicate_context_files` (keeps the `context_file` role on tool-answering messages so pairs stay valid). `CompressionStrength`: Absent/Low/Medium/High.
- **`prepare.rs`** `requested_output_tokens`: per-chat `max_tokens` and model-slot `max_new_tokens` win; otherwise the model's `default_max_tokens`, else `DEFAULT_OUTPUT_TOKENS` (32K) bounded by half the request window. Every value is clamped to the model's `max_output_tokens`. The GUI mirrors this default in `src/utils/tokenDefaults.ts`.

### Compression contract

Chat compression produces first-class chat messages and runtime status, not trailing instructions.

- `compression_report` is a visible message role for deterministic/reactive compression reports. It stores Markdown content plus `extra.compression_report = { kind: "chat_compression_report", context_files_removed, context_messages_dropped, tool_results_truncated, tokens_before, tokens_after, estimated_tokens_saved, reduction_percent }`, uses `summarization_tier: "tier2_reactive"`, and is preserved by model-switch/new-thread sanitization.
- Automatic and manual trajectory compression must share `build_compression_report_message()` (or the fingerprinted variant) and `insert_compression_report_at_boundary()`. The helper inserts the report at the earliest affected boundary while staying after the entire leading control prefix (`system`/`event`/`goal`/`plan`) and after the first user when present, and never between an assistant's tool calls and their results. Report equivalence for idempotent removal is decided by the stable `op_fingerprint` when both reports carry one (`compress_in_place` hashes options + affected ids); fingerprint-less legacy pairs still compare by metrics, and mixed pairs are never equivalent.
- Runtime compression status is carried on both `ChatSession` and `RuntimeState` as `is_compressing`, `compression_phase`, and `compression_reason`, and is emitted through `RuntimeUpdated` and snapshots.
- Active compression phases are `checking` and `running`; terminal phases are `applied`, `skipped`, and `failed`. Active phases must set/keep `is_compressing` consistently, while terminal runtime transitions clear stale active phases and preserve already-terminal phase/reason metadata.
- Segment summarization writes compressed assistant messages with `extra.compression.kind === "llm_segment_summary"`; these summaries remain visible UI artifacts and are excluded from repeated summarization by source metadata.
- The proactive per-iteration gate (`proactive_gate_quiet`) is event-silent: routine skips below the effective `auto_compression_cap`, with no eligible segment, or while another attempt is active record `compression_phase`/`compression_reason` on the session without emitting `RuntimeUpdated`, so the GUI indicator does not blink every generation round. New chats resolve `auto_compression_cap` to `DEFAULT_AUTO_COMPRESSION_CAP_PERCENT` (60%) of the smallest known model/request window, and the gate treats an absent cap the same way (`ThreadParams::effective_auto_compression_cap`); an explicit positive cap wins, bounded by the request window, and an explicit zero leaves only the window. Subagent children never copy the parent's absolute cap: the default resolves against the child's own launch window in `stateful_thread_from_config`, and the `subagent` tool's `auto_compression_cap_percent` (10–100) sets an explicit share of that window instead. Stateful subagent runners apply the same cap proactively (`maybe_auto_compact_subchat`, before each model step): the latest reply's provider usage (its own request only when discarded retry attempts were billed onto it, `subchat_request_context_tokens`) plus a local estimate of later messages is compared with the live child thread's effective cap for the runner's refreshed request window (`refresh_context_window_for_thread` normalizes a resolved model like request preparation, so an unknown model window uses the fallback instead of a raw or stale cap). The rebuild targets the cap, carries the child's unanswered input (deliveries, tool results with their calling reply, the latest user turn) verbatim at the end of the report payload, and runs at most once per reply; if the first reply after a compaction is still above the cap, the next one waits until the context has grown by half the cap. The reactive context-limit compaction remains the fallback. Forced reactive compression keeps full Checking/Running/terminal event emission.
- The proactive gate measures the post-linearize provider-visible next request: the local estimate counts the frozen system prompt and tools once, the history, and the output reserve. Fresh provider input usage anchors the request that produced the latest assistant message, while the selected provider/model tokenizer counts that assistant output and later user/tool growth. The gate compacts when either measure reaches the effective cap: the anchored measure can raise the local estimate (provider-only input such as preserved reasoning, or denser provider tokenization) but never lowers it, and the tokenizer-less fast path may skip only when the local bound and, with fresh usage, the anchored bound are both below budget. The tokenizer-less fallback counts `count_text_tokens` (~chars/3.5) — never raw byte length — so a below-cap chat is never rebuilt because bytes were mistaken for tokens. `ChatSession.provider_usage_stale` is set by every compression apply path, history edit and `reset_compaction_runtime_state`, then cleared only when the next successful generation's own reply (matched by message id) reports provider input. `ChatSession.provider_usage_confirmed` starts false for new and restored sessions and follows that same reply, so usage restored from disk, older than an unmetered reply, or stale never anchors the gate.
- `rebuild_session` budgets the rebuilt context from a usable frozen request prefix (`budget_prefix_is_usable`: schema 1, non-empty system prompt, and `tools_canonical` that is a JSON array). An absent or unusable prefix (first use, legacy chats, repaired transition chats with `system_prompt: null`, non-array tools) gets a local-only replacement built from the reserved tool catalog and the mode system prompt; `payload_request_cap` rejects unusable prefixes as `incomplete frozen request prefix` instead of reporting a missing system prompt.
- Reconstruction reports carry `metrics` (`messages_before`, `messages_after`, `tokens_before`, `tokens_after`, `estimated_tokens_saved`, `reduction_percent`) computed by `validate_output`; the GUI renders them on the `Context rebuilt` report card while it is collapsed.
- Quiet compression status writes (`set_compression_status_quiet`) never mutate state while another reserved attempt is active, and `compression_attempt_active` treats attempts older than 15 minutes (`compression_attempt_started_at_ms`) as stale so an aborted/cancelled summarizer cannot wedge `is_compressing` forever.
- Source-preserving summary suppression is id-membership-based at linearize time: a summary's `summarized_source_message_ids` suppress exactly the present source messages with those ids, minus `preserved_source_message_ids`; `user`/`system`/`plan`/`goal` roles and `Never`-exempt messages never suppress, and exempt `event` roles (every subkind except DropOnAge ones like `mode_switch`/`tick`) always stay on the wire even when listed as summarized sources — segment collection also refuses to put them (or any message already covered by an active summary) inside a new segment. The stored `source_hash` is diagnostic metadata and never gates suppression: engine-side compaction legitimately mutates sources in place after summarization, and a hash gate would silently disable compression exactly when the context is under pressure. When sources are not fully present (handoff/branch flows carry summaries without their sources on purpose), the summary stays visible as carried context and absent ids simply suppress nothing. `remove_message`/`truncate_messages` invalidate referencing summaries like `update_message` does (in-thread orphans are removed at mutation time), new-thread/model-switch sanitization recomputes summary + report `source_hash` over the fully-present sanitized sources.
- Preserved tool/diff results expand to their whole call group at summary build and metadata refresh time (`expand_preserved_call_groups`): the calling assistant plus every sibling result answering its calls join `preserved_source_message_ids`, so wire suppression never orphans a preserved tool result (an orphaned result keeps a dangling `tool_call_id` and history repair silently drops it — observed as data loss in field trajectories). Preserved `context_file` results whose call is suppressed are instead detached (`tool_call_id` cleared) at linearize time.
- Candidates below `MIN_SOURCE_TOKENS_FOR_COMPRESSION` (2K), or larger than the summarizer's own input budget (`summarizer_input_budget_tokens`), are skipped. A summary must save at least 256 estimated tokens and 90% of its effective source. Insufficient spans are remembered per session, while every provider attempt records and durably saves both source-specific and episode-wide ten-minute cooldowns before dispatch; a failed save prevents the provider call, and successful application clears only the source hash. Explicit edit/remove/truncate/replace operations clear cooldowns because the source graph changed. Privacy provenance keeps every distinct file record, with stable HashSet-backed deduplication.
- Applied report + summary pairs are emitted immediately as `MessageAdded` events (plus the final snapshot), so reports stay visible even if a later pass aborts.
- One compression episode makes zero or one provider call against the largest budget-fitting eligible candidate and accepts it only when effective reduction is at least 90%. The compression-specific subchat disables context-limit, empty-choice, forced-final, and wrap-up retries, and the episode cooldown prevents immediate follow-up calls against another candidate. Candidates never include sources already covered by an active summary, spans must contain summarizable text, and post-await application revalidates every source ID/hash. The per-attempt abort token is propagated into the summarizer subchat; invalidating ownership cancels provider work. Context-limit recovery allows one LLM compression; if the retry still overflows, it may apply one deterministic full sweep before final failure.
- `compress_duplicate_context_files` treats a newer attachment of the same path with the same line range as superseding older copies (the file may have changed); across different ranges the largest copy still wins, with newer preferred on size ties. Wire preparation (`fix_and_limit_messages_history`) relocates stray tool results to sit contiguously after their assistant call, and history validation rejects results separated from their call by a `user`/`assistant`/`system` barrier.
- Forced context-limit compression that still cannot apply appends a visible `event(system_notice, "chat.summarizer")` whose content starts with `Context compression failed:`; context-overflow threads must never fail without a visible explanation. Every owned forced-skip path appends the notice (auto-compact disabled, busy session/draft pending, pending tool calls, no eligible segment, insufficient savings); only the attempt-already-active path stays silent because the owning attempt reports its own outcome.
- Provider length stops (`finish_reason: length`-class) are auto-recovered in `maybe_recover_after_length_stop`: empty/near-empty outputs (e.g. reasoning ate the budget) drop the dead-end assistant message, boost `max_new_tokens` once via `pending_max_new_tokens_boost` (16K, only when the user has not set `thread.max_tokens`), append a `cd_instruction` marker (`length_stop_continue`), and retry; partial cuts append a continue instruction and retry. The marker bound is checked **before** any compaction and is authoritative: recovery is bounded by marker count per user turn (max 2), every retry — including compaction-driven retries on the user-`max_tokens` partial path — appends a marker, and exhaustion appends a visible ui-only error without running compaction. High-pressure empty stops still trigger forced compaction first when the budget allows.
- Editing a message via `update_message` removes any segment summaries (and their reports, matched by `source_hash`) whose `summarized_source_message_ids` reference the edited message, so stale summaries never keep suppressing changed sources.
- `compression_report` never reaches the provider wire: prepare filters it, linearize drops it, and `render_extra::is_context_role` excludes it; the role is GUI-only.
- Compressed/truncated tool previews and public summarization failure text must redact sensitive values before truncating or persisting preview text, so split secrets cannot leak through length caps.
- Manual trajectory compression must follow compression placement, report-deduplication, memory-path detection, redaction, path-preservation, and provider-order tool-call cleanup rules. It only mutates the selected modifiable prefix; preserved and active tails remain byte-identical except for insertion of the current compression report at the boundary.

### Hidden message roles

The chat thread can contain hidden internal roles that are stored in trajectories and SSE snapshots but are not rendered as normal chat turns:

| Role | Stored shape | Purpose | GUI default |
|---|---|---|---|
| `event` | `extra.event = { subkind, source, payload }` plus human-readable `content` | Internal facts such as mode switches, tool decisions, plan deltas, goal deltas, goal pursuit, cron fires, process exits, ticks, verifier reports, and notices | Hidden from normal transcript; shown in EventLog except `plan_delta`, `goal_delta`, and `goal_pursuit` |
| `goal` | `extra.goal = { mode, version, created_at_ms, supersedes, active, status?, budget, progress?, attempts?, events?, transferred_from?, transferred_to?, truncated?, original_chars? }` plus Markdown `content` | Single install-once base goal; body is capped at 96KB (`MAX_GOAL_BODY_CHARS`) and owns the active goal projection | Hidden from normal transcript; projected into `Snapshot.goal`, runtime goal fields, and GUI TaskProgressWidget |
| `event(goal_delta)` | `extra.event = { subkind: "goal_delta", source, payload: { seq, truncated?, original_chars?, kept_chars?, at_ms? } }` plus Markdown `content` | Append-only goal updates; note content is capped at 16KB (`MAX_GOAL_DELTA_CHARS`) | Hidden from normal transcript and EventLog; merged into the synthesized goal/get_goal |
| `event(goal_pursuit)` | `extra.event = { subkind: "goal_pursuit", source, payload: { kind, at_ms?, gaps?, account_progress? } }` plus human-readable `content` | Internal pursuit facts such as verifier verdicts, re-arm gaps, monitor nudges, quiescence pauses, budget stops, and transfer notices | Hidden from normal transcript and EventLog; contributes to `GoalSnapshot.events` and TaskProgressWidget history |
| `event(mode_switch)` | `extra.event = { subkind: "mode_switch", source, payload: { from, to, reason, diff } }` plus human-readable `content`; `diff` carries resolved tool additions/removals (full counts and at most 20 names each), system-prompt and tool-confirm changes, integration/MCP/subagent permission deltas, and editing/dangerous-command auto-approval deltas | Explains the effective policy transition without changing the legacy `{ from, to, reason }` fields; `diff.resolved` is false only when either mode cannot be resolved | DropOnAge; hidden from normal transcript and EventLog |
| `plan` | `extra.plan = { mode, version, created_at_ms, supersedes, truncated?, original_chars? }` plus Markdown `content` | Single install-once base plan; body is capped at 96KB (`MAX_PLAN_BODY_CHARS`) | Hidden from normal transcript; latest shown in PlanBanner |
| `event(plan_delta)` | `extra.event = { subkind: "plan_delta", source, payload: { seq, summary?, truncated?, original_chars?, kept_chars? } }` plus Markdown `content` | Append-only plan updates; note content is capped at 16KB (`MAX_PLAN_DELTA_CHARS`) | Hidden from normal transcript and general EventLog; merged into PlanBanner/get_plan |

`EventSubkind` serializes in snake_case. Current subkinds:

| Subkind | Typical source | Compression rule |
|---|---|---|
| `mode_switch` | `chat.session` | DropOnAge |
| `tool_decision` | `chat.session` | PreserveWindow |
| `ide_callback` | `ide.bridge` | PreserveWindow |
| `process_completed` | `exec.registry` | KeepRecentN |
| `cron_fire` | `scheduler.cron` | KeepRecentN |
| `tick` | `tool.sleep` | DropOnAge |
| `summarization_marker` | `chat.summarizer` | PreserveAnchor |
| `verifier_report` | `chat.verifier` | PreserveWindow |
| `cancellation_note` | cancellation paths | PreserveAnchor |
| `system_notice` | assorted internal emitters | PreserveAnchor |
| `plan_delta` | `tool.update_plan` | Never |
| `goal_delta` | `tool.update_goal` / `chat.command.update_goal` | Never |
| `goal_pursuit` | `chat.goal_verifier` / `chat.goal_monitor` / transition helpers | PreserveAnchor |

Compression rules live in `crates/refact-chat-history/src/compression_exemption.rs`: `plan`, `goal`, `event(plan_delta)`, and `event(goal_delta)` are `Never` and must never be compressed, truncated by compression, or dropped; `event(goal_pursuit)` is `PreserveAnchor`; non-event/non-plan/non-goal roles are `PreserveAnchor`; unknown event subkinds default to `PreserveAnchor`. Keep the table above in sync when adding a subkind.

Wire mapping rules: provider adapters must never send literal `event`, `goal`, or `plan` roles. Normal `event` lowers to provider-visible user context with structured `<event subkind="..." source="...">` framing. Base `goal` lowers as `<goal mode="..." version="...">...` and must appear before `<plan>` whenever both are present; `event(goal_delta)` lowers as append-only `<goal-update seq="...">...` blocks. Base `plan` lowers as `<plan mode="..." version="...">...`; `event(plan_delta)` lowers as append-only `<plan-update seq="...">...` blocks. This keeps cached base goal/plan bytes stable while still exposing synthesized current goal and plan text to the model. `event(goal_pursuit)` remains a generic event block. Preserve Anthropic thinking/signature block order across hidden-role lowering.

### Goal-owned planning

`set_goal({content, criteria?, plan?: {content}, push?})` installs one goal owned by the current chat or task. `update_goal({note?, plan?: {content} | {note}, push?})` requires at least one change: `plan.content` installs an absent plan and `plan.note` appends an update. Existing approved bases are not rewritten. `get_goal({include_history?})` returns the goal, owner/revision, nested plan projection and optional full histories. `validate_goal` checks the outcome and explicit criteria, not whether every plan step was followed.

The plan base lives under goal metadata; updates use `event(goal_delta)` with `payload.target = "plan"`. Outcome deltas exclude plan-targeted notes. Shared types and deterministic bounded projections live in `refact-chat-api`; full history is retained even when old deltas are folded for context budgeting. Legacy `plan`/`plan_delta` messages remain readable for historical import/display only; standalone plan tools are not callable.

A task's canonical control history, ledger and revision live in `goal.json`. Planner chats attach through the board controller rather than owning independent copies. Other task artifacts and document/memory APIs remain intact. Newly created planning-only goals are owned but paused until explicit user approval. Import preserves existing goal status, budgets, progress and source history; ambiguous authority is reported, never guessed. Loading old data does not itself authorize pursuit.

### Goal pursuit contract

`GoalSnapshot` fields are `content`, `version`, `active`, `status`, `budget`, `progress`, `attempts`, `events`, `transferred_from`, and `transferred_to`. `active=true` means ownership, not current execution; pursuit is allowed only when `active && status == Active`. `GoalStatus` serializes as `active`, `verifying`, `paused`, `completed`, `stopped`, `budget_exhausted`, `no_progress`, or `transferred`.

`RuntimeState` and `RuntimeUpdated` mirror `goal_active`, `goal_status`, `goal_turns_used`, `goal_tokens_used`, and `goal_no_progress_turns`. `Snapshot` carries `goal: Option<GoalSnapshot>`. `ChatCommand::{SetGoal, SetGoalBudget, UpdateGoal, GoalControl}` mutates the hidden messages/projection through the queue and persists trajectories. GUI command dispatchers send `set_goal`, `set_goal_budget`, `update_goal`, and `goal_control`; budgets are user-set only, while the `set_goal` tool remains unlimited.

Verifier-on-done gates finish-like tools (`update_goal` with `completion`, and `agent_finish`) before the session reaches `Completed`. Active goals move to `verifying`; the verifier runs in a cache-reusing fork of the parent chat with one hidden verification prompt. `GOAL: MET` records an attempt, emits `event(goal_pursuit, kind=verified)`, marks the goal `completed`, and then completes the session. A board card worker (`agents` task role with a card, not a native child or trace) whose `update_goal(completion)` passes with no stop requested in the same step instead stays `Idle` and gets a waking `chat.card_finish` system notice asking its next turn to call `agent_finish`; because the session is not `Completed`, admission synchronization parks its run instead of ending it. `GOAL: UNMET` or an inconclusive verifier records gaps, emits `event(goal_pursuit, kind=verification_gaps, account_progress=true)`, counts a no-progress turn, re-arms the goal as `active`, and enqueues priority `Regenerate` without emitting a completed runtime or Buddy event. Re-arm is capped: once `progress.no_progress_turns` reaches `QUIESCENCE_NUDGES` (3) the unmet verdict stalls instead (`GoalVerificationApplyOutcome::Stalled`), the session completes, and the goal stays `active` for later pursuit. Verifier infrastructure failures (model/auth/network, cache-guard pause) never fabricate an UNMET verdict: `handle_verifier_failure` restores `verifying → active`, emits `event(goal_pursuit, kind=verification_blocked)`, sets a 5-minute backoff (`goal_verification_blocked_until_ms`, persisted in `TrajectorySnapshot` and restored on load), and the gate returns `VerificationUnavailable` so the session completes without a Regenerate storm. The `validate_goal` tool shares the same failure handler, so manual validation failures also arm the backoff instead of allowing immediate retry hammering. A `goal_control stop`/`pause` issued during in-flight verification is preserved by the verdict application (held status) and never silently re-armed. Stale `verifying` snapshots heal to `active` (or `paused` when unowned) in the trajectory load clamp so a crash mid-verification cannot wedge the goal. Verdicts additionally apply only while the parent `trajectory_version` still matches the verification fork (`apply_goal_verdict_guarded`, shared by the completion gate and `validate_goal`); if history changed mid-verification (queue command, edit, or compaction) the verdict is discarded as `Superseded` and the goal re-arms from `verifying` to `active` for a fresh verification.

The goal monitor nudges stalled active goal owners with hidden `event(goal_pursuit, kind=nudge, account_progress=true)` events and priority regeneration. The default nudge cooldown is 30s (`default_goal_budget_cooldown_ms`); non-explicit persisted budgets with the legacy 1.5s cooldown and no hard limits migrate to the new default on load. Consecutive nudges with no intervening messages coalesce into the existing tail nudge event instead of appending a new one: the payload gains `count` and `last_at_ms` while `at_ms` keeps the first fire. Nudge cadence uses escalating backoff gated by `progress.no_progress_turns`: the effective cooldown is `cooldown_ms << min(no_progress_turns, 8)` capped at 5 minutes, so a healthy stall (`no_progress_turns == 0`) keeps the base cadence while an idle/blocked goal backs off. After `QUIESCENCE_NUDGES` (3) consecutive no-progress nudges an active goal whose no-progress budget is unlimited (`budget.no_progress_turns` is `None`/`0`) goes quiescent: the monitor stops nudging, keeps `status = Active` (never auto-terminal for unlimited budgets), and emits one idempotent `event(goal_pursuit, kind=pursuit_quiescent)` per quiescent episode. When a generation ends in a non-retryable `ContextTooLarge` that compaction could not clear, `goal_monitor::mark_goal_blocked_on_context_limit` forces this same stop immediately (unlimited budgets stay `Active` but quiescent; finite no-progress budgets become terminal `no_progress`), so the chat stops auto-regenerating into the same wall and resumes on the next user message; it raises the counter through `goal_note_no_progress_turn` (ledgered `no_progress_noted` ops) and, for finite budgets above the quiescence floor, appends an explicit `status_changed(no_progress, "context_limit")` so replay and the verification CAS guard both observe the block. Quiescence re-arms on real agent progress (`goal_record_progress`) or when a genuine `ChatCommand::UserMessage` resets `no_progress_turns` via `goal_reset_no_progress`. Explicit finite no-progress budgets still terminate through the existing budget-exhaustion path instead of going quiescent. Goal hard budgets are opt-in: `max_turns`, `max_minutes`, `max_tokens`, and `no_progress_turns` are `Option` fields where `None` and `Some(0)` are unlimited/disabled; cooldown and no-progress token thresholds remain concrete. Restore must not derive `progress.started_at_ms` from creation time, and old implicit defaults (`10` turns, `15` minutes, `200000` tokens, `2` no-progress turns) migrate to unlimited on load only when the budget lacks `explicit=true`; user-set budgets are stamped explicit by the command path and are never migrated. Turn-end accounting occurs after assistant output and can mark terminal `budget_exhausted` or `no_progress` status instead of completing.

Ownership transfer on manual mode-transition routes carries the current goal into the target chat before any plan messages, preserves the source progress counters (backfilling `started_at_ms` only when it was 0), sets `transferred_from`, and marks the source `active=false, status=transferred, transferred_to=<target_chat_id>`. Only goals with `active && status == active` transfer; paused, stopped, completed, verifying, exhausted, and already-transferred goals stay with the source and are never re-armed by a handoff. Transfer appliers must set the source projection explicitly (`set_goal_projection`) after replacing messages because live projections win over pinned metadata on rebuild. Restart/reload rehydrates the same owner from `TrajectorySnapshot.goal` and hidden goal messages; it must not synthesize a transfer event.

Goal projection precedence: mutable pursuit state (`active`, `status`, `progress`, `attempts`, `events`, transfer markers) is owned by the live projection once one exists for the goal version; pinned goal-message metadata only seeds fresh projections (install, transfer-in, trajectory load without a persisted snapshot). `budget`, `content`, and `version` remain message-owned. `GoalSnapshot.events` is the union of message-derived pursuit/delta events and snapshot-only extras, deduplicated by `(kind, at_ms, text)` and capped at the most recent 100. The rebuild-time terminal-status heal applies only to freshly seeded projections; live stop/exhaustion decisions always stand. `goal_control resume` requires a paused or stopped goal; `goal_control stop`/`pause` purges queued goal-generated `Regenerate` commands (`goal-nudge-*`, `goal-verifier-regenerate-*`), and stop records `event(goal_pursuit, kind=stopped, trigger=goal_control)`. Branch flows that copy messages without transferring ownership (`BranchFromChat`, HTTP handoff-select) demote copied goal metadata via `demote_goal_ownership_for_branch` (`active=false`, `active`/`verifying` statuses become `paused`) so a branched chat never co-owns pursuit; ownership moves only through the transfer paths. A copied (`active=false`) goal cannot be resumed: `goal_control resume` and the `pause`/`resume` tools refuse it with `queue::unowned_goal_error`, which names the owning chat when known (`transferred_to`, a foreign `GoalOwner::Chat`, or the branch `parent_id`) and points to `set_goal`. `set_goal` (UI command and tool, both via `queue::ensure_set_goal_allowed`) refuses while this chat owns a goal (use `update_goal`), a task goal, or a queued goal install, but supersedes an unowned copied goal by installing a fresh owned goal at `version = previous + 1` with `supersedes = <previous goal message id>`; the copied goal message stays in history and the ledger gains a new `installed` entry.

### Goal ledger

Every goal mutation is also recorded in an append-only ledger (`refact-chat-api::goal_ledger`): `GoalLedgerEntry { seq, at_ms, op }` with ops `installed`, `status_changed{from,to,reason}`, `progress_recorded{tokens,made_progress,cost_cents}`, `verifier_attempt_recorded`, `no_progress_noted`, `nudge_recorded`, `progress_reset`, `attempt_pushed`, `event_pushed`, `budget_set`, `criteria_set`, `snooze_set`, `transferred_out`, `transferred_in{progress}`. `ChatSession` goal helpers are the single funnel that appends ops; `rebuild_goal_projection_from_messages` auto-seeds a missing `installed` entry from the projection so legacy chats and side-effect-installed goals migrate lazily. Status flips triggered by budget changes (`handle_set_goal_budget_command`) and context-limit blocks go through `goal_set_status_reason`/`goal_note_no_progress_turn` so they are always ledgered and CAS-visible; do not mutate `goal.status`/`goal.progress` directly. Consecutive `nudge_recorded` ops coalesce into the existing tail entry (its `at_ms` advances) so nudge runs cannot grow the ledger unboundedly. The ledger persists in `TrajectorySnapshot.goal_ledger` (serde-default, additive; deserialization is per-entry tolerant — unknown future ops are skipped with a warning instead of emptying the ledger) and on load `reduce_goal_ledger` replays it into the prior passed to `goal_snapshot_from_messages` whenever the persisted snapshot is absent or unreadable; a present persisted snapshot stays authoritative. Transfers seed the target ledger with `seed_transferred_goal_ledger` (`installed` + `transferred_in` carrying the preserved progress) and append `transferred_out` on the source. Verification is epoch-guarded: the gate captures `goal_ledger_last_seq()` when `verifying` begins, and `apply_goal_verdict` discards the verdict (`Superseded`) if any `status_changed`/transfer op landed after that seq. `goal_budget_exhaustion_status` lives in refact-chat-api and is the single budget-transition function used by both the live helpers and the reducer.

### Evidence, cadence, and off-ramps

Turn accounting is evidence-based: a tool result added while a goal is installed sets `goal_turn_evidence` unless the tool failed (`tool_failed = true`) or resolves to an introspection/no-op tool (`wait`, `get_goal`, `pause`, `resume`); `goal_record_progress_from_usage` counts the turn as progress when evidence exists or completion tokens meet `no_progress_token_threshold`, and it also accumulates `progress.cost_used_cents` from `usage.metering_usd.total_usd`. `GoalBudget.max_cost_cents` is an optional hard limit checked alongside turns/tokens/minutes. Nudge events are contentful: the hidden message body carries the truncated synthesized goal, remaining gaps from the last verifier attempt, and progress/budget counters, plus a pointer to `validate_goal`/`pause`/`pause`. The `pause` tool (agent off-ramp) purges queued goal regenerates and parks the goal `paused` until the user resumes; `snooze_goal(minutes)` sets `GoalSnapshot.snoozed_until_ms` (1-1440 min) — the monitor skips snoozed goals (`GoalNudgeSkip::Snoozed`) and the snooze clears on the next user message via `goal_reset_no_progress`. `GoalSnapshot.stop_reason` records why a goal stopped (`goal_control`, `manual_abort`, `pause_goal: …`) and clears when the goal re-arms.

### Criteria and verification tiers

`set_goal` (tool and command) accepts optional structured `criteria: [{id, text, verify_hint?}]`, stored in goal-message meta, the ledger (`criteria_set`), and `GoalSnapshot.criteria`. The verifier prompt lists them and demands per-criterion `CRITERION <id>: MET|UNMET — note` lines, parsed by `parse_criteria_verdicts` into `GoalAttempt.criteria_verdicts`. Verifier infrastructure failures set `goal_verification_blocked_until_ms` (5 min backoff): while it is in the future the completion gate returns `VerificationUnavailable` immediately instead of re-running the verifier.

### Pursuit wire hygiene

`goal_pursuit` events with archival kinds (`pursuit_quiescent`, `budget_exhausted`, `no_progress`, `stopped`, `paused`, `snoozed`, `resumed`) never reach the provider wire — `linearize::is_linearization_only_message` drops them like `compression_report`. Nudges and verification kinds (`nudge`, `verified`, `verification_gaps`, `verification_blocked`, `transfer`) stay provider-visible because the model needs the pursuit context. All kinds remain in session messages, trajectories, and `GoalSnapshot.events`.

### Plan transitions

Manual mode transitions carry or attach the goal with its nested plan. They do not create new authoritative planning documents. Old initial-plan documents remain readable references; fresh standalone handoff plan parameters are not accepted.

### Anthropic Thinking/Signatures

Thinking blocks with cryptographic signatures must be preserved verbatim — no JSON rebuilding, no field reordering. Signatures validate exact prior content-block sequence. During streaming, accumulate deltas preserving metadata (block_index, signature) separately from text. For multi-provider chats, strip provider-specific blocks (thinking/signatures) on model switch. `strip_thinking_blocks_if_disabled()` in prepare.rs removes them when model lacks reasoning support.

### Trajectories

Atomic writes (`.tmp` → rename). Rich JSON: id, title, model, mode, tool_use, messages, `goal`, task_meta, version, created_at, reasoning_effort, parent_id, root_chat_id, etc. `goal` is a serialized `GoalSnapshot` projection and is rebuilt from hidden goal messages on restore/restart when possible.

#### Storage layout

New chats use a per-conversation folder under `.refact/trajectories/`, with one uniform rule: a trajectory always lives at `<folder>/<chat_id>.json`.

```
.refact/trajectories/
  index.json                  one global index for every displayable chat
  <root_chat_id>/
    <root_chat_id>.json       the root chat itself
    <child_chat_id>.json      subagent / review agent / internal trace (legacy delegate records may remain)
  <legacy_id>.json            pre-existing flat files, still read and written in place
```

The folder is chosen by `chat_folder_name(chat_id, root_chat_id)`: the root chat id when it is present and valid, otherwise the chat's own id. Legacy flat files are never migrated — `save_trajectory_snapshot` resolves an existing file first (flat slot, own folder, then the index) and only creates a nested file when none exists, so a chat that already lives at `<id>.json` keeps being written there. `ensure_legacy_flat_slot_is_safe` refuses the write when the flat slot is squatted by a symlink or an id-mismatched file.

Index entries store a relative `file_name` (`"<folder>/<file>.json"`, forward slashes) validated by `index_entry_file_name_is_valid`, which accepts at most one folder level and rejects traversal, drive-absolute names, nested `index.json`, and non-`.json` names. Every index writer resolves its directory with `index_dir_for_trajectory_file` so an `index.json` is never created inside a chat folder.

Path resolution reads `index.json` directly (`read_trajectory_index`) and never reconciles: reconciliation (`list_trajectory_entries_from_index_or_rebuild`, which scans the root plus one folder level under the per-directory lock) belongs to listing/history surfaces only. This matters because saves resolve their destination through the same candidate path, and per-step subchat persistence would otherwise scan the whole tree on every step. When the index misses, the load path falls back to a bounded chat-folder scan; saves do not scan, because a new nested file's path is derived deterministically from `chat_folder_name`.

Internal traces are not indexed. `save_trajectory_snapshot` skips indexing when `link_type` is an `internal:` trace, and each owning folder is pruned to the 200 newest persisted internal traces on a throttled interval, so counts can temporarily exceed that limit between prunes. This keeps `index.json` and conversation folders bounded. Their paths stay resolvable because a persisted trace always carries a `root_chat_id`, so its location is deterministic. Directory walkers must decide file type with `entry.file_type()` / `symlink_metadata` — `DirEntry::metadata()` follows symlinks and silently defeats the symlink guard.

Task-owned trajectories keep their own layout under `tasks/<task_id>/trajectories/{planner,agents/<agent_id>,subchats}/`, and buddy chats under `.refact/buddy/chats/conversations/`. Anything scanning the trajectories root must descend one folder level.

#### Internal traces

Every subchat persists, including non-stateful internal ones, except the one-shot `segment_summarize` subchat, whose successful and failed traces are ephemeral. `run_subchat` saves a seed before the loop and `persist_subchat_progress` re-saves after each LLM step and tool step, so an in-progress subagent trajectory can be opened and inspected live; failures save partial work with persisted model-invisible `error` messages at each failed attempt; hard-abort cancellations save partial work without creating an error. The segment-summarizer exception skips all of those trajectory writes without changing its returned messages or errors.

Non-stateful subchats are tagged `link_type = "internal:<feature>"` (`internal_trace_link_type`). `is_internal_trace_link_type` keeps them out of chat history listings while leaving them openable by direct link.

Attribution is carried by `SubchatConfig.trace_parent` (`TraceParent { chat_id, root_chat_id }`), which decides only the trace folder and has no effect on runtime chat semantics — it is deliberately separate from `config.root_chat_id`, which flows into `AtCommandsContext`. `TraceParent::trace_folder_owner()` prefers the root chat id over the immediate chat id. `run_subchat_once`, `run_subchat_once_with_abort`, `run_subchat_once_with_parent`, and `run_subchat_once_with_explicit_params` all take a `TraceParent` so each call site must state its owner explicitly. Traces fall back to the shared `internal/` bucket (`UNATTRIBUTED_TRACES_DIR`) only where no owning conversation exists: MCP sampling (the client handler spans multiple chats), task briefings (cached per task, shared across chats), stateless HTTP endpoints such as code edit and diff-only commit messages, and workspace-wide background loops.

OpenAI conversion lives in `src/llm/adapters/openai_chat.rs` (`convert_messages_to_openai()`).

## Tools

~50+ tools, filtered by mode/capabilities/config. Registered in `tools_list.rs`.

**Categories**: Codebase search (CodeGraph definitions, tree, cat, regex) · CodeGraph analysis (overview, health, git risk, why, duplication, dead code, security scan, PR blast, map) · Codebase change (create/update/rm/mv/undo/apply_patch — confirmation required) · Web (fetch, search, Chrome automation) · Code execution (python, shell, process_*, wait, schedule, pause/resume) · System integrations (cmdline_*, service_*) · Knowledge (search, create, trajectories) · Agent (subagent — independent domain-specific reviews and adversarial challenges use the existing child-agent system) · Task management (~18 tools) · IDE (open_file, paste_text) · Integration-defined + MCP tools.

Tool trait: `tool_execute(&mut self, ccx, tool_call_id, args) -> Result<(bool, Vec<ContextEnum>)>`.

`manage_mcp` lists, inspects, tails redacted logs, reconnects, saves and removes MCP servers from chat. Save/remove require confirmation; provider MCP access policy applies to every action. Settings merge preserves omitted keys and `***` secrets.

`AtCommandsContext` provides: global_context, chat_id, n_ctx, abort_flag, messages, current_model, task_meta, subchat depth/channels, postprocess params.

### Python tool (Code Mode)

`python` runs a script in a persistent per-chat Python session to compose tool calls and local computation. The interpreter is Monty (a Python subset), not CPython. Contract labels C11 to C15 name the parts below.

#### Architecture

- `crates/refact-python-kernel`: the Monty REPL, the `HostFs` filesystem backend, snapshots, the framed protocol and `KernelClient`. Production starts the engine executable with `--python-worker`; both `refact-lsp` and `refact` handle it in `self_exec::run_if_requested` before normal startup. Stdin/stdout carry tagged JSON frames with a little-endian u32 length, at most 64 MiB (`MAX_FRAME_BYTES`); stderr keeps a bounded diagnostic tail. Configure/Feed start a run; a host call suspends it until its result arrives; completion, exceptions, limits, file audits and snapshots are separate events. `KernelClient` samples the worker's RSS every 250 ms and kills it over `python_max_memory_bytes`; Monty enforces allocation and compute limits itself. The worker process gives forced termination and failure isolation, not filesystem confinement. The in-thread backend is for tests (no RSS watchdog, no forced stop).
- `crates/refact-python-catalog`: turns the effective `ToolDesc` catalog into keyword-only async bindings, the tier-1 description and `help()` texts. `NATIVE_ONLY_TOOLS` (`python`, goal tools, `tool_job`, `wait`, `worktree_create`, `worktree_merge`, `review_open`, `ask_questions`, `agent_finish`, the direct MCP tools) are not bound. Reserved helper names: `help`, `tools`, `host_path`, `virtual_path`, `read`, `grep`, `replace` and `show` (sync); `git`, `run` (when `shell` is available), `llm`, `engine`, and `mcp_search`/`mcp_call` under lazy MCP (async). `read`, `grep`, `replace`, `git` and `run` are script helpers, not separately callable tools.
- `crates/refact-chat-api/src/python_tool.rs`: wire types (`PythonCallRecord`, `PythonRunUpdate`, `PythonDisplay`, `PythonApprovalRequest`, `PythonEngineRequest`/`Item`/`Change`, decisions, run snapshot).
- `src/python_tool/` (core, the state): `registry` (one serialized session per chat, worker lifecycle), `workspace` (files, snapshots, quota), `approvals` (broker), `display`, `workspace_view`, `catalog_binding`, skill-tool grants and binding. `src/tools/tool_python/` (core) is the tool's catalog entry (name, description, schema) and per-call context; its execution is installed through `src/wiring/python.rs`.
- `crates/refact-python-tool` (above `refact-lsp`, the runtime): `python_tool/` `dispatcher` (nested calls), `envelope`, `render`, `run_output` (privacy merge, written-file diffs), `llm`, `engine_fns/`, skill-tool execution; `tools/tool_python.rs` runs the tool: it binds globals, runs the feed loop, handles sync helpers and builds the result. Every binary calls `refact_python_tool::install()` before the engine starts; `run_engine` refuses to start without it.
- Tool job: `chat/tools.rs` reserves Python turns in assistant-message call order before dispatch, so parallel-admitted `python` calls see variables in that order. A run holds `ScopeKey::PythonRun { chat_id, tool_call_id }` with the normal chat and workspace keys; nested calls register only under that key, so pending scope changes drain the outer owner without deadlocking nested calls, and `python` does not hold the ordinary dispatch gate over nested execution. `run_in_background` (or the normal inline budget) detaches the run behind a `tool_job` receipt and the result is delivered later in the chat. A detached run keeps its session lease; another `python` call then fails with `PythonBusy` naming the job and pointing to `tool_job`. Native foreground-only chats keep runs in the foreground and prefix the result with "Background runs are not available in this chat." (`background` is false).
- Sessions: running scripts have no worker-count cap; idle workers beyond `python_max_live_sessions` are persisted as needed and recycled least-recently-used first. Exceptions keep committed globals. A limit failure (Monty limit or RSS kill) discards the worker and rolls back to the last authenticated snapshot; that run's `state.reset_reason` and text say "restored to the state saved before this run; variables set in this run are lost" or "reset and has no variables". Worker exit, protocol errors or an uncooperative stop lose unsnapshotted changes. `reset_reason` (requested restart, worker/session loss, bad or unauthenticated metadata, load failure, privacy ledger reset) is reported only by the run that starts from that reset. Engine restart cannot resume a running script.

#### Input, envelope, globals and result

Input (strict, unknown fields rejected): `code` (non-empty string), optional `description` (one sentence, the run title), `restart` (false; clears variables and the saved snapshot, not files) and `run_in_background` (false). Top-level `await` works; the last expression is the result, alongside captured `print()` output.

Ordinary nested tools that return normally give the script `{ok, data, text, files, diffs, images, images_dropped, error, truncated}`: `data` is the first `extra["tool_output"]` payload or null, `text` the joined tool text, `files` context-file chunks, `diffs` parsed diff chunks, `images` references forwarded on the outer result (at most 8 per call, 16 per run, 5 MiB each). Tool failures are `ok: false`, not exceptions. The script-only helpers below have their own return contracts.

Globals: `PROJECT_ROOT`, `CHAT_ID`, `WORKSPACE_DIR`, `ARTIFACTS_DIR`, `RUNS_DIR`, `RUN_ID`, `RUN_DIR` and `PARENT_ARTIFACTS_DIR` (set only for subagent, delegate and task-agent children, else None), as slash paths on every platform; and the helpers above. The kernel prelude binds `asyncio`, `os`, `re`, `json` and `Path` (from `pathlib`) before every run, replacing previous values at those names. The default bindings are omitted from variable previews. These are Monty implementations, not full CPython modules.

The model sees rendered text bounded by `python_max_result_chars` (result, output, errors, a `Model calls:` totals line when `llm()` ran, then one line per display), optional images, privacy records and `extra.python` (never sent to providers: adapters build tool messages from content only). `extra.python` (schema 1): `run_id`, `status` (`completed | failed | cancelled | timed_out | limit_exceeded`), `background`, `started_at_ms`/`finished_at_ms`, `workspace_dir`, `run_dir`, `calls` (last 200 records), `calls_total`, `calls_truncated`, `stdout_preview`/`result_preview` (4 KiB), `stdout_bytes`, `result_bytes`, `error` (`{type, message, traceback, line?}` or null), `files_read`, `files_written` (with bounded diffs or a note, and an `action`: `created | modified | deleted | renamed`, or null for what is listed without a known change, such as a new folder. Before and after the run count: what a run made and removed again is missing, a file replaced through a temporary one is compared with its old text, and a name that something had only in between is not told. A move has `renamed_to`, and `folder: true` when it was a folder, also if something else has its old name now. Of its files only those are listed that the run changed as well. A file over 2 MiB has no diff), `artifacts`, `state {restored, reset_reason, persisted, bytes}`; plus, when non-empty: `description` (whitespace collapsed, 160 characters), `code_preview` (the code's title line, 120 characters; the GUI derives the card title with the same rule), `result_truncated: true` (the last expression exceeded 200,000 values / 2 MiB and parts became `{"__repr__": ...}`; the text says so), `llm {calls, input_tokens, output_tokens, models}`, `displays`/`displays_total`/`displays_truncated`, and `engine_changes` (≤ 50)/`engine_changes_total`. `run.json` holds the same object without `displays`, `displays_truncated` and `engine_changes`, and is written with `status: "running"` when the run starts. After the terminal `run.json` the run writes `summary.json` (a failed write is logged and the run keeps its status) with only `schema`, `run_id`, `status`, `started_at_ms`, `finished_at_ms`, `background`, `calls_total`, `description`, `code_preview`, `llm.calls`, `displays_total` and `engine_changes_total`. Call records have `seq`, `call_id`, `tool`, `args_preview` (JSON, 1,000/200 characters), `status`, `summary`, timing, `approval` (`not_needed | auto | allowed | allowed_for_chat | allowed_for_run | denied | cancelled`), `diffs`, optional `line`/`col` of the call in this run's code (absent for calls inside functions defined by earlier runs) and, for `llm`, `model`/`tokens_in`/`tokens_out`. `stdout.txt` keeps every printed byte up to the 1 MiB feed limit (beyond it the run is `limit_exceeded`); live snapshots keep a 4 KiB tail.

After hooks and output filters, chat delivery counts Unicode characters in the combined text of each Python run. Above the inline limit it saves the complete text to `ARTIFACTS_DIR/result-<sha256>.txt` and returns a redacted preview with a read example and the artifact URI. The message keeps its images and status, with the manifest in `result_artifact`. Preparing subsequent requests never rebundles previously delivered outputs. The general tool budget still applies to new inline results.

For recognized interpreter errors, `python_tool/hints.rs` supplies an optional `error.hint` with a working alternative. It supplements the original exception and traceback; it does not change how the script executes. `state.note`, `state.not_saved` and `state.notes` are optional session notices, not run-status values. A direct-write-restricted run sets `read_only: true` in its final metadata and run summary.

#### Script-only file, Git and shell helpers

- `read(path, start=1, end=None, *, numbered=True)` reads UTF-8 lines from disk (1-based and inclusive; negative `start` reads from the end). `numbered=False` keeps the original line endings, so the returned text can be passed to `replace` without normalization.
- `grep(pattern, path=".", *, context=0, glob=None, ignore_case=False, limit=200, data=False)` searches with Rust regex syntax (no look-around or back-references). Directory search uses the normal search file list, ignore rules and privacy filtering. It returns bounded display text, or `{matches, total, truncated, files_searched, files_skipped}` with `data=True`; a truncated search's total covers only the files searched.
- `replace(path, old, new, *, count=1)` edits exact UTF-8 text on disk, not unsaved editor buffers. It requires exactly `count` non-overlapping matches (`count=0` replaces all, with at least one match) and returns a bounded unified diff. It stages a same-directory replacement preserving permissions and checks for intervening changes before renaming. Detection of concurrent external edits is best-effort, not a lock or compare-and-swap; direct writes are not covered by `undo_textdoc`. All three sync file helpers resolve relative paths against `PROJECT_ROOT` independently of `os.chdir()` and use `HostFs` checks and file auditing.
- `await git(subcommand, ...)` returns `ToolResult` data for `status`, `diff`, `log`, `show` and `branches`. It uses `refact-git`, not a Git executable or shell, and neither fetches nor writes the index. It works in read-only chats; `python_tool/git.rs` applies hooks, mode deny rules, result limits, and workspace and privacy checks for file data. Use `help("git")` for arguments and result shapes.
- `await run(cmd, *, timeout=None, cwd=None, tail=60)` is available when the catalog exposes `shell`. It waits for a foreground command through the ordinary shell tool, including its tool restrictions, hooks, approvals, sandbox policy and cancellation. It returns structured exit status, bounded output and problem lines, and a log path under `RUN_DIR/logs` when available; withheld output stays withheld. `run()` is not an alternate execution or approval path.

#### Nested calls and approvals

`python_tool/dispatcher.rs` (in `crates/refact-python-tool`) runs each tool call in this order:

1. Resolve the binding (unknown: RuntimeError) and check it is in the chat's tool catalog (PermissionError).
2. Truncated arguments raise ValueError; the input schema is checked with `refact_tool_api::schema_validate` (TypeError; depth and work budgets guard hostile schemas); then the call is charged to `python_max_nested_calls` (RuntimeError when exhausted).
3. Command `allowed_tools` and the child tool ceiling (PermissionError); `PreToolUse` hooks with the run and parent call IDs (deny: PermissionError; a rewrite is revalidated); the normal confirmation and policy check (deny rule: PermissionError).
4. Approval, before a parallel permit is taken (below).
5. Under the `python_max_parallel_calls` semaphore, `execute_tools` with `structured_output`, `wait_until_terminal` (nested calls wait for terminal tool-job results; nested foreground shell waits past its window until exit, still bounded by its timeout and the run) and `results_for_script` (skips model-context truncation of tool text; context files still pass post-processing, and a cut or skipped file sets `truncated`).
6. Envelope, record, `calls/<seq>_<tool>.json`, live `call_finished`.

Approvals. Root chats emit `python_approval_requested`/`python_approval_resolved`, and snapshots carry `runtime.python_approvals`. `python_approval_decision {request_id, decision}` takes `allow_once | allow_for_run | allow_for_chat | deny | stop`; the PermissionDecision hook can turn an allow into a deny.
- Allow once: this call only. Deny: that call raises a catchable PermissionError. Stop: the whole run is cancelled.
- Allow for this run (editing tools only): the request and every other pending editing-tool request of the run are allowed, and later editing-tool calls of the run that would ask proceed (`approval: allowed_for_run`). The permit lives in `ApprovalBroker::run_permits`, is granted only while the run is registered and not cancelled, and is dropped by `cancel_run_requests` and the run's `RunGuard`; nothing is persisted. Hooks and deny rules still apply; non-editing tools still ask.
- Allow for this chat (editing tools only): also sets `auto_approve_editing_tools=true` on the chat.
- Requests that always need a person: `needs_person` (`approvals::needs_person`) is true for rules where `chat::tools::requires_actual_human_approval` holds (`ForcedAsk::ProtectedConfig`: edits, `rm` and `mv` of `.refact/privacy.yaml`, `integrations.d`, `.refact/coordination.yaml`, `.refact/shell_policy.yaml` and the global privacy/integrations locations; `ForcedAsk::HumanAutomation`) and for every engine change. It is sent on the wire (omitted when false). Run and chat permits never cover it, and `decide` rejects `allow_for_run`/`allow_for_chat` with "Allowing for this run/chat cannot cover this change: it needs a person's approval each time. Choose Allow once, Deny or Stop." Shell commands are not covered by the protected-configuration rule.
- Child chats (background agents, task agents, `subagent`/`delegate`/`task_agent` links) never raise root prompts: background-agent and task-agent contexts use `agents::approval::request_with_parking(.., park=false)` and the parent child-approval flow (parking would wait for the outer `python` call itself), and a child session reached without such a context is denied.
- `auto` is reported by the same confirmation check when an auto-approve flag suppressed an ask.

Cancellation. Stop, `python_run_control {tool_call_id, action: "stop"}`, outer abort and the run deadline cancel the run and its pending requests (a call stopped while waiting records `approval: cancelled`). Nested jobs get their own abort flag; the run keeps its scope lease until every nested task ends. After 5 s of draining, still-running records get the summary "stopping…" and one output line "Waiting for <tool> to stop"; only engine shutdown ends the drain early. At a host suspension the engine tries Abort and waits 2 s to keep the REPL, otherwise discards the worker. Stop does not undo effects already made.

Limits and large results. A nested envelope over `python_max_nested_result_bytes` is cut by `envelope::build_envelope`: `text` to a quarter of the cap, then `data` null and `files`, `diffs`, `images` emptied as needed, then `text` refilled; `truncated` is true and a failed call keeps a non-empty `error`. A script receives any host result whole up to `RunLimits.max_result_bytes` (= `python_max_nested_result_bytes`, clamped to 32 MiB) and `max_result_nodes = bytes / 2 + 1`; this covers tool envelopes, `llm()`, `engine()`, MCP helpers and sync helpers. A result that still does not fit (over the bytes or nodes, deeper than 32, or gathered results over the frame) raises RuntimeError at the awaiting call naming the function, the size and the limit and saying to narrow the call. Diffs in records and written files share a 256 KiB budget per run.

#### `llm()`, `show()`, description and `help()`

`llm(prompt, *, system=None, schema=None, model=None, max_tokens=None)` (C11, `crates/refact-python-tool/src/python_tool/llm.rs`) asks one question without tools, chat history or the chat's system prompt. It is bound and described only when `python_max_llm_calls` > 0. `model=None` uses the `light` slot when its provider may receive the run's data, otherwise the chat's model; `light`/`default`/`thinking` are configured slots (unset means the chat's model), `chat` is the chat's model, an explicit model is strict; `None`/`light` request the model's lowest reasoning effort. Before sending, the chat's records, the session taint and the run's records and reads are cleared for that provider with `privacy::destinations::clear_for_model` (refusal: PermissionError). `schema` (a dict, ≤ 16 KB) asks for one JSON value, validates it and retries once while the token budget allows; a mismatch returns `ok: false` with `error: "response did not match schema: …"`. Provider errors and the 180 s deadline (retry included) return `ok: false`; bad arguments (prompt plus system over 400,000 characters included) raise TypeError; an exhausted call or token budget raises RuntimeError. Output is 8192 tokens by default, capped at the model's limit. Calls go through `subchat::subchat_stream` with stream id `<chat>-pyllm-<run>-<seq>` (no session, trajectory or trace file; the usual stats event meters them), share `python_max_parallel_calls`, are not charged to `python_max_nested_calls`, have no approval or hooks, and are aborted by Stop or the deadline while keeping the usage already reported. Each is a call record with tool `llm` and `calls/<seq>_llm.json` keeps prompt, system, schema, answers, usage and model.

`show(value, *, kind=None, title=None, x=None, y=None, columns=None)` (C13, `python_tool/display.rs`) shows a table, chart or markdown to the user and returns None. Kinds: `table`, `markdown`, `bar`, `line`, `area`, `scatter`, `pie`; without `kind` a str is markdown, anything else a table. Accepted values: list of dicts, list of lists/tuples, dict of lists, dict of scalars, list of scalars; anything else, an unknown kind, a missing x/y column, a non-numeric y column or more than 200 columns raise TypeError. Its arguments use their own conversion budget (1,000,000 values / 32 MiB). Each call writes `RUN_DIR/displays/<index>.json` (up to 10,000 rows, cells up to 10,000 characters) before it is announced with `python_run_update {kind: "display"}`. The inline `PythonDisplay` keeps at most 200 table rows, 500 chart rows, 30 columns, 200-character cells and 20,000 markdown characters; a run keeps at most 12 displays and 512 KB inline (later ones set `displays_truncated`). At most 200 `show` calls and 256 MiB of display files per run (then RuntimeError). The model gets one line per display (`shown to the user: table "T" (12000 rows × 4 columns)`), at most 12.

Two-tier description (C14). Tier 1 is the `python` tool description: `catalog_binding::INTRO`, conventions, the ToolResult envelope, constants, helper stubs (`llm` when enabled, `show`, the `engine` stub and `# engine areas: …` when reads are enabled, lazy MCP helpers), the runtime note (pre-imported bindings, supported and missing imports), then one line per tool function sorted by Python name: `name(required, …) -> {data keys}` (`key?`, `key[]`, `key[{…}]`, `key{…}`, `{*}`; shapes cut at 160 characters; ` # tool "<name>"` when names differ; no input schemas, the tools are also offered directly). Over `python_max_catalog_chars` it degrades: shapes to top-level keys, no shapes, `name(…)`, then a one-line omission notice; bindings never shrink. Tier 2 is `help("name")`: the typed stub, full description and input schema; `help()` lists `name: summary` for every helper and function, bounded to half of `python_max_result_chars` and ending with `… and N more; tools() lists every name.`; `help("engine")`, `help("engine.<area>")` and `help("engine.<area>.<function>")` document engine functions. `%CODE_MODE%` in a mode prompt expands to `chat/prompt_snippets.rs` instructions (with the `llm` and `engine` bullets when enabled) only when the effective tools contain `python`; subagent prompts get the same section (`spawn::append_python_instructions`). Built-in modes `agent`, `ask`, `buddy`, `debug`, `design`, `explore`, `plan`, `review`, `shell`, `solo` and `task_agent` list `python`.

#### Workspace, privacy and retention

A workspace is `<trajectory parent>/python/<chat_id>/` (usually `.refact/trajectories/<root_chat_id>/python/<chat_id>/`): `state-<id>.monty` generation files, `state.json` (published generation, digest, HMAC, variable previews, taint), `privacy_ledger.json`, `artifacts/`, and `runs/<run_id>/` with `code.py`, `stdout.txt`, `result.json`, `run.json`, `summary.json`, `calls/`, `displays/` and `captures/`. Older manifests may still name `state.monty`. Indexing (CodeGraph, trajectories) skips workspace paths.

Snapshots are idle Monty dumps. Each save writes a separate generation and publishes it by replacing the manifest only after the generation is ready. HMAC-SHA256 binds the generation's byte digest, chat ID and taint digest using the config-dir `python_state.key` (0600); the worker checks the pinned digest over the bytes it actually loads, subject to `python_max_state_bytes`, before the engine adopts that generation's taint. Variable previews are not proof of a successful restore. Fork copies verified state when available (re-signed), the ledger and artifacts, not runs; chat deletion removes the workspace and the worker.

Each engine serializes its own per-chat worker, not other engines' workers. For a shared workspace, the last complete publish wins on disk; variables are neither merged nor synchronized into already-live workers. An oversized save or an attempt that fails before publication leaves the last good generation in place. Oversized state can remain in memory until restart or eviction. If saved state is temporarily unreadable, the new worker can serve one run empty with a notice; it cannot publish that empty worker's state over the saved generation. A later start can retry. Explicit restart and invalid-state handling are separate from these unavailable-save paths.

File access. Scripts use `open`/`pathlib`/`os` on host paths; the initial working directory is `PROJECT_ROOT`. Reads remain subject to the read rules below; mutations outside `ARTIFACTS_DIR` must resolve within the chat's workspace folders or attached worktree and pass native file-edit privacy checks. `tool_python.rs::protected_paths` denies writes under extension-loader directories, the project's `.claude`/`.refact`, protected configuration files, `.refact/hooks.yaml` and this chat's workspace, except strict descendants of a real (non-symlink) `artifacts/`; it denies reads of the config directory (except this chat's workspace and a child's parent artifacts), `integrations.d`, `secrets.yaml`, `python_state.key`, bug reports and `~/.claude/.credentials.json`. Paths are checked after symlink resolution. Imports of the project's `.py` files go through the same read checks. `getenv` sees the scrubbed child environment with `variables.yaml` values, never secrets; the worker itself starts with a cleared environment.

Direct writes. Outside `ARTIFACTS_DIR`, `HostFs` permits a mutation only if the equivalent authorized file tool would auto-approve it: `create_textdoc` for a new file or directory, `update_textdoc` for existing file content, `rm` for deletion and `mv` for rename (both endpoints are checked). If there is no exact authorized equivalent, at least one file editor must be authorized and all authorized file-editing tools must auto-approve. `shell`, `process_start`, MCP and integration tool availability do not grant direct writes. Artifacts remain writable subject to the filesystem checks. Direct writes do not run `PreToolUse` hooks. The run starts with a snapshot of edit approvals, path scope, and privacy policy. Writable runs check for on-disk privacy changes about once a second, subject to the normal reload throttle. When the engine installs a changed privacy policy, it marks active runs revoked using positional I/O on their private markers. The worker checks its marker before each project mutation; reads and artifact writes are unaffected by a delivered revocation. If a marker write fails during an admitted script run, the engine immediately requests termination of that run's worker and reports a privacy error; a run already being stopped while it waited on a nested call keeps its cancel or timeout outcome, because it could not write. Mutations the worker makes before termination takes effect are not prevented and may be missing from the run's file list. A new run uses the current policy. Other approval changes take effect on the next run. Tools called from a script use their own approval rules and re-read live settings. This is not an OS sandbox or protection against concurrent external filesystem changes.

Privacy. File reads and writes reported by the worker become privacy records. Files the engine writes into the run folder with run data (`code.py`, `stdout.txt`, `result.json`, `displays/*`, `calls/*`) enter the ledger with the run's zones like script writes, so reading them later (even after `restart`) carries the zone. The result merges prior context records, nested-call records and the session taint (file records persistent variables may hold); writes inherit derived zones through `privacy_ledger.json` across runs, restores and forks. Observation markers (`privacy_observation`, `privacy_shell`) stay on their run's message and never enter the taint. An unreadable ledger is reset with a reset reason.

Retention. Quota cleanup (`python_disk_quota_bytes`, at most once per minute per root) walks owned roots (project and config-dir trajectories, tasks, Buddy chats) with bounded depth and entries, never following symlinks. Only terminal runs finished more than ten minutes ago are pruned, oldest first; `running` runs are kept unless they started more than `python_max_run_ms` plus one hour ago; malformed runs become eligible after ten minutes. State and artifacts are never deleted for quota; this is best-effort retention, not a hard ceiling.

`GET /v1/python/workspace?chat_id=` returns a read-only view (schema 1): `exists`, paths, session state, up to 200 variable previews (120 characters; `variables_truncated`, `variables_total`, `variables_unknown` when inspection was incomplete), `last_run_restored`, up to 500 artifacts and runs (each run from its `summary.json`, or its `run.json` for runs without one, ≤ 64 KiB; workspace pruning reads them the same way; with optional `description`, `code_preview`, `llm_calls`, `displays_total`, `engine_changes` and `read_only`), the newest 8 `displays`, and byte counts. It never starts a worker or creates a workspace; an empty chat id is 400.

#### Settings

Project-resolved `CoordinationSettings` (`crates/refact-work-core/src/settings.rs`, bounds in `runtime_settings.rs`). Ranges are inclusive; bytes in bytes, times in milliseconds.

| Key | Default | Range | Meaning |
|---|---:|---:|---|
| `python_tool_enabled` | true | bool | The tool exists and runs |
| `python_max_run_ms` | 7,200,000 | 1,000–86,400,000 | Wall time of a run, waits included |
| `python_max_compute_ms` | 300,000 | 100–7,200,000 | Interpreter time without host waits |
| `python_max_memory_bytes` | 1,073,741,824 | 16,777,216–17,179,869,184 | Worker RSS and Monty allocation |
| `python_max_nested_calls` | 1,000 | 1–100,000 | Tool and engine calls per run |
| `python_max_parallel_calls` | 8 | 1–64 | Concurrent nested and `llm()` calls |
| `python_max_live_sessions` | 8 | 1–128 | Maximum idle Python workers kept |
| `python_disk_quota_bytes` | 5,368,709,120 | 104,857,600–1,099,511,627,776 | Per-project retention target |
| `python_max_state_bytes` | 1,073,741,824 | 1,048,576–17,179,869,184 | Snapshot size |
| `python_max_result_chars` | 64,000 | 1,000–1,000,000 | Maximum inline characters per Python run. Values above 64,000 have an effective limit of 64,000. |
| `python_max_catalog_chars` | 60,000 | 10,000–2,000,000 | Tier-1 description |
| `python_max_nested_result_bytes` | 16,777,216 | 65,536–268,435,456 | Nested envelope cap and result budget of a script (clamped to 32 MiB) |
| `python_max_llm_calls` | 200 | 0–100,000 | `llm()` calls per run; 0 unbinds it |
| `python_max_llm_tokens` | 2,000,000 | 1,000–1,000,000,000 | Tokens of finished `llm()` calls per run; checked before each call and retry, so parallel calls can overshoot |
| `python_engine_read_enabled` | true | bool | Binds and describes `engine()` |
| `python_engine_change_enabled` | true | bool | Allows class `change` |
| `python_engine_risky_enabled` | true | bool | Allows classes `risky` and `destructive` |
| `python_engine_change_with_auto_commands` | false | bool | Allows engine changes in chats with `auto_approve_dangerous_commands` |

The five boolean keys are narrow-only (`runtime_settings::NARROW_ONLY_COORDINATION_SETTINGS`): the effective value is global AND project, so a project file can only switch them off. They are also locked (`engine_fns/settings.rs::LOCKED`): no engine function may change them.

#### Engine functions (C15)

`await engine("area.function", **kwargs)` reads and changes the engine itself. `engine` is a reserved name bound (`GlobalKind::AsyncFnPositional`; the name arrives under the key `#function`, `engine_fns::FUNCTION_KEY`, so an argument called `name` works) and described only when `python_engine_read_enabled` is on and the chat is not restricted: a chat with command `allowed_tools`, a child tool ceiling other than all tools, or a background agent whose tools are not all tools gets neither the binding nor the description or prompt bullet (`tools_list::python_engine_hidden`, `tool_python.rs`, `spawn::append_python_instructions`). The registry (`engine_fns/mod.rs::registry`, one `EngineFn` per function in `engine_fns/<area>.rs`) and `help("engine")` are the source of truth.

Pipeline (`engine_fns/dispatch.rs::dispatch_engine`):

1. Name: an unknown name raises TypeError with up to three close matches. Truncated arguments raise TypeError; arguments are validated against the input schema (TypeError); the call is charged to `python_max_nested_calls` (RuntimeError).
2. Switches, read per call from the project-resolved settings: `python_engine_change_enabled` for `change`, `python_engine_risky_enabled` for `risky` and `destructive` (PermissionError).
3. Who may (changes only; reads run everywhere): refused in background-agent, task-agent and child chats, scheduled or automation chats (`cron_*`, `subchat-*`, Buddy workflows) and `autonomous_no_confirm` chats (`unattended_kind`); in chats with `auto_approve_dangerous_commands` unless `python_engine_change_with_auto_commands`; and in a turn not started by a person. The queue latches who starts each turn when it takes the command (`ChatSession::turn_origin`, `command_handlers::latch_turn_origin`, `history_gates::turn_origin_of`); the transcript does not decide it. A person is a user message, a retry or an edit with regenerate that arrives from outside the engine; a recovery retry and a regenerate from the GUI keep the latched origin of the turn they continue (unknown, so not a person, after an engine restart); deliveries and wakes (scheduler, webhook, agent completion, goal monitor, tool-job result), every command an engine function queues (`engine-` request ids: `chats.send`, `chats.regenerate`, `chats.retry_from`, `chats.create` with `start`, `chat.send`) and any other start are not. A run that started before the latched turn is refused too. User messages a script writes or edits keep their delivery stamp as provenance, and their text is literal: `@` commands do not run for stamp sources `engine.*` (`execute_at::run_at_commands_locally`).
4. `PreToolUse` hook with tool name `engine.<name>` and masked arguments (deny: PermissionError; a rewrite gets back real values wherever it kept the masked ones, `unmask_rewrite`, and is revalidated). Mode `tool_confirm` rules matching `engine.<name>`: `deny` refuses; `auto` is never applied.
5. The run's gate: every other nested call of the run holds a read guard (`NestedDispatcher::gate`) while it runs; a change takes the write guard before its preview and keeps it until its handler ends. A change waits at most 60 s, then raises RuntimeError telling the script to await its other calls first. Background processes and jobs do not hold the gate.
6. Preview and card: the function's `preview` returns title, items, scope, class (may raise the base class, never lower it), warning (required for risky and destructive; a `change` preview that carries a warning is raised to `risky`, so the warning is always shown) and plan. The switch is checked again for the raised class. Then the card: `PythonApprovalRequest` with `engine` (function, class, title, items, scope, warning), masked `args_preview`, `tool_name` `engine.<name>`, `editing_tool` false, rule `approvals::ENGINE_CHANGE_APPROVAL` and `needs_person` true. Only allow once, deny and stop are accepted; no auto-approve flag, rule or permit is consulted; the PermissionDecision hook can only veto.
7. Apply lock: after approval the call takes `dispatch::APPLY`, a process-wide lock also taken by the Settings POST routes for trajectory and coordination settings. Functions in `dispatch::runs_without_apply_lock` (only `chats.compact`, whose handler makes a model call of up to 300 s) run without it and rely on their target's guard and the plan.
8. Handler with the approved plan: the plan goes to the handler through `EngineCtx.plan`. The handler reads the current state and calls `EngineCtx::take_plan`, which yields exactly the planned payload when the state equals the one the preview was computed from, else fails with "changed since the preview (moved: <top-level keys>); nothing was applied" (never values; file and memory text is kept as a sha256). Once started, a handler runs to its end or its timeout (30 s default, longer per function); Stop no longer interrupts it.
9. Recording on every exit after the handler started (stored `engine_changes` cut each `old`/`new` to 2 KB with `truncated: true` and the list to 256 KB keeping the newest; `engine_changes_total` stays the true count; a `system.shutdown` dropped because the run did not complete has its call record, its call file and the live call record set to `cancelled` with summary "shutdown dropped: the run ended <status>"): success is listed as applied; a `PostToolUse` deny is listed as applied and returns ok:false saying the change is in place, and the call record's summary carries that text; a timeout or panic, or a handler that succeeded without taking its plan, is listed with `outcome: "unknown"` and returns ok:false. Each is logged (`python engine change applied`: function, labels, scope, outcome, chat, run; never values). The call record has tool `engine.<name>` and summary `label: old → new`; `calls/<seq>_engine.json` holds the masked log. Privacy records from `EngineOutput.privacy` join the run's taint. A read whose result is too large returns ok:false naming the limit and `python_max_nested_result_bytes`; a nested tool result cut to fit the cap starts its `text` (and `error`) with a line naming the size, `python_max_nested_result_bytes` and its value; an applied change over the cap returns ok:true with `data` null and `truncated` true.
10. Masking (`engine_fns/mask.rs`): `scrub` turns strings under secret-looking names into `***`, masks values after secret-looking flags and passes every other string through `scrub_text` (the shared scrubber plus `scheme://user:secret@`). Arguments are masked in records, call files, hook payloads and the card; output data, text, warnings and errors are scrubbed before they reach the script. `secret_looking` is the one name rule for fields, flags and labels; a label built from a name a user chose (a zone, provider, model, tool, hook event, agent or worktree id, path; `mask::named_item`) is not a field name, so the rule is not applied to it while its values are still scrubbed (a credential inside a URL still refuses the call): `secret`, `password`, `passwd`, `credential(s)`, `authorization`, `cookie(s)`, `bearer`, `apikey` anywhere; `token`, `auth`, `pat`, `dsn` only as the last word; `key` only last and after a qualifier that is not an ordinary one (`api_key` yes; `key`, `primary_key`, `hotkey` no); connection strings.

Call-record approval: reads `not_needed`; a change refused before the card (switch, who may, hook, rule, preview error, gate wait) `denied`; a change stopped before its card `cancelled`; after the card `allowed`, `denied` or `cancelled`.

Classes: `read` (nothing secret in the output), `redacted_read` (output may hold secrets and is masked; configs, logs, command lines), `change`, `risky` (weakens a safety boundary: approvals, privacy, hooks, sandbox, budgets, review) and `destructive` (cannot be undone). Reads run without a card; the other three always ask.

Rules for cards:
- A card never carries a masked or cut new value: an item whose `new` value masking would change refuses the call with PermissionError ("scripts cannot set secrets, set it in Settings instead"), and a `new` value over 16 KB serialized refuses it naming the size; both before the card, recorded `denied`. Old values are masked and cut to 16 KB with `truncated: true`. Existing secrets are kept by the function's merge, not restated.
- A preview whose plan is `Plan::nothing()` returns ok:true with "nothing to change", raises no card and is not recorded; any other plan must list at least one item (else an internal error before the card).
- Outcome unknown: a timeout, a panic or an untaken plan after the handler started; the change is still listed, with `outcome: "unknown"`.

Trust limit. The card stops a script from changing the engine through its own calls and catches mistakes; it is not a security boundary. `python_approval_decision` is accepted by request id on the local command route without authentication and snapshots carry the id, so a command the chat may run without asking (for example `curl` under the default shell policy, also one started in the background earlier) or any other local program that can reach the engine's HTTP port can answer a card; the same port serves the Settings routes, as was already true for ordinary tool confirmations. `python_engine_change_with_auto_commands` (default false) only refuses changes in chats with `auto_approve_dangerous_commands`; it does not cover shell policies, `auto` mode rules, allow rules or background processes. A program that posts a plain `user_message` is indistinguishable from a person for step 3.

Areas (classes: R read, RR redacted_read, C change, K risky, D destructive; the preview may raise a call's class):

| Area | Covers | Functions | Special rules |
|---|---|---|---|
| `agents` | background agents, tasks, worktrees | `list` R, `wait_graph` R, `attention` R, `tasks` R, `worktrees` R, `worktree_diff` R, `set_task` C, `message` C, `set_planner_instructions` C, `cancel` D, `delete_task` D, `cleanup_worktrees` D, `forget_provenance` D | Acts only on other chats' agents (own agents: `agent_message`/`agent_cancel`); reads outside this chat's tree are reduced |
| `apps` | app catalog | `details` RR | |
| `chat` | this chat | `get` R, `messages` R, `queue` R, `usage` R, `tools` R, `set_model` C, `set_mode` C, `set_reasoning` C, `set_sampling` C, `set_context` C, `set_flags` C, `set_recovery` C, `set_goal_budget` C, `stop_goal` C, `cancel_queued` C, `set_auto_approve` C, `send` C | Changes are queued and land after the turn; `send` delivers a follow-up user message when the chat is idle (stamped `engine.chat.send`, literal text, the run's records and the egress check for this chat's model), and the turn it starts cannot raise engine change cards; `set_mode` (a queued `SetParams`) changes tools and approval rules from the next turn and resets the frozen request prefix and `previous_response_id` while the chat keeps its system prompt (the GUI's live `SetParams` path keeps the prefix); `set_goal_budget` refuses supervised goals and goals with hard limits; the auto-approve flags never affect engine functions; content reads carry privacy records |
| `chats` | other chats | `live` R, `list` R, `activity` R, `read` R, `queue` R, `compact_preview` R, `set_params` C, `set_title` C, `send` C, `regenerate` C, `abort` C, `fork` C, `compact` C, `create` C, `cancel_queued` C, `goal_control` C, `set_goal_budget` C, `set_auto_approve` C, `patch` K, `clear_privacy_records` K, `retry_from` D, `edit_message` D, `remove_message` D, `delete` D | Refuse this chat, unknown ids, companions, background-agent chats and runner-owned chats; most changes need an idle target and refuse one that moved since the preview. The trajectory functions (`patch`, `regenerate`, `queue`, `cancel_queued`, `goal_control`, `set_goal_budget`, `create`, `delete`, `set_params`, `set_auto_approve`, `send`) and the short history forms (`edit_message`, `remove_message`, `retry_from`) work on chats of this project only and pass one target-authority check before their preview and again when they apply (`history_gates::target_refusal`: child callers and supervised chats, or chats whose supervision cannot be read, are refused too, and so are task chats, planner chats included, because whether a board runs an operation for them cannot be checked cheaply; background-agent chats stay refused even in a terminal state, because continue and recover cannot be fenced against the change). Their previews read a detached view and never open a saved chat; the handler opens it after approval and says `opened`, and a card says when opening a chat with an active goal lets that goal continue. History changes and turn starts need the idle gate (`history_gates::idle_refusal`, which also refuses a command the processor took but has not started and a pending or taken review or verifier continuation, a pending recovery or wake) and compare an opaque history pin (`read` returns it as `digest`) and the file on disk; history saves check the pinned disk state and do not rebase on a detected change. These checks are not a distributed lock; they are separate from the last-complete-publish rule for Python state. `patch` applies edit (whole text, or `find`/`replace` for long plain messages), remove (`with_results`, ranges with `through` up to 1,000) and insert (user, plain assistant or assistant with closed tool calls whose results the script gives, a leading system message) whole or not at all, within 50 ops, 16 KB per text, 64 KB per call, 2,000 affected messages, a 256 KB card and a 64 MiB history (a loaded history is measured before it is copied); it is destructive when it edits or removes, syncs a complete frozen system prompt, resets provider continuation, keeps removed delivery ids in the duplicate filter and sends viewers one snapshot. The privacy records of every text of the target that a card shows join the run before the card is sent (also for `edit_message` and `remove_message`; the `retry_from` card shows where it cuts, not that message's text), and call summaries, results, stored change items, the call file and the call record carry counts and positions, never that text (a `patch` `find` fragment is kept as its size). Functions that start a turn there (`send`, `regenerate`, `retry_from`, `create` with `start`, and `edit_message` or `remove_message` with `regenerate`) show its mode, model, approval flags and goal on the card and are risky when it runs a tool that changes something without asking (an approval flag, or a mode rule that runs an editing tool, `rm`, `shell` or `process_start` without asking) or pursues an active goal; `regenerate` refuses a held goal or any recovery record (`goal_control` first) and a history ending in a finished answer. `send` takes `push` (`when_idle`, `append`, `preempt`), compares model, mode, approval flags and goal state under the lock that accepts it (`delivery::deliver_to_chat_admitted`, which never routes to a runner and admits once before the outbox writes) and reports delivered or queued truthfully; a queued message lands under the chat's settings at that time. `set_params` takes the approval flags (`set_auto_approve` is its flag-only form) and compares the settings again under the lock that accepts its command; turning approvals on or widening the mode of a chat of another root tree is a risky card naming that chat, its tree, project and worktree with its mode and each flag before and after. `queue` returns command text as size only and delivery previews with their records; `cancel_queued` is destructive for a queued user message or user delivery. `create` makes a root chat with settings, an optional system prompt and first messages (planned like `patch` inserts, user messages stamped `engine.chats.create`), stored in the engine's first project folder and so allowed only from a chat of that project; a failed save discards it. `delete` with `cascade` deletes the subtree children first (at most 50), closes a loaded idle chat first (refused while a viewer holds it: close it first), refuses worktree chats, chats saved twice, this chat and its ancestors, checks each member again before deleting it and stops at the first one that changed, listing what was deleted and what was kept. `read` carries privacy records; `send` and `edit_message` carry the run's records (`edit_message` checks they stay readable on the edited message) and pass the egress check for the target's model; `retry_from` refuses when the run carries privacy records, because the new message cannot carry them; `edit_message` with `regenerate` on the last message deletes nothing and is a no-op when the text is unchanged; `fork` waits at most 10 s; `compact` runs without the apply lock; `compact_preview` reads saved chats without opening them; `chat.patch` (a patch of this chat applied after its turn) is not built |
| `gui` | attached GUIs | `open_page` C | `open_page` reaches every attached GUI |
| `hooks` | engine hooks | `list` RR, `get` RR, `add` K, `edit` K, `remove` D | Changes in the project's hooks file only; global scope is refused; a change refuses a hooks file that resolves outside the project or has entries the loader skips; `list` re-reads after a change, lists hooks that will not run with the reason, and gives entries of this project's file `scope: local` and the `index` that `remove` and `edit` expect |
| `index` | CodeGraph, file index | `status` RR, `settings` R, `rescan` C, `set_settings` C | Indexing more files is risky; a project `indexing.yaml` that resolves outside the project is refused |
| `integrations` | integration configs, MCP | `list` RR, `mcp_get` RR, `mcp_oauth_status` R, `mcp_interactions` R, `mcp_export` RR, `mcp_interaction_respond` C, `save` K, `delete` D, `mcp_oauth_logout` D | Servers by name, only those this chat's model may use; `save` refuses `oauth_tokens`, keeps secrets with `***` and names the command and new environment variables in its warning; `save` and `delete` refuse a project-scope file that resolves outside the project or inside the config directory |
| `knowledge` | memories and knowledge graph | `graph` R, `enrichment_preview` R, `relink` C, `update` C, `delete` C | Memories are shared, so new text is egress-checked; replacing content is destructive; `enrichment_preview` spends one `llm()` call |
| `models` | model list and default slots | `list` R, `get` R, `defaults` R, `set_defaults` C, `reload` C | `set_defaults` compares against the effective model; risky when a slot moves provider |
| `modes` | modes, subagents, toolbox commands, code lenses, skills, project info | `list` R, `get` R, `skills` R, `project_info` R, `save` C, `set_project_info` C, `set_skills_trigger` C, `delete` C | `save` judges override files on resolved configs and confirm rules by effective action, is risky when it widens, and refuses widening this chat's mode; `delete` is a change when another definition takes over, risky when what takes over is wider (the same widening check as `save`) and refused when that is this chat's mode (legacy mode names mapped), destructive otherwise; local-scope files that resolve outside the project are refused |
| `privacy` | filename privacy policy | `status` R, `policy` R, `check` R, `tighten` C, `relax` K | Never returns messages; `tighten` refuses anything that would relax; `relax` refuses leaving no restriction, also by opening every zone to every known destination |
| `processes` | exec processes, tool jobs | `list` RR, `jobs` R, `cancel_job` C, `kill` D | Cancel and kill refuse this chat's tree |
| `providers` | providers and their models | `list` R, `get` RR, `status` RR, `available_models` R, `pressure` R, `set_model_enabled` C, `add_custom_model` C, `remove_custom_model` C, `set` C, `sign_out` D | `set` refuses credential and identity keys and `$ENV` values; it is a change only for `enabled`, `wire_format`, `supports_cache_control` and boolean or number values, every other key and any old or new value that is a URL or host makes it risky (with "Requests ... different server" when an endpoint host changes) |
| `scheduler` | scheduler configuration | `config` R, `credentials` RR | Credential identities only, never values |
| `session` | this chat's Python session | `limits` R, `status` R, `runs` R, `budget` R | |
| `settings` | runtime and coordination settings | `get` R, `schema` R, `diff` R, `set` C, `reset` C, `clear_project_override` C | Outputs keyed by name; locked and restart-only keys refused; a key is ordinary only when listed in `ORDINARY`, every other key is guarded (a named `GUARDED` group or `other`) and makes the change risky; project scope writes `.refact/coordination.yaml` (refused when it resolves outside the project), global scope `trajectory-settings.yaml`; the card's old value is the value in force, marked `(default)` or `(global)` when this scope had no override; a changed `python_*` key applies from the next script run, which the result text says |
| `stats` | usage and cost | `usage` R, `events` RR, `estimate_cost` R | |
| `system` | engine process | `info` RR, `resources` R, `perf` R, `logs` RR, `errors` RR, `setup` R, `browser_settings` RR, `set_perf` C, `reload_config` C, `bug_bundle` C, `set_browser_settings` C, `shutdown` D | Logs are redacted and privacy-filtered; `shutdown` is sent only after the run's tool message is stored (waited up to 600 s) and dropped when the run ends other than `completed` (the text says "The approved engine shutdown was not performed because the run ended <status>.") |
| `tools` | tools and shell policy | `list` R, `check` R, `shell_policy` R, `shell_test` R, `shell_audit` RR, `set_enabled` C, `refresh` C, `set_shell_policy` C | `check` simulates the shell gate without LLM validation or an audit line; `set_enabled` refuses python and MCP tools; `set_shell_policy` refuses mode yolo and every `add_allow` (an allow rule passes a whole compound command when one part matches; you add allow rules in the settings), may remove allow rules, treats turning `trust_caller_confirmation` off as risky (it stops honouring the model's request to ask) and on as a change, treats every change after which an `ask_and_allow` validator is active and was not before (enabling it, switching to `ask_and_allow`) or its model changes as risky, refuses `timeout_secs` outside 1–120 and treats a shorter timeout with `on_failure: pass` as risky, and refuses a policy file that resolves outside the project |

For trajectory history, use `chat.messages` for this chat and `chats.read` for another chat in this project; the latter returns an opaque `digest` for `chats.patch(expected_digest=...)`. History-changing `chats.*` calls target eligible other chats. `chat.patch(ops=...)` queues an approved patch to this chat's own history for after the turn. It accepts message IDs from before the running turn as anchors, rechecks the approved patch before applying it, and reports a stale patch in the chat. The script receives the queue receipt, not the apply outcome. The HTTP command route does not accept this script-only command. A valid digest is a freshness check, not authority.

Totals: 20 areas, 151 functions (56 read, 17 redacted_read, 56 change, 7 risky, 15 destructive), counted by registered class. Test builds add a `testing` area.

`EngineCtx` gives handlers `app`, `ccx`, `chat_id`, `run_id`, `outer_tool_call_id`, `project_root`, `settings` (project-resolved), `llm` (the run's `llm()` budget or None), `nested` (`used`, `limit`, `parallel_limit`), `plan`/`take_plan` and `run` (per-run state, e.g. a requested shutdown).

Adding a function or an area:
- Add one `EngineFn` to `engine_fns/<area>.rs` (`pub fn functions() -> Vec<EngineFn>`). A new area adds one `mod` line and one `all.extend(<area>::functions())` line in `engine_fns/mod.rs`; the dispatch code does not change.
- Names are lower snake case `area.function`: reads `area.noun`, `area.get`, `area.list`; changes `area.verb` or `area.verb_noun`.
- Pick the lowest honest base class and let the preview raise it per call.
- Handlers call the engine's Rust functions directly; when the logic sits in an HTTP route, factor out the smallest shared function. Return `EngineError::Type` for bad arguments (TypeError), `Permission` for refusals (PermissionError) and `Failed` for failures (ok:false). Keep outputs compact, keyed by name, empty fields omitted.
- A change needs `preview`: a lower-case verb-phrase `title` without a full stop, one `mask::item(label, old, new)` per changed value (absent old: not set, never a placeholder such as `""`; absent new: removed; `mask::named_item` when the label is a name a user chose), `scope` when it applies, the class, one plain `warning` sentence for risky and destructive, and `plan`. Validate everything in the preview so errors come before the card. Plans: `Plan::new(state, payload)` with `ctx.take_plan::<T>(name, &current_state)` in the handler; `previewed::plan(state)` with `previewed::take(ctx, name, &current_state)` when the call's arguments are the payload; `Plan::nothing()` when nothing would change. The handler reads the state again and applies only the taken plan; never re-plan after approval. A long handler that cannot hold the apply lock goes into `runs_without_apply_lock` and needs its own target guard.
- Apply the shared filename policy to explicit tool paths, use `ctx.llm` for model spend, and use `ctx.nested` for the call budget.
- Tests per function: a happy path through a real script; bad arguments raise TypeError before any card; for a change, the card's class, title, items and warning, the effect seen by the code that reads it, deny leaving the state unchanged, and a moved state refusing; masking of every secret-looking field it can return; the record summary.

#### Structured tool outputs

`ToolDesc.output_schema` declares a tool's structured payload, emitted in `extra["tool_output"]` beside the unchanged text contract; `execute_tools` strips it unless the caller asks for structured output. To add one: declare the schema, emit matching JSON on every result path, and add fixtures to `crates/refact-tools/src/tools/output_contracts/{read,edit,exec,codegraph,agents_mcp}_tests.rs` (or a new module). `run_tool_for_contract` runs through the real pipeline; `assert_output_matches_schema` validates every payload and rejects payloads without a schema. Also assert the unchanged text and meaningful values.

#### Legacy, testing and known limits

The old `code_mode` tool is removed; retired `code_mode_*` coordination keys (and other retired keys) are accepted on load and dropped (`RETIRED_COORDINATION_SETTINGS`).

Tests: `cargo test -p refact-python-catalog`, `cargo test -p refact-python-kernel`, then `cargo test --lib python_tool`, `cargo test --lib tools::tool_python`, `cargo test --lib output_contracts`, and the real-process suite `cargo test --test it python_worker`. One engine test build needs a lot of memory: reuse it and never run engine builds in parallel. Documentation-only changes need source reading, not builds.

Known limits:
- Monty is a subset: no third-party or native packages, subprocess or network; use nested tools. The runtime note lists supported and missing imports from one tested inventory (`AVAILABLE_MODULES`, `MISSING_MODULES`). `Path.relative_to` is missing and paths are not orderable (sort with `key=str`).
- A user-raised `MemoryError`/`TimeoutError` looks like an interpreter limit.
- Host sleep, async sleep included, blocks the worker.
- The zombie-reap fallback at shutdown is Unix-only.

### Background subagents and coordination

`subagent` is the only tool that creates new background agents. It always starts a stateful child
trajectory and returns immediately; completion is pushed to the parent. Omitted prompt, tools and raw
settings inherit the parent chat, never `subagent.yaml`. Explicit parameters override inherited values;
`system_prompt` replaces only system text and approval overrides may only narrow parent flags. Tools
inherit the parent ceiling plus the always-added child coordination toolset; explicit `tools` must fit
the parent ceiling. Legacy YAML consumers are unchanged. `model_name` selects a concrete configured chat model and takes precedence over `model_type`,
whose valid slots are `default`, `light`, `thinking`, `buddy`, `model_2`, and `task_planner`.

The optional `goal` accepts a string or `{content, criteria?, budget?, plan?: {content}}` object; use
`goal.budget.max_turns` to bound child steps. `goal.plan` installs the child's execution plan. `target_files` communicates
expected edit targets and is compared with active peers for collision warnings. `worktree` is `inherit` by
default or `isolated`; isolated worktrees default `auto_merge` to true and retain conflict state for the
parent to inspect. The old `delegate` tool is not registered; legacy delegate records remain supported for
deserialization and display.

The interaction surface is `agents_overview`, `agent_message`, and child-only `progress_report`.
`agents_overview` renders the root-scoped agent tree with active work and questions.
`agent_message` sends to a child or descendant, or uses `to: "parent"` for a note or a tracked question
with `expects_reply`; a parent answers a question with its `reply_to` id. `progress_report` publishes a
child's concise status line. Existing lifecycle tools are `agent_list`, `agent_status`, `wait`,
`agent_result`, and `agent_cancel` (which cancels descendants by default). When `agent_status`,
`agent_result`, or `agent_lifecycle` targets an agent owned by a different chat in the caller's root
(e.g. the source of a branch), the refusal names that owning chat; agents in other roots and unknown ids
keep the identical generic not-found refusal, and the lookup never grants access. Agent records and their live
introspection fields are emitted through snapshots and `background_agent_updated` SSE events.

#### Concrete child tool authority

A background child never runs under an open `ToolsPolicy::All`. `agents::tool_authority` derives the
parent's current ceiling (the parent mode inventory for both the child model and the parent model,
intersected with the active command allowlist and, for nested children, the parent's own saved child
authority) and `freeze` turns the requested policy into a concrete `ToolsPolicy::Only` list before the
launch is accepted; explicitly requested names outside the ceiling are rejected, and
`SUBAGENT_FORCE_TOOLS` are added only when the ceiling already permits them. Queued dispatch,
same-child resume and cold recovery intersect the accepted list with the current ceiling again, so
parent narrowing applies to queued children while the persisted accepted launch bytes stay
immutable. A persisted seed with `ToolsPolicy::All` is refused until explicitly migrated.
Enforcement is at execution, not only visibility: `ensure_context_tool` runs inside
`ToolRegistry::execute_tool*`, the MCP `tool_search`/`call` proxies and their confirmation path, and a
registered child whose saved configuration is unavailable is deny-all. The proxy names `mcp_call` /
`mcp_tool_search` are transport only; a concrete `mcp_<server>_<tool>` name must be in the child's
authority for the target to be searchable or executable. Launch previews expose `effective_tools`
next to `effective_model`.

#### Launch spec extras and deliverable contracts

`launch_spec.include_parent_goal` copies the parent's goal and nested plan text as
`context_file` messages tagged `{type: parent_goal, historical: true,
trusted_as_instructions: false}`; they never install child control state. `launch_spec.deliverable`
(`required_sections`, `output_schema`, `evidence_required`; shared type
`refact_chat_api::DeliverableContract`) is validated against the Settings launch bounds, rendered
into the child prompt, installed once on the queued record (`install_deliverable`) and evaluated
structurally on the completed final message: section headings, exactly one ```json block checked
against a JSON-schema subset (`type`, `required`, `properties`, `items`, `enum`, bounds,
`additionalProperties: false`) and a non-empty `Evidence` section. The result is
`BackgroundAgent.deliverable_status` (`check: "structural"`, `met`, `missing_sections`,
`schema_error`, `evidence_missing`), copied into the completion notice, `BackgroundAgentSummary`
and the GUI card. It is a structural contract check, never proof of verified success; a declared
contract without a completed final message stays "not evaluated".

#### Handoff sufficiency

Every subagent prompt carries optional handoff-sufficiency instructions. A child may close its final
message with exactly one ```handoff block (`{"gaps":[{category, detail, path?, extra_steps?}]}`,
categories `missing_file`, `missing_decision`, `missing_message_context`, `ambiguous_requirement`,
`missing_verification_command`, `expected_discovery`, `other`) — a deliberately different fence from the deliverable
contract's single ```json block. `refact_chat_api::handoff::parse_report` turns it into
`BackgroundAgent.handoff` with provenance (`source: "child_declaration"`, `claimed_by`,
`claimed_at_ms`). Absent is `unknown`, never "sufficient", and never blocks completion; an
unreadable or scope-widening declaration (unknown fields are refused) also stays `unknown` with an
explicit note. Entries and per-field characters are bounded by `handoff_report_max_entries` /
`handoff_report_max_chars`, over-long input is truncated with a visible marker. Declared paths pass
the same destination-model privacy filtering as any other content before they reach the parent, and
`handoff_metric_max_records` finished children are aggregated per `profile:<name>` / `config:<name>`
into a `handoff_metric` shown in the launch preview. Suggested sources are a suggestion only: the
report is the child's claim about its brief and can never widen tool authority, path scope or
budget.

The same aggregation produces a `handoff_finding` review signal in the launch preview
(`insufficient_data` / `no_recurring_gap` / `brief_improvement`). The sample is the declarations,
not the completions: a child that declared nothing says nothing about its brief. Below
`handoff_finding_min_samples` declarations inside the `handoff_finding_retention_ms` window the
answer is `insufficient_data`, never a verdict, and a category recurs only when at least
`HANDOFF_MIN_RECURRING_CHILDREN` distinct children reported it. `expected_discovery` — what an
exploratory card asked the child to find out — and the unclassified `other` are never evidence of a
short brief. The finding is advisory: it names the profile, the recurring category and the sample
size, and never edits a launch template, profile or specification.

### CodeGraph tools

CodeGraph-dependent tools are visible only when `gcx.codegraph` is available. `search_symbol_definition` is the compatibility definition lookup tool, backed by CodeGraph definitions, fuzzy suggestions, and `type_hierarchy` inheritance context; it does not read an old AST database. The dedicated CodeGraph analysis tool set is:

| Tool | Purpose |
|---|---|
| `codegraph_overview` | Project-wide summary from `cached_graph_analytics`: readiness warning, node/edge counts, SCCs/components, PageRank/betweenness symbols with paths, communities, entry points, API-contract files, and likely dead code. |
| `dead_code` | Static reachability candidates from cached CodeGraph data, with override/build-script/shell-entry exclusions, path and confidence filters, git recency/churn confidence, and partial-index warnings. |
| `code_health` | Per-file deterministic health: function complexity/nesting/LOC/maintainability index, duplication, structural/git/coverage/trend/performance findings, hot-path and fan-in graph enrichment, cached unchanged-file analysis, 1-10 defect/maintainability/performance scores, A-F grade, health-impact contributors, and refactoring targets. |
| `git_risk` | Git intelligence from mined history: churn/temporal hotspots, ownership and bus-factor risk, co-change/coupling pairs, reviewer ownership hints, recent commit risk factors, and git-biomarker findings with function facts for the top hotspot files. |
| `code_why` | Decision mining from significant commit prose, merge PR bodies, ADR files, and changelogs, reporting source refs, confidence, corroboration, provenance tags, and related-decision links. |
| `code_duplication` | Project-wide cross-file duplication from a graph-generation cache: token clone pairs, duplication percentage, git co-change counts joined to clone paths, co-change-weighted DRY findings, and test smells. |
| `security_scan` | Per-file/file-text security heuristics for deduped hardcoded secrets, dynamic SQL, command execution, dangerous eval/deserialization, TLS verification disabled, weak crypto, and insecure randomness. |
| `pr_blast` | Blast-radius analysis for changed files: indexed-path resolution, reverse CodeGraph dependency walk to bounded depth, direct/transitive impacted symbols, structural vs behavioral impact kind, impacted file count, risk score, git-ownership reviewer suggestions with bot authors filtered, and readiness/partial-index warnings. |
| `code_map` | Documentation-worthy map from CodeGraph and git signals: file centrality, churn hotspots, real symbol kinds and parsed visibility when present, file/module/SCC/API/infra pages, edge-derived links and backlink hubs, readiness warnings, optional hybrid query filtering, token budget trimming, and markdown or `claude_md` output. |

All nine tools return **JSON**, never formatted prose. The envelope is `ToolJson<T>` from `src/codegraph/code_intel_api.rs`:

```jsonc
{ "tool": "pr_blast", "summary": "PR blast radius: 10 impacted files, risk 0.71", /* ...flattened payload... */ }
```

`code_intel_api.rs` is the single source of truth for these shapes and is shared by the `/v1/code-intel/*` HTTP handlers and the agent tools, so the GUI types match both surfaces. Payloads: `codegraph_overview` → `OverviewResponse` plus `communities`/`execution_flows`/`dead_code`/`entry_points`/`api_contract_files`; `code_health` → `HealthResponse` plus `file_category`/`file_role`/`call_graph`/`coverage`/`warm_cache`; `git_risk` → `GitRiskResponse`; `code_duplication` → `DuplicationResponse`; `pr_blast` → `PrBlastResponse` plus `max_depth`; `dead_code` → `DeadCodeReport` plus `shown`/`total_candidates`; `security_scan` → `SecurityScanResponse`; `code_map` → page/link/hub arrays plus optional `markdown` for `claude_md`; `code_why` → `decisions`/`related` arrays.

Rules when changing them: readiness warnings are a `warning` field (never a `⚠` text prefix); empty/not-indexed branches still return valid JSON with an explanatory `summary`; only hard failures return `Err`; existing truncation limits stay so token cost does not grow; and a new field must be added to the Rust struct, the GUI interface in `engineAnalysisJson.ts`, and its adapter in the same change.

Code-intelligence surfaces use readiness fields rather than pretending a building index is complete. `CodeGraphService::index_readiness()` reports `queued`, `dirty_paths`, `pending_refs`, `cross_file_edges`, and `cross_file_ready`; overview, graph, health, PR blast, communities, dead-code, and code-map surfaces expose the relevant subset or warning text. `code_health` intentionally exposes two maintainability scales: `maintainability_index` is the classic MI-style structural metric, while `maintainability_score` / `avg_maintainability_signal` are normalized 1-10 health dimensions after findings are applied.

The health letter grade is a deliberate presentation-layer divergence from repowise's no-grade stance because GUI and user-facing summaries need a compact label. Numeric scores remain the source of truth; grades are only labels with cutoffs `A >= 9.0`, `B >= 7.5`, `C >= 6.0`, `D >= 4.0`, and `F < 4.0`.

### Exec runtime — PTY and process tools

The unified exec runtime owns foreground commands, background processes, and services. `shell` and `process_start` both accept `tty: bool` (default `false`):

- `tty: false` uses normal stdout/stderr pipes. Streams remain separate and output buffering follows pipe behavior.
- `tty: true` runs through the PTY path. It exposes an interactive stdin writer and combines stdout/stderr into the `combined` stream. Use it for REPLs, prompts, interactive CLIs, and programs that only flush when connected to a terminal.
- PTY output is transcripted through the same bounded runtime buffers as pipe output. PTY can change command behavior; do not turn it on for plain builds/tests unless needed.
- Windows uses the portable PTY backend (ConPTY where available). If the host cannot allocate a PTY, the tool must fail clearly rather than silently falling back to pipes.

#### `shell`

Model-facing prompt includes: run a command, `description` is required, `tty` enables PTY behavior, `run_in_background` returns immediately and points to process tools.

Schema highlights: `command: string` required, `description: string` required, optional `workdir`, optional `timeout`, optional output filters, optional `tty: boolean = false`, optional `run_in_background: boolean = false`.

Examples:

```json
{"command":"npm test","description":"Run frontend tests"}
{"command":"python3 -i","description":"Start Python REPL","tty":true,"run_in_background":true}
```

Edge cases: `description` must be non-empty; numeric `timeout` must be a positive integer; `run_in_background` skips the foreground timeout path and returns a process id; do not append `&` when using `run_in_background`. A foreground command is awaited for at most `SHELL_FOREGROUND_WINDOW` (tool job inline budget minus 5 s, i.e. 55 s); the up-to-3 s wait for privacy observation after exit runs inside that window, not after it. When the window ends first, the command detaches to runtime ownership.

#### `process_start`

Model-facing prompt: start a runtime-owned background or service process and return its process ID, initial status, output cursor, and metadata.

Schema highlights: `command: string`, `description: string`, optional `mode: "background" | "service"` (default `background`), optional `service_name` for services, optional `workdir`, optional `startup_wait_ms`, `startup_wait_port`, `startup_wait_keyword`, optional `tty: boolean = false`.

Examples:

```json
{"command":"npm run dev","description":"Start dev server","mode":"service","service_name":"web","startup_wait_port":5173}
{"command":"bash","description":"Open interactive shell","tty":true}
```

Edge cases: service mode requires `service_name`; duplicate running services in the same owner/workspace are rejected; workdir is resolved through active worktree privacy rules.

#### `process_list`

Schema: optional `status: "running" | "completed" | "all"` (default `running`), optional `scope: "chat" | "workspace" | "all"` (default `chat`). Returns process summaries under `extra.exec.processes`.

#### `process_read`

Schema highlights: `process_id: string` required, optional `since_seq`, optional `stream: "stdout" | "stderr" | "combined" | "all"`, optional output filters. It returns transcript chunks and cursor metadata (`since_seq`, `next_seq`, `latest_seq`) under `extra.exec.transcript`.

Empty-output reads are normal for long-running processes that have not emitted new chunks yet. Use the returned cursor for the next poll.

#### Process completion

Use `wait({target:{kind:"process",process_id},timeout_ms?})`. It returns terminal/partial process evidence with an explicit wait outcome. Interruption stops waiting, not the underlying process. Process read, output subscriptions, startup readiness and stdin yield remain specialized IO operations.

#### `process_kill`

Schema: `{ "process_id": "exec_..." }`. Kills a runtime-owned process and returns its terminal metadata. Use before restarting a service with the same name.

#### `process_write_stdin`

Planned/contracted tool for PTY processes. Schema:

```json
{
  "type": "object",
  "properties": {
    "process_id": { "type": "string" },
    "chars": { "type": "string", "default": "" },
    "yield_time_ms": { "type": "integer", "default": 250, "maximum": 10000 }
  },
  "required": ["process_id"]
}
```

Behavior contract: require a `tty=true` process, write `chars` bytes to stdin, then wait up to `yield_time_ms` for new output or exit. `chars: ""` means poll only: do not write, just wait and return new chunks. Output metadata should include standard `extra.exec` fields plus `bytes_written` and `chunks_returned`.

Example:

```json
{"process_id":"exec_123","chars":"echo hi\n","yield_time_ms":500}
```

Edge cases: reject non-PTY processes with a clear error; cap `yield_time_ms`; preserve exact bytes, including newlines/control characters.

### Background process notifications

`ExecRegistry` emits a completion event on the first terminal transition for background/service processes with an owning `chat_id`. `chat::notifications` subscribes from background tasks, waits until the chat is idle if generation/tool execution is active, then appends:

```json
{
  "role": "event",
  "content": "Process <description> exited with code 0",
  "extra": {
    "event": {
      "subkind": "process_completed",
      "source": "exec.registry",
      "payload": {
        "process_id": "exec_...",
        "status": "exited",
        "exit_code": 0,
        "duration_ms": 1234,
        "short_description": "Run dev server"
      }
    }
  }
}
```

Foreground processes and records without `chat_id` do not inject notifications. Closed/missing chats are dropped cleanly. Current SSE delivery is the ordinary `MessageAdded` envelope carrying the hidden event; keep any future dedicated `ProcessCompleted` envelope additive and update GUI docs/tests together.

### Tool jobs: delivery, retention and restarts

Every tool call is a job owned by the in-memory runtime (`tool_jobs/`). There is no journal: a restart clears every job, and nothing is replayed or retried from a stored trajectory. The old `<cache_dir>/tool-jobs/ownership.sqlite` is neither read nor deleted, and the tool-job runtime no longer takes a machine-wide lock on the cache directory. Invocation identities are kept for the process lifetime, so the same call is never admitted twice.

Inline results return to the caller directly. A background result reaches its chat once through the completion bridge, which lists candidates without cloning payloads (`background_terminal_refs`) and acknowledges a `tool_job:*` delivery the chat recorded as dropped after the save. Retention is bounded: retained payloads stay within `RESULT_RETENTION_BYTES` (256 MiB, the serialized JSON size of the results, counted without copying them, not process memory) and are released oldest first, consumed before undelivered; terminal records beyond `TERMINAL_RECORD_CAP` (4096) are evicted oldest first, consumed records only. Undelivered records are never evicted by that cap; only beyond the last-resort `UNDELIVERED_RECORD_CAP` (65,536) are the oldest of them evicted. A deferred delivery whose record is gone, and an undelivered job whose payload was released, each land one non-waking notice that the call's result was not kept and that it was not retried (the same notice, under the delivery's stable id and the same tool-authority check as a result); the notice settles the receipt, so a later restore does not report the call as orphaned. A pending deferred envelope does not settle its receipt: on restore, a receipt whose job the running process does not know is reported as orphaned even when its envelope is still queued, and once that report (or a not-kept notice) has landed, the restore retires every such envelope as dropped (`Failed`) without a further message. If the report could not be delivered, the envelope stays and a later boundary lands the not-kept notice for it. An undelivered record evicted by `UNDELIVERED_RECORD_CAP` while its chat stays open and idle gets no landing attempt of its own: its not-kept notice appears at the chat's next generation, tool or command boundary, or at its next restore from disk (as an orphan report). A payload released by the byte budget is not affected, since its record stays known and the completion bridge keeps retrying it. `tool_job` and `GET /v1/chats/:chat_id/tool-jobs/:job_id` answer "result no longer kept" for a released payload and "not found ... no longer kept" for an unknown or evicted record. When a chat is opened, background receipts whose job the runtime does not know and that have no result event in the trajectory get one non-waking notice (`event.source = "tool_job.orphaned"`, job ids in its payload, delivery id derived from them), saying they have no result because the engine restarted or the result was not kept, and that they were not retried. A later open adds nothing for the same calls, and jobs the running process knows are never reported. Before that report, calls in the chat's latest assistant tool window that have no result at all (the engine stopped while they ran) each get one failed tool result (`TOOL_CALL_CUT_OFF_BY_RESTART`) saying they were not retried and their effects are unknown; nothing runs for them, and the closed window lets queued deliveries land and the next request validate. Only interactive chats are repaired: task-board, buddy and agent-owned chats (subagent link types or a child the agent registry knows) keep such calls for their own recovery, such as `reconcile_incomplete` on agent resume or the board's restart flow.

`get_or_create_session_with_trajectory` returns `Result<_, SessionOpenError>` and never hangs. It waits at most `SESSION_OPEN_DRAIN_TIMEOUT` (10 s) for the chat's scope and then returns `Busy`, which means either the chat's jobs are still draining or another open of the same chat is still in progress; dropping the pending scope change reopens the scope, so a timed-out or abandoned open never leaves it closed. A released or dropped execution lease does not poison a scope. Once a restored session is in the sessions map, its initialisation (card pause reconcile, board execution check, migration, repair, task goal hydration, save, privacy compaction, orphan report) continues in a task owned by the sessions map (`SessionStore` → `RestoreTasks`) if the caller's future is dropped, and the transition keeps the chat's scope held until it has finished; `close_all_chat_sessions` joins those tasks for at most `RESTORE_SHUTDOWN_BOUND` (5 s), then aborts what is left (logged), which releases the scope and the initialising mark, and refuses to start new ones; openers that find the session still initialising go through the scope wait like any other open. HTTP maps `Closed`/`Busy` to 503; `Failed` is a 500 with a fixed public text, and the detail goes to the log only. `restore_session_if_trajectory_exists` returns `SessionRestore::{Open, NoTrajectory, Refused(error)}` (the bool `try_restore_session_if_trajectory_exists` is only a wrapper; production callers must use the enum): exec HTTP propagates a refusal and never falls back to the main workspace for a chat that has a trajectory, and the scheduler defers a refused durable target as temporarily unavailable through its ordinary 30 s deferral (a missing trajectory keeps the 60 s invalid-target deferral). A refused open of an isolated scheduled chat is recorded as a rejected enqueue (nothing ran), never as an interrupted effect. `get_app_workspace` returns the refusal as an error to the `app` tool and HTTP callers; only a chat without a workspace reads as empty.

### Files through the chat's editor

An ACP editor can serve one chat (`src/editor_link.rs`; wire contract in `crates/refact-acp/README.md`).
While its event stream is open, `cat`, the edit tools, `apply_patch` and undo of that chat work on the text
the user sees. Rules for file tools:

- `editor_link::in_chat` scopes tool execution and its postprocessing. Outside of it, and in child agents
  and other chats, `EditorLinks::current()` is `None` and everything is as without a link.
- Replace text with `file_edit::auxiliary::begin_edit` and `OpenFile::write`, never with your own request.
  They look at editor and disk once more and refuse if one has changed, send a write once, compare what the
  editor shows afterwards, and use the disk only when the editor certainly did nothing and had nothing
  unsaved. An unknown outcome is an error and needs a fresh read.
- The file on disk may be newer than the editor's text, because an editor loads changes late and never over
  unsaved text. `editor_link::basis` tells which one is: a text that was on disk before is outdated and
  gives way to the disk, and an edit is refused when both sides changed, until `cat` has shown what each
  of them has. That counts once the model has it: `cat` puts the read into `pending_reads` of its message, a
  script hands it on to the message of its run, and `publish_visible_reads` drops it unless the delivered
  text has these lines word for word, from the name of the file on. `withdraw_reads` takes it back when the
  text is replaced later.
- New files get their text through the editor too, after an empty file on disk has decided who creates
  them. Deletes, moves, shell and Python file access stay on disk. `begin_writes` refuses every chat's write
  to a file that is known to hold unsaved text in a linked editor, or that a write without an answer may
  still change: for a minute after the link has ended, and with an open link until editor and disk agree,
  a minute after it was sent at the earliest.
- A linked chat ignores `memory_document_map` for reading, because its entries do not tell which checkout
  they come from. It only blocks writes.

### Execution control

The three semantic families expose four tools:

- `wait`: tagged duration/process/agents/task_agents target. Duration uses `duration_ms` (at least 100 ms), optional tick interval, and top-level description; other targets accept a timeout. Child waits settle on the first terminal authorized child and impose no numeric target-count or timeout ceiling. Task-agent waits are planner-bound and return `parked`, not completion, with an optional best-effort deadline of at least 30 seconds. Durations must be representable by the system clock. Interruption never cancels target work; duration tick events follow the tool result.
- `schedule`: `action: create|list|update|delete`, using existing cron/interval/one-shot/webhook jobs and durable/session storage. Update supports `run_now`; enable/disable belongs to pause/resume.
- `pause` / `resume`: tagged `target.kind: goal|child|card|schedule`. Goal `until_ms` is a bounded timed snooze; indefinite/manual/safety holds remain user-resumable only. Child controls require `expected_run_generation` and release only the cooperative parent hold, never recovery. Card controls require planner authority. Schedule controls change future eligibility, not running executions.

Recovery stays separate: `agent_lifecycle(action: inspect|close|recover|continue|raise_and_recover)` retains generation/CAS, saved configuration and incomplete-outcome reconciliation. Retired tool names have no callable aliases; historical tool cards remain readable.

## Scheduler / Automation Platform

The scheduler is now a small automation platform built around `Job { trigger, action, delivery }`.
Session jobs live in the in-memory `session_cron_store()` and disappear on engine restart. Durable
jobs are project-scoped and stored at `<project>/.refact/scheduled_tasks.json`.

### Job model

| Field | Purpose |
|---|---|
| `trigger` | When work becomes due: `cron`, `interval`, `once`, `manual`, `webhook`, or reserved `on_process_exit`. |
| `action` | What runs: an agent turn or a foreground command. |
| `delivery` | Where command output goes: chat, outgoing webhook, notifier integration, or nowhere. |
| `recurring` | Explicit compatibility flag. `once` forces `false`; legacy one-shot cron jobs stay one-shot. |
| `durable` | `true` stores the job in `.refact/scheduled_tasks.json`; `false` stores it in memory. |
| `enabled` / `paused_at_ms` | Pause/resume state. Paused jobs skip ordinary schedule fires; a queued `trigger_at_ms` still makes the job due. |
| `trigger_at_ms` | Manual run marker set by `cron_update(run_now=true)`, HTTP run, or webhook dispatch. |
| `last_fired_at_ms`, `fire_count` | Last successful/error firing timestamp and counter. |
| `last_status`, `last_error`, `recent_runs` | Run history. `recent_runs` is capped by `scheduler.recent_runs_cap` (default 20). |
| `auto_expire_after_ms` | Legacy field saved as zero; recurring jobs no longer expire, and old configured expiry values are ignored on load. |
| `retry_attempts` | Transient retry counter for classifiable rate-limit/overload/network/timeout/5xx failures. |

Serialized shapes:

```json
{
  "id": "cron_...",
  "description": "Nightly build",
  "enabled": true,
  "durable": true,
  "created_at_ms": 1770000000000,
  "recurring": true,
  "trigger": { "kind": "cron", "expr": "0 2 * * *", "tz": "UTC" },
  "action": {
    "kind": "command",
    "argv": ["cargo", "check"],
    "target": { "kind": "isolated" },
    "cwd": ".",
    "env": null,
    "timeout_secs": 600
  },
  "delivery": { "kind": "webhook", "url": "https://example.test/hook", "token": "secret" },
  "last_fired_at_ms": null,
  "fire_count": 0,
  "last_status": null,
  "last_error": null,
  "recent_runs": [],
  "paused_at_ms": null,
  "trigger_at_ms": null,
  "auto_expire_after_ms": 2592000000,
  "retry_attempts": 0
}
```

Back-compat: `JsonFileCronStore` deserializes the old flat
`{ cron, prompt, chat_id, mode, ... }` shape into a nested `cron` trigger,
`agent_turn` action, and `chat` delivery. The next write persists only the nested
shape and drops the legacy `cron` / `prompt` top-level fields.

### Triggers

| Trigger | Public creation path | Runtime behavior |
|---|---|---|
| `Cron { expr, tz }` | `cron` plus optional `tz` | 5-field cron, evaluated in `tz` or `scheduler_timezone()`; cron fires receive deterministic jitter. |
| `Interval { every_ms }` | `every: "30m"`, `"2h"`, `"1d"`, etc. | Repeats from `created_at_ms` / `last_fired_at_ms`; no cron jitter. |
| `Once { at_ms }` | `at` as RFC3339 or `in 30m` | One-shot; `recurring` is forced to `false` and the job is removed after fire/error/skip unless retry is scheduled. |
| `Manual` | Inline daemon hook agent jobs | No time-based next run; fired immediately through the manual runner. |
| `Webhook { hook_id }` | `trigger: {kind:"webhook", hook_id}` or top-level `hook_id` | No time-based next run; fired by daemon/worker hook dispatch. |
| `OnProcessExit { match_kind }` | Storage enum only | Reserved optional trigger; not created by public cron tools and has no time-based next run. |

`parse_schedule()` requires exactly one of `cron`, `every`, or `at`. A webhook trigger is
mutually exclusive with `cron`, `every`, `at`, and `tz`.

### Actions and targets

| Action | Shape | Notes |
|---|---|---|
| `agent_turn` | `{ kind, prompt, target, mode?, model?, tools? }` | Enqueues a `ChatCommand::UserMessage`. Existing-chat targets require an open/restorable chat id. Isolated targets create a fresh `cron_<job_id>_<fire_ms>` chat per fire, in the project, so they are refused for a chat in a worktree. |
| `command` | `{ kind, argv, target, cwd?, env?, timeout_secs? }` | No-agent path. Runs via the exec registry as a foreground non-PTY command. `command` input is shell-split into `argv`; `command_argv` is used verbatim. It runs where its target chat works, in that chat's worktree if it has one, or fails if that is gone. `cwd` must stay inside that folder. A command that does not deliver to its chat can outlive it, so for a chat in a worktree the folder is saved as its `cwd`. Default timeout is 300s, capped at 3600s. |

Public `schedule(action="create")` does not expose `env`; it stores `env: null`. Command output is captured
from stdout/stderr with exec transcript limits. Command jobs can target chat for output delivery,
but `webhook`, `notifier`, and `none` deliveries do not require a chat target.

### Delivery

| Delivery | Behavior |
|---|---|
| `chat` | Agent turns enqueue into chat. Command jobs append `event(cron_fire)` and a `plain_text` output message; error output becomes a `system_notice`. Empty output is silent. |
| `webhook` | Command jobs POST `{job_id, description, status, output, ts}` to `url` with optional `Authorization: Bearer <token>`. Tool/HTTP responses expose `has_token`, never the token. Timeout is 10s. |
| `notifier` | Command jobs resolve `integration_id` through the notifier framework and call `NotifierBackend::send(target, output)`. Current built-in backend: `notifier_telegram`. |
| `none` | Command output is discarded after run history is recorded. |

Non-chat delivery is supported for command jobs only. Agent-turn jobs and inline daemon agent hooks
must use `chat` delivery.

### Runtime behavior

- Background startup spawns the session runner and, when an active project exists, a durable runner
  over `<project>/.refact/scheduled_tasks.json`. `REFACT_DISABLE_SCHEDULER=1` suppresses runner spawn.
  `--no-scheduler`, engine `scheduler.enabled: false`, and daemon `scheduler.enabled: false` are
  resolved through `SchedulerConfig`; disabled daemon schedulers still scan durable schedules for
  status/idle-stop visibility but do not wake workers.
- `schedule::next_run_ms` is the shared dispatcher used by the runner, cron-clock wakeups, list output,
  and create/update validation.
- Existing-chat agent turns and chat-delivered command jobs defer while the chat is busy, paused, missing,
  or closed. Busy defers retry after 30s; invalid targets defer after 60s for durable/recurring jobs.
- Command jobs and isolated agent-turn jobs use the cron lane without a configurable execution-count quota. Legacy `scheduler.max_concurrent_runs` and `scheduler.max_jobs` values are ignored and omitted from saved configuration. Per-job ownership and duplicate-occurrence checks remain active.
- Durable catch-up runs on runner start. Legacy one-shot cron jobs whose first scheduled time passed
  fire ASAP when their target can be restored; recurring jobs use `recurring_missed_grace_state()`.
- Missed recurring grace is half the schedule period clamped by `scheduler.missed_grace_min_ms` (default
  120s) and `scheduler.missed_grace_max_ms` (default 2h). Runs outside the grace window are advanced
  without replaying a burst.
- Classifiable transient failures (`429`/rate-limit, overload/529, network, timeout, HTTP 5xx) schedule
  retries using `scheduler.retry` (default delays: 60s, 120s, 300s; default max attempts: 3).
- The runner is best-effort at-most-once per due marker: successful/error fires update
  `last_fired_at_ms` / `fire_count`, clear due `trigger_at_ms`, and one-shot jobs are removed unless a
  retry was scheduled. Chat and isolated jobs are counted only after their scheduled prompt is accepted
  by the queue; command jobs are counted after the command run completes.
- Run history status values include `fired`, `error`, `deferred`, `skipped`, and `advanced`.
- Recurring jobs have no lifetime cutoff. Legacy `auto_expire_after_ms` values are ignored. One-shot jobs still remove their accepted occurrence after firing.

### Schedule tool

`schedule` dispatches create/list/update/delete through strict action-specific fields. Create preserves exactly one cron/every/at/webhook trigger and exactly one prompt/command/argv action, scope, durability, delivery, recurrence and timezone validation. List accepts scope. Update accepts job ID, schedule/prompt/description changes and `run_now`; use pause/resume for enabled state. Delete removes by ID. Stored job IDs, run history, existing scheduler feature HTTP routes and historical cron-fire events stay intact. Old cron tool names are not registered.

### HTTP scheduler surface

Routes live under `/v1/scheduler/cron`:

| Route | Request | Response |
|---|---|---|
| `GET /v1/scheduler/cron` | none | `CronTaskResponse[]` with `enabled`, `paused`, trigger fields (`trigger_kind`, `hook_id`, `tz`, `every_ms`, `at_ms`), `last_status`, `last_error`, and `recent_runs`. |
| `POST /v1/scheduler/cron` | `CronCreateRequest` | `{ id, human_schedule, recurring, durable, action_kind, delivery }` |
| `PATCH /v1/scheduler/cron/:id` | `CronUpdateRequest` | `{ id, updated, human_schedule }` |
| `POST /v1/scheduler/cron/:id/run` | none | Sets `trigger_at_ms`; returns `{ id, triggered: true }`. |
| `DELETE /v1/scheduler/cron/:id` | none | `{ removed }` |

HTTP creation mirrors `schedule(action="create")` plus `chat_id` and `mode`. If `durable` is omitted, HTTP and
`schedule(action="create")` persist into the active project store when one exists; explicit `durable: false`
keeps the job session-only. If the request creates an agent turn or uses `chat` delivery, `chat_id`
must name an existing open chat. HTTP list responses flatten trigger details for the GUI and still
redact webhook tokens as `has_token`.

### Daemon cron clock

The headless daemon does not run jobs itself. Its `cron_clock` scans each open project's
`.refact/scheduled_tasks.json`, records the nearest pending durable job, and wakes the project worker
about 90s before fire time. The scan intentionally supports only durable cron-triggered
`agent_turn` jobs targeting an existing chat with `chat` delivery; unsupported jobs are skipped by the
clock, but can still run once a worker is already alive.

`GET /cron/status` returns:

```json
{ "enabled": true, "jobs": 1, "next_wake_ms": 1770000000000 }
```

`jobs` is the count of projects with pending cron-clock entries, not a full job count.

### Daemon inbound webhooks

Daemon HTTP routes:

| Route | Body | Behavior |
|---|---|---|
| `POST /hooks/wake` | `{project, text}` | Wakes the project worker and injects `text` as a `system_notice`. |
| `POST /hooks/agent` | `{project, message, mode?, model?, deliver?}` | Wakes the worker and fires an isolated inline agent job. Delivery must resolve to `chat`. |
| `POST /hooks/:name` | Mapping-specific body | Resolves `hooks.mappings[name]`, applies mapping defaults, wakes the worker, then forwards to `/v1/hooks/fire`. |
| `POST /hooks` | none | Authenticates, then returns `400 missing hook name` when hooks are enabled. |

Daemon config (`daemon.yaml`):

```yaml
bind: 127.0.0.1
mdns: {}
scheduler:
  enabled: true
  disable_durable: false
hooks:
  enabled: true
  token: hook-secret
  default_project: demo
  allowed_projects: [demo, /abs/path/to/project]
  mappings:
    deploy:
      project: demo
      kind: agent        # wake | agent
      mode: agent
      model: test-model
      deliver:
        type: chat
```

Project resolution order is request body `project` → mapping `project` → `default_project`.
Allowed projects can match project id, slug, or root path. Hook auth accepts `Authorization: Bearer`
or `x-refact-token`; query-string daemon tokens are rejected for hook routes. Hooks may be open only
when the daemon is bound to loopback (`127.0.0.1` or `::1`); non-loopback binds require `hooks.token`
or daemon auth and refuse to start otherwise. The worker forward token is the daemon auth token when
present, otherwise the hook token.
Daemon bind defaults to `127.0.0.1`; explicit `bind: 0.0.0.0` keeps LAN exposure opt-in. Daemon mDNS uses `mdns.enabled: true|false`; omitted means auto-advertise only for non-loopback binds. Advertisements use the generic `Refact Daemon` instance name and include TXT `auth=required|none`.
The engine's own HTTP routes enforce no client authorization: no loopback-peer, bind-address, Origin, Host or `sec-fetch-site` checks. The only engine-side credential is the daemon token (`REFACT_DAEMON_TOKEN`) on daemon-managed workers, together with the broker secret and observation capability derived from that launch; access control for remote clients belongs to the daemon.

Worker endpoint `POST /v1/hooks/fire` accepts:

```json
{
  "kind": "wake",
  "text": "optional wake text",
  "message": "optional agent message",
  "mode": "agent",
  "model": "model-id",
  "hook_id": "deploy",
  "deliver": { "kind": "chat" }
}
```

`kind="wake"` with text injects a notice. `kind="agent"` with message creates and fires an isolated
manual `agent_turn` job. Any `hook_id` also fires matching stored `Trigger::Webhook` jobs from both
session and durable stores, so a single hook call may perform the inline action and stored webhook jobs.

### Non-goals / boundaries

- No chat-platform messaging gateway is implemented here. Deliveries are Refact chat session,
  outgoing HTTP webhook, configured notifier backend, or no-op.
- Slack/email notifiers are framework-ready future plugins, not shipped backends. The in-tree notifier
  backend is Telegram (`notifier_telegram`).
- `OnProcessExit` is an optional/reserved trigger shape and is not wired through public cron creation or
  process-exit event handling.

## HTTP API

Base: `http://127.0.0.1:{port}/v1/`. Middleware: permissive CORS, 15MB body limit.

Key endpoints: `/ping`, `/caps`, `/graceful-shutdown`, `/p/{project_id}/v1/chats/{id}/commands`, `/p/{project_id}/v1/event-bus` (project-scoped subscriptions), `/chat` (legacy), `/code-lens`, `/tools`, `/tools-check-if-confirmation-needed`, `/ast-file-symbols`, `/codegraph-search`, `/event-bus` (topic streams, CodeGraph indexing status among them), `/indexing/refresh`, `/code-intel/*`, `/git-commit`, `/integrations`, `/integration-get`, `/integration-save`, `/knowledge/update-memory`, `/knowledge/delete-memory`, `/knowledge-graph`.

## CodeGraph and indexing

CodeGraph is the source-code index. `codegraph_init()` opens a persistent SQLite schema v7 database at `~/.cache/refact/codegraph/<project-hash>/codegraph.sqlite` (or `~/.cache/refact/codegraph/codegraph.sqlite` when no project root is known), and `codegraph_background_task()` drains the workspace queue, indexes or removes changed paths, reconciles deleted paths on startup, and connects pending usages periodically after 8 batches or 30 seconds as well as on drain completion. The store contains graph nodes/edges/symbols, pending references, dirty paths, file hashes, a reserved `schema_version` meta row plus tool-owned meta KV, and an FTS5 `fts_code` table. Parser coverage comes from `refact-codegraph-parsers`: Rust, Python, JavaScript/JSX, TypeScript/TSX, Java, Kotlin, C, C++, Bash, Elixir, OCaml, Haskell, Go, C#, Ruby, PHP, Swift, and Scala.

`CodeGraphService` is the async facade used by tools, HTTP, and code-lens surfaces. It exposes counts, search, definition lookup, `doc_usages`, `type_hierarchy`, `index_readiness`, `graph_generation`, `meta_get`/`meta_set`, `cached_graph_analytics`, communities, execution flows, dead-code analysis, security scan, and PR blast-radius helpers. The cross-file resolver tries path-qualified/local names before bare names, and fuzzy last-segment matches only when the candidate is globally unique or uniquely in the same file; ambiguous candidates are skipped rather than creating speculative edges. `doc_usages` is consumed by CodeLens debug output, and `type_hierarchy` is consumed by `search_symbol_definition` inheritance context.

Cached analytics are generation-keyed by `graph_generation`, which bumps when indexing, removals, or usage-connection changes mutate graph data. The shared analytics cache covers graph overview data, file centrality, communities, and dead-code candidates; cross-file clone analysis has a separate generation-keyed cache, and health analysis caches unchanged per-file results by content hash plus git/coverage/trend signatures. Code-map output uses `refact-codewiki` page selection and rendering over CodeGraph and git signals. Code-intelligence severity unions are `Low`, `Medium`, `High`, and `Critical`; there is no `Info` variant.

`indexing_routing.rs` builds `MemoryPlaneRoots` from project roots, global knowledge, and global trajectories, and excludes those paths before enqueueing source files in CodeGraph. Keep this boundary intact so generated history and knowledge documents do not pollute the source index.

Knowledge retrieval uses `KnowledgeIndex` lexical matching with graph expansion for related memories. Trajectory search reads persisted conversations locally, with scope, current-chat exclusion, and privacy checks preserved. Automatic enrichment constructs bounded knowledge cards from the local knowledge search. No model provider is needed for retrieval; metadata enrichment remains a separate chat-model operation. Feature removal does not migrate or delete existing knowledge, trajectory, configuration, or cache files.

Status and code-intelligence surfaces:

- CodeGraph status is the event-bus topic `workspace.indexing` (`GET /v1/event-bus`, subscribed through `POST /v1/event-bus/control`): a snapshot, then ordered updates, shaped `{ counts: { nodes, edges, files, fts_docs }, queued, cross_file_edges, cross_file_ready, throughput_files_per_min, eta_seconds, state, parse_failures, parse_failure_note, file_index }`. `POST /v1/indexing/refresh` (rate-limited) republishes the cached status without rescanning. The former `GET /v1/ast-status`, `/v1/rag-status` and `/v1/codegraph-status` reads and the `/v1/client-state/*` routes are gone; refact-server's `v1_router_routes_each_domain_and_keeps_shared_layers` test asserts they answer 404.
- `state` is one of `turned_off`, `indexing`, `working`, or `error`.
- `POST /v1/codegraph-search` accepts `{ "query": string, "top_n": number }` and returns `{ query_text, results: [{ path, line1, line2, symbol, score }] }`.
- `/v1/ast-file-symbols` reads file definitions from CodeGraph.
- `/v1/code-intel/overview`, `/graph`, `/communities`, `/dead-code`, `/health`, `/git-risk`, `/duplication`, `/pr-blast`, and `/security-scan` back the GUI code-intelligence page and mirror the tool implementations where applicable. Overview/graph/health/pr-blast responses carry top-level `index_state`; `/communities` returns an array with readiness attached per item; `/dead-code` returns a `DeadCodeReport` envelope (`entries`, `index_state`, `partial`, optional `warning`); PR blast also returns `partial` and `warning` when impact may be under-reported. Response structs live in `src/codegraph/code_intel_api.rs` and are shared with the agent tools, so changing one changes both surfaces.

Worker flags `--ast` and `--wait-ast` remain for compatibility. CodeGraph opens during startup and readiness is observed through the `workspace.indexing` event-bus topic. Do not add CodeGraph-specific CLI switches to docs unless they exist in `global_context.rs`.

### Concurrent-chat performance switches

The trajectory writer, trajectory index coordinator, watcher self-write suppression, and tool catalog snapshots are **enabled by default** and independently configurable through trajectory settings: `trajectory_writer_enabled`, `trajectory_index_coordinator_enabled`, `trajectory_watcher_self_write_enabled`, and `tool_catalog_snapshots_enabled`. The environment overrides `REFACT_TRAJECTORY_WRITER`, `REFACT_TRAJECTORY_INDEX_COORDINATOR`, `REFACT_TRAJECTORY_WATCHER_SELF_WRITE`, and `REFACT_TOOL_CATALOG_SNAPSHOTS` take precedence; each accepts trimmed, case-insensitive `1`, `true`, `yes`, or `on`, and any other value disables that switch. Persisted writer, index coordinator, and tool catalog changes require restart; watcher self-write suppression applies live. Set a switch to `false` or its environment override to `0` to restore its legacy path. This changes no trajectory JSON or index schema, performs no migration, and deletes no data. Full-soak benchmarks set and restore all four values serially, using all-off `legacy` and all-on `optimized` variants.

### Performance telemetry and trajectory settings API

`GET /v1/performance/telemetry` returns schema version `1`, the process-local collection state and start time, uptime, aggregate component counters, aggregate rollups, and the resolved four rollout-switch values. Component and rollup aggregates contain only bounded labels and numeric counts, latency percentiles, timestamps, and byte/item/batch totals. The response does not expose raw chat IDs, paths, queries, prompts, arguments, or message content. Collection starts disabled unless `REFACT_PERF_DIAGNOSTICS` is truthy (`1`, `true`, `yes`, or `on`) when the process initializes. `POST /v1/performance/telemetry` with `{ "enabled": boolean }` changes collection for the running engine and returns schema version `1` plus the resulting state. `POST /v1/performance/telemetry/reset` clears the in-process aggregates, resets their start time, preserves the current enabled state, and returns `{ schema_version: 1, reset: true, enabled }`. Runtime enablement is not persisted across an engine restart.

`GET /v1/trajectory-settings` supplies the persisted `config`, active `current` settings, `defaults`, per-field `name`/`value_type`/range/`apply_mode` metadata, and environment-precedence text. An absent settings file resolves to these defaults:

| Group | Fields, default, and valid range | Apply mode |
| --- | --- | --- |
| Retention | `internal_traces_keep_per_folder`: 200, 10–10,000; `internal_trace_prune_interval_secs`: 3,600, 60–86,400; `buddy_conversations_keep`: 500, 10–100,000; `buddy_conversations_prune_interval_secs`: 3,600, 60–86,400; `buddy_conversations_prune_min_age_secs`: 86,400, 60–31,536,000 | Live |
| Session lifecycle | `session_idle_timeout_secs`: 1,800, 60–86,400; `session_cleanup_interval_secs`: 300, 10–86,400; `stream_idle_timeout_secs`: 300, 10–86,400; `stream_total_timeout_secs`: 1,800, 60–172,800 | Live |
| Chat limits | `max_queue_size`: 100, 1–10,000; `event_channel_capacity`: 4,096, 16–1,000,000; `recent_request_ids_capacity`: 100, 1–100,000; `max_images_per_message`: 50, 1–1,000; `max_file_size`: 40,000, 1,024–50,000,000; `tool_max_line_chars`: 2,000, 100–1,000,000 (hard cap for individual file/search output lines, preserving head + tail with an omission marker) | Live except `event_channel_capacity`, which requires restart |
| Automatic enrichment | `auto_enrichment_total_token_cap`: 1,600, 64–32,000; `auto_enrichment_card_token_cap`: 480, 32–16,000 and no greater than the total cap; `auto_enrichment_knowledge_top_n`: 3, 1–20 | Live |
| Performance rollouts | `trajectory_writer_enabled`, `trajectory_index_coordinator_enabled`, `trajectory_watcher_self_write_enabled`, `tool_catalog_snapshots_enabled`: all `true` | Watcher self-write suppression is live; the other three require restart |

`POST /v1/trajectory-settings` persists and validates a complete `TrajectoryRuntimeSettings`, then applies its live fields. It accepts either the direct configuration object or `{ "config": completeConfiguration }`. This is a full-replace contract, not a patch: omitted fields silently deserialize to defaults and overwrite their prior persisted values. Clients **must** merge edits onto the last server-returned complete `config` and post that complete object, including any unknown or unrendered fields, or they risk silent settings data loss. The four rollout environment variables above still win over the persisted setting at runtime.

## Providers

15+ providers in `src/providers/`: Anthropic, Claude Code, OpenAI, Codex, DeepSeek, Google Gemini, Groq, LM Studio, Ollama, OpenRouter, vLLM, xAI, custom. Each defines ProviderDefaults for chat models. OAuth support for Codex/Claude Code. YAML configs in `yaml_configs/default_providers/`.

## Integrations

GitHub, GitLab, Bitbucket, Chrome (headless), PostgreSQL, MySQL, Docker, PDB, shell, cmdline_* (one-off), service_* (long-running), MCP (stdio + SSE). Config: `.refact/integrations/*.yaml`. Trait: `integr_tools()`, `integr_schema()`, `integr_settings_apply()`.

## Per-destination file privacy

Filename privacy checks structured file paths exposed by supported tools. It does not scan messages, shell commands, Python source, or tool output text for filenames, and it does not record where copied data came from. Without an explicit path there is no file privacy decision. Shell and process tools no longer launch with Refact OS confinement or observe file access for privacy; command approvals, process ownership, and environment scrubbing are separate and remain in place. Built-in credential and browser-profile protections apply to explicit paths even with filename filtering off. They do not constrain arbitrary commands. Browser and app isolation are separate.

The file policy matches normalized, canonical, workspace-relative and registered worktree aliases against ordered zones. `blocked` precedes the configured zones, and an omitted `normal` zone allows all destinations. Where several path aliases match, the effective destinations are the intersection of their `send_to` sets. Model and subagent destinations use the provider id; MCP destinations use the configured server name. An empty `send_to` denies every destination; `"*"` allows all destinations. The settings read projection uses the global policy as the editable document; the engine applies the merged policy. A project can narrow the rules, including when global filename filtering is off.

`tool_access.providers.<provider>.mcp` controls server availability separately from filename rules. It still applies when the filename filter is off. Project rules can only narrow an MCP allowlist.

### Standardized exec env

All foreground, background, service, and PTY exec spawns apply `EXEC_ENV_DEFAULTS` before request env overrides. Request-provided env values win. Defaults:

| Key | Value | Why |
|---|---|---|
| `NO_COLOR` | `1` | Keep transcripts stable and readable without ANSI color noise. |
| `TERM` | `dumb` | Discourage interactive/full-screen terminal behavior unless `tty=true`. |
| `LANG` | `C.UTF-8` | Provide deterministic UTF-8 locale. |
| `LC_CTYPE` | `C.UTF-8` | Preserve UTF-8 character classification. |
| `LC_ALL` | `C.UTF-8` | Avoid locale-specific output drift. |
| `COLORTERM` | empty | Disable color auto-detection. |
| `PAGER` | `cat` | Prevent commands from blocking in pagers. |
| `GIT_PAGER` | `cat` | Prevent git from blocking in pagers. |
| `GH_PAGER` | `cat` | Prevent GitHub CLI from blocking in pagers. |
| `REFACT_EXEC` | `1` | Marker that a process is running under Refact exec. |

## Testing

- Follow `../../docs/rust-test-policy.md` for behavioral oracles, deterministic fixtures and critical-contract review. Obtain independent code review and execute affected tests, build and formatting checks; do not treat skipped feature/platform scenarios as validated.
- **Integration tests in `tests/`**: live HTTP+SSE Python suites plus the Rust `crates/refact-app/tests/it` harness (daemon proxy/supervisor suites remain separate binaries because their process-global environment mutation is isolated with `serial_test`). Python helpers include `fake_worker.py` and `lsp_connect.py`; 7 `test_chat_session_*.py` files cover the chat session flow.
- **Rust unit tests**: `src/chat/tests.rs`, CodeGraph/parser tests, 50+ modules. `cargo test --lib`.
- **Test data**: `tests/emergency_frog_situation/` — themed frog simulations for parsing edge cases.

## Config

- **User**: `~/.config/refact/` (default_privacy.yaml, providers.d/*.yaml)
- **Cache**: `~/.cache/refact/` (worktrees, logs, integrations, `codegraph/` SQLite stores)
- **Project**: `.refact/` (trajectories/, knowledge/, tasks/, integrations/, `project_information.yaml` — schema_version 1, toggles + size caps for the `system_info` / `environment_instructions` / `detected_environments` / `git_info` / `project_tree` / `instruction_files` / `project_configs` / `memories` sections surfaced to the model)
- **System prompts**: `yaml_configs/defaults/` — modes (built-in modes in `modes/`, plus project-setup wizard modes like `setup`, `setup_skills`, `setup_agents_md`, `setup_mcp`, `setup_commands`, `setup_subagents`, `setup_modes`, `setup_hooks`, `setup_knowledge`), subagents, toolbox commands. Magic vars: `%ARGS%`, `%CODE_SELECTION%`, `%WORKSPACE_INFO%`, `%PROJECT_TREE%`, `%MODELS_INFO%`. The latter expands, when the `models_info` project-information section is enabled, to model slots, catalog capabilities, privacy zones, and provider-to-MCP access.
