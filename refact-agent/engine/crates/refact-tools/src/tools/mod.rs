//! Builtin tool implementations. The tool catalog (`tools_list`, `tools_description`) and the
//! tools core owns or names itself stay in `refact_lsp::tools`, the agent and task-board tools
//! live in `refact_agents_rt::tools` and Buddy's tools in `refact_buddy::tools`; all are
//! re-exported here so the moved code keeps its `crate::tools::...` paths. `tool_chrome` shadows the core module of the same
//! name that keeps the help text core shares; `tool_manage_mcp` re-exports the MCP helpers that
//! live in `refact-integrations-rt`.

// Core's tools and the agent tools.
pub use refact_agents_rt::tools::*;
// The tools of review, apps and the scheduler live with their subsystems in refact-features.
pub use refact_features::tools::{tool_app, tool_review, tool_schedule};
// Buddy's tools live in `refact-buddy`; the builtin tool factory builds them from there.
pub use refact_buddy::tools::{
    buddy, tool_buddy_create_draft, tool_buddy_create_issue, tool_buddy_get_context,
    tool_buddy_get_logs, tool_buddy_launch_investigation, tool_buddy_open_setup_flow,
    tool_buddy_open_view, tool_buddy_say, tool_organization,
};

pub(crate) mod builtin_tools;

pub mod design_tools;
#[cfg(test)]
mod output_contracts;
#[cfg(test)]
mod peer_authority_boundary_tests;
pub mod subagent_phases;
#[cfg(test)]
mod tests_schema;
mod tool_add_workspace_folder;
mod tool_agent_chat_summary;
mod tool_agent_diff;
mod tool_agent_pulse;
mod tool_agent_steer;
mod tool_ast_definition;
mod tool_card_comment;
pub mod tool_causal_trace;
#[cfg(test)]
mod tool_causal_trace_tests;
pub mod tool_chrome;
mod tool_clean_background_processes;
mod tool_collaboration;
mod tool_contrast_audit;
mod tool_create_knowledge;
mod tool_design_system;
pub(crate) mod tool_disagreement;
mod tool_fact_ledger;
mod tool_image_region;
mod tool_knowledge;
pub mod tool_manage_mcp;
mod tool_mark_elements;
pub mod tool_metrics;
mod tool_process_subscribe;
mod tool_process_write_stdin;
pub(crate) mod tool_regex_search;
mod tool_search_trajectories;
mod tool_set_trajectory_label;
mod tool_subagent;
mod tool_task_batch;
mod tool_task_board;
#[cfg(test)]
mod tool_task_board_attest_tests;
mod tool_task_board_authority;
mod tool_task_broadcast;
mod tool_task_init;
mod tool_task_mark_card;
mod tool_task_overview;
mod tool_task_verify_card;
pub mod tool_team;
#[cfg(test)]
mod tool_team_role_grant_root_tests;
#[cfg(test)]
mod tool_team_role_grant_tests;
#[cfg(test)]
mod tool_team_tests;
mod tool_trajectory_context;
pub(crate) mod tool_tree;
mod tool_ui_probe;
mod tool_visual_diff;
mod tool_web;
mod tool_web_search;

// Tests moved out of core modules because they exercise tools that live in this crate.
#[cfg(test)]
mod restart_agent_admission_tests;
#[cfg(test)]
mod subagent_verify_command_tests;
#[cfg(test)]
mod worktree_scope_read_tools;
