# First-party capability guide coverage

This is a source audit and maintenance index, not a skill, configuration input,
dynamic tool manifest (SK-3/SK-4), or dispatch allowlist. `SKILL.md` provides
static usage guidance; loading it does not make a tool available or change
approvals. Use effective native descriptions, Python `tools()`/`help()`, and
`help("engine")` for live signatures.

## Audit sources (relative to `refact-agent/engine`)

- `src/tools/tools_list.rs`: `builtin_system_tools`, `get_builtin_tools`,
  integration/config-subagent groups, gating, `select_and_order_mode_tools`,
  `filter_chat_tools`, lazy MCP, and `project_provider_tools`.
- `src/chat/generation.rs` and `src/chat/prepare.rs`: provider-facing projection
  and provider-native web-search selection. `crates/refact-providers/src/registry.rs`
  and `src/providers/` resolve the actual provider/model; model support for tools
  and provider access policy are not implied by registration.
- `crates/refact-python-catalog/src/lib.rs`: `NATIVE_ONLY_TOOLS`, `HELPERS`,
  and binding conditions. `src/python_tool/catalog_binding.rs` builds from the
  authorized catalog; it does not make an unavailable tool callable.
- `crates/refact-python-kernel/src/facades/*.py` and
  `crates/refact-python-tool/src/python_tool/automation.rs`: the `desktop`,
  `browser` and `feeds` Python namespaces and the per-operation records
  (`desktop_<op>`, `feeds_<op>`) they produce; `browser` lowers to `chrome`.
- `src/python_tool/engine_fns/mod.rs`: shipping areas and class metadata. Consult
  `help("engine.<area>")` for function names and `help("engine.<area>.<function>")`
  for the current class, including `automatic_change` in chat/agent areas.
- `src/yaml_configs/customization_registry.rs` and
  `crates/refact-yaml-configs/src/defaults/subagents/`: configured tools are
  exposed only for eligible entries, separate from Rust builtin constructors.

## Builtin tool names

Names use canonical registry spelling. Registration is not default exposure:
mode, role, tool allowlists, features, model capabilities, provider MCP policy,
workspace, and dependencies (for example CodeGraph readiness or availability)
can limit what a chat sees or can execute. Ordinary bindings are usually hidden
from the provider when Code Mode is active, but callable in Python if authorized.

