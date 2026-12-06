# Pebble Ledger smoke fixture

Use with [the SK-41 runbook](../../../../../docs/skills/live-smoke.md). Copy
`project/.` (including hidden directories) into a new disposable workspace.
Never open or modify this tracked copy through a live engine.

- `.agents/skills/pebble-notes`: winning inline pack, one text companion and
  an isolated `ARGS`-only echo function. `.claude` has a shadowed copy; the
  higher-priority `.refact` copy is intentionally invalid.
- `.refact/skills/pebble-{manual,hidden,fork}`: invocation and scope probes.
- `packs/marketplace.json` and `packs/pebble-import`: local source, staged review
  and drift; the missing prerequisite is deliberate. `scripts/display.py` is
  data to review, not an install hook. Do not execute it in the smoke.
- `ledger.py` and `sample.html`: tiny read/review/visual inputs with no service.
- `mcp_stdio.py`: optional fixture-only MCP static skill, no network or logs.
- `attach.cjs`: Playwright wrapper for the real packaged project. No test server,
  route mocks, service workers or provider credentials.

The prep card validates static inputs only. Browser and live provider outcomes
belong to SK-41.
