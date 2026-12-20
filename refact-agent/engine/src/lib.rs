#![recursion_limit = "256"]

#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

// mods roughly sorted by dependency ↓

pub use refact_agentic;
pub use refact_agents_core;
pub use refact_at_web;
pub use refact_browser;
pub use refact_buddy_core;
pub use refact_caps_core;
pub use refact_context_api;
pub use refact_exec;
pub use refact_file_edit_core;
pub use refact_files;
pub use refact_pricing_core;
pub use refact_runtime_api;
pub use refact_scope_utils;
pub use refact_self_update;
pub use refact_tasks;
pub use refact_chat_api;
pub use refact_chat_history;
pub use refact_core;
pub use refact_ext;
pub use refact_yaml_configs;
pub use refact_worktrees;
pub use refact_core::custom_error;
pub use refact_integrations;
pub use refact_scratchpads;
pub use refact_tool_api;
pub use refact_voice;
pub mod fuzzy_search;

pub mod agents;
pub mod app_state;
pub mod automation;
pub mod background_tasks;
pub mod browser_settings;
pub mod cache_maintenance;
pub mod caps;
pub mod client_state;
pub mod daemon_auth;
pub mod daemon_link;
pub mod desktop;
pub mod event_bus;
pub mod event_bus_core;
pub mod feeds;
pub mod global_context;
pub mod host;
pub mod indexing_utils;
pub mod json_utils;
pub mod knowledge;
pub mod nicer_logs;
pub mod version;
pub mod yaml_configs;

pub mod at_commands;
pub mod coordination;
pub mod file_activity;
pub mod file_filter;
pub mod file_index;
pub mod files_blocklist;
pub mod files_correction;
pub mod files_in_jsonl;
pub mod files_in_workspace;
pub mod indexing_routing;

pub mod codegraph;
pub mod postprocessing;
pub mod runtime_config;
pub mod scratchpad_abstract;
pub mod scratchpads;
pub mod self_exec;
pub mod self_update;
pub mod settings_files;
pub mod subchat;
#[cfg(test)]
mod subchat_retry_tests;
pub mod supervision;
pub mod test_mode;
pub mod tokens;
pub mod tool_jobs;
pub mod tools;
pub mod web_search_settings;
pub mod wiring;

pub mod llm;
pub use refact_postprocessing;
pub use refact_providers;
pub mod attention;
pub mod attention_delivery;
#[cfg(test)]
mod attention_leave_tests;
#[cfg(test)]
mod attention_timeout_tests;
pub mod providers;
pub mod questions;
pub mod runtime_settings;
pub mod workspace_roots;
pub mod worktrees;

pub mod call_validation;
pub mod chat;
pub mod http;

pub mod agentic;
pub mod constants;
pub mod exec;
pub mod ext;
pub mod files_correction_cache;
pub mod git;
pub mod knowledge_graph;
pub mod knowledge_index;
pub mod memories;
pub mod privacy;
pub mod stats;
pub mod tasks;
pub mod voice;

#[cfg(any(test, feature = "test-support"))]
pub mod test_paths;

#[cfg(any(test, feature = "bench", feature = "test-support"))]
pub mod test_tmp;

/// Also the guard `refact-features`' lib tests run their fixtures under.
#[cfg(any(test, feature = "test-support"))]
pub mod home_isolation_tests;

pub mod python_tool;