| Guide | Rust builtin tool names |
|---|---|
| [refact-browser-visual-qa](refact-browser-visual-qa/SKILL.md) | `chrome`, `ui_probe`, `mark_elements`, `contrast_audit`, `image_region`, `visual_diff`, `design_system` |
| [refact-task-board](refact-task-board/SKILL.md) | `task_start`, `board_get`, `board_create`, `board_update`, `board_move`, `board_delete`, `ready_cards`, `board_claim`, `board_discover`, `task_board_authority`, `board_create_batch`, `agent_update`, `agent_complete`, `agent_fail`, `assign_agent`, `spawn_agent`, `spawn_ab`, `pick_ab_winner`, `spawn_agents_batch`, `check_agents`, `task_overview`, `agent_diff`, `agent_pulse`, `agent_chat_summary`, `agent_steer`, `agent_ask_planner`, `planner_reply`, `task_questions_list`, `card_comment_add`, `card_comment_list`, `task_broadcast`, `cancel_agent`, `agent_finish`, `mark_done`, `mark_failed`, `finalize_card`, `mark_done_batch`, `mark_failed_batch`, `merge_agent`, `merge_ready_in_order`, `restart_agent`, `task_verify_card` |
| [refact-code-navigation](refact-code-navigation/SKILL.md) | `tree`, `glob`, `search_pattern`, `search_symbol_definition` |
| [refact-codegraph-review](refact-codegraph-review/SKILL.md) | `codegraph_overview`, `code_health`, `code_duplication`, `dead_code`, `security_scan`, `pr_blast`, `code_map`, `git_risk`, `code_why` |
| [refact-computer-use](refact-computer-use/SKILL.md) | — |
| [refact-review](refact-review/SKILL.md) | `review_open`, `review_read`, `review_tour`, `review_finding`, `review_source`, `review_reply`, `review_import_comments`, `review_outbox`, `review_prepare_execution`, `review_record_evidence` |
| [refact-python-code-mode](refact-python-code-mode/SKILL.md) | `python` |
| [refact-web-search](refact-web-search/SKILL.md) | `web`, `web_search` |
| [refact-apps](refact-apps/SKILL.md) | `app`, `app_build`, `app_state`, `app_binding`, `app_layout`, `app_view`, `app_source`, `app_event`, `app_inspect`, `app_screenshot` |
| [refact-artifacts](refact-artifacts/SKILL.md) | Chat artifact links, Python `ARTIFACTS_DIR`, scoped chat artifact operations |
| [refact-worktrees](refact-worktrees/SKILL.md) | `worktree_create`, `worktree_merge`, `work_inspect` |
| [refact-engine-operations](refact-engine-operations/SKILL.md) | — |
| [refact-workspace-files](refact-workspace-files/SKILL.md) | `cat`, `create_textdoc`, `update_textdoc`, `update_textdoc_by_lines`, `update_textdoc_regex`, `update_textdoc_anchored`, `apply_patch`, `undo_textdoc`, `rm`, `mv`, `add_workspace_folder` |
| [refact-shell-processes](refact-shell-processes/SKILL.md) | `shell`, `process_start`, `process_list`, `process_read`, `process_kill`, `process_write_stdin`, `process_subscribe`, `clean_background_processes`, `shell_service`, `tool_job`, `wait`, `schedule`, `pause`, `resume` |
| [refact-git](refact-git/SKILL.md) | — |
| [refact-agents](refact-agents/SKILL.md) | `subagent`, `agents_overview`, `agent_list`, `agent_status`, `agent_result`, `agent_cancel`, `agent_lifecycle`, `agent_message`, `agent_peer_grant`, `agent_mailbox`, `agent_approval`, `progress_report`, `work_overview`, `work_inspect`, `metrics`, `causal_trace`, `disagreement_file`, `disagreement_list`, `disagreement_adjudicate`, `claim_record`, `claim_list`, `team_seat`, `team_role_grant` |
| [refact-knowledge-history](refact-knowledge-history/SKILL.md) | `knowledge`, `create_knowledge`, `get_trajectory_context`, `search_trajectories`, `set_trajectory_label`, `doc_list`, `doc_get`, `doc_create`, `doc_update`, `doc_append`, `doc_delete`, `doc_pin`, `doc_history`, `task_mem_save`, `task_mem_get`, `task_mem_search`, `task_mem_pin`, `task_mem_archive`, `task_mem_unarchive`, `task_mem_inbox`, `task_mem_triage_done`, `organization_list`, `organization_candidates`, `organization_apply`, `organization_status` |
| [refact-integrations-models](refact-integrations-models/SKILL.md) | Configured integrations and model slots |
| [refact-mcp](refact-mcp/SKILL.md) | `manage_mcp`, `mcp_tool_search`, `mcp_call`, direct MCP integrations |
| [refact-context-recovery](refact-context-recovery/SKILL.md) | Active context, history, recovery and reconciliation |
| [refact-presentation](refact-presentation/SKILL.md) | Chat preview fences, Python displays, `ask_questions` |
| [refact-scheduling](refact-scheduling/SKILL.md) | `schedule`, timing, delivery, automation approvals |
| [refact-goals](refact-goals/SKILL.md) | `set_goal`, `update_goal`, `get_goal`, `validate_goal` |
| [refact-skill-authoring](refact-skill-authoring/SKILL.md) | `activate_skill` |
| [refact-buddy](refact-buddy/SKILL.md) | `ask_questions`, `buddy_say`, `buddy_render_controls`, `buddy_get_logs`, `buddy_get_internal_context`, `buddy_create_issue`, `buddy_open_view`, `buddy_open_setup_flow`, `buddy_create_draft`, `buddy_launch_investigation`, `buddy_log_activity`, `buddy_speak`, `buddy_runtime_event`, `buddy_memory_search`, `buddy_memory_create`, `buddy_memory_archive`, `buddy_memory_retag`, `buddy_memory_merge`, `buddy_user_pref_list`, `buddy_user_pref_upsert`, `buddy_user_pref_remove`, `refact_engine_clone`, `refact_engine_search`, `refact_engine_cat`, `buddy_open_issue` |

