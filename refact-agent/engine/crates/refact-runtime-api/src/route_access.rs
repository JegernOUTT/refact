pub mod role_policy;

use crate::event_bus::topic_access::AccessClass;
use crate::event_bus::topic_access::AccessClass::{
    AdminOnly, Chat, Host, Open, OwnList, ReadOnly, Task, Workspace,
};
use RouteMethod::{Delete, Get, Patch, Post, Put};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RouteMethod {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Trace,
}

pub const PROVIDER_MANAGEMENT_ROUTES: [(RouteMethod, &str); 29] = [
    (RouteMethod::Get, "/providers"),
    (RouteMethod::Get, "/providers/quotas"),
    (RouteMethod::Get, "/providers/:name"),
    (RouteMethod::Post, "/providers/:name"),
    (RouteMethod::Delete, "/providers/:name"),
    (RouteMethod::Get, "/providers/:name/bedrock/profiles"),
    (RouteMethod::Post, "/providers/:name/bedrock/verify"),
    (RouteMethod::Post, "/providers/:name/bedrock/probe"),
    (RouteMethod::Post, "/providers/:name/bedrock/apply"),
    (RouteMethod::Get, "/providers/:name/schema"),
    (RouteMethod::Get, "/providers/:name/available-models"),
    (
        RouteMethod::Get,
        "/providers/:name/models/:model_id/endpoints",
    ),
    (RouteMethod::Post, "/providers/:name/models/toggle"),
    (RouteMethod::Post, "/providers/:name/models/provider"),
    (RouteMethod::Post, "/providers/:name/custom-models"),
    (RouteMethod::Delete, "/providers/:name/custom-models"),
    (RouteMethod::Post, "/providers/:name/custom-models/remove"),
    (RouteMethod::Get, "/providers/:name/account-info"),
    (RouteMethod::Get, "/providers/:name/health"),
    (RouteMethod::Get, "/providers/:name/litellm/account"),
    (RouteMethod::Get, "/providers/:name/litellm/usage"),
    (RouteMethod::Post, "/providers/:name/usage/redeem"),
    (RouteMethod::Get, "/providers/:name/usage/resets"),
    (RouteMethod::Post, "/providers/:name/oauth/start"),
    (RouteMethod::Post, "/providers/:name/oauth/exchange"),
    (RouteMethod::Post, "/providers/:name/oauth/logout"),
    (RouteMethod::Get, "/providers/:name/oauth/callback"),
    (RouteMethod::Post, "/defaults"),
    (RouteMethod::Post, "/project-defaults"),
];

