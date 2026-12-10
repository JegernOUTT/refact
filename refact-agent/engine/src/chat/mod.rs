pub mod activity_sessions;
pub mod alias;
pub mod app_context;
pub mod app_workspace;
pub mod history_revisions;
pub mod mail;
pub mod browser_context;
pub(crate) mod browser_decisions;
pub mod native_decisions;
pub mod cache_diagnostics;
pub mod cache_guard;
#[cfg(any(test, feature = "test-support"))]
pub mod cache_stability_tests;
pub mod cloud_token_count;
pub mod companion;
#[cfg(test)]
mod compaction_hook_tests;
#[cfg(test)]
mod compression_vocabulary_tests;
pub mod config;
pub mod content;
pub mod context_rebuild;
pub mod decision_receipts;
#[cfg(test)]
mod context_rebuild_recovery_tests;
pub mod delivery;
pub mod diagnostics;
mod generation;
mod instant_enrichment;
mod instant_progress;
pub use generation::{
    compute_code_mode_status, request_tool_availability_notice,
    tool_catalog_intent_for_thread,
    ProviderGovernance,
};
pub use generation::effective_generation_model;
// The review tests that moved to refact-features drive these directly.
#[cfg(any(test, feature = "test-support"))]
pub use generation::{
    append_prepared_context, gather_review_context, prepare_review_context_at_boundary,
    test_support as generation_test_support,
};
pub mod live_diagnostics;
pub(crate) use generation::{length_stop_continue_instruction, LengthStopKind};
pub use generation::{normalize_stop_reason, NormalizedStopReason};
#[cfg(test)]
mod generation_retry_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod generation_retry_fixture;
#[cfg(any(test, feature = "test-support"))]
pub mod task_agent_monitor_fixture;
#[cfg(any(test, feature = "test-support"))]
pub mod preamble_install_fixture;
#[cfg(any(test, feature = "test-support"))]
pub use generation::preamble_buddy_fixture;
#[cfg(any(test, feature = "test-support"))]
pub use handlers::open_chat_buddy_fixture;
#[cfg(test)]
mod goal_disagreement_gate_tests;
pub(crate) mod goal_validation_hook;
#[cfg(test)]
mod goal_validation_hook_tests;
#[cfg(test)]
mod notification_hook_tests;
#[cfg(test)]
mod plan_fold_compaction_tests;
#[cfg(test)]
mod planner_pause_edge_tests;
#[cfg(test)]
mod planner_pause_load_race_tests;
#[cfg(test)]
pub(crate) use generation::prepare_project_work_context;
#[cfg(any(test, feature = "test-support"))]
pub use generation::maybe_recover_after_length_stop;
pub use generation::start_generation;
pub(crate) mod draft_settings;
pub mod evidence;
pub(crate) mod evidence_cache;
pub(crate) mod evidence_revision;
#[cfg(test)]
mod goal_checkpoint_snapshot_tests;
pub(crate) mod goal_completion;
pub mod goal_execution;
pub mod goal_monitor;
pub mod goal_retention;
pub mod goal_role;
pub mod goal_verifier;
pub mod goal_wait;
mod handlers;
pub(crate) use handlers::instant_settings::{provider_committed_modes, scoped_cached_caps, verify_provider_request};
#[cfg(test)]
pub(crate) use handlers::instant_settings::{
    published_caps as test_published_caps, enqueue_live_test_send, enqueue_test_send,
};
#[cfg(any(test, feature = "test-support"))]
pub use handlers::instant_settings::{install_test_send_caps, queued_user_message, test_command_request};
pub mod history_limit;
mod image_artifacts;
mod image_dispatch;
mod image_files;
pub mod internal_roles;
pub mod linearize;
pub mod notifications;
pub(crate) mod openai_codex_ws;
mod openai_merge;
pub mod perf_diagnostics;
#[cfg(any(test, feature = "bench"))]
pub mod perf_harness;
pub mod perf_telemetry;
pub(crate) mod permission_decision_hooks;
#[cfg(test)]
mod permission_decision_hooks_tests;
pub(crate) mod persistence;
// The trajectory backing lock that refact-server's task-owner recovery holds.
pub use persistence::SourceLock;
pub mod plan_role;
pub mod post_merge_check;
pub(crate) mod preamble_cache;
pub mod prepare;
pub mod prompt_snippets;
pub mod prompts;
#[cfg(test)]
pub(crate) mod questions_closure_tests;
pub mod queue;
pub(crate) mod refusal_followup;
mod request_timing;
pub(crate) mod retry_policy;
pub(crate) mod send_events;
mod session;
pub mod worktree_lifecycle;
pub use session::goal_snapshot_from_messages;
pub use session::NativeMutationGuard;
pub use session::{keyed_start_marker, keyed_start_of};
pub(crate) use session::CommittedScope;
pub use handlers::{abort_run_locked, cancel_queued_locked, cancel_recovery_for_goal_stop};
pub mod session_runtime;
pub mod stream_core;
pub mod summarization;
pub mod system_context;
#[cfg(test)]
mod task_agent_attention_tests;
pub mod task_agent_monitor;
pub mod transition_reservation;
#[cfg(test)]
mod tests;
mod tool_call_recovery;
mod tool_call_recovery_oss;
pub mod tool_job_delivery;
pub mod tools;
pub mod trajectories;
pub mod trajectory_archive;
pub mod trajectory_index;
pub mod trajectory_ops;
pub mod trajectory_search;
pub mod types;
pub mod ui_history;
pub mod verifier;
mod verifier_diff;
#[cfg(test)]
mod verifier_false_fail_tests;
#[cfg(test)]
mod verifier_infra_tests;
pub mod verifier_merge_gate;
pub mod verify_cmd;
#[cfg(test)]
mod verify_command_boundary_tests;
#[cfg(test)]
mod verify_command_readonly_tests;
#[cfg(test)]
mod verify_line_parsing_tests;
pub(crate) mod versioned_settings;

pub use session::{
    SessionsMap, create_sessions_map, start_session_cleanup_task,
    get_or_create_session_with_trajectory, close_all_chat_sessions,
    try_restore_session_if_trajectory_exists, snapshot_with_agents, snapshot_with_agents_mode,
};
pub use queue::process_command_queue;
#[cfg(test)]
pub(crate) use queue::handle_tool_decisions_guarded;
pub use delivery::{deliver_to_chat, drain_deliveries_at_boundary, update_pending_delivery_in_chat};
pub use trajectories::{
    start_trajectory_watcher, TrajectoryEvent, TrajectoryMeta, handle_v1_trajectories_list,
    handle_v1_trajectories_all, handle_v1_trajectories_get, handle_v1_trajectory_path,
    handle_v1_trajectories_save, handle_v1_trajectories_delete, handle_v1_trajectories_subscribe,
    maybe_save_trajectory_background, find_trajectory_path, find_trajectory_or_buddy_path,
    find_trajectory_path_for_active_chat, list_all_trajectories_meta, list_trajectories_page,
    list_trajectories_page_for,
};
pub use handlers::handle_v1_chat_command_http;
pub use handlers::{
    handle_v1_chats_subscribe_many, handle_v1_chat_subscribe, handle_v1_chat_command,
    handle_v1_create_chat, handle_v1_create_review_chat, handle_v1_create_setup_chat, handle_v1_chat_cancel_queued, handle_v1_chat_reprioritize_queued,
    handle_v1_chat_app_workspace,
};
pub use app_workspace::{get_app_workspace, set_app_workspace};
pub use goal_monitor::start_goal_monitor;
pub use task_agent_monitor::start_agent_monitor;

pub mod recovery;

mod observations;