## Native-only, helpers, and engine areas

When Code Mode is active, the provider keeps the authorized native-only tools
**except** the two direct MCP proxies, which are represented through lazy
Python helpers only when available. Native-only here means excluded from
ordinary Python binding generation, not guaranteed to be shown in every chat.

| Guide | Native-only exclusions from the Python catalog |
|---|---|
| [refact-python-code-mode](refact-python-code-mode/SKILL.md) | `python` |
| [refact-buddy](refact-buddy/SKILL.md) | `ask_questions` |
| [refact-goals](refact-goals/SKILL.md) | `set_goal`, `update_goal`, `get_goal`, `validate_goal` |
| [refact-shell-processes](refact-shell-processes/SKILL.md) | `tool_job`, `wait` |
| [refact-task-board](refact-task-board/SKILL.md) | `worktree_create`, `worktree_merge`, `agent_finish` |
| [refact-codegraph-review](refact-codegraph-review/SKILL.md) | `review_open` |
| [refact-integrations-models](refact-integrations-models/SKILL.md) | `mcp_tool_search`, `mcp_call` |

| Guide | Python-only helper names |
|---|---|
| [refact-python-code-mode](refact-python-code-mode/SKILL.md) | `help`, `tools`, `host_path`, `virtual_path`, `show`, `llm` |
| [refact-workspace-files](refact-workspace-files/SKILL.md) | `read`, `replace` |
| [refact-code-navigation](refact-code-navigation/SKILL.md) | `grep` |
| [refact-git](refact-git/SKILL.md) | `git` |
| [refact-shell-processes](refact-shell-processes/SKILL.md) | `run` |
| [refact-engine-operations](refact-engine-operations/SKILL.md) | `engine` |
| [refact-integrations-models](refact-integrations-models/SKILL.md) | `mcp_search`, `mcp_call` |
| [refact-skill-authoring](refact-skill-authoring/SKILL.md) | `skill_search`, `skill_inspect`, `skill_diagnose`, `skill_enable`, `skill_install`, `skill_update`, `skill_tool_search`, `skill_tool_call` |
| [refact-browser-visual-qa](refact-browser-visual-qa/SKILL.md) | `browser`, `feeds` |
| [refact-computer-use](refact-computer-use/SKILL.md) | `desktop` |

`run` needs `shell`; `llm` depends on settings and budget; `engine` depends on
settings and authority; the MCP helpers need lazy MCP and its proxy authority.
The Python `mcp_call` helper and native `mcp_call` have different dispatch surfaces.
Skill discovery and management need eligible Code Mode. `skill_enable`, `skill_install`
and `skill_update` act without a built-in prompt; remote inspection and explicit
network search still ask. Manifest tools require a separate grant and one approval per call.
`browser`, `desktop` and `feeds` are namespace objects, not functions: `browser` is offered
exactly when the `chrome` binding is; `desktop` and `feeds` only in ordinary chats with
unrestricted tools (as for `engine`). Desktop operations raise `PermissionError` until the
user starts Computer Use for the chat. Feed sources keep their own requirement: `chrome` for
pages, `process_subscribe` for process output. Their private `_refact_*` host calls are
never listed. Nested records name each operation (`desktop_<op>`, `feeds_<op>`; `browser`
lowers to `chrome`), which tool guides map back to the namespace.

