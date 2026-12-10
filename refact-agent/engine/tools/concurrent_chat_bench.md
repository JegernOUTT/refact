# Concurrent chat benchmark

Run the provider-free quick baseline:

```bash
cd refact-agent/engine && cargo run -p refact-app --features bench --bin concurrent_chat_bench -- --quick
```

The command writes one `refact.concurrent_chat_benchmark.v2` JSON report to stdout. It runs the fixed 1/4/8/16/32-chat, logical 1/10/50 MiB, 10/50/200-descriptor trajectory matrix plus a provider-free `python-tool-pool-8-chats-50-tools` fixture in an isolated Tokio workspace. Quick mode caps materialized history at 8 KiB and reports both logical and materialized history bytes. Schema v2 replaced v1 when the tool-pool fixture moved to the Python path below; v1 tool-pool numbers measured direct provider calls of catalog tools, which the engine no longer accepts, and are not comparable.

Every trajectory workload saves real `ChatSession` snapshots through `save_trajectory_snapshot`, performs same-directory concurrent trajectory saves and rapid same-chat checkpoints, reloads a saved trajectory to verify integrity, and runs real index upsert/rebuild paths. Files and byte amplification are derived from filesystem deltas.

The turn-pool fixture serializes `REFACT_TOOL_CATALOG_SNAPSHOTS` while comparing `legacy` (`0`) and `pooled` (`1`) behavior with the same deterministic seed. The provider is declared only the native tools and `python`, so the fixture drives the production path a model's catalog-tool calls take: each of 8 sessions, one after another, acquires its turn's catalog (50 deterministic tools and `python`), prepares the request schema and aliases, and runs one provider `python` call through `process_tool_calls_once`; the call's script (Python tool runtime, in-thread worker) makes 50 catalog calls through the Python dispatcher, each with its own confirmation preflight, execution lookup and runtime against the turn's catalog and pool. It starts with an 8-call same-name batch (`asyncio.gather`) whose calls all hold an instance of the tool at once, so the pooled variant expands the turn pool 7 times per chat; the batch's runtime samples include that wait for the batch. The script checks it received every result in call order, and the harness checks the dispatcher's call records and the fixture tools' runs against the script. Catalog-call runtime returns an immediate result and is reported separately from `tool_start_overhead_latency`; `python_call_latency` reports each `python` call's runtime, its script and every call it made. Its test runs from `refact-app`, which installs the Python tool runtime: `cargo test -p refact-app --features perf-tests --test tool_pool -- --test-threads=1 --nocapture`.

`tool_pool_workload.counters` reports immutable catalog builds, mutable vector builds, parallel-vector expansions, confirmation/preflight starts and checks, execution lookups, `python_calls`, catalog `tool_calls`, `fixture_tool_executions`, runtime calls, and errors; every sample must count exactly what the workload derives for the production path (`ToolPoolWorkload::expected_counters`): per sample, 8 `python` calls and 400 catalog calls, each checked, looked up and run once (408 of each); legacy builds 8 catalogs and 816 mutable vectors, pooled 1 catalog, 8 turn pools and 56 parallel expansions. Its comparison reports p50/p95/p99 latency summaries, catalog/preflight operation reduction, and `remaining_stage` whenever the ≥80% reduction, <100 ms p95 tool-start, or <1 ms warm schema/alias threshold misses; T-12 should use that stage as its measured-only input. The report intentionally contains no simulated GUI timing, watcher or provider/MCP/network activity.

Run the full-history soak benchmark explicitly in a release build:

```bash
cd refact-agent/engine && cargo run --release -p refact-app --features bench --bin concurrent_chat_bench -- --soak
```

CI runs the bounded quick fixtures and structural invariant tests; soak is for deliberate local before/after measurements.

Run the provider-free full-system fixture in CI-sized form through its test, or collect the release soak report explicitly. The fixture starts Buddy, so its test lives in `refact-app`, which installs every runtime the binary does:

