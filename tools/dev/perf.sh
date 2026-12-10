#!/usr/bin/env bash
# perf.sh — run the engine performance benchmarks.
#
# These live behind the `perf-tests` feature so they stay out of the correctness
# gate: they execute real workloads and measure wall-clock, CPU and IO, so they
# are slow and only meaningful when run single-threaded on an idle machine.
#
# Usage:
#   tools/dev/perf.sh              # run every perf_harness benchmark
#   tools/dev/perf.sh fanout       # run only benchmarks matching "fanout"
#
# Note: the CPU and IO counters are Linux-only, so some assertions are skipped
# or unavailable on macOS and Windows.
set -euo pipefail

FILTER="${1:-chat::perf_harness}"

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root/refact-agent/engine"

if [ -n "$(pgrep -f 'cargo (test|build|check)' || true)" ]; then
  echo "⚠ Another cargo process is running; benchmark numbers will be unreliable." >&2
fi

echo "▶ Running engine performance benchmarks (filter: $FILTER)"
cargo test -p refact-lsp --lib --features perf-tests -- \
  "$FILTER" --test-threads=1 --nocapture
# The tool-pool fixture runs its catalog tools from `python` calls and the full soak starts Buddy,
# runtimes core's own tests cannot install: both fixtures run from refact-app, which installs every
# runtime the binary does, and the full soak's Buddy-never-starts case runs in a process of its own.
# Their tests keep the chat::perf_harness path, so the same filter selects them.
cargo test -p refact-app --features perf-tests --test full_soak --test full_soak_without_buddy --test tool_pool -- \
  "$FILTER" --test-threads=1 --nocapture