| Guide | Production engine registry areas |
|---|---|
| [refact-codegraph-review](refact-codegraph-review/SKILL.md) | `index` |
| [refact-python-code-mode](refact-python-code-mode/SKILL.md) | `session` |
| [refact-apps](refact-apps/SKILL.md) | `apps` |
| [refact-engine-operations](refact-engine-operations/SKILL.md) | `gui`, `hooks`, `stats`, `system`, `tools` |
| [refact-shell-processes](refact-shell-processes/SKILL.md) | `processes`, `scheduler` |
| [refact-agents](refact-agents/SKILL.md) | `agents` |
| [refact-knowledge-history](refact-knowledge-history/SKILL.md) | `chat`, `chats`, `knowledge` |
| [refact-integrations-models](refact-integrations-models/SKILL.md) | `integrations`, `models`, `privacy`, `providers`, `settings` |
| [refact-skill-authoring](refact-skill-authoring/SKILL.md) | `modes` |

## Conditional surfaces and exceptions

| Surface | Coverage or reason not callable |
|---|---|
| Configured `design_review`, `visual_qa` | [Browser/visual QA](refact-browser-visual-qa/SKILL.md); the shipped exposable subagent configs. Caller-defined and other eligible subagent configs are covered by [Agents](refact-agents/SKILL.md). `has_code` or `expose_as_tool: false` templates and `.yaml.example` entries are not independent callable tools. |
| Dynamic `cmdline_*`, `service_*`, `mcp_<server>_<tool>` | [Integrations](refact-integrations-models/SKILL.md); names and arguments are resolved from the actual configuration, not promised by this inventory. Notifier integrations are covered by the [Scheduler workflow](refact-shell-processes/SKILL.md) as delivery backends, not generic chat tools. |
| Provider-hosted native web search | [Web/search](refact-web-search/SKILL.md); provider capability, not a local callable or Python binding. Use the current model/request configuration. |
| Mode-/role-gated examples | [Task board](refact-task-board/SKILL.md) for planner/card/worktree controls; [Agents](refact-agents/SKILL.md) for child-only `progress_report`; [Buddy](refact-buddy/SKILL.md) for Buddy tools. Mode and role rules still apply if the tool is registered but not present in this chat. |
| `shell_service` | Still registered as a compatibility alias. Prefer managed `process_start` services and lifecycle in [Shell/processes](refact-shell-processes/SKILL.md). |
| `code_mode`, `delegate`, `set_plan`, `update_plan`, `get_plan`, `tasks_set`, `task_done` | Removed/legacy; no alias in the callable catalog. Use [Python Code Mode](refact-python-code-mode/SKILL.md), [Agents](refact-agents/SKILL.md), [Goals](refact-goals/SKILL.md) or [Task board](refact-task-board/SKILL.md). Old cards and plan data may still be readable. |
| `compress_chat_probe`, `compress_chat_apply`, `ctx_probe`, `ctx_apply`, `handoff_to_mode` | Removed from the builtin registry. [Knowledge/history](refact-knowledge-history/SKILL.md) covers inspection; use the available chat UI or documented engine operations for authorized chat management. |
| Old named cron and sleep/resume tools; scheduler `on_process_exit` trigger | Use [Shell/processes](refact-shell-processes/SKILL.md) for `wait`, `schedule` and `pause`/`resume`. `on_process_exit` is reserved storage, not a public creation option. |
| Engine `testing` area; IDE/browser UI actions or HTTP routes without a ToolDesc | Not production chat tools. Do not manufacture native calls or use endpoints as fallbacks for permission refusals. |

## Verification boundary

The asset-only check validates file names/frontmatter, family links, inventories
against the provider/engine registries and Python catalog, and read-only example
routing. Examples that need an external browser, web service, model, or a state
change use signature discovery rather than doing the action. Embedding,
selection, provider request schema conformance, and cross-mode runtime fixtures
for the complete asset tree belong to SK-12; this tree does not register tools,
change defaults, or alter dispatch. `tests/builtin_inventory.rs` also checks that the
Computer Use and browser guides call only methods and `help()` entries that the
namespace files in `crates/refact-python-kernel/src/facades/` define, and that every
capability example avoids Python the Monty runtime rejects.
