# Refact Agent Engine (`refact-lsp`)

`refact-lsp` is the local Rust engine behind Refact. It runs on the user's machine, exposes HTTP and LSP entry points for IDE clients, maintains workspace indexes, talks to configured model providers, and executes the tools used by chat and autonomous agent workflows.

The engine is designed for local-first/BYOK usage: provider credentials and project state live in local configuration directories, while model calls go only to the providers or local runtimes the user enables.

## What the engine provides

- **HTTP and HTTPS API** on loopback for chat commands, SSE subscriptions, caps, tools, integrations, knowledge, tasks, trajectories, and voice endpoints.
- **LSP transport** over stdio or TCP for IDE integrations.
- **Chat and agent runtime** with streaming deltas, tool calls, pause/confirmation handling, subagents, and trajectory persistence.
- **Code intelligence** with workspace file tracking, CodeGraph symbol/reference indexes, lexical knowledge search, and code lens.
- **Provider registry** that loads BYOK/local provider configs and dynamically refreshes available models.
- **Tooling layer** for filesystem edits, search, shell/cmdline execution, browser automation, MCP, knowledge, tasks, and VCS workflows.
- **Integrations** for GitHub, GitLab, Bitbucket, PDB, PostgreSQL, MySQL, command-line tools, long-running services, and MCP transports.

## Build and run

Development builds use the repository-pinned `nightly-2026-11-04` toolchain. Ordinary
`cargo build`, `cargo run`, and `cargo test` compile `refact-lsp` with four frontend
workers. All profiles use LLVM, including release and `ci-release`. Cranelift is
not supported: the pinned backend failed panic-containment verification. The
executable build peaked around 42 GiB RAM and test compilation around 48 GiB;
leave at least 48 GiB available, allow extra headroom for tests, and avoid
concurrent engine builds. Ordinary Cargo does not enforce a
memory guard; `tools/dev/rust-dev.py` provides a guarded, API-only workflow.

Use a rustup-managed toolchain in RustRover and reload the Cargo project after
updating. An explicit IDE toolchain or `RUSTUP_TOOLCHAIN` overrides repository
discovery. Stable Cargo cannot parse the development profile-rustflags configuration; CI
explicitly disables that configuration and retains stable LLVM builds. Hosts
must have the pinned nightly toolchain available for local development.

```bash
cd refact-agent/engine

# Fast type/borrow check
cargo check

# Debug build
cargo build

# Release build with default features
cargo build --release
```

Run a standalone server for development:

```bash
cargo run -- --http-port 8001 --logs-stderr --workspace-folder /path/to/project
```

Useful flags:

- `--http-port <port>` (`-p`) selects the standalone HTTPS port, overriding `https.port` when nonzero. Direct loopback HTTP for IDEs and administration uses the same port by default. LAN HTTP only redirects browser bookmarks for the advertised host; it never serves the API.
- `--local-http-port <port>` moves local HTTP to a separate `127.0.0.1` port. Pass this local port to `refact https status --port`. For example, `--http-port 8443 --local-http-port 8001 --lsp-port 8002` preserves the VS Code debug ports.
- `--http-host <ip>` overrides the standalone HTTPS `bind`. A non-loopback address opts into LAN access. Disabling HTTPS never exposes HTTP on the network.
- `--lsp-stdin-stdout 1` runs the LSP transport over stdio.
- `--lsp-port <port>` runs LSP over TCP.
- `--workspace-folder <path>` seeds workspace indexing before an IDE connects.
- `--ast` and `--wait-ast` remain compatibility flags for clients that still request the old AST switch; source-code indexing is handled by CodeGraph.
- `--logs-stderr` sends logs to stderr; otherwise logs are stored under `~/.cache/refact/logs/`.
- `--only-create-yaml-configs` creates default YAML configuration files and exits.

CodeGraph opens during startup and stores its SQLite database under `~/.cache/refact/codegraph/`. For readiness, subscribe to the `workspace.indexing` topic on `/v1/event-bus`: it delivers a snapshot and subsequent updates. `POST /v1/indexing/refresh` republishes the last known status; it does not start indexing.

Run `cargo run -- --help` for the full option list.

## Embedded standalone GUI

Open `http://127.0.0.1:8001/` on the host for the example above. Run `refact https status --port 8001` to find its HTTPS URL, public CA download and fingerprint. The embedded page uses its own origin for `/v1` and SSE.

`cargo build`, `cargo run`, and release builds automatically run the GUI build from `refact-agent/gui`, copy `dist/chat` into `refact-agent/engine/assets/chat/dist/chat`, and embed those assets into `refact-lsp`. Node.js and npm must be available for normal engine builds. Set `REFACT_SKIP_GUI_BUILD=1` only for API-only developer builds that intentionally do not refresh the embedded GUI assets.

`refact`, standalone `refact-lsp` and the daemon default to loopback HTTPS. Set `https.enabled` and `https.port` (`0` for automatic) in `~/.config/refact/server.yaml` for standalone or `daemon.yaml` for the daemon. Check existing LAN binds before starting.

