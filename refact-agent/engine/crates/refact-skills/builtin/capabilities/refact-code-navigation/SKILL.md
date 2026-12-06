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
