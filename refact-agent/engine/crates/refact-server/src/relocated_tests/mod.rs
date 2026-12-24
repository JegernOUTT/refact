//! Core tests that drive the engine through refact-server's handlers, its event-bus producers or
//! the LSP handlers, relocated from `refact-lsp`; each file is named after the core module whose
//! behaviour it tests.

mod apps;
mod buddy;
mod chat_handlers_open_chat;
mod event_bus_browser_topics;
mod event_bus_buddy;
mod indexing_utils;
mod privacy_scope_refusal;
mod tasks_dependency_gate_paths;
mod v1_browser_project;
mod v1_integrations;
mod work_topics_buddy;
mod worktrees_adopted;
mod worktrees_sync_runtime;
