# Code Mode skill tools

An active pack may declare tools in `tools.json` (the `refact_skills::tool_manifest` V1 format). An entrypoint is a bounded UTF-8 `.py` regular file. It receives `ARGS` as a typed JSON object, and its last expression supplies the JSON result. It has no shell, stdout, host filesystem, network, ambient environment, native helpers, or persistent interpreter state.

An eligible Code Mode run discovers the helpers via `tools()` and `help(name)`. Use `await skill_tool_search(query="title")` (or `query=""`) to get up to 16 entries in `result["data"]["tools"]`, with input and optional output schemas. Pass the exact ID, such as `vendor:library/fiction/echo@v1`, to `await skill_tool_call(tool_name=..., args={...})`. A hit is not a grant. Every invocation requires a person to approve it once. As with other Python host calls, denied calls raise `PermissionError` and invalid arguments raise `TypeError`; results and failures appear in the run's call records. There is no native registration or alias for either helper or any skill tool.

## Operator trust

The engine does not infer authorization from installation, activation, or a skill's own claims. The local operator can configure `REFACT_SKILL_TOOL_GRANTS_JSON` in the **engine process environment** before starting it. The value is a JSON array (64 records and 64 KiB at most). Each record has these fields:

| Field | Value |
| --- | --- |
| `chat_id` | The exact destination chat ID |
| `checkout` | The canonical enforced checkout path, or `null` for an unscoped chat |
| `skill_id` | The exact active skill ID, including any `plugin:` qualifier |
| `canonical_root` | The canonical skill directory containing `SKILL.md` |
| `skill_sha256` | The SHA-256 hex digest of the exact `SKILL.md` bytes |
| `manifest_sha256` | The SHA-256 hex digest of the exact `tools.json` bytes |
| `entrypoints` | Map of all manifest entrypoint paths to the SHA-256 hex digests of their exact bytes |

Pin content only after review. Restart the engine with a changed environment to replace or revoke operator grants. Internal temporary grants use independent cancellation tokens: the trusted snapshot owner must cancel its token on expiry or revocation. Neither grant source is accessible through tool calls.

The bridge revalidates the actual activation and resolver winner, run/session and worktree scope, Code Mode availability, live skill/mode restrictions and filename privacy policy. The runner checks the pinned files before and after approval using bounded descriptor-relative opens that refuse symlinks, then executes the pinned bytes. An expired or invalid pack does not disable unrelated active packs. Binding fails closed on non-Unix platforms.