To change HTTPS, LAN access or mDNS discovery without restarting, use **Settings → General → Network access** in a local project browser, **Settings → Network access** in the daemon dashboard, or `refact https --help` for CLI options. [Verify the public CA and pair a trusted browser](../../docs/https.md) for remote Voice Calls. Approval grants full owner access, including tools. For other people, use [multi-user accounts](../../docs/multiuser.md).

### OAuth from another machine

Some providers (Claude Code, OpenAI Codex, Google Antigravity, and xAI) redirect the browser to a loopback address after sign-in. Ordinary and LiteLLM-managed MCP integrations can also do this. If the browser cannot reach that address, copy the full URL from its address bar, open **Sign-in didn’t finish?** in Refact, and paste it there. Do not share the callback URL: it contains a one-time authorization code. OpenAI Codex and xAI offer device sign-in in the same recovery section. GitHub Copilot uses a device code from the start.

Use trusted HTTPS for recovery. If you use an SSH local forward instead, forward only the local UI port (daemon default `8488`), never the OAuth callback. **A loopback tunnel grants owner access.** Paste the callback only into your own sign-in form.

## Refact daemon

The daemon serves `/daemon/v1/*` and proxies `/p/<project>/v1/*` to the project worker. `GET /daemon/v1/status` is public and read-only. Keep the `Bearer` token in `daemon.json` private: it grants owner access.

Managed workers serve their API only over loopback HTTPS. The daemon verifies worker certificates against the local CA. Workers verify the daemon the same way for callbacks, even if browser HTTPS is off. Workers ignore `server.yaml`. Only explicitly selected custom worker fixtures (`REFACT_DAEMON_WORKER_CMD`) retain the legacy HTTP transport.

If you previously installed a separate worker build, reselect a compatible build with `refact update engine <version|local-build-path>`. Older selections lack verified HTTPS support and are refused rather than launched with HTTP.

For MCP OAuth redirects without a configured callback URL, managed workers use a separate, ephemeral HTTP port on `127.0.0.1`. It serves only `GET /v1/mcp/oauth/callback`, not the worker API.

## Tests

```bash
cd refact-agent/engine
cargo check
cargo test --lib
cargo test --doc
```

Python integration tests under `tests/` expect a running `refact-lsp` instance and are not part of the quick local check.

## Configuration

The engine uses these local locations by default:

| Location | Purpose |
| --- | --- |
| `~/.config/refact/` | User configuration, provider YAML files, privacy settings, global customization |
| `~/.config/refact/providers.d/*.yaml` | BYOK/local provider configs loaded by the provider registry |
| `~/.cache/refact/` | Logs, caches, worktrees, integration state |
| `.refact/` in a workspace | Project trajectories, knowledge, tasks, integrations, and customization overrides |

Provider setup is normally handled from the GUI, but the engine ultimately loads YAML files from `providers.d`. Current provider families include OpenAI-compatible APIs, Anthropic, OpenRouter, Ollama, LM Studio, vLLM, Groq, DeepSeek, Doubao, xAI, Google Gemini, Qwen, Kimi, Zhipu, MiniMax, GitHub Copilot, Claude Code, and custom endpoints. Available models are derived from provider config and provider/runtime catalogs instead of a fixed hard-coded model list.

### Command credentials and LiteLLM

Custom and native LiteLLM providers may obtain a credential from a command in their **user-level** `~/.config/refact/providers.d/*.yaml` config. For a generic LiteLLM gateway, create (for example) `~/.config/refact/providers.d/team-gateway.yaml`:

```yaml
base_provider: litellm
endpoint: https://gateway.example/v1
api_key: ""
credential:
  type: command
  command: credential-helper
  args: ["token"]
  timeout_ms: 5000
  refresh_interval_ms: 300000
  # cwd: /optional/working/directory
  # env_passthrough: ["PROFILE_NAME", "CREDENTIAL_*"]
enabled: true
# Optional: discovered models are enabled by default.
# disabled_models: [legacy-model]
```

The native provider obtains every accessible alias dynamically from `/v1/models` and enriches entries when `/v1/model/info` is available, so models do not need hand-written capability records. Discovered aliases are enabled by default; model toggles persist explicit opt-outs in `disabled_models`. LiteLLM aliases identified as Responses models are routed to `/v1/responses`; other aliases use the appropriate OpenAI-compatible chat route.

`credential` and a non-empty `api_key` are mutually exclusive. Existing static `api_key` values and `$ENV_VAR` references remain supported unchanged. The helper is executed directly with the listed arguments, never through a shell; use a shell executable and explicit arguments only when shell behavior is intentional. `cwd` and `env_passthrough` are optional, while `timeout_ms` and `refresh_interval_ms` default to 5,000 ms and 300,000 ms if omitted. Command credentials are accepted only for `custom` and `litellm` base providers.

Helper stdout is trimmed and used only as the credential. It is cached in process memory until the refresh TTL, then regenerated; after a provider returns 401 or 403, the engine regenerates it and retries once. Helper output is never persisted or included in errors. The child starts with a scrubbed environment containing a small platform-safe baseline; add only required names or wildcard patterns to `env_passthrough`. Command credentials are not accepted from project-level configuration.

