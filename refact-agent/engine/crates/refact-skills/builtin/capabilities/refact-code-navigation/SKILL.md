---
name: refact-code-navigation
description: Use for locating files, symbols, and exact source evidence in the active workspace.
user-invocable: false
---

# Search and code navigation

- Start with narrow `tree` or `glob` scope to find candidate paths. Use `search_symbol_definition` for known symbols and `search_pattern` for text or caller discovery. Follow with `cat` or `read` on a small line range. Keep paths relative to the active workspace/worktree.
- Treat fuzzy definition matches as suggestions. Check definition lines and callers before inferring behavior. Rust regex syntax in `search_pattern` and `grep` lacks lookaround/backreferences. Scope searches by path and cap results rather than dumping the repo.
- Check match paths/line numbers, limits and truncation; no results may mean missing index coverage, ignored or protected paths, not absence. If CodeGraph is unavailable, use approved text search and inspect the files directly. Permission and privacy filtering still apply; do not route around a refusal.
- Use `tools()` and `help("search_pattern")` for current arguments. For example, on this repository search just the engine instructions, not the entire workspace:

```python
if "search_pattern" in tools():
    r = await search_pattern(pattern="CodeGraph", scope="refact-agent/engine/AGENTS.md", max_total_matches=3)
    if r["ok"]:
        for hit in r["data"]["matches"]:
            print(hit["line"], hit["text"])
        print("truncated:", r["truncated"] or r["data"]["truncated"])
    else:
        print(r["error"])
```

## Locate, inspect, and establish coverage

1. Use `tree` for shape, `glob` for a path pattern, and `search_pattern` for text/regular expressions. Start with one subsystem root and a file filter; escape regex metacharacters when searching for literal code. For a rename or call-site audit, search both definitions and uses, including tests and configuration where relevant.
2. Use `search_symbol_definition` for exact identifiers. A suggestion is not a definition. This lookup uses the graph index without waiting for it to finish; a missing result can mean indexing is incomplete or the parser did not extract the symbol. Fall back to a scoped text query and inspect real source in the current checkout.
3. Follow results with `cat` or Python `read` for a precise range. For candidate-vs-base comparisons or stable references, use `git("show", rev, path)` instead of reading the current file. Workspace tools may see live editor content; name the revision or buffer context when it matters.
4. Search is bounded by file, result and byte limits. Returned match counts are bounded findings, not proof of exhaustiveness; unreadable or oversized files may be skipped. Narrow by directory, extension and literal identifiers. A requested line range is applied after the file is opened; it does not necessarily bypass a whole-file byte cap. Do not equate no matches with absence when scope or coverage is uncertain.
