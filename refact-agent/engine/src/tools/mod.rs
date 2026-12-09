//! The tool catalog and the builtin tools core owns. The other builtin tool implementations live
//! in `refact-tools` and reach the catalog through `crate::wiring::tools`.

pub(crate) mod command_checkout;
pub mod native_enrichment;
pub mod planner_delivery;
pub mod scope_utils;
pub mod shell_gate;
pub mod shell_gate_llm;
pub mod tools_description;
pub mod tools_list;

#[cfg(test)]
mod cancel_agent_discard_tests;
#[cfg(test)]
mod cancel_agent_stop_tests;
#[cfg(test)]
mod merge_agent_force_stop_tests;
#[cfg(test)]
mod merge_agent_legacy_conflict_tests;
#[cfg(test)]
mod merge_agent_target_checkout_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod merge_agent_target_checkout_fixture;
#[cfg(test)]
mod restart_capture_followup_tests;
#[cfg(test)]
mod restart_fresh_diff_tests;
pub mod task_tool_helpers;
pub mod tool_helpers;
pub mod tool_name_alias;

mod role_history;
pub mod tool_activate_skill;
pub mod tool_agent_approval;
pub mod tool_agent_interact;
pub mod tool_agent_lifecycle;
pub mod tool_agent_planner_qna;
pub mod tool_app;
#[cfg(test)]
mod tool_app_source;
pub mod tool_background_agents;
pub mod tool_cat;
pub mod tool_chrome;
#[cfg(test)]
pub mod tool_cmdline;
pub mod tool_codegraph;
pub mod tool_config_subagent;
pub(crate) mod tool_cron_create;
pub(crate) mod tool_cron_delete;
mod tool_cron_list;
pub(crate) mod tool_cron_update;
pub mod tool_get_goal;
pub mod tool_glob;
pub mod tool_goal_pursuit_controls;
pub mod tool_manage_mcp;
mod tool_mcp_search;
pub mod tool_mv;
pub mod tool_pause;
pub mod tool_process;
pub mod tool_review;
pub mod tool_rm;
pub mod tool_schedule;
pub mod tool_set_goal;
pub mod tool_shell;
pub(crate) use tool_shell::approval_request as shell_approval_request;
pub(crate) use tool_process::approval_request as process_approval_request;
pub(crate) use tool_shell::approval_request_without_cache as shell_approval_request_without_cache;
pub(crate) use tool_process::approval_request_without_cache as process_approval_request_without_cache;
#[cfg(test)]
mod plan_history_archive_tests;
pub mod tool_organization;
pub(crate) mod tool_sleep;
pub mod tool_spawn_ab;
pub mod tool_tool_job;
pub mod tool_update_goal;
pub mod tool_validate_goal;
pub mod tool_wait;
pub mod tool_work_inspect;
pub mod tool_work_overview;

pub mod buddy;
pub mod file_edit;
#[cfg(any(test, feature = "test-support"))]
pub mod settings_guard;
pub mod tool_ask_questions;
pub mod tool_buddy_create_draft;
pub mod tool_buddy_create_issue;
pub mod tool_buddy_get_context;
pub mod tool_buddy_get_logs;
pub mod tool_buddy_launch_investigation;
pub mod tool_buddy_open_setup_flow;
pub mod tool_buddy_open_view;
pub mod tool_buddy_say;
pub(crate) mod tool_mcp_call;
pub mod tool_task_agent;
pub mod tool_task_agent_finish;
pub mod tool_task_check_agents;
pub mod tool_task_documents;
pub mod tool_task_memory;
pub mod tool_task_merge_agent;
pub mod tool_task_restart_agent;
pub mod tool_task_spawn_agent;
mod tool_task_wait_for_agents;
pub mod tool_worktree_create;
pub mod tool_worktree_merge;

pub mod tool_python;