Failures are deliberately sanitized. Check the executable path, `cwd`, timeout, exit status, non-empty UTF-8 stdout, output size, and required `env_passthrough` entries locally; helper stdout and stderr are not echoed in diagnostics.

## API overview

Selected HTTP endpoints under `/v1`:

| Endpoint | Purpose |
| --- | --- |
| `/ping` | Health check and process identity |
| `/caps` | Current provider/model/tool capabilities |
| `/chats/{id}/commands` | Queue chat commands such as user messages, aborts, retries, and tool decisions |
| `/chats/subscribe` | SSE stream for chat snapshots, deltas, queue changes, and runtime updates |
| `/tools` and `/tools-check-if-confirmation-needed` | Tool metadata and confirmation checks |
| `/event-bus` | Topic streams (subscribed through `/event-bus/control`), including CodeGraph indexing status (`workspace.indexing`) |
| `/indexing/refresh` | Rate-limited POST to republish cached indexing status without rescanning |
| `/ast-file-symbols`, `/codegraph-search` | File definitions and hybrid code search |
| `/integrations`, `/integration-get`, `/integration-save` | Integration configuration |
| `/knowledge/*`, `/knowledge-graph` | Memory and knowledge graph operations |
| `/tasks/*` | Task board operations |
| `/`, `/index.html`, `/favicon.ico`, `/dist/chat/*` | Embedded chat GUI assets served by the HTTP server |

Chat clients use the commands API plus `/v1/chats/subscribe` SSE events rather than the legacy one-shot chat endpoint.

## Source pointers

| Path | Notes |
| --- | --- |
| `crates/refact-app/src/main.rs` | `refact-lsp` binary entry; the worker startup itself is `run_with_cmdline` in `src/lib.rs` |
| `crates/refact-app/src/daemon/` | Headless daemon, CLI client and supervisor (binary `refact`) |
| `src/global_context.rs` | Shared state, CLI options, provider loading, workspace initialization |
| `src/http/routers/v1/` | HTTP route handlers |
| `src/chat/` | Chat sessions, queues, streaming, tools, trajectories, history limits |
| `src/chat/trajectory_ops.rs` | Handoff and trajectory selection helpers for model-switch, handoff preview/apply, and plan carry-over |
| `src/llm/` | Provider wire-format adapters and streaming conversions |
| `src/providers/` | Provider implementations and registry |
| `src/tools/` | Tool catalog (`tools_list`, `tools_description`) and the builtin tools core still owns (file edit, cat/glob, shell/process, codegraph, apps, goals, task memory and documents, agent spawn/merge/lifecycle, waits, review); `src/wiring/tools.rs` is the seam the other builtin tools register through |
| `crates/refact-tools/` | The other builtin tool implementations and the builtin tool factory; binaries call `refact_tools::install()` before the engine starts |
| `src/codegraph/` | CodeGraph startup, persistent DB path, background indexing, and status helpers |
| `src/indexing_routing.rs` | Routes source files to CodeGraph while excluding memory-plane paths |
| `crates/refact-codegraph/` | SQLite graph store, FTS retrieval, facade, analytics, and graph tools support |
| `crates/refact-codegraph-parsers/` | Tree-sitter symbol/reference extractors and language normalization |
| `crates/refact-codehealth/` | Deterministic code-health and duplication analysis |
| `crates/refact-codewiki/` | Code-map/wiki scoring and link graph helpers |
| `crates/refact-git-intel/` | Churn, coupling, blame, provenance, and change-risk helpers |
| `src/tasks/` | Task board storage and events |
| `src/yaml_configs/` | Default modes, toolbox commands, subagents, and provider templates |

## CodeGraph and knowledge retrieval

CodeGraph is the source-code index. It stores graph nodes, edges, symbols, file hashes, and FTS text in SQLite under `~/.cache/refact/codegraph/`, then powers symbol definitions, code lens data, hybrid code search, and CodeGraph analysis tools. Parser coverage currently includes Rust, Python, JavaScript/JSX, TypeScript/TSX, Java, Kotlin, C, C++, Bash, Elixir, OCaml, Haskell, Go, C#, Ruby, PHP, Swift, and Scala.

Knowledge retrieval uses the local lexical `KnowledgeIndex`, with graph expansion for related memories. Trajectory search reads persisted conversation data locally. Workspace enqueueing runs through `src/indexing_routing.rs`, which excludes memory-plane roots such as knowledge and trajectories from CodeGraph source indexing. Existing knowledge, trajectories, configuration, and cached user data are not deleted by feature removal.

CodeGraph-dependent built-in tools are `search_symbol_definition`, `codegraph_overview`, `code_health`, `git_risk`, `code_why`, `code_duplication`, `security_scan`, `pr_blast`, and `code_map`.

## Contributing

- Root repository: <https://github.com/JegernOUTT/refact>
- Docs: <https://github.com/JegernOUTT/refact/wiki>
- Issues: <https://github.com/JegernOUTT/refact/issues>
- Discussions: <https://github.com/JegernOUTT/refact/discussions>

Run `cargo fmt`, `cargo check`, and the relevant tests before submitting engine changes.