```bash
cd refact-agent/engine && cargo test -p refact-app --features perf-tests --test full_soak -- --test-threads=1 --nocapture
cd refact-agent/engine && cargo run --release -p refact-app --features bench --bin concurrent_chat_bench -- --full-soak > /tmp/refact-full-soak.json
```

`--full-soak` uses an isolated workspace and exercises actual chat sessions, queue processors, trajectory writer/index coordinator, trajectory watcher, CodeGraph's in-memory service and background scheduler, Buddy, task/goal and background-agent monitors, scheduler, exec registry, and session-cleanup startup. It uses deterministic local generation deltas and local tools; it makes no provider or network calls. The report compares `legacy` and `optimized` rollout switches serially on the same executable and machine, and labels this accurately as a **synthetic same-version comparison**, not a historical Wave 0 baseline.

The four performance switches are enabled by default: `trajectory_writer_enabled`, `trajectory_index_coordinator_enabled`, `trajectory_watcher_self_write_enabled`, and `tool_catalog_snapshots_enabled`. Configure them through the complete `POST /v1/trajectory-settings` configuration returned by `GET /v1/trajectory-settings`; do not construct a partial payload because omitted fields reset to defaults. `REFACT_TRAJECTORY_WRITER`, `REFACT_TRAJECTORY_INDEX_COORDINATOR`, `REFACT_TRAJECTORY_WATCHER_SELF_WRITE`, and `REFACT_TOOL_CATALOG_SNAPSHOTS` are recovery overrides that take precedence over persisted settings and accept truthy `1`, `true`, `yes`, or `on`; use `0` or `false` to disable one switch and recover its legacy path. Persisted writer, index coordinator, and tool catalog setting changes require an engine restart; watcher self-write suppression changes apply live. Trajectory JSON and index schema stay unchanged, with no migration or data deletion.

Full soak sets all four switches to `0` for `legacy` and all four to `1` for `optimized`, serializes the samples, restores every prior environment value, and reports every switch state. Its counters include catalog snapshot and turn-pool build counts alongside p95 queue wait, first delta, checkpoint return, required flush, precise end-to-end tool-call latency, its session/history, catalog/pool, alias, confirmation, hook, execution, postprocess/privacy, session-merge/event, and checkpoint stages, SSE serialization/broadcast, trajectory/index write bytes, session queue counters, monitor/cleanup scans, CPU/RSS, process IO, errors, tool ordering, and trajectory restore results. CodeGraph is an actual in-memory service whose background task drains the isolated workspace queue.

Run the focused high-rate delta and large-history fanout fixture with:

```bash
cd refact-agent/engine && cargo run --release -p refact-app --features bench --bin concurrent_chat_bench -- --fanout > /tmp/refact-chat-fanout.json
```

`--fanout` streams 512 deltas through a 3-active/1-lagging subscriber setup against a 256-message, 1 MiB history. It reports deltas/sec, operations/bytes per delta, emit-lock wait, SSE serialize/broadcast and first-delta latency, large-history snapshot clone/serialization bytes and time, subscriber counts, and verified lag recovery. It fails if an active subscriber lags or recovery sequence monotonicity is broken.

Run the provider-free automatic memory-enrichment benchmark with:

```bash
cd refact-agent/engine && cargo run --release -p refact-app --features bench --bin concurrent_chat_bench -- --auto-enrichment > /tmp/refact-auto-enrichment.json
```

`--auto-enrichment` exercises automatic enrichment, lexical knowledge and trajectory retrieval, current-chat exclusion, card construction, and bounded fallback paths with local data only. Its fixed matrix covers 1/10/50/100 chats; 1/2/8 knowledge roots; 0/10/1000 knowledge files; repeated and distinct queries; histories; and privacy exclusions. The report uses only hashed chat identities and numeric timing/count metrics, provides p50/p95/p99 per stage, reports lock contention and maximum search concurrency, marks every stage exceeding 15% of accounted time, and exposes repeated work.
