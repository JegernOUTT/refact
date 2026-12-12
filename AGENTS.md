# Refact Monorepo

AI coding assistant: Rust engine (LSP/HTTP server) + React chat UI + IDE plugins (VSCode, JetBrains) + cloud backend.

## Repository Map

| Subproject | Path | Language | AGENTS.md |
|---|---|---|---|
| Agent Engine | `refact-agent/engine/` | Rust 2021, async/tokio | ✅ `refact-agent/engine/AGENTS.md` |
| Engine CodeGraph crates | `refact-agent/engine/crates/refact-codegraph*`, `refact-codehealth`, `refact-codewiki`, `refact-git-intel` | Rust 2021 | ✅ `refact-agent/engine/AGENTS.md` |
| Agent GUI | `refact-agent/gui/` | TypeScript/React 18 | ✅ `refact-agent/gui/AGENTS.md` |
| VSCode Extension | `plugins/vscode/` | TypeScript | — |
| JetBrains Plugin | `plugins/intellij/` | Kotlin, Gradle | — |
| Documentation | `docs/` | Astro (static site) | — |
| IDE metadata | `.idea/` | IntelliJ project config | keep local/editor files out of commits; `.idea/workspace.xml` is ignored by `.gitignore` |
| Agent notes | `.agents/` | onboarding notes | checked for repo-specific guidance when present |
| Codex workspace | `.codex/` | Codex config/data | checked for repo-specific guidance when present |
| GitHub metadata | `.github/` | repo-level GitHub config | `PULL_REQUEST_TEMPLATE.md` mirrors the minimum pre-commit checks (engine/GUI/plugins); `FUNDING.yml` lists the maintainer |
| Root `.gitignore` | `.gitignore` | repository ignore rules | includes local editor and build output exclusions; check before adding new generated files |
| JetBrains local release helper | `build-jb-plugin-local.sh` | shell script | local JetBrains packaging helper; root `.gitignore` excludes copied `/refact-*.zip` archives |
| Root README | `README.md` | Markdown | primary human entry point; mirrors the subproject layout in the Repository Map and links to engine/GUI/plugin docs |
| Contributing guide | `CONTRIBUTING.md` | Markdown | repo-level contributor workflow; defer to sub-project `CONTRIBUTING.md` (engine, IntelliJ) for component-specific rules |
| License | `LICENSE` | Apache-2.0 | applies repo-wide; sub-project `LICENSE.txt` files (GUI, plugins) are equivalent copies |

Sub-project `AGENTS.md` files contain detailed architecture, patterns, and checklists. Read them before working in those directories.

## Verification Commands

**Always verify your changes compile and pass tests before finishing.** Both engine and GUI builds are heavy — plan accordingly.

### Rust testing

Follow `docs/rust-test-policy.md` for behavioral test quality, deterministic fixtures
and critical-contract review. Preserve independent code review and run the affected
tests, build and formatting checks; report execution limits honestly.

### Engine (`refact-agent/engine/`)

```bash
cd refact-agent/engine

# Fast check — type/borrow errors only (~1-3 min, no codegen)
cargo check

# Unit + doc tests (~3-8 min first build, ~1-3 min incremental)
cargo test --lib && cargo test --doc

# Full release build (~10-20 min cold, ~2-5 min incremental)
# LTO + opt-level=z + strip — very slow from scratch
cargo build --release
```

⚠️ **First build compiles ~85 crates + 7 tree-sitter parsers + SQLite. Expect 10-20 minutes cold.** Incremental builds are much faster. CI runs `ci-test` correctness checks on Linux x86_64, Windows x86_64, and macOS arm64; distribution jobs build `ci-release` across supported targets.

Python integration tests (`tests/*.py`) require a running `refact-lsp` instance — don't run them as a quick check.

