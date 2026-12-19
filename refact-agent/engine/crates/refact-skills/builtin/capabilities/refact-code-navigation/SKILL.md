---
name: refact-code-navigation
description: Locate symbols and callers and recover from missing or incomplete search results.
user-invocable: false
---

# Search and code navigation

Start with a question that source can answer. “Where is the timeout set?” may mean the public option, its default, or the point where a process is actually stopped. Find one concrete name or error string, then trace it from input to effect. A definition alone rarely establishes behavior.

## Choose the first lookup

- **Know a filename or suffix?** Use `tree` for layout or `await glob(pattern="**/*timeout*.rs", path="src/")` for paths. A glob does not search contents. `*` stays within a path segment; `**` crosses directories. Check `truncated` before relying on a path list.
- **Know an identifier?** `await search_symbol_definition(symbols="Parser,parse_timeout")` accepts comma-separated names. Inspect `definitions` by `path`, `kind`, `line1` and `line2`; disambiguate same-name methods by receiver and imports. Check `not_found` separately. `suggestions` are spelling leads, not resolved definitions. Lookup uses CodeGraph without waiting for indexing to finish.
- **Know a message, option, route or syntax?** Use `search_pattern` for regex matches in a file, a directory ending in `/`, or `workspace`. For a language filter, Python `grep(r"\bparse_timeout\b", "src", glob="*.rs", context=2)` is synchronous. Both use Rust regex syntax: escape literal punctuation, use `(?i)` for case-insensitive search, and inspect context instead of using lookaround or backreferences.
- **Looking for project guidance?** Before tracing a specialized workflow, activate its matching skill. If none is listed, try offline `await skill_search(query="database migrations")` when offered. For a missing pack, check `<root>/<id>/SKILL.md` directly in the active checkout: `.claude/skills`, `.agents/skills`, `.refact/skills`, then configured additional roots. Later valid definitions win. Use `await skill_diagnose(name="migrations")` to verify resolution; a file hit alone doesn't establish the active ID.

## From an occurrence to a claim

Check `tools()` and `help("search_pattern")` for current bindings. For example, on this repository find the engine's description of CodeGraph without scanning its implementation:

```python
if "search_pattern" in tools():
    r = await search_pattern(pattern="CodeGraph", scope="refact-agent/engine/AGENTS.md", max_total_matches=3)
    if r["ok"] and r["data"]:
        for hit in r["data"]["matches"]:
            print(hit["path"], hit["line"], hit["text"][:160])
        print("truncated:", r["truncated"] or r["data"]["truncated"])
    else:
        print(r["error"], r["text"][:300])
```

That proves what the instructions say, not what the engine does. For a behavior question:

1. Open the relevant branch with `cat` or `read(path, max(1, line-8), line+12)`; `read` uses inclusive, one-based lines. Capture the guard, fallback and return value, not just the matching line.
2. Search the containing function's name. Separate definitions, callers, re-exports and tests. For a rename, also check serialized strings, aliases, feature gates, registration tables and fixtures. A search for `name\(` alone misses callbacks and method references.
3. Follow one actual caller through argument construction to its handling of the result. For a timeout, compare “omitted” with an explicitly supplied zero. Find the test that distinguishes those inputs or report that the branch is untested in the inspected scope.
4. Cite the decisive `path:line` and the checkout or commit. Workspace tools may reflect live editor text; `read` sees disk. For a pinned comparison use `await git("show", rev, path)` with a repo-relative path rather than today's line numbers.

## When results look wrong

An empty lookup can mean an incomplete or unhealthy index, unsupported syntax, a wrong root or a genuinely absent symbol. Check the path and spelling, then use scoped text search when graph support is missing. Do not retry an unhealthy index blindly or work around a privacy refusal.

Limits on files, matches per file and total matches apply independently. A common generated file can consume the budget. Split by subsystem and search for a distinctive literal; inspect skipped files and truncation notices. `grep(..., data=True)` exposes `files_searched`, `files_skipped`, `total` and `truncated`. Ignored, protected, binary or oversized content can be absent; a narrow line range need not bypass a whole-file byte cap. Report “no matches in the searched Rust files,” not “no callers anywhere.”