pub const ROUTE_CLASSES: [(RouteMethod, &str, AccessClass); 479] = [
    (Post, "/access/check", Host),
    (Get, "/access/items/:key", AdminOnly),
    (Put, "/access/items/:key/users/:id", AdminOnly),
    (Get, "/access/users", AdminOnly),
    (Put, "/access/users/:id", AdminOnly),
    (Get, "/acp", Open),
    (Post, "/auth/disable", AdminOnly),
    (Post, "/auth/enable", Host),
    (Get, "/auth/invite/:code", Open),
    (Post, "/auth/invite/:code", Open),
    (Post, "/auth/login", Open),
    (Post, "/auth/logout", Open),
    (Get, "/auth/reset/:code", Open),
    (Post, "/auth/reset/:code", Open),
    (Get, "/auth/whoami", Open),
    (Get, "/shared/:code", Open),
    (Get, "/shares", AdminOnly),
    (Post, "/shares", AdminOnly),
    (Delete, "/shares/:id", AdminOnly),
    (Get, "/users", AdminOnly),
    (Patch, "/users/:id", AdminOnly),
    (Delete, "/users/:id", AdminOnly),
    (Post, "/users/:id/reset-link", AdminOnly),
    (Post, "/users/:id/sign-out-everywhere", AdminOnly),
    (Get, "/users/invites", AdminOnly),
    (Post, "/users/invites", AdminOnly),
    (Delete, "/users/invites/:id", AdminOnly),
    (Get, "/apps/:app_id/document", AdminOnly),
    (Get, "/apps/:app_id/published", ReadOnly),
    (Post, "/apps/commands", AdminOnly),
    (Get, "/artifacts/resolve", Chat),
    (Post, "/ast-file-dump", ReadOnly),
    (Post, "/ast-file-symbols", ReadOnly),
    (Post, "/at-command-completion", Open),
    (Post, "/at-command-execute", Chat),
    (Post, "/at-command-preview", Open),
    (Get, "/automation/status", Host),
    (Post, "/background-agents/:agent_id/cancel", Chat),
    (Post, "/background-agents/:agent_id/message", Chat),
    (Post, "/browser-settings", AdminOnly),
    (Post, "/browser-settings/reveal-launch", Host),
    (Post, "/browser/accessibility", Host),
    (Post, "/browser/action", Host),
    (Post, "/browser/annotate/clear", Host),
    (Post, "/browser/annotate/start", Host),
    (Post, "/browser/context", Host),
    (Post, "/browser/context/commit", Host),
    (Post, "/browser/curl", Host),
    (Post, "/browser/dom-snapshot", Host),
    (Post, "/browser/element-pick", Host),
    (Post, "/browser/element-pick/cancel", Host),
    (Post, "/browser/eval", Host),
    (Post, "/browser/handoff", Host),
    (Post, "/browser/inject-css", Host),
    (Post, "/browser/project/auth/respond", AdminOnly),
    (Post, "/browser/project/chooser/cancel", AdminOnly),
    (Post, "/browser/project/clipboard/copy", AdminOnly),
    (Post, "/browser/project/clipboard/copy_image", AdminOnly),
    (Post, "/browser/project/clipboard/paste", AdminOnly),
    (Post, "/browser/project/context_menu", AdminOnly),
    (Post, "/browser/project/dialog/respond", AdminOnly),
    (Post, "/browser/project/downloads/cancel", AdminOnly),
    (Get, "/browser/project/downloads/content", AdminOnly),
    (Post, "/browser/project/downloads/fetch", AdminOnly),
    (Post, "/browser/project/downloads/list", AdminOnly),
    (Post, "/browser/project/downloads/remove", AdminOnly),
    (Post, "/browser/project/events/subscribe", AdminOnly),
    (Get, "/browser/project/favicon", AdminOnly),
    (Post, "/browser/project/find", AdminOnly),
    (Post, "/browser/project/history/delete", AdminOnly),
    (Post, "/browser/project/history/list", AdminOnly),
    (Post, "/browser/project/history/suggest", AdminOnly),
    (Post, "/browser/project/input", AdminOnly),
    (Post, "/browser/project/navigate", AdminOnly),
    (Post, "/browser/project/resize", AdminOnly),
    (Post, "/browser/project/start", AdminOnly),
    (Post, "/browser/project/tab", AdminOnly),
    (Post, "/browser/project/uploads/abort", AdminOnly),
    (Post, "/browser/project/uploads/begin", AdminOnly),
    (Post, "/browser/project/uploads/chunk", AdminOnly),
    (Post, "/browser/project/uploads/commit", AdminOnly),
    (Post, "/browser/project/viewer/release", AdminOnly),
    (Post, "/browser/record-animation", Host),
    (Post, "/browser/remove-css", Host),
    (Post, "/browser/screenshot", Host),
    (Post, "/browser/start", Host),
    (Post, "/browser/stop", Host),
    (Post, "/buddy/actions/draft", AdminOnly),
    (Post, "/buddy/actions/execute", AdminOnly),
    (Post, "/buddy/actions/grant", AdminOnly),
    (Post, "/buddy/actions/prepare", AdminOnly),
    (Post, "/buddy/actions/preview", AdminOnly),
    (Post, "/buddy/actions/rights", AdminOnly),
    (Post, "/buddy/actions/undo", AdminOnly),
    (Post, "/buddy/approvals/:chat_id/response", AdminOnly),
    (Get, "/buddy/artifacts/:id", AdminOnly),
    (Get, "/buddy/artifacts/:id/revisions", AdminOnly),
    (Post, "/buddy/care", AdminOnly),
    (Post, "/buddy/companion/:source_id", AdminOnly),
    (Post, "/buddy/conversations", AdminOnly),
    (Post, "/buddy/conversations/setup", AdminOnly),
    (
        Post,
        "/buddy/decisions/questions/:chat_id/:tool_call_id",
        AdminOnly,
    ),
    (Post, "/buddy/diagnostics/collect", AdminOnly),
    (Delete, "/buddy/drafts/:id", AdminOnly),
    (Get, "/buddy/drafts/:id", AdminOnly),
    (Post, "/buddy/drafts/agents_md", AdminOnly),
    (Post, "/buddy/drafts/command", AdminOnly),
    (Post, "/buddy/drafts/defaults", AdminOnly),
    (Post, "/buddy/drafts/hook", AdminOnly),
    (Post, "/buddy/drafts/mode", AdminOnly),
    (Post, "/buddy/drafts/pulse_report", AdminOnly),
    (Post, "/buddy/drafts/skill", AdminOnly),
    (Post, "/buddy/drafts/subagent", AdminOnly),
    (Post, "/buddy/editorial/claim", AdminOnly),
    (Post, "/buddy/editorial/feedback", AdminOnly),
    (Get, "/buddy/executions/:id", AdminOnly),
    (Post, "/buddy/executions/:id/recover", AdminOnly),
    (Post, "/buddy/frontend-error", AdminOnly),
    (Post, "/buddy/grants/:id/revoke", AdminOnly),
    (Post, "/buddy/improvement/artifacts/inspect", AdminOnly),
    (Get, "/buddy/improvement/attempts", AdminOnly),
    (Get, "/buddy/improvement/candidates", AdminOnly),
    (Post, "/buddy/improvement/candidates", AdminOnly),
    (Get, "/buddy/improvement/candidates/:id", AdminOnly),
    (
        Post,
        "/buddy/improvement/candidates/:id/activate",
        AdminOnly,
    ),
    (
        Post,
        "/buddy/improvement/candidates/:id/activation-check",
        AdminOnly,
    ),
    (
        Post,
        "/buddy/improvement/candidates/:id/evaluate",
        AdminOnly,
    ),
    (Post, "/buddy/improvement/candidates/:id/proofs", AdminOnly),
    (Post, "/buddy/improvement/candidates/:id/spawn", AdminOnly),
    (Get, "/buddy/improvement/evaluations", AdminOnly),
    (Get, "/buddy/improvement/evaluations/:id", AdminOnly),
    (Post, "/buddy/improvement/evaluations/:id/cancel", AdminOnly),
    (Post, "/buddy/improvement/inspect", AdminOnly),
    (Post, "/buddy/improvement/specs", AdminOnly),
    (Post, "/buddy/investigation-context", AdminOnly),
    (Post, "/buddy/issues/create", AdminOnly),
    (Get, "/buddy/operator/diagnostics", AdminOnly),
    (Get, "/buddy/operator/legacy-drafts/:id/work", AdminOnly),
    (Post, "/buddy/operator/pending-publications", AdminOnly),
    (
        Post,
        "/buddy/operator/pending-publications/:id/retry",
        AdminOnly,
    ),
    (Post, "/buddy/operator/policy/confirm", AdminOnly),
    (Post, "/buddy/operator/policy/preview", AdminOnly),
    (Post, "/buddy/operator/reopen", AdminOnly),
    (Get, "/buddy/operator/retention/preview", AdminOnly),
    (Post, "/buddy/opportunities/:id/accept", AdminOnly),
    (Post, "/buddy/opportunities/:id/dismiss", AdminOnly),
    (Get, "/buddy/outcomes/:id", AdminOnly),
    (Post, "/buddy/personality/reroll", AdminOnly),
    (Get, "/buddy/pulse_preview", AdminOnly),
    (Post, "/buddy/quest/accept", AdminOnly),
    (Post, "/buddy/quest/dismiss", AdminOnly),
    (Post, "/buddy/rules/unmute", AdminOnly),
    (Post, "/buddy/runtime/:id/dismiss", AdminOnly),
    (Post, "/buddy/settings", AdminOnly),
    (Post, "/buddy/suggestions/:id/dismiss", AdminOnly),
    (Post, "/buddy/supervision/mandates", AdminOnly),
    (
        Post,
        "/buddy/supervision/mandates/:id/assess-candidate",
        AdminOnly,
    ),
    (Post, "/buddy/supervision/mandates/:id/cancel", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/intake", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/message", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/pause", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/reconcile", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/resume", AdminOnly),
    (Post, "/buddy/supervision/mandates/:id/revoke", AdminOnly),
    (
        Post,
        "/buddy/supervision/mandates/:id/routine-question",
        AdminOnly,
    ),
    (Post, "/buddy/supervision/mandates/:id/spawn", AdminOnly),
    (Post, "/buddy/user_action", AdminOnly),
    (Get, "/buddy/user_activity", AdminOnly),
    (Get, "/buddy/work", AdminOnly),
    (Get, "/buddy/work/:id", AdminOnly),
    (Get, "/buddy/work/:id/actions", AdminOnly),
    (
        Post,
        "/buddy/work/:id/actions/:action_id/execute",
        AdminOnly,
    ),
    (Post, "/buddy/work/:id/actions/attach", AdminOnly),
    (Get, "/buddy/work/:id/outcomes", AdminOnly),
    (Get, "/buddy/work/:id/read", AdminOnly),
    (Post, "/buddy/work/:id/read", AdminOnly),
    (Get, "/buddy/work/:id/snooze", AdminOnly),
    (Post, "/buddy/work/:id/snooze", AdminOnly),
    (Get, "/buddy/work/actions", AdminOnly),
    (Post, "/bug-report/bundle", AdminOnly),
    (Get, "/bug-report/context", AdminOnly),
    (Get, "/bug-report/errors", AdminOnly),
    (Get, "/bug-report/logs", AdminOnly),
    (Post, "/catalog/caps/refresh", AdminOnly),
    (Post, "/chats", Chat),
    (Post, "/chats/:chat_id/app-workspace", Chat),
    (Post, "/chats/:chat_id/attachments", Chat),
    (Get, "/chats/:chat_id/attachments/:path", Chat),
    (Get, "/chats/:chat_id/automation", Host),
    (Post, "/chats/:chat_id/automation", Host),
    (Get, "/chats/:chat_id/collaboration", Chat),
    (Post, "/chats/:chat_id/collaboration", Chat),
    (Post, "/chats/:chat_id/commands", Chat),
    (Post, "/chats/:chat_id/editor-link/:link_id/answer", Chat),
    (Post, "/chats/:chat_id/editor-link/subscribe", Chat),
    (Get, "/chats/:chat_id/history", Chat),
    (Get, "/chats/:chat_id/history/message", Chat),
    (Post, "/chats/:chat_id/mcp-leases", AdminOnly),
    (
        Post,
        "/chats/:chat_id/mcp-leases/:lease_id/release",
        AdminOnly,
    ),
    (
        Post,
        "/chats/:chat_id/mcp-leases/:lease_id/renew",
        AdminOnly,
    ),
    (Post, "/chats/:chat_id/memory-enrichment/preview", Chat),
    (Get, "/chats/:chat_id/messages/:message_id", Chat),
    (Delete, "/chats/:chat_id/queue/:client_request_id", Chat),
    (Patch, "/chats/:chat_id/queue/:client_request_id", Chat),
    (Get, "/chats/:chat_id/skill-diagnostics", Chat),
    (Post, "/chats/:chat_id/tool-jobs/:job_id/cancel", Chat),
    (Get, "/chats/:chat_id/tool-jobs/:job_id/result", Chat),
    (Post, "/chats/:chat_id/trajectory/continue", Chat),
    (Post, "/chats/:chat_id/trajectory/llm-compress/apply", Chat),
    (
        Post,
        "/chats/:chat_id/trajectory/llm-compress/preview",
        Chat,
    ),
    (
        Post,
        "/chats/:chat_id/trajectory/mode-transition/apply",
        Chat,
    ),
    (Post, "/chats/:chat_id/trajectory/transform/apply", Chat),
    (Post, "/chats/:chat_id/trajectory/transform/preview", Chat),
    (Post, "/code-completion", AdminOnly),
    (Post, "/code-edit", Workspace),
    (Get, "/code-intel/health", ReadOnly),
    (Get, "/code-intel/overview", ReadOnly),
    (Post, "/code-intel/pr-blast", ReadOnly),
    (Post, "/code-intel/security-scan", ReadOnly),
    (Post, "/code-lens", ReadOnly),
    (Post, "/codegraph-search", ReadOnly),
    (Get, "/collaboration/inbox", OwnList),
    (Get, "/commands/marketplace", AdminOnly),
    (Post, "/commands/marketplace/install", AdminOnly),
    (Get, "/commands_marketplace", AdminOnly),
    (Post, "/commands_marketplace/install", AdminOnly),
    (Get, "/commands_marketplace/sources", AdminOnly),
    (Post, "/commands_marketplace/sources", AdminOnly),
    (Delete, "/commands_marketplace/sources/:id", AdminOnly),
    (
        Post,
        "/commands_marketplace/sources/:id/configure",
        AdminOnly,
    ),
    (Post, "/commit-message-from-diff", AdminOnly),
    (Get, "/config-path", AdminOnly),
    (Post, "/coordination-settings", AdminOnly),
    (Get, "/customization", AdminOnly),
    (Post, "/customization/:kind", AdminOnly),
    (Delete, "/customization/:kind/:id", AdminOnly),
    (Get, "/customization/:kind/:id", AdminOnly),
    (Put, "/customization/:kind/:id", AdminOnly),
    (Get, "/event-bus", AdminOnly),
    (Post, "/event-bus/ack", AdminOnly),
    (Post, "/event-bus/control", AdminOnly),
    (Post, "/exec/:process_id/kill", AdminOnly),
    (Post, "/exec/:process_id/resize", AdminOnly),
    (Post, "/exec/:process_id/stdin", AdminOnly),
    (Post, "/exec/spawn", AdminOnly),
    (Post, "/ext/commands", AdminOnly),
    (Delete, "/ext/commands/:name", AdminOnly),
    (Get, "/ext/commands/:name", AdminOnly),
    (Put, "/ext/commands/:name", AdminOnly),
    (Get, "/ext/competitor-import", AdminOnly),
    (Post, "/ext/competitor-import", AdminOnly),
    (Get, "/ext/hooks", AdminOnly),
    (Put, "/ext/hooks", AdminOnly),
    (Delete, "/ext/hooks/:index", AdminOnly),
    (Get, "/ext/marketplace/sources", AdminOnly),
    (Post, "/ext/marketplace/sources", AdminOnly),
    (Delete, "/ext/marketplace/sources/:id", AdminOnly),
    (Post, "/ext/marketplace/sources/:id/configure", AdminOnly),
    (Post, "/ext/marketplace/sources/:id/refresh", AdminOnly),
    (Get, "/ext/registry", AdminOnly),
    (Post, "/ext/skills", AdminOnly),
    (Delete, "/ext/skills/:name", AdminOnly),
    (Get, "/ext/skills/:name", AdminOnly),
    (Put, "/ext/skills/:name", AdminOnly),
    (Post, "/ext/skills/:name/evaluate", AdminOnly),
    (Post, "/file_edit_tool_dry_run", Workspace),
    (Post, "/files/browse", Workspace),
    (Post, "/files/open", Workspace),
    (Get, "/files/read", Workspace),
    (Post, "/files/write", Workspace),
    (Post, "/fullpath", Workspace),
    (Get, "/get-app-searchable-id", AdminOnly),
    (Post, "/git-branch-changed", Host),
    (Post, "/git-commit", AdminOnly),
    (Post, "/git/branch/checkout", AdminOnly),
    (Post, "/git/branch/create", AdminOnly),
    (Post, "/git/branch/delete", AdminOnly),
    (Post, "/git/branch/rename", AdminOnly),
    (Get, "/git/branches", Workspace),
    (Get, "/git/commit", Workspace),
    (Post, "/git/commit", AdminOnly),
    (Post, "/git/fetch", AdminOnly),
    (Get, "/git/file", Workspace),
    (Get, "/git/log", Workspace),
    (Post, "/git/pull", AdminOnly),
    (Post, "/git/push", AdminOnly),
    (Post, "/git/rollback", AdminOnly),
    (Post, "/git/stage", Workspace),
    (Get, "/git/status", Workspace),
    (Post, "/git/unstage", Workspace),
    (Get, "/graceful-shutdown", Host),
    (Post, "/graceful-shutdown", Host),
    (Post, "/hooks/fire", Host),
    (Post, "/indexing-settings", AdminOnly),
    (Post, "/indexing/refresh", AdminOnly),
    (Delete, "/integration-delete", AdminOnly),
    (Post, "/integration-get", AdminOnly),
    (Get, "/integration-icon/:icon_name", AdminOnly),
    (Post, "/integration-save", AdminOnly),
    (Post, "/integrations-mcp-logs", AdminOnly),
    (Post, "/knowledge/delete-memory", AdminOnly),
    (Post, "/knowledge/read-memory", ReadOnly),
    (Post, "/knowledge/relink-memories", AdminOnly),
    (Post, "/knowledge/update-memory", AdminOnly),
    (Post, "/links", Chat),
    (Post, "/lsp-add-folder", Host),
    (Post, "/lsp-did-changed", Host),
    (Post, "/lsp-initialize", Host),
    (Post, "/lsp-remove-folder", Host),
    (Post, "/lsp-set-active-document", Host),
    (Post, "/mcp-server-reconnect", AdminOnly),
    (Post, "/mcp/auto-name", AdminOnly),
    (Post, "/mcp/export", AdminOnly),
    (Post, "/mcp/import", AdminOnly),
    (Post, "/mcp/interactions/detail", AdminOnly),
    (Post, "/mcp/interactions/respond", AdminOnly),
    (Get, "/mcp/marketplace", AdminOnly),
    (Post, "/mcp/marketplace/install", AdminOnly),
    (Get, "/mcp/marketplace/installed", AdminOnly),
    (Get, "/mcp/marketplace/sources", AdminOnly),
    (Post, "/mcp/marketplace/sources", AdminOnly),
    (Delete, "/mcp/marketplace/sources/:id", AdminOnly),
    (Post, "/mcp/marketplace/sources/:id/configure", AdminOnly),
    (Post, "/mcp/marketplace/uninstall", AdminOnly),
    (Post, "/mcp/marketplace/update", AdminOnly),
    (Get, "/mcp/oauth/callback", AdminOnly),
    (Post, "/mcp/oauth/cancel", AdminOnly),
    (Post, "/mcp/oauth/exchange", AdminOnly),
    (Post, "/mcp/oauth/logout", AdminOnly),
    (Post, "/mcp/oauth/start", AdminOnly),
    (Post, "/mcp/server/detail", AdminOnly),
    (Post, "/mcp/wizard-probe", AdminOnly),
    (Post, "/organization/apply", AdminOnly),
    (Post, "/performance/telemetry", AdminOnly),
    (Post, "/performance/telemetry/reset", AdminOnly),
    (Post, "/plugins/install", AdminOnly),
    (Get, "/plugins/installed", AdminOnly),
    (Delete, "/plugins/installed/:name", AdminOnly),
    (Get, "/plugins/marketplace/:name/plugins", AdminOnly),
    (Get, "/plugins/marketplaces", AdminOnly),
    (Post, "/plugins/marketplaces", AdminOnly),
    (Delete, "/plugins/marketplaces/:name", AdminOnly),
    (
        Post,
        "/prepend-system-prompt-and-maybe-more-initial-messages",
        AdminOnly,
    ),
    (Post, "/privacy/policy", AdminOnly),
    (Post, "/project-configs/bootstrap", AdminOnly),
    (Post, "/project-configs/rescan", AdminOnly),
    (Post, "/project-information", AdminOnly),
    (Post, "/project-information/preview", AdminOnly),
    (Get, "/providers/:name/litellm/mcp", AdminOnly),
    (
        Post,
        "/providers/:name/litellm/mcp/:server_id/disable",
        AdminOnly,
    ),
    (
        Post,
        "/providers/:name/litellm/mcp/:server_id/enable",
        AdminOnly,
    ),
    (Post, "/providers/:name/litellm/mcp/rescan", AdminOnly),
    (Post, "/providers/quotas/refresh", AdminOnly),
    (Post, "/review-chats", AdminOnly),
    (
        Get,
        "/review-stacks/by-chat/:chat/cumulative/:member",
        AdminOnly,
    ),
    (
        Get,
        "/review-stacks/by-chat/:chat/cumulative/:member/files",
        AdminOnly,
    ),
    (Get, "/review-stacks/by-chat/:chat/history", AdminOnly),
    (Post, "/review-stacks/by-chat/:chat/import", AdminOnly),
    (
        Get,
        "/review-stacks/by-chat/:chat/members/:member",
        AdminOnly,
    ),
    (Post, "/review-stacks/by-chat/:chat/prepare", AdminOnly),
    (Post, "/review-stacks/by-chat/:chat/refresh", AdminOnly),
    (Post, "/reviews/:id/activity", AdminOnly),
    (Post, "/reviews/:id/anchors", AdminOnly),
    (Get, "/reviews/:id/blobs/:digest", AdminOnly),
    (
        Get,
        "/reviews/:id/candidates/:candidate_id/files",
        AdminOnly,
    ),
    (Post, "/reviews/:id/comments", AdminOnly),
    (Get, "/reviews/:id/files", AdminOnly),
    (Get, "/reviews/:id/handoff", AdminOnly),
    (Get, "/reviews/:id/history", AdminOnly),
    (Post, "/reviews/:id/mutations", AdminOnly),
    (Post, "/reviews/:id/outbox", AdminOnly),
    (Post, "/reviews/:id/pr-sync", AdminOnly),
    (Post, "/reviews/:id/runs/:run_id/cancel", AdminOnly),
    (Post, "/scheduler/automation", AdminOnly),
    (Delete, "/scheduler/automation/:id", AdminOnly),
    (Put, "/scheduler/automation/:id", AdminOnly),
    (Post, "/scheduler/automation/:id/control", AdminOnly),
    (Get, "/scheduler/credentials", AdminOnly),
    (Post, "/scheduler/credentials/create", AdminOnly),
    (Post, "/scheduler/credentials/remove", AdminOnly),
    (Post, "/scheduler/credentials/rotate", AdminOnly),
    (Get, "/scheduler/cron", AdminOnly),
    (Post, "/scheduler/cron", AdminOnly),
    (Delete, "/scheduler/cron/:id", AdminOnly),
    (Patch, "/scheduler/cron/:id", AdminOnly),
    (Post, "/scheduler/cron/:id/run", AdminOnly),
    (Post, "/setup-chats/:target", AdminOnly),
    (Get, "/shell-policy", AdminOnly),
    (Post, "/shell-policy", AdminOnly),
    (Get, "/shell-policy/audit", AdminOnly),
    (Post, "/shell-policy/test", AdminOnly),
    (Get, "/skills/marketplace", AdminOnly),
    (Get, "/skills/marketplace/catalogs", AdminOnly),
    (Post, "/skills/marketplace/inspect", AdminOnly),
    (Post, "/skills/marketplace/install", AdminOnly),
    (Post, "/skills/marketplace/stage", AdminOnly),
    (Post, "/skills/settings", AdminOnly),
    (Get, "/skills/temporary/:chat_id", Chat),
    (Post, "/skills/temporary/:chat_id/enable", Chat),
    (Post, "/skills/temporary/:chat_id/save", AdminOnly),
    (Post, "/skills/temporary/:chat_id/stage", Chat),
    (Post, "/skills/temporary/:chat_id/stage-save", AdminOnly),
    (Post, "/skills/temporary/:chat_id/tools", Chat),
    (Post, "/skills/update/decide", AdminOnly),
    (Post, "/skills/update/stage", AdminOnly),
    (Get, "/skills_marketplace", AdminOnly),
    (Post, "/skills_marketplace/install", AdminOnly),
    (Get, "/skills_marketplace/sources", AdminOnly),
    (Post, "/skills_marketplace/sources", AdminOnly),
    (Delete, "/skills_marketplace/sources/:id", AdminOnly),
    (Post, "/skills_marketplace/sources/:id/configure", AdminOnly),
    (Get, "/stats/llm/summary", AdminOnly),
    (Get, "/subagents/marketplace", AdminOnly),
    (Post, "/subagents/marketplace/install", AdminOnly),
    (Get, "/subagents_marketplace", AdminOnly),
    (Post, "/subagents_marketplace/install", AdminOnly),
    (Get, "/subagents_marketplace/sources", AdminOnly),
    (Post, "/subagents_marketplace/sources", AdminOnly),
    (Delete, "/subagents_marketplace/sources/:id", AdminOnly),
    (
        Post,
        "/subagents_marketplace/sources/:id/configure",
        AdminOnly,
    ),
    (Post, "/sync-files-extract-tar", Host),
    (Post, "/task/:task_id/documents", Task),
    (Delete, "/task/:task_id/documents/:slug", Task),
    (Get, "/task/:task_id/documents/:slug", Task),
    (Put, "/task/:task_id/documents/:slug", Task),
    (Post, "/task/:task_id/documents/:slug/append", Task),
    (Get, "/task/:task_id/documents/:slug/history", Task),
    (Post, "/task/:task_id/documents/:slug/pin", Task),
    (Get, "/task/:task_id/memories", Task),
    (Post, "/task/:task_id/memories/:filename/archive", Task),
    (Post, "/task/:task_id/memories/:filename/pin", Task),
    (Get, "/task/:task_id/memories/facets", Task),
    (Post, "/task/:task_id/memories/triage-done", Task),
    (Post, "/tasks", Task),
    (Delete, "/tasks/:task_id", Task),
    (Post, "/tasks/:task_id/board", Task),
    (Get, "/tasks/:task_id/board/owner-recovery", AdminOnly),
    (Post, "/tasks/:task_id/board/owner-recovery", AdminOnly),
    (
        Post,
        "/tasks/:task_id/board/owner-recovery/preview",
        AdminOnly,
    ),
    (Post, "/tasks/:task_id/board/provenance-repair", AdminOnly),
    (
        Post,
        "/tasks/:task_id/board/provenance-repair/preview",
        AdminOnly,
    ),
    (Post, "/tasks/:task_id/cards/:card_id/comments", Task),
    (Post, "/tasks/:task_id/cards/comments", Task),
    (Post, "/tasks/:task_id/linked-chats", Task),
    (Patch, "/tasks/:task_id/meta", Task),
    (Post, "/tasks/:task_id/planner-chats", Task),
    (Delete, "/tasks/:task_id/planner-chats/:chat_id", Task),
    (Post, "/tasks/:task_id/planner-chats/from-transition", Task),
    (Put, "/tasks/:task_id/planner-instructions", Task),
    (Post, "/tasks/:task_id/status", Task),
    (Get, "/tools", Open),
    (Post, "/tools", AdminOnly),
    (Post, "/tools-check-if-confirmation-needed", AdminOnly),
    (Post, "/tools-execute", Host),
    (Delete, "/trajectories/:id", AdminOnly),
    (Get, "/trajectories/:id", AdminOnly),
    (Put, "/trajectories/:id", AdminOnly),
    (Post, "/trajectories/:id/archive", AdminOnly),
    (Get, "/trajectories/:id/path", AdminOnly),
    (Get, "/trajectories/all", AdminOnly),
    (Post, "/trajectory-compress", AdminOnly),
    (Post, "/trajectory-settings", AdminOnly),
    (Post, "/trajectory/refresh-tools", Chat),
    (Post, "/voice/call/reply", Host),
    (Post, "/voice/call/subscribe", Host),
    (Post, "/web-search-settings", AdminOnly),
    (Post, "/web-search-settings/test", AdminOnly),
    (Delete, "/work/provenance", AdminOnly),
    (Get, "/workspaces", Workspace),
    (Delete, "/workspaces/:workspace_id", Workspace),
    (Put, "/workspaces/:workspace_id", Workspace),
    (Post, "/worktrees", AdminOnly),
    (Delete, "/worktrees/:id", AdminOnly),
    (Post, "/worktrees/:id/merge", AdminOnly),
    (Post, "/worktrees/:id/open", AdminOnly),
    (Post, "/worktrees/:id/sync", AdminOnly),
    (Post, "/worktrees/adopt", AdminOnly),
    (Post, "/worktrees/cleanup", AdminOnly),
    (Post, "/worktrees/cleanup-dry-run", AdminOnly),
];

pub const ANONYMOUS_UI_ROUTES: [(RouteMethod, &str); 3] =
    [(Get, "/"), (Get, "/index.html"), (Get, "/dist/chat/*path")];

pub const UNCLASSIFIED_ROOT_ROUTES: [(RouteMethod, &str); 3] = [
    (Get, "/auth/callback"),
    (Get, "/build_info"),
    (Get, "/favicon.ico"),
];

/// Axum also serves HEAD for a GET registration. These pairs are not explicit registrations.
pub const IMPLICIT_METHODS: [(RouteMethod, RouteMethod); 1] =
    [(RouteMethod::Head, RouteMethod::Get)];

pub fn route_access_class(method: RouteMethod, template: &str) -> Option<AccessClass> {
    let declared = |method: RouteMethod| {
        PROVIDER_MANAGEMENT_ROUTES
            .iter()
            .map(|&(declared_method, declared_template)| {
                (declared_method, declared_template, AccessClass::AdminOnly)
            })
            .chain(ROUTE_CLASSES.iter().copied())
            .find(|&(declared_method, declared_template, _)| {
                declared_method == method && declared_template == template
            })
            .map(|(_, _, class)| class)
    };
    declared(method).or_else(|| {
        IMPLICIT_METHODS
            .iter()
            .find(|&&(implicit_method, _)| implicit_method == method)
            .and_then(|&(_, served_by)| declared(served_by))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::RouteMethod::{self, Delete, Get, Head, Options, Patch, Post, Put, Trace};
    use super::{
        route_access_class, ANONYMOUS_UI_ROUTES, IMPLICIT_METHODS, PROVIDER_MANAGEMENT_ROUTES,
        ROUTE_CLASSES, UNCLASSIFIED_ROOT_ROUTES,
    };
    use crate::event_bus::topic_access::AccessClass::{
        AdminOnly, Chat, Host, Open, ReadOnly, Task, Workspace,
    };
    use crate::event_bus::Topic;

    const METHODS: [RouteMethod; 8] = [Get, Head, Post, Put, Patch, Delete, Options, Trace];

    const EXPECTED: [(RouteMethod, &str); 29] = [
        (Get, "/providers"),
        (Get, "/providers/quotas"),
        (Get, "/providers/:name"),
        (Post, "/providers/:name"),
        (Delete, "/providers/:name"),
        (Get, "/providers/:name/bedrock/profiles"),
        (Post, "/providers/:name/bedrock/verify"),
        (Post, "/providers/:name/bedrock/probe"),
        (Post, "/providers/:name/bedrock/apply"),
        (Get, "/providers/:name/schema"),
        (Get, "/providers/:name/available-models"),
        (Get, "/providers/:name/models/:model_id/endpoints"),
        (Post, "/providers/:name/models/toggle"),
        (Post, "/providers/:name/models/provider"),
        (Post, "/providers/:name/custom-models"),
        (Delete, "/providers/:name/custom-models"),
        (Post, "/providers/:name/custom-models/remove"),
        (Get, "/providers/:name/account-info"),
        (Get, "/providers/:name/health"),
        (Get, "/providers/:name/litellm/account"),
        (Get, "/providers/:name/litellm/usage"),
        (Post, "/providers/:name/usage/redeem"),
        (Get, "/providers/:name/usage/resets"),
        (Post, "/providers/:name/oauth/start"),
        (Post, "/providers/:name/oauth/exchange"),
        (Post, "/providers/:name/oauth/logout"),
        (Get, "/providers/:name/oauth/callback"),
        (Post, "/defaults"),
        (Post, "/project-defaults"),
    ];

    const GET_TEMPLATES: [&str; 13] = [
        "/providers",
        "/providers/quotas",
        "/providers/:name",
        "/providers/:name/bedrock/profiles",
        "/providers/:name/schema",
        "/providers/:name/available-models",
        "/providers/:name/models/:model_id/endpoints",
        "/providers/:name/account-info",
        "/providers/:name/health",
        "/providers/:name/litellm/account",
        "/providers/:name/litellm/usage",
        "/providers/:name/usage/resets",
        "/providers/:name/oauth/callback",
    ];

    const NON_GET_TEMPLATES: [&str; 13] = [
        "/providers/:name/bedrock/verify",
        "/providers/:name/bedrock/probe",
        "/providers/:name/bedrock/apply",
        "/providers/:name/models/toggle",
        "/providers/:name/models/provider",
        "/providers/:name/custom-models",
        "/providers/:name/custom-models/remove",
        "/providers/:name/usage/redeem",
        "/providers/:name/oauth/start",
        "/providers/:name/oauth/exchange",
        "/providers/:name/oauth/logout",
        "/defaults",
        "/project-defaults",
    ];

    fn expected_declared(method: RouteMethod, template: &str) -> bool {
        EXPECTED.iter().any(|&(m, t)| m == method && t == template)
    }

    fn assert_unclassified_for_every_method(template: &str) {
        for method in METHODS {
            assert_eq!(
                route_access_class(method, template),
                None,
                "{method:?} {template:?}"
            );
        }
    }

    #[test]
    fn declared_manifest_matches_expected_provider_method_templates() {
        assert_eq!(PROVIDER_MANAGEMENT_ROUTES, EXPECTED);
        let distinct: HashSet<_> = PROVIDER_MANAGEMENT_ROUTES.iter().collect();
        assert_eq!(distinct.len(), 29);
        let count = |method| EXPECTED.iter().filter(|&&(m, _)| m == method).count();
        assert_eq!((count(Get), count(Post), count(Delete)), (13, 14, 2));
        for (method, template) in EXPECTED {
            assert_eq!(
                route_access_class(method, template),
                Some(AdminOnly),
                "{method:?} {template}"
            );
        }
    }

    #[test]
    fn head_is_classified_only_where_get_is_registered() {
        assert_eq!(IMPLICIT_METHODS, [(Head, Get)]);
        assert!(!EXPECTED.iter().any(|&(m, _)| m == Head));
        let templates: HashSet<&str> = EXPECTED.iter().map(|&(_, t)| t).collect();
        let listed: HashSet<&str> = GET_TEMPLATES.into_iter().chain(NON_GET_TEMPLATES).collect();
        assert_eq!(templates, listed);
        for template in GET_TEMPLATES {
            assert_eq!(
                route_access_class(Get, template),
                Some(AdminOnly),
                "{template}"
            );
            assert_eq!(
                route_access_class(Head, template),
                Some(AdminOnly),
                "{template}"
            );
        }
        for template in NON_GET_TEMPLATES {
            assert_eq!(route_access_class(Get, template), None, "{template}");
            assert_eq!(route_access_class(Head, template), None, "{template}");
        }
    }

    #[test]
    fn methods_outside_the_registration_are_unclassified() {
        for (method, template) in [
            (Get, "/defaults"),
            (Head, "/defaults"),
            (Put, "/defaults"),
            (Get, "/project-defaults"),
            (Delete, "/project-defaults"),
            (Post, "/providers"),
            (Delete, "/providers"),
            (Post, "/providers/quotas"),
            (Delete, "/providers/quotas"),
            (Put, "/providers/:name"),
            (Patch, "/providers/:name"),
            (Options, "/providers/:name"),
            (Trace, "/providers/:name"),
            (Get, "/providers/:name/custom-models"),
            (Patch, "/providers/:name/custom-models"),
            (Delete, "/providers/:name/custom-models/remove"),
            (Get, "/providers/:name/oauth/start"),
            (Post, "/providers/:name/oauth/callback"),
            (Options, "/providers"),
        ] {
            assert_eq!(
                route_access_class(method, template),
                None,
                "{method:?} {template}"
            );
        }
        for &(_, template) in &EXPECTED {
            for method in METHODS {
                let expected = expected_declared(method, template)
                    || (method == Head && expected_declared(Get, template));
                assert_eq!(
                    route_access_class(method, template),
                    expected.then_some(AdminOnly),
                    "{method:?} {template}"
                );
            }
        }
    }

    #[test]
    fn neighboring_and_similarly_named_routes_are_unclassified() {
        for template in [
            "/providers/:name/models",
            "/providers/:name/usage",
            "/providers/:name/quota",
            "/caps",
            "/models",
            "/model-capabilities",
            "/model-supported",
            "/v1/models",
            "/openrouter/health",
            "/openrouter/account-info",
            "/google-gemini/health",
            "/settings/defaults",
            "/project-configs",
            "/provider",
            "/providers-list",
            "/defaults-update",
        ] {
            assert_unclassified_for_every_method(template);
        }
    }

    #[test]
    fn mounted_neighbors_of_the_provider_table_have_their_own_classes() {
        for (registered, template) in [
            (Post, "/providers/quotas/refresh"),
            (Get, "/providers/:name/litellm/mcp"),
            (Post, "/providers/:name/litellm/mcp/rescan"),
            (Post, "/providers/:name/litellm/mcp/:server_id/enable"),
            (Post, "/providers/:name/litellm/mcp/:server_id/disable"),
            (Post, "/catalog/caps/refresh"),
            (Post, "/mcp/oauth/start"),
            (Post, "/mcp/oauth/exchange"),
            (Post, "/mcp/oauth/logout"),
            (Get, "/mcp/oauth/callback"),
            (Post, "/buddy/drafts/defaults"),
        ] {
            for method in METHODS {
                let mounted = method == registered || (registered == Get && method == Head);
                assert_eq!(
                    route_access_class(method, template),
                    mounted.then_some(AdminOnly),
                    "{method:?} {template}"
                );
            }
        }
    }

    #[test]
    fn anonymous_routes_are_only_the_ui_document_and_its_assets() {
        assert_eq!(
            ANONYMOUS_UI_ROUTES,
            [(Get, "/"), (Get, "/index.html"), (Get, "/dist/chat/*path")]
        );
        for (registered, template) in [
            (Get, "/auth/whoami"),
            (Post, "/auth/login"),
            (Post, "/auth/logout"),
        ] {
            for method in METHODS {
                let allowed = method == registered || (method == Head && registered == Get);
                assert_eq!(
                    route_access_class(method, template),
                    allowed.then_some(Open)
                );
            }
        }
        for template in ["/auth/callback", "/build_info", "/favicon.ico"] {
            assert_unclassified_for_every_method(template);
        }
    }

    #[test]
    fn inventory_tables_are_disjoint_and_declare_no_implicit_methods() {
        let mut seen = HashSet::new();
        for (method, template) in PROVIDER_MANAGEMENT_ROUTES.iter().copied().chain(
            ROUTE_CLASSES
                .iter()
                .map(|&(method, template, _)| (method, template)),
        ) {
            assert!(seen.insert((method, template)), "{method:?} {template}");
            assert!(template.starts_with('/'), "{template}");
            assert!(!template.starts_with("/v1/"), "{template}");
            assert_ne!(method, Head, "{template}");
        }
        assert_eq!(seen.len(), 29 + ROUTE_CLASSES.len());
        let mut root = HashSet::new();
        for (method, template) in ANONYMOUS_UI_ROUTES
            .iter()
            .chain(UNCLASSIFIED_ROOT_ROUTES.iter())
        {
            assert!(root.insert((*method, *template)), "{method:?} {template}");
            assert_eq!(route_access_class(*method, template), None, "{template}");
        }
    }

    #[test]
    fn route_classes_follow_the_declared_table() {
        for &(method, template, class) in &ROUTE_CLASSES {
            assert_eq!(
                route_access_class(method, template),
                Some(class),
                "{method:?} {template}"
            );
            if method == Get {
                assert_eq!(
                    route_access_class(Head, template),
                    Some(class),
                    "{template}"
                );
            }
        }
        for (method, template, class) in [
            (Post, "/exec/spawn", AdminOnly),
            (Post, "/exec/:process_id/stdin", AdminOnly),
            (Post, "/exec/:process_id/resize", AdminOnly),
            (Post, "/exec/:process_id/kill", AdminOnly),
            (Post, "/tools-execute", Host),
            (Get, "/graceful-shutdown", Host),
            (Post, "/browser/project/start", AdminOnly),
            (Post, "/browser-settings/reveal-launch", Host),
            (Post, "/browser/start", Host),
            (Post, "/lsp-add-folder", Host),
            (Get, "/tools", Open),
            (Post, "/tools", AdminOnly),
            (Post, "/at-command-completion", Open),
            (Post, "/at-command-preview", Open),
            (Post, "/at-command-execute", Chat),
            (Post, "/voice/call/reply", Host),
            (Post, "/voice/call/subscribe", Host),
            (Get, "/code-intel/overview", ReadOnly),
            (Post, "/knowledge/read-memory", ReadOnly),
            (Post, "/knowledge/update-memory", AdminOnly),
            (Get, "/files/read", Workspace),
            (Get, "/workspaces", Workspace),
            (Put, "/workspaces/:workspace_id", Workspace),
            (Delete, "/workspaces/:workspace_id", Workspace),
            (Post, "/git/stage", Workspace),
            (Get, "/git/commit", Workspace),
            (Post, "/git/commit", AdminOnly),
            (Post, "/git/push", AdminOnly),
            (Post, "/chats/:chat_id/commands", Chat),
            (Get, "/chats/:chat_id/tool-jobs/:job_id/result", Chat),
            (Post, "/chats", Chat),
            (Post, "/tasks", Task),
            (Post, "/trajectory-compress", AdminOnly),
            (Get, "/trajectories/:id", AdminOnly),
            (Get, "/trajectories/all", AdminOnly),
            (Get, "/task/:task_id/memories", Task),
            (Post, "/tasks/:task_id/planner-chats", Task),
            (Post, "/tasks/:task_id/board/owner-recovery", AdminOnly),
            (Get, "/event-bus", AdminOnly),
        ] {
            assert_eq!(
                route_access_class(method, template),
                Some(class),
                "{method:?} {template}"
            );
        }
        for (method, template) in [
            (Options, "/files/read"),
            (Trace, "/exec/spawn"),
            (Put, "/chats/:chat_id/commands"),
            (Get, "/chats"),
            (Post, "/auth/whoami"),
            (Get, "/"),
            (Get, "/build_info"),
            (Get, "/v1/files/read"),
        ] {
            assert_eq!(
                route_access_class(method, template),
                None,
                "{method:?} {template}"
            );
        }
    }

    #[test]
    fn concrete_and_malformed_inputs_are_unclassified() {
        for template in [
            "",
            "/",
            "*",
            "/*",
            "providers",
            "providers/:name",
            "/v1/providers",
            "/v1/providers/:name",
            "/v1/defaults",
            "/providers/",
            "/providers/:name/",
            "/defaults/",
            "/project-defaults/",
            "//providers",
            "/providers//schema",
            "/Providers",
            "/PROVIDERS",
            "/Defaults",
            " /providers",
            "/providers ",
            "/providers\n",
            "/providers?x=1",
            "/providers#top",
            "/providers/openai",
            "/providers/openai/schema",
            "/providers/:name/models/gpt-4/endpoints",
            "/providers/openai/oauth/callback?code=x",
            "/providers/:NAME",
            "/providers/:id",
            "/providers/:name/models/:id/endpoints",
            "/providers/{name}",
            "/providers/*name",
            "/providers/%3Aname",
            "/providers/:name/../defaults",
            "/providers/./quotas",
            "/providers/:name/bedrock",
            "/providers/:name/oauth",
            "/providers/:name/litellm",
            "/providers/:name/custom-models/remove/extra",
            "/providers/quotas/",
            "/project-defaults/:name",
        ] {
            assert_unclassified_for_every_method(template);
        }
    }

    #[test]
    fn collaboration_routes_are_chat_scoped_and_the_inbox_is_an_own_list() {
        use super::role_policy::RoleDecision::{Allow, Deny, RequireScope};
        use super::role_policy::{decide_route_access, ItemDecision, ScopeEvidence, ScopeKind};
        use crate::caller::{Account, AccountId, AccountRole, Caller, MultiUserMode};
        use crate::event_bus::topic_access::AccessClass::OwnList;

        let thread = "/chats/:chat_id/collaboration";
        let inbox = "/collaboration/inbox";
        for method in METHODS {
            let expected = matches!(method, Get | Head | Post).then_some(Chat);
            assert_eq!(route_access_class(method, thread), expected, "{method:?}");
            let expected = matches!(method, Get | Head).then_some(OwnList);
            assert_eq!(route_access_class(method, inbox), expected, "{method:?}");
        }
        for template in [
            "/collaboration",
            "/collaboration/inbox/:item_id",
            "/collaboration/members",
            "/chats/:chat_id/collaboration/:thread_id",
            "/chats/:chat_id/collaboration/inbox",
            "/chats/:id/collaboration",
            "/v1/collaboration/inbox",
            "/v1/chats/:chat_id/collaboration",
            "/shared/:code/collaboration",
        ] {
            assert_unclassified_for_every_method(template);
        }
        let account = |id: &str, role| {
            Caller::Account(Account {
                id: AccountId::new(id).unwrap(),
                role,
            })
        };
        let user = account("acct-bob", AccountRole::User);
        let admin = account("acct-alice", AccountRole::Admin);
        let decide = |caller: &Caller, method, template, scope: Option<ScopeEvidence>| {
            decide_route_access(
                MultiUserMode::On,
                caller,
                Some(method),
                route_access_class(method, template),
                scope.as_ref(),
            )
        };
        let granted = || Some(ScopeEvidence::Chat(ItemDecision::Granted));
        let refused = || Some(ScopeEvidence::Chat(ItemDecision::Refused));
        let own = |id: &str| Some(ScopeEvidence::OwnList(AccountId::new(id).unwrap()));
        for method in [Get, Head, Post] {
            assert_eq!(
                decide(&user, method, thread, None),
                RequireScope(ScopeKind::Chat)
            );
            assert_eq!(decide(&user, method, thread, granted()), Allow);
            assert_eq!(decide(&user, method, thread, refused()), Deny);
            assert_eq!(decide(&user, method, thread, own("acct-bob")), Deny);
            assert_eq!(decide(&admin, method, thread, None), Allow);
            assert_eq!(decide(&Caller::Owner, method, thread, None), Allow);
            assert_eq!(
                decide(&Caller::Unauthenticated, method, thread, granted()),
                Deny
            );
        }
        for method in [Put, Patch, Delete, Options, Trace] {
            assert_eq!(decide(&user, method, thread, granted()), Deny);
            assert_eq!(decide(&admin, method, thread, None), Deny);
        }
        for method in [Get, Head] {
            assert_eq!(
                decide(&user, method, inbox, None),
                RequireScope(ScopeKind::OwnList)
            );
            assert_eq!(decide(&user, method, inbox, own("acct-bob")), Allow);
            assert_eq!(decide(&user, method, inbox, own("acct-alice")), Deny);
            assert_eq!(decide(&user, method, inbox, own("ACCT-BOB")), Deny);
            assert_eq!(decide(&user, method, inbox, granted()), Deny);
            assert_eq!(decide(&admin, method, inbox, None), Allow);
            assert_eq!(
                decide(&Caller::Unauthenticated, method, inbox, own("acct-bob")),
                Deny
            );
        }
        for method in [Post, Put, Patch, Delete] {
            assert_eq!(decide(&user, method, inbox, own("acct-bob")), Deny);
            assert_eq!(decide(&admin, method, inbox, None), Deny);
        }
    }

    #[test]
    fn topic_classes_are_preserved() {
        for topic in [
            Topic::ProviderCatalog,
            Topic::ProviderReadiness,
            Topic::ProviderQuota,
            Topic::ProviderAccount,
            Topic::ProviderOauth,
            Topic::ProviderOauthAttempt,
            Topic::SettingsDefaults,
            Topic::SettingsProjectDefaults,
        ] {
            assert_eq!(topic.access_class(), AdminOnly, "{topic:?}");
        }
        for topic in [Topic::CatalogModels, Topic::CatalogCaps] {
            assert_eq!(topic.access_class(), Open, "{topic:?}");
        }
    }
}