**Performance tests are a separate category.** The `chat::perf_harness` benchmarks
execute real workloads and measure wall-clock, CPU and IO. They sit behind the
non-default `perf-tests` feature and are skipped by `cargo test` — they are slow,
only meaningful single-threaded on an idle machine, and their CPU/IO counters are
`cfg(target_os = "linux")`. Run them deliberately:

```bash
tools/dev/perf.sh            # all benchmarks
tools/dev/perf.sh fanout     # only benchmarks matching "fanout"
```

CI runs them in the separate `Engine Performance` workflow (nightly, on
`workflow_dispatch`, or on a PR labelled `engine-perf`) — never in the
per-commit correctness gate. Do not add benchmarks to the default suite: a test
that asserts a wall-clock bound or an exact byte count is measuring the machine,
not the code, and will flake under parallel load.

### GUI (`refact-agent/gui/`)

```bash
cd refact-agent/gui

# All CI checks (~1-3 min total)
npm run test              # vitest (unit, excludes integration)
npm run format:check      # prettier — no code changes
npm run types             # tsc --noEmit
npm run lint              # eslint, 0 warnings allowed

# Full build (~30-60s)
npm run build
```

⚠️ **ESLint is strict-type-checked with `--max-warnings 0`.** Any new warning fails CI. Run `npm run lint` before committing TypeScript changes.

### Minimum pre-commit checks

If you changed **only engine Rust code**: `cd refact-agent/engine && cargo check && cargo test --lib`
If you changed **only GUI TypeScript**: `cd refact-agent/gui && npm run types && npm run lint && npm run test`
If you changed **both**: run both sets.

## CI Quality Gates (GitHub Actions)

| Workflow | Trigger paths | Checks |
|---|---|---|
| `agent_engine_check` | `refact-agent/engine/**` | Linux x86_64 `ci-test` library, integration, daemon E2E, and documentation tests; Windows x86_64/macOS arm64 platform tests on PRs, tags, and dispatch |
| `agent_engine_build` | `refact-agent/engine/**` | `ci-release` distribution builds for Windows/Linux/macOS targets; tests run in `agent_engine_check` |
| `agent_gui_build` | `refact-agent/gui/**` | `npm test` → `format:check` → `types` → `lint` → `build` (Node LTS + latest) |
| `server_build` | `refact-server/**` | Docker multi-arch build |
| `docs_build` | `docs/**` | Docker build + push |
| `plugin_vscode_build` | `plugins/vscode/**`, engine, GUI | VS Code extension packaging against same-commit engine/GUI artifacts |
| `plugin_intellij_build` | `plugins/intellij/**`, engine, GUI | JetBrains plugin build against same-commit engine/GUI artifacts |

## Dev Workflow & Tooling

The development loop is **error-driven and worktree-based**: work happens in an
isolated worktree, then squash-merges to `main` as a single commit. Composable
slash commands (local, in `.refact/commands/`) orchestrate reusable scripts
(tracked, in `tools/dev/`). Use what you need; skip what you don't.

### Reusable scripts (`tools/dev/`, tracked)

| Script | Purpose |
|---|---|
| `changed.sh [base]` | Print changed components (engine/gui/vscode/intellij/docs/infra) vs base (default `origin/main`) |
| `check.sh [components...]` | Run pre-push checks only for changed components. Auto-detects; runs in the current worktree |
| `ci-status.sh <run-url\|id>` | GitHub Actions run status: per-job pass/fail + pinpointed failed steps |
| `ci-logs.sh <run-url\|id> [N]` | Tail (default 300) of each **failed** job's log. Use this, not `gh run view --log-failed` (unreliable for reusable-workflow jobs) |
| `release.sh <ver> <build\|plugins\|engine> [--push]` | Bump all manifests, commit, tag, optionally push |
| `perf.sh [filter]` | Run the engine performance benchmarks (see Performance tests below) |
| `setup-cache.sh [--status]` | Enable/inspect the shared sccache build cache |

### Slash commands (`.refact/commands/`, local/personal)

- **`/ship`** — review ×2 → `check.sh` → land. In a worktree: `merge_worktree`
  (squash, single commit) then **`git push` separately** (merge is local-only).
  On main: commit + push. Creates a PR only via `/pr`, not by default.
- **`/fix-ci`** — paste a run URL → `ci-status.sh` + `ci-logs.sh` → fix iteratively
  → re-check (schedule via `cron`, don't busy-wait). Caps at 3 rounds.
- **`/issue`** — file a **high-level** labeled issue (feature/bug/initiative).
- **`/pr`** — push the worktree branch + open a PR; **keep the worktree alive**
  until the PR merges (for review changes), then clean up.
- **`/release`** — bump + tag + push from `main`. Tag taxonomy below.

### Worktree → main (the normal land flow)

1. Work in the worktree (branch `refact/chat/...` or `refact/task/...`).
2. `merge_worktree` squashes it into `main` as one commit and deletes the worktree.
3. **Merge ≠ push.** `git push origin main` from the main checkout is a separate step.
4. Run review and `check.sh` **in the worktree** before merging — not against the
   main checkout (a stale main checkout yields false review findings).

### Release tags (what triggers what)

| Tag | Triggers |
|---|---|
| `v<ver>` (any tag matches `*`) | All CI builds (engine, gui, vscode, intellij) — no publish |
| `release/v<ver>` | VS Code + JetBrains **publish** |
| `engine/v<ver>` | Engine release |

`tools/bump_release_version.py <ver>` bumps all 7 manifests (intellij, vscode×2,
gui×2, engine `Cargo.toml`, `Cargo.lock`) in one shot;
`release.sh` wraps it with tagging. `refact-lsp` is the only
crate carrying the release version — every other crate stays at `0.1.0`, and
the script aborts if a crate drifts off that without being registered in
`RELEASE_CRATES`.

### GitHub CLI & CI logs

- `gh` is authenticated (`repo` + `workflow` scope) — covers issues, PRs, runs,
  job logs, releases. Projects v2 board would need `gh auth refresh -s read:project,project`.
- For failed CI: use `tools/dev/ci-logs.sh` (walks the jobs API + tails each failed
  job). `gh run view --log-failed` returns nothing for the reusable-workflow matrix.
- Parse run/job ids straight from pasted URLs
  (`.../actions/runs/<id>[/job/<jid>]`).

### Build cache across worktrees (sccache)

Each worktree has its own `target/` (cold build = 10-20 min). **sccache** caches
compiled crates globally so fresh worktree builds become cache hits, and it's
parallel-safe (unlike a shared `CARGO_TARGET_DIR`, which locks).

- Enable/check: `tools/dev/setup-cache.sh` (writes `~/.cargo/config.toml`
  `rustc-wrapper = "sccache"` + `CARGO_INCREMENTAL=0` + `SCCACHE_CACHE_SIZE`).
- `CARGO_INCREMENTAL=0` is **required** for sccache to cache. Trade-off: slightly
  slower single-worktree incremental rebuilds, much faster cold cross-worktree builds.
- npm cache (`~/.npm`) is already shared; use `npm ci --prefer-offline` in worktrees.
- Optional mold linking: install mold (`apt install mold` on Ubuntu), then uncomment the `-B/usr/libexec/mold` rustflag in `refact-agent/engine/.cargo/config.toml` (adjust the path for your distro); Rust ≥1.90's default rust-lld already links in 2.7–3.4 s, while mold saves about 2 s per link.

### Issues = WHAT, task planner = HOW

GitHub issues are **high-level** (a feature, bug, or initiative — roughly one
task-planner's *name*). The technical breakdown (T-1, T-2, … cards) stays in the
**internal task planner**: isolated, disposable, never synced to GitHub. Label
taxonomy: `component/*`, `type/*`, `P0-critical`/`P1-important`/`P2-nice`,
`needs-triage`, `blocked`.

## Architecture Overview

```
┌─────────────────┐     postMessage      ┌──────────────────┐
│  IDE Plugins    │◄────────────────────►│   Agent GUI      │
│  (VSCode/JB)    │                      │   (React webview)│
└────────┬────────┘                      └────────┬─────────┘
         │ LSP (stdin/stdout)                     │ HTTP + SSE
         │ or HTTP                                │
         └──────────────┬─────────────────────────┘
                        ▼
              ┌─────────────────────┐
              │   Agent Engine      │
              │   (refact-lsp)      │
              │   HTTP :8001 + LSP  │
              └──────────┬──────────┘
                         │
       ┌─────────────────┼──────────────────┬──────────────────┐
       ▼                 ▼                  ▼                  ▼
┌─────────────┐  hidden roles wire map  ┌──────────────┐  ┌──────────────┐
│ Chat Layer  │────────────────────────►│   LLM APIs   │  │  Scheduler   │
│ event/plan  │                         │ 15+ providers│  │ cron + sleep │
└──────┬──────┘                         └──────────────┘  └──────┬───────┘
       │                                                         │
       ├──────────────► Local indexes (CodeGraph) ◄──────────────┘
       └──────────────► Integrations (GitHub, MCP, shell, browser, DBs)
```

- **Engine ↔ GUI**: HTTP commands (`POST /v1/chats/{id}/commands`) and one SSE event bus (`GET /v1/event-bus`, `POST /v1/event-bus/control`). The daemon mounts project routes under `/p/{project_id}/`. Cursors are per topic key, not global.
- **Engine ↔ IDE**: LSP protocol (tower-lsp) for editor integration, plus HTTP for chat and tools.
- **IDE ↔ GUI**: `postMessage` bridge (VSCode `acquireVsCodeApi`, JetBrains `postIntellijMessage`). Events: file context, theme, tool calls.

### Multi-user mode

Off by default. See [the operator guide](docs/multiuser.md) for the trust model, setup,
recovery and checks. `refact-auth-core` owns the shared account file; named grants are
project-local. The standalone engine and daemon must agree on caller, route and topic
permissions. Public links grant a separate read-only projection, never a workspace session.
The UI hides unavailable operations; enforcement belongs on the server. Agent tools still
run with host rights. Use isolated temporary accounts and projects for all tests.

### Background subagents

`subagent` is the unified background-only tool for stateful child trajectories. It returns a child
trajectory immediately and auto-pushes completion. Omitted prompt, tools and raw settings inherit the
parent chat, not `subagent.yaml`; explicit parameters override them. `system_prompt` replaces only the
system text, preserving allowlisted project context. Approval overrides may only narrow parent flags.
The child coordination toolset is always added; explicit `tools` must fit the parent ceiling.
The automatic compression cap is not inherited: the child starts at the 60% default of its own window,
or at the share given by `auto_compression_cap_percent`. Callers can select `model_type` or `model_name`, install a goal (whose budget controls child steps) and
plan, provide `target_files` collision hints, or request an isolated worktree with optional auto-merge.
Use the registered agent interaction and lifecycle tools documented in the engine guide; new work must not
use the retired `delegate` tool. Legacy delegate records remain displayable for trajectory compatibility.

### Goal-owned plans

Plans belong to the owning chat or task goal. Install one with `set_goal(content, criteria?, plan: { content })`; evolve it with `update_goal(note?, plan: { content } | { note })`; read the goal and nested plan projection/history with `get_goal`. There are no standalone plan tools. Legacy `plan` and `plan_delta` roles remain readable as historical context.

### Hidden Goal Budgets

- Chat goal budgets are unlimited by default. `GoalBudget` hard limits (`max_turns`, `max_minutes`, `max_tokens`, `no_progress_turns`) are optional; `None` and zero values disable that limit. `cooldown_ms` and `no_progress_token_threshold` remain concrete. Restore must not backfill `progress.started_at_ms` from goal creation time, and legacy implicit defaults (`10` turns, `15` minutes, `200000` tokens, `2` no-progress turns) self-heal to unlimited on load.

## Cross-Project Conventions

### Rust (Engine)

- **Formatting**: `rustfmt.toml` — 100 char lines, 4-space indent, Unix newlines, `reorder_imports = false`.
- **Async discipline**: All shared state through `GlobalContext` (`Arc<ARwLock<>>`). Drop read guards before `.await`. Never hold `gcx.read()` across await points.
- **Shutdown**: Check `shutdown_flag.load(Ordering::Relaxed)` in loops. Use `select!` with shutdown arm for channel receivers. Never `loop { sleep }` without a shutdown check. Store `JoinHandle` for spawned tasks — no fire-and-forget `tokio::spawn`.
- **Lock ordering**: Always acquire `gcx` ARwLock before inner mutexes. Reversing order risks deadlocks in background threads.
- **Error handling**: `Result<>` with contextual errors. `.ok_or_else()` over `.unwrap()` for runtime data.

### TypeScript/React (GUI)

- **Linting**: ESLint strict-type-checked, 0 warnings. Prettier enforced in CI.
- **State**: Redux Toolkit + RTK Query. Always use selectors from `features/Chat/Thread/selectors.ts`. Never access `state.chat.threads[id]` directly.
- **Styling**: Radix UI primitives + CSS Modules + design tokens. No inline styles, no hardcoded colors, no magic numbers.
- **File naming**: `PascalCase.tsx` (components), `useCamelCase.ts` (hooks), `camelCase.ts` (utils), `PascalCase.module.css`.
- **No `any` types.**

### Kotlin (JetBrains Plugin)

- Java 17 target. Gradle build with IntelliJ Platform Plugin. Communicates with engine via HTTP + JCEF webview for chat.

### Python (Backend)

- Python 3.10+. FastAPI + Uvicorn. Type hints expected.

## Project Config Locations

| Scope | Path | Contents |
|---|---|---|
| User config | `~/.config/refact/` | `default_privacy.yaml`, `providers.d/*.yaml` |
| Cache | `~/.cache/refact/` | Shadow repos, logs, telemetry, integrations |
| Project | `.refact/` | `trajectories/`, `knowledge/`, `tasks/`, `integrations.d/`, `model_defaults.yaml` (per-project model slot overrides) |
| System prompts | `refact-agent/engine/yaml_configs/defaults/` | Modes, subagents, toolbox commands; `%MODELS_INFO%` expands to the configured model/access snapshot when enabled |

### AGENTS.md Scoping Rules

AGENTS.md files can appear at any directory level. Scope = entire directory tree rooted at that folder. More-deeply-nested files take precedence on conflicts. Direct user instructions override all AGENTS.md content.

## Common Pitfalls

- **Shutdown hangs**: `loop {}` without `shutdown_flag`, bare `.recv().await`/`.changed().await` without `select!` + timeout, `tokio::spawn` without stored handle.
- **Lock inversion**: `gcx.read().await` → inner mutex is safe order. Reversing (inner mutex → gcx) causes deadlocks under load.
- **Event-bus gaps**: A gap or epoch change invalidates the affected topic cursor. Request a fresh snapshot before applying more deltas; never reuse cursors across identities.
- **Thinking block signatures**: Anthropic thinking blocks with cryptographic signatures must be preserved byte-for-byte. No JSON rebuilding, no field reordering.
- **GUI state**: Chat/history state is ephemeral (not persisted). Only `tour` and `userSurvey` survive Redux persist.
- **CodeGraph docs**: Source-code indexing is CodeGraph-backed and stored under `~/.cache/refact/codegraph/`; memory/knowledge search is a lexical `KnowledgeIndex` plus knowledge-graph expansion (no vector/embedding search), and past-chat search (`search_trajectories`) is BM25 keyword search over saved trajectories. Do not describe old AST database internals, and do not document CodeGraph-specific CLI flags unless they exist in `global_context.rs`.
