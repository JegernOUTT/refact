use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const INTERNAL_TRACES_KEEP_PER_FOLDER_DEFAULT: usize = 200;
const INTERNAL_TRACE_PRUNE_INTERVAL_SECS_DEFAULT: u64 = 3600;
const BUDDY_CONVERSATIONS_KEEP_DEFAULT: usize = 500;
const BUDDY_CONVERSATIONS_PRUNE_INTERVAL_SECS_DEFAULT: u64 = 3600;
const BUDDY_CONVERSATIONS_PRUNE_MIN_AGE_SECS_DEFAULT: u64 = 86_400;
const SESSION_IDLE_TIMEOUT_SECS_DEFAULT: u64 = 30 * 60;
const SESSION_CLEANUP_INTERVAL_SECS_DEFAULT: u64 = 5 * 60;
const STREAM_IDLE_TIMEOUT_SECS_DEFAULT: u64 = 5 * 60;
const STREAM_TOTAL_TIMEOUT_SECS_DEFAULT: u64 = 30 * 60;
const MAX_QUEUE_SIZE_DEFAULT: usize = 100;
const EVENT_CHANNEL_CAPACITY_DEFAULT: usize = 4096;
const RECENT_REQUEST_IDS_CAPACITY_DEFAULT: usize = 100;
const MAX_IMAGES_PER_MESSAGE_DEFAULT: usize = 50;
const MAX_FILE_SIZE_DEFAULT: usize = 40_000;
const AUTO_ENRICHMENT_TOTAL_TOKEN_CAP_DEFAULT: usize = 1600;
const AUTO_ENRICHMENT_CARD_TOKEN_CAP_DEFAULT: usize = 480;
const KNOWLEDGE_TOP_N_DEFAULT: usize = 3;
const PP_MAX_TOOL_BUDGET_TOKENS_DEFAULT: usize = 131_072;
const PP_MAX_PER_FILE_BUDGET_TOKENS_DEFAULT: usize = 131_072;
const PP_MAX_LINE_LENGTH_CHARS_DEFAULT: usize = 10_000;
const TOOL_MAX_LINE_CHARS_DEFAULT: usize = 2_000;
const PP_TOKENS_FOR_TEXT_PERCENT_DEFAULT: usize = 30;
const GIT_INTEL_MAX_COMMITS_DEFAULT: usize = 5_000;
const GIT_INTEL_DEEP_WALK_LIMIT_DEFAULT: usize = 50_000;
const GIT_INTEL_MAX_FILES_PER_COMMIT_COCHANGE_DEFAULT: usize = 1_000;
const GIT_INTEL_MAX_FILES_PER_COMMIT_ENTROPY_DEFAULT: usize = 200;
const CODEGRAPH_DEAD_CODE_MAX_RESULTS_DEFAULT: usize = 5_000;
const CODEGRAPH_EXEC_FLOW_MAX_NODES_DEFAULT: usize = 5_000;
const CAT_MAX_INPUT_PATHS_DEFAULT: usize = 512;
const CAT_MAX_LINES_DEFAULT: usize = 5_000;
const CAT_MAX_FILE_BYTES_DEFAULT: usize = 8_388_608;
const CAT_MAX_EXPANDED_FILES_DEFAULT: usize = 2_048;
const GET_LOGS_MAX_TAIL_BYTES_DEFAULT: usize = 1_048_576;
const PLANNER_QNA_QUESTION_LIMIT_DEFAULT: usize = 8_000;
const PLANNER_QNA_ANSWER_LIMIT_DEFAULT: usize = 8_000;
const HIST_SEARCH_PREVIEW_CHARS_DEFAULT: usize = 2_000;
const AGENT_DIFF_MAX_OUTPUT_BYTES_DEFAULT: usize = 4_194_304;
const PROCESS_SUBSCRIBE_PREVIEW_BYTES_DEFAULT: usize = 2_000;
const PLAN_CHECKPOINT_DELTA_THRESHOLD_DEFAULT: usize =
    refact_chat_api::role_projection::DEFAULT_CHECKPOINT_DELTA_THRESHOLD;
const PLAN_PROJECTION_MAX_CHARS_DEFAULT: usize =
    refact_chat_api::role_projection::DEFAULT_PROJECTION_MAX_CHARS;
const VERIFICATION_EVIDENCE_TIMEOUT_SECS_DEFAULT: u64 = 600;
const VERIFICATION_EVIDENCE_OUTPUT_CAP_BYTES_DEFAULT: usize = 4_000;
const GOAL_SUB_GOAL_MAX_DEPTH_DEFAULT: usize = refact_chat_api::DEFAULT_SUB_GOAL_MAX_DEPTH;
const GOAL_SUB_GOAL_MAX_FAN_OUT_DEFAULT: usize = refact_chat_api::DEFAULT_SUB_GOAL_MAX_FAN_OUT;
const GOAL_AUTO_SUB_GOAL_LANE_CAP_DEFAULT: usize = refact_chat_api::DEFAULT_SUB_GOAL_MAX_FAN_OUT;
const VERIFICATION_EVIDENCE_CACHE_MAX_ENTRIES_DEFAULT: usize = 512;
const VERIFICATION_EVIDENCE_CACHE_MAX_BYTES_DEFAULT: usize = 8_388_608;
const VERIFICATION_EVIDENCE_CACHE_TTL_SECS_DEFAULT: u64 = 3_600;

pub use refact_work_core::CoordinationSettings;

/// Single source of truth for every coordination bound.
///
/// `validate` walks this table generically and the HTTP layer publishes it
/// verbatim, so engine enforcement and the ranges the GUI offers cannot drift.
/// Defaults live in `refact_work_core`; only the admissible range lives here.
pub struct CoordinationFieldBound {
    pub name: &'static str,
    pub value_type: &'static str,
    pub minimum: Option<u64>,
    pub maximum: Option<u64>,
    /// The only accepted values of a `string_enum` leaf.
    pub allowed: Option<&'static [&'static str]>,
}

const fn coordination_bool(name: &'static str) -> CoordinationFieldBound {
    CoordinationFieldBound {
        name,
        value_type: "boolean",
        minimum: None,
        maximum: None,
        allowed: None,
    }
}

const fn coordination_integer(
    name: &'static str,
    minimum: u64,
    maximum: u64,
) -> CoordinationFieldBound {
    CoordinationFieldBound {
        name,
        value_type: "integer",
        minimum: Some(minimum),
        maximum: Some(maximum),
        allowed: None,
    }
}

const fn coordination_string_enum(
    name: &'static str,
    allowed: &'static [&'static str],
) -> CoordinationFieldBound {
    CoordinationFieldBound {
        name,
        value_type: "string_enum",
        minimum: None,
        maximum: None,
        allowed: Some(allowed),
    }
}

static COORDINATION_FIELD_BOUNDS: &[CoordinationFieldBound] = &[
    coordination_bool("enabled"),
    coordination_bool("auto_inject_enabled"),
    coordination_bool("memory_supervisor_override"),
    coordination_integer("root_fairness_quantum", 1, 1_024),
    CoordinationFieldBound {
        name: "root_weights",
        value_type: "integer_map",
        minimum: Some(1),
        maximum: Some(1_024),
        allowed: None,
    },
    coordination_integer("max_root_weight_entries", 1, 1_000_000),
    coordination_integer("max_resume_burst", 1, 1_024),
    coordination_string_enum("default_priority", refact_work_core::WorkPriority::NAMES),
    coordination_integer("max_priority_burst", 1, 1_024),
    coordination_integer("max_parked_residency", 1, 4_000_000),
    coordination_integer("max_subchat_depth", 1, 64),
    coordination_integer("max_read_stamps", 64, 1_048_576),
    coordination_integer("max_write_records", 64, 4_194_304),
    coordination_integer("max_undo_entries_per_file", 1, 100_000),
    coordination_integer("max_undo_bytes", 1024, 1_073_741_824),
    coordination_integer("overview_default_rows", 1, 10_000),
    coordination_integer("overview_max_rows", 1, 10_000),
    coordination_integer("max_work_views", 1, 1_000_000),
    coordination_integer("max_work_cursors", 1, 1_000_000),
    coordination_integer("max_work_history_rows", 1, 1_000_000),
    coordination_integer("max_work_history_bytes", 1024, 1_073_741_824),
    coordination_integer("max_work_provenance_records", 1, 1_000_000),
    coordination_integer("max_work_provenance_bytes", 1024, 268_435_456),
    coordination_integer("work_cursor_ttl_secs", 1, 86_400),
    coordination_integer("work_subscription_interval_ms", 100, 60_000),
    coordination_integer("work_stream_timeout_ms", 30_000, 3_600_000),
    coordination_integer("work_reconnect_max_ms", 100, 60_000),
    coordination_integer("inspect_max_paths", 1, 10_000),
    coordination_integer("capsule_token_budget", 1600, 128_000),
    coordination_integer("capsule_max_rows", 1, 1_000),
    coordination_integer("min_interval_secs", 0, 86_400),
    coordination_integer("debounce_secs", 0, 3_600),
    coordination_integer("recent_window_secs", 60, 2_592_000),
    coordination_integer("work_root_presence_ttl_ms", 100, 86_400_000),
    coordination_integer("lock_timeout_secs", 1, 3_600),
    coordination_integer("lock_poll_interval_ms", 1, 60_000),
    coordination_integer("approval_timeout_secs", 1, 604_800),
    coordination_integer("question_default_expiry_secs", 1, 31_536_000),
    coordination_integer("question_max_expiry_secs", 1, 31_536_000),
    coordination_bool("deadlock_detection_enabled"),
    coordination_integer("deadlock_scan_interval_ms", 100, 3_600_000),
    coordination_integer("deadlock_max_nodes", 1, 1_000_000),
    coordination_integer("deadlock_max_edges", 1, 4_000_000),
    coordination_integer("deadlock_detection_attempts", 1, 1_000),
    coordination_bool("deadlock_auto_cancel"),
    coordination_integer("attention_batch_window_ms", 0, 600_000),
    coordination_integer("attention_max_outstanding_questions", 1, 100_000),
    coordination_integer("attention_default_timeout_secs", 1, 31_536_000),
    coordination_integer("delivery_default_ttl_secs", 1, 2_592_000),
    coordination_integer("delivery_max_ttl_secs", 1, 2_592_000),
    coordination_integer("delivery_status_retention", 1, 4_000_000),
    coordination_integer("agent_followup_max_bytes", 1, 64 * 1024 * 1024),
    coordination_integer("agent_message_max_chars", 1, 4_000_000),
    coordination_integer("peer_grant_default_ttl_secs", 1, 2_592_000),
    coordination_integer("peer_grant_max_ttl_secs", 1, 2_592_000),
    coordination_integer("peer_grant_max_count", 1, 100_000),
    coordination_integer("broadcast_rate_limit", 1, 100_000),
    coordination_integer("broadcast_rate_window_secs", 1, 86_400),
    coordination_integer("mailbox_default_rows", 1, 10_000),
    coordination_integer("mailbox_max_rows", 1, 10_000),
    coordination_integer("board_max_reviewers", 1, 100_000),
    coordination_integer("board_claim_key_max_len", 1, 100_000),
    coordination_bool("board_allow_self_review"),
    coordination_integer("max_pipeline_depth", 1, 10_000),
    coordination_bool("overlap_ordering_enabled"),
    coordination_integer("agent_wait_default_ms", 1, 3_600_000),
    coordination_integer("subagent_max_steps", 1, 100_000),
    coordination_integer("subagent_default_steps", 1, 100_000),
    coordination_integer("launch_context_tokens", 1, 1_000_000),
    coordination_integer("launch_context_messages", 1, 100_000),
    coordination_integer("launch_context_entries", 1, 100_000),
    coordination_integer("launch_context_bytes", 1, 1_073_741_824),
    coordination_integer("launch_source_bytes", 1, 1_073_741_824),
    coordination_integer("agent_profile_max_count", 1, 100_000),
    coordination_integer("agent_profile_max_bytes", 1_024, 16_777_216),
    coordination_integer("handoff_report_max_entries", 1, 10_000),
    coordination_integer("handoff_report_max_chars", 1, 100_000),
    coordination_integer("handoff_metric_max_records", 1, 1_000_000),
    coordination_integer("handoff_finding_min_samples", 1, 100_000),
    coordination_integer("handoff_finding_retention_ms", 1, 31_536_000_000),
    coordination_integer("deliverable_max_corrections", 0, 16),
    coordination_integer("deliverable_result_budget_tokens", 0, 1_000_000),
    coordination_bool("strict_path_scope_default"),
    coordination_integer("max_path_scope_entries", 1, 100_000),
    coordination_integer("agent_closed_retained_max", 1, 100_000),
    coordination_integer("agent_terminal_retained_max", 50, 10_000),
    coordination_integer("presence_heartbeat_interval_ms", 100, 3_600_000),
    coordination_integer("presence_stale_after_ms", 100, 86_400_000),
    coordination_integer("lease_ttl_ms", 1, 86_400_000),
    coordination_integer("lease_renew_interval_ms", 1, 86_400_000),
    coordination_integer("lease_takeover_grace_ms", 0, 86_400_000),
    coordination_integer("merge_lease_wait_ms", 1, 86_400_000),
    coordination_integer("merge_lease_poll_interval_ms", 1, 3_600_000),
    coordination_integer("store_busy_timeout_ms", 1, 600_000),
    coordination_bool("store_allow_non_local_filesystem"),
    coordination_integer("store_max_engine_instances", 1, 100_000),
    coordination_integer("store_max_run_intents", 1, 4_000_000),
    coordination_integer("store_max_queued_work", 1, 4_000_000),
    coordination_integer("store_max_leases", 1, 4_000_000),
    coordination_integer("store_max_outbox_messages", 1, 4_000_000),
    coordination_integer("store_max_activity_observations", 1, 16_000_000),
    coordination_integer("store_max_decomposition_outcomes", 1, 4_000_000),
    coordination_integer("store_max_disagreements", 1, 4_000_000),
    coordination_integer("disagreement_max_open", 1, 100_000),
    coordination_integer("disagreement_retention_ms", 1, 31_536_000_000),
    coordination_bool("disagreement_blocks_completion"),
    coordination_integer("store_max_claims", 1, 4_000_000),
    coordination_integer("claim_max_per_subject", 1, 100_000),
    coordination_integer("claim_retention_ms", 1, 31_536_000_000),
    coordination_integer("claim_corroboration_step_per_mille", 1, 1_000),
    coordination_integer("claim_contradiction_min_confidence_per_mille", 0, 1_000),
    coordination_integer("store_max_causal_events", 1, 4_000_000),
    coordination_integer("decomposition_min_samples", 1, 100_000),
    coordination_integer("team_max_count", 1, 100_000),
    coordination_integer("team_role_max_count", 1, 100_000),
    coordination_integer("team_mission_log_max_entries", 1, 1_000_000),
    coordination_integer("team_heartbeat_ttl_ms", 1, 86_400_000),
    coordination_integer("outbox_retention_secs", 1, 31_536_000),
    coordination_integer("outbox_prune_interval_secs", 1, 86_400),
    coordination_integer("run_intent_retention_secs", 1, 31_536_000),
    coordination_integer("python_max_run_ms", 1_000, 86_400_000),
    coordination_integer("python_max_compute_ms", 100, 7_200_000),
    coordination_integer("python_max_memory_bytes", 16_777_216, 17_179_869_184),
    coordination_integer("python_max_nested_calls", 1, 100_000),
    coordination_integer("python_max_parallel_calls", 1, 64),
    coordination_integer("python_max_live_sessions", 1, 128),
    coordination_integer("python_disk_quota_bytes", 104_857_600, 1_099_511_627_776),
    coordination_integer("python_max_state_bytes", 1_048_576, 17_179_869_184),
    coordination_integer("python_max_result_chars", 1_000, 1_000_000),
    coordination_integer("python_max_catalog_chars", 10_000, 2_000_000),
    coordination_integer("python_max_nested_result_bytes", 65_536, 268_435_456),
    coordination_integer("python_max_llm_calls", 0, 100_000),
    coordination_integer("python_max_llm_tokens", 1_000, 1_000_000_000),
    coordination_bool("python_engine_read_enabled"),
    coordination_bool("python_engine_change_enabled"),
    coordination_bool("python_engine_risky_enabled"),
    coordination_bool("python_engine_change_with_auto_commands"),
    coordination_bool("recovery_auto_retry_enabled"),
    coordination_integer("recovery_max_retries", 0, 100),
    coordination_integer("recovery_delay_ms", 0, 3_600_000),
    coordination_integer("recovery_total_timeout_ms", 1_000, 86_400_000),
    coordination_integer("no_progress_repeat_threshold", 2, 100_000),
    coordination_integer("no_progress_unchanged_turns", 2, 100_000),
    coordination_integer("no_progress_window_turns", 2, 100_000),
    coordination_bool("metrics_enabled"),
    coordination_integer("metrics_max_series", 1, 1_000_000),
    coordination_integer("metrics_max_explanations", 1, 1_000_000),
    coordination_integer("metrics_max_label_chars", 8, 4_096),
];

pub fn coordination_field_bounds() -> &'static [CoordinationFieldBound] {
    COORDINATION_FIELD_BOUNDS
}

/// Dotted names the GUI addresses coordination leaves by, e.g.
/// `coordination.max_subchat_depth`.
pub const COORDINATION_SETTINGS_KEY: &str = "coordination";

const RETIRED_COORDINATION_SETTINGS: &[&str] = &[
    "code_mode_enabled",
    "code_mode_timeout_ms",
    "code_mode_max_host_calls",
    "code_mode_max_intermediate_bytes",
    "work_stream_max_bytes",
    "max_active_engine",
    "max_active_project",
    "max_active_root",
    "max_pending",
    "max_outstanding",
    "agent_wait_max_ms",
    "agent_wait_max_agents",
    "max_pending_approvals",
    "max_wave_width",
    "team_member_max_count",
    "max_pending_questions",
    "delivery_max_pending",
    "agent_followup_max_count",
    "provider_pressure_enabled",
    "provider_max_concurrency",
    "provider_min_concurrency",
    "provider_initial_concurrency",
    "provider_interactive_reserved_slots",
    "provider_aimd_increase_after_successes",
    "provider_aimd_decrease_cooldown_ms",
    "provider_retry_max_attempts",
    "provider_retry_base_backoff_ms",
    "provider_retry_max_backoff_ms",
    "provider_retry_jitter_per_mille",
    "provider_breaker_failure_threshold",
    "provider_breaker_cooldown_ms",
    "provider_max_retry_after_ms",
    "provider_pressure_max_buckets",
];

pub const RETIRED_TRAJECTORY_SETTINGS: &[&str] = &[
    "max_parallel_tools",
    "auto_enrichment_trajectory_top_n",
    "vecdb_path_coalescing_enabled",
    "vecdb_trajectory_split_bytes",
];

pub fn coordination_field_path(name: &str) -> String {
    format!("{COORDINATION_SETTINGS_KEY}.{name}")
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct TrajectoryRuntimeSettings {
    pub internal_traces_keep_per_folder: usize,
    pub internal_trace_prune_interval_secs: u64,
    pub buddy_conversations_keep: usize,
    pub buddy_conversations_prune_interval_secs: u64,
    pub buddy_conversations_prune_min_age_secs: u64,
    pub session_idle_timeout_secs: u64,
    pub session_cleanup_interval_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub stream_total_timeout_secs: u64,
    pub max_queue_size: usize,
    pub event_channel_capacity: usize,
    pub recent_request_ids_capacity: usize,
    pub max_images_per_message: usize,
    pub max_file_size: usize,
    pub max_user_text_chars: usize,
    pub auto_enrichment_total_token_cap: usize,
    pub auto_enrichment_card_token_cap: usize,
    pub auto_enrichment_knowledge_top_n: usize,
    pub trajectory_index_coordinator_enabled: bool,
    pub trajectory_watcher_self_write_enabled: bool,
    pub tool_catalog_snapshots_enabled: bool,
    pub pp_max_tool_budget_tokens: usize,
    pub pp_max_per_file_budget_tokens: usize,
    pub pp_max_line_length_chars: usize,
    pub tool_max_line_chars: usize,
    pub pp_tokens_for_text_percent: usize,
    pub git_intel_max_commits: usize,
    pub git_intel_deep_walk_limit: usize,
    pub git_intel_max_files_per_commit_cochange: usize,
    pub git_intel_max_files_per_commit_entropy: usize,
    pub codegraph_dead_code_max_results: usize,
    pub codegraph_exec_flow_max_nodes: usize,
    pub cat_max_input_paths: usize,
    pub cat_max_lines: usize,
    pub cat_max_file_bytes: usize,
    pub cat_max_expanded_files: usize,
    pub get_logs_max_tail_bytes: usize,
    pub planner_qna_question_limit: usize,
    pub planner_qna_answer_limit: usize,
    pub hist_search_preview_chars: usize,
    pub agent_diff_max_output_bytes: usize,
    pub process_subscribe_preview_bytes: usize,
    /// Deltas kept verbatim in a hidden plan/goal projection before older ones
    /// fold into an approved-base checkpoint. Never touches what is on disk.
    pub plan_checkpoint_delta_threshold: usize,
    /// Upper bound on the projected hidden plan/goal text. The approved base is
    /// always kept in full; only the delta region is bounded.
    pub plan_projection_max_chars: usize,
    pub verification_evidence_timeout_secs: u64,
    pub verification_evidence_output_cap_bytes: usize,
    /// How deep a sub-goal lane may sit below the top-level goal.
    pub goal_sub_goal_max_depth: usize,
    /// How many child lanes one sub-goal may own.
    pub goal_sub_goal_max_fan_out: usize,
    /// How many sub-goal lanes a goal may have opened automatically for
    /// spawned children. Past the cap the lane is refused explicitly and the
    /// child runs untracked, rather than the ledger growing without limit.
    pub goal_auto_sub_goal_lane_cap: usize,
    /// Bounds on the replayable evidence cache. Eviction is deterministic, so
    /// these decide exactly which entries survive.
    pub verification_evidence_cache_max_entries: usize,
    pub verification_evidence_cache_max_bytes: usize,
    pub verification_evidence_cache_ttl_secs: u64,
    pub coordination: CoordinationSettings,
}

impl Default for TrajectoryRuntimeSettings {
    fn default() -> Self {
        Self {
            internal_traces_keep_per_folder: INTERNAL_TRACES_KEEP_PER_FOLDER_DEFAULT,
            internal_trace_prune_interval_secs: INTERNAL_TRACE_PRUNE_INTERVAL_SECS_DEFAULT,
            buddy_conversations_keep: BUDDY_CONVERSATIONS_KEEP_DEFAULT,
            buddy_conversations_prune_interval_secs:
                BUDDY_CONVERSATIONS_PRUNE_INTERVAL_SECS_DEFAULT,
            buddy_conversations_prune_min_age_secs: BUDDY_CONVERSATIONS_PRUNE_MIN_AGE_SECS_DEFAULT,
            session_idle_timeout_secs: SESSION_IDLE_TIMEOUT_SECS_DEFAULT,
            session_cleanup_interval_secs: SESSION_CLEANUP_INTERVAL_SECS_DEFAULT,
            stream_idle_timeout_secs: STREAM_IDLE_TIMEOUT_SECS_DEFAULT,
            stream_total_timeout_secs: STREAM_TOTAL_TIMEOUT_SECS_DEFAULT,
            max_queue_size: MAX_QUEUE_SIZE_DEFAULT,
            event_channel_capacity: EVENT_CHANNEL_CAPACITY_DEFAULT,
            recent_request_ids_capacity: RECENT_REQUEST_IDS_CAPACITY_DEFAULT,
            max_images_per_message: MAX_IMAGES_PER_MESSAGE_DEFAULT,
            max_file_size: MAX_FILE_SIZE_DEFAULT,
            max_user_text_chars: 64_000,
            auto_enrichment_total_token_cap: AUTO_ENRICHMENT_TOTAL_TOKEN_CAP_DEFAULT,
            auto_enrichment_card_token_cap: AUTO_ENRICHMENT_CARD_TOKEN_CAP_DEFAULT,
            auto_enrichment_knowledge_top_n: KNOWLEDGE_TOP_N_DEFAULT,
            trajectory_index_coordinator_enabled: true,
            trajectory_watcher_self_write_enabled: true,
            tool_catalog_snapshots_enabled: true,
            pp_max_tool_budget_tokens: PP_MAX_TOOL_BUDGET_TOKENS_DEFAULT,
            pp_max_per_file_budget_tokens: PP_MAX_PER_FILE_BUDGET_TOKENS_DEFAULT,
            pp_max_line_length_chars: PP_MAX_LINE_LENGTH_CHARS_DEFAULT,
            tool_max_line_chars: TOOL_MAX_LINE_CHARS_DEFAULT,
            pp_tokens_for_text_percent: PP_TOKENS_FOR_TEXT_PERCENT_DEFAULT,
            git_intel_max_commits: GIT_INTEL_MAX_COMMITS_DEFAULT,
            git_intel_deep_walk_limit: GIT_INTEL_DEEP_WALK_LIMIT_DEFAULT,
            git_intel_max_files_per_commit_cochange:
                GIT_INTEL_MAX_FILES_PER_COMMIT_COCHANGE_DEFAULT,
            git_intel_max_files_per_commit_entropy: GIT_INTEL_MAX_FILES_PER_COMMIT_ENTROPY_DEFAULT,
            codegraph_dead_code_max_results: CODEGRAPH_DEAD_CODE_MAX_RESULTS_DEFAULT,
            codegraph_exec_flow_max_nodes: CODEGRAPH_EXEC_FLOW_MAX_NODES_DEFAULT,
            cat_max_input_paths: CAT_MAX_INPUT_PATHS_DEFAULT,
            cat_max_lines: CAT_MAX_LINES_DEFAULT,
            cat_max_file_bytes: CAT_MAX_FILE_BYTES_DEFAULT,
            cat_max_expanded_files: CAT_MAX_EXPANDED_FILES_DEFAULT,
            get_logs_max_tail_bytes: GET_LOGS_MAX_TAIL_BYTES_DEFAULT,
            planner_qna_question_limit: PLANNER_QNA_QUESTION_LIMIT_DEFAULT,
            planner_qna_answer_limit: PLANNER_QNA_ANSWER_LIMIT_DEFAULT,
            hist_search_preview_chars: HIST_SEARCH_PREVIEW_CHARS_DEFAULT,
            agent_diff_max_output_bytes: AGENT_DIFF_MAX_OUTPUT_BYTES_DEFAULT,
            process_subscribe_preview_bytes: PROCESS_SUBSCRIBE_PREVIEW_BYTES_DEFAULT,
            plan_checkpoint_delta_threshold: PLAN_CHECKPOINT_DELTA_THRESHOLD_DEFAULT,
            plan_projection_max_chars: PLAN_PROJECTION_MAX_CHARS_DEFAULT,
            verification_evidence_timeout_secs: VERIFICATION_EVIDENCE_TIMEOUT_SECS_DEFAULT,
            verification_evidence_output_cap_bytes: VERIFICATION_EVIDENCE_OUTPUT_CAP_BYTES_DEFAULT,
            goal_sub_goal_max_depth: GOAL_SUB_GOAL_MAX_DEPTH_DEFAULT,
            goal_sub_goal_max_fan_out: GOAL_SUB_GOAL_MAX_FAN_OUT_DEFAULT,
            goal_auto_sub_goal_lane_cap: GOAL_AUTO_SUB_GOAL_LANE_CAP_DEFAULT,
            verification_evidence_cache_max_entries:
                VERIFICATION_EVIDENCE_CACHE_MAX_ENTRIES_DEFAULT,
            verification_evidence_cache_max_bytes: VERIFICATION_EVIDENCE_CACHE_MAX_BYTES_DEFAULT,
            verification_evidence_cache_ttl_secs: VERIFICATION_EVIDENCE_CACHE_TTL_SECS_DEFAULT,
            coordination: CoordinationSettings::default(),
        }
    }
}

static ACTIVE_SETTINGS: LazyLock<RwLock<TrajectoryRuntimeSettings>> =
    LazyLock::new(|| RwLock::new(TrajectoryRuntimeSettings::default()));

static STREAM_TIMEOUTS: LazyLock<tokio::sync::watch::Sender<(Duration, Duration)>> =
    LazyLock::new(|| {
        tokio::sync::watch::channel((
            refact_chat_api::stream_total_timeout(),
            refact_chat_api::stream_idle_timeout(),
        ))
        .0
    });

pub(crate) fn subscribe_stream_timeouts() -> tokio::sync::watch::Receiver<(Duration, Duration)> {
    STREAM_TIMEOUTS.subscribe()
}

fn publish_stream_timeouts(settings: &TrajectoryRuntimeSettings) {
    STREAM_TIMEOUTS.send_if_modified(|current| {
        let new = (
            Duration::from_secs(settings.stream_total_timeout_secs),
            Duration::from_secs(settings.stream_idle_timeout_secs),
        );
        if *current == new {
            return false;
        }
        *current = new;
        true
    });
}

pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join("trajectory-settings.yaml")
}

pub fn parse_persisted(bytes: &[u8]) -> Result<TrajectoryRuntimeSettings, String> {
    let mut value: serde_yaml::Value =
        serde_yaml::from_slice(bytes).map_err(|_| "invalid trajectory settings")?;
    let defaults = serde_yaml::to_value(TrajectoryRuntimeSettings::default())
        .map_err(|_| "invalid trajectory settings")?;
    let known = defaults.as_mapping().ok_or("invalid trajectory settings")?;
    let map = value
        .as_mapping_mut()
        .ok_or("invalid trajectory settings")?;
    if map.contains_key(serde_yaml::Value::String("schema_version".into())) {
        return Err("versioned trajectory settings are unsupported".into());
    }
    map.retain(|key, _| known.contains_key(key));
    if let Some(coordination) = map
        .get_mut(serde_yaml::Value::String(COORDINATION_SETTINGS_KEY.into()))
        .and_then(serde_yaml::Value::as_mapping_mut)
    {
        // Older files may contain the former Python opt-out, but it has no effect.
        if let Some(value) =
            coordination.remove(serde_yaml::Value::String("python_tool_enabled".into()))
        {
            if !value.is_bool() {
                return Err("coordination.python_tool_enabled must be true or false".into());
            }
        }
        coordination.retain(|key, _| {
            !key.as_str()
                .is_some_and(|key| RETIRED_COORDINATION_SETTINGS.contains(&key))
        });
    }
    let settings = serde_yaml::from_value(value).map_err(|_| "invalid trajectory settings")?;
    validate(&settings)?;
    Ok(settings)
}

pub async fn load_from_path(path: &Path) -> Result<TrajectoryRuntimeSettings, String> {
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => parse_persisted(contents.as_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(TrajectoryRuntimeSettings::default())
        }
        Err(error) => Err(format!(
            "cannot read trajectory settings {}: {error}",
            path.display()
        )),
    }
}

pub fn current() -> TrajectoryRuntimeSettings {
    ACTIVE_SETTINGS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Push the live crate-backed limits into every consuming crate.
///
/// Called from both `install_startup` and `install_live`: none of these limits
/// size a boot-time allocation, so all of them apply immediately.
fn install_crate_limits(settings: &TrajectoryRuntimeSettings) {
    refact_postprocessing::config::install_postprocessing_limits(
        refact_postprocessing::config::PostprocessingLimits {
            max_tool_budget_tokens: settings.pp_max_tool_budget_tokens,
            max_per_file_budget_tokens: settings.pp_max_per_file_budget_tokens,
            max_line_length_chars: settings.pp_max_line_length_chars,
            tool_max_line_chars: settings.tool_max_line_chars,
            tokens_for_text_percent: settings.pp_tokens_for_text_percent,
        },
    );
    refact_git_intel::config::install_git_intel_limits(refact_git_intel::config::GitIntelLimits {
        max_commits: settings.git_intel_max_commits,
        deep_walk_limit: settings.git_intel_deep_walk_limit,
        max_files_per_commit_for_cochange: settings.git_intel_max_files_per_commit_cochange,
        max_files_per_commit_for_entropy: settings.git_intel_max_files_per_commit_entropy,
    });
    refact_codegraph::config::install_codegraph_limits(refact_codegraph::config::CodegraphLimits {
        dead_code_max_results: settings.codegraph_dead_code_max_results,
        exec_flow_max_nodes: settings.codegraph_exec_flow_max_nodes,
    });
    if let Err(error) =
        refact_work_core::install_coordination_settings(settings.coordination.clone())
    {
        tracing::warn!("keeping previous coordination settings: {error}");
    }
}

pub fn install_startup(settings: TrajectoryRuntimeSettings) {
    install_crate_limits(&settings);
    refact_chat_history::config::install_runtime_config(refact_chat_history::config::ChatConfig {
        limits: refact_chat_history::config::ChatLimits {
            max_queue_size: settings.max_queue_size,
            event_channel_capacity: settings.event_channel_capacity,
            recent_request_ids_capacity: settings.recent_request_ids_capacity,
            max_images_per_message: settings.max_images_per_message,
            max_file_size: settings.max_file_size,
        },
        ..Default::default()
    });
    refact_chat_api::install_runtime_timeouts(refact_chat_api::RuntimeChatTimeouts {
        max_queue_size: settings.max_queue_size,
        session_idle: Duration::from_secs(settings.session_idle_timeout_secs),
        session_cleanup_interval: Duration::from_secs(settings.session_cleanup_interval_secs),
        stream_idle: Duration::from_secs(settings.stream_idle_timeout_secs),
        stream_total: Duration::from_secs(settings.stream_total_timeout_secs),
    });
    publish_stream_timeouts(&settings);
    *ACTIVE_SETTINGS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings;
}

pub fn install_live(settings: &TrajectoryRuntimeSettings) {
    let active_before = current();
    install_crate_limits(settings);
    refact_chat_history::config::apply_live_limits(refact_chat_history::config::ChatLimits {
        max_queue_size: settings.max_queue_size,
        event_channel_capacity: active_before.event_channel_capacity,
        recent_request_ids_capacity: settings.recent_request_ids_capacity,
        max_images_per_message: settings.max_images_per_message,
        max_file_size: settings.max_file_size,
    });
    refact_chat_api::install_runtime_timeouts(refact_chat_api::RuntimeChatTimeouts {
        max_queue_size: settings.max_queue_size,
        session_idle: Duration::from_secs(settings.session_idle_timeout_secs),
        session_cleanup_interval: Duration::from_secs(settings.session_cleanup_interval_secs),
        stream_idle: Duration::from_secs(settings.stream_idle_timeout_secs),
        stream_total: Duration::from_secs(settings.stream_total_timeout_secs),
    });
    publish_stream_timeouts(settings);
    let mut active = ACTIVE_SETTINGS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let restart_required = (
        active.event_channel_capacity,
        active.trajectory_index_coordinator_enabled,
        active.tool_catalog_snapshots_enabled,
    );
    *active = settings.clone();
    active.event_channel_capacity = restart_required.0;
    active.trajectory_index_coordinator_enabled = restart_required.1;
    active.tool_catalog_snapshots_enabled = restart_required.2;
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_test() {
    install_startup(TrajectoryRuntimeSettings::default());
}

pub fn validate(settings: &TrajectoryRuntimeSettings) -> Result<(), String> {
    validate_usize(
        "internal_traces_keep_per_folder",
        settings.internal_traces_keep_per_folder,
        10,
        10_000,
    )?;
    validate_u64(
        "internal_trace_prune_interval_secs",
        settings.internal_trace_prune_interval_secs,
        60,
        86_400,
    )?;
    validate_usize(
        "buddy_conversations_keep",
        settings.buddy_conversations_keep,
        10,
        100_000,
    )?;
    validate_u64(
        "buddy_conversations_prune_interval_secs",
        settings.buddy_conversations_prune_interval_secs,
        60,
        86_400,
    )?;
    validate_u64(
        "buddy_conversations_prune_min_age_secs",
        settings.buddy_conversations_prune_min_age_secs,
        60,
        365 * 86_400,
    )?;
    validate_u64(
        "session_idle_timeout_secs",
        settings.session_idle_timeout_secs,
        60,
        86_400,
    )?;
    validate_u64(
        "session_cleanup_interval_secs",
        settings.session_cleanup_interval_secs,
        10,
        86_400,
    )?;
    validate_u64(
        "stream_idle_timeout_secs",
        settings.stream_idle_timeout_secs,
        10,
        86_400,
    )?;
    validate_u64(
        "stream_total_timeout_secs",
        settings.stream_total_timeout_secs,
        60,
        172_800,
    )?;
    validate_usize("max_queue_size", settings.max_queue_size, 1, 10_000)?;
    validate_usize(
        "event_channel_capacity",
        settings.event_channel_capacity,
        16,
        1_000_000,
    )?;
    validate_usize(
        "recent_request_ids_capacity",
        settings.recent_request_ids_capacity,
        1,
        100_000,
    )?;
    validate_usize(
        "max_images_per_message",
        settings.max_images_per_message,
        1,
        1_000,
    )?;
    validate_usize("max_file_size", settings.max_file_size, 1_024, 50_000_000)?;
    validate_usize(
        "max_user_text_chars",
        settings.max_user_text_chars,
        1_024,
        1_000_000,
    )?;
    validate_usize(
        "auto_enrichment_total_token_cap",
        settings.auto_enrichment_total_token_cap,
        64,
        32_000,
    )?;
    validate_usize(
        "auto_enrichment_card_token_cap",
        settings.auto_enrichment_card_token_cap,
        32,
        16_000,
    )?;
    if settings.auto_enrichment_card_token_cap > settings.auto_enrichment_total_token_cap {
        return Err(
            "auto_enrichment_card_token_cap must not exceed auto_enrichment_total_token_cap"
                .to_string(),
        );
    }
    validate_usize(
        "auto_enrichment_knowledge_top_n",
        settings.auto_enrichment_knowledge_top_n,
        1,
        20,
    )?;
    validate_usize(
        "pp_max_tool_budget_tokens",
        settings.pp_max_tool_budget_tokens,
        4_096,
        2_000_000,
    )?;
    validate_usize(
        "pp_max_per_file_budget_tokens",
        settings.pp_max_per_file_budget_tokens,
        1_024,
        2_000_000,
    )?;
    validate_usize(
        "pp_max_line_length_chars",
        settings.pp_max_line_length_chars,
        80,
        1_000_000,
    )?;
    validate_usize(
        "tool_max_line_chars",
        settings.tool_max_line_chars,
        100,
        1_000_000,
    )?;
    validate_usize(
        "pp_tokens_for_text_percent",
        settings.pp_tokens_for_text_percent,
        1,
        100,
    )?;
    validate_usize(
        "git_intel_max_commits",
        settings.git_intel_max_commits,
        100,
        1_000_000,
    )?;
    validate_usize(
        "git_intel_deep_walk_limit",
        settings.git_intel_deep_walk_limit,
        100,
        5_000_000,
    )?;
    validate_usize(
        "git_intel_max_files_per_commit_cochange",
        settings.git_intel_max_files_per_commit_cochange,
        10,
        100_000,
    )?;
    validate_usize(
        "git_intel_max_files_per_commit_entropy",
        settings.git_intel_max_files_per_commit_entropy,
        5,
        100_000,
    )?;
    validate_usize(
        "codegraph_dead_code_max_results",
        settings.codegraph_dead_code_max_results,
        50,
        1_000_000,
    )?;
    validate_usize(
        "codegraph_exec_flow_max_nodes",
        settings.codegraph_exec_flow_max_nodes,
        50,
        1_000_000,
    )?;
    validate_usize(
        "cat_max_input_paths",
        settings.cat_max_input_paths,
        1,
        100_000,
    )?;
    validate_usize("cat_max_lines", settings.cat_max_lines, 100, 1_000_000)?;
    validate_usize(
        "cat_max_file_bytes",
        settings.cat_max_file_bytes,
        4_096,
        268_435_456,
    )?;
    validate_usize(
        "cat_max_expanded_files",
        settings.cat_max_expanded_files,
        1,
        100_000,
    )?;
    validate_usize(
        "get_logs_max_tail_bytes",
        settings.get_logs_max_tail_bytes,
        4_096,
        268_435_456,
    )?;
    validate_usize(
        "planner_qna_question_limit",
        settings.planner_qna_question_limit,
        200,
        1_000_000,
    )?;
    validate_usize(
        "planner_qna_answer_limit",
        settings.planner_qna_answer_limit,
        200,
        1_000_000,
    )?;
    validate_usize(
        "hist_search_preview_chars",
        settings.hist_search_preview_chars,
        100,
        100_000,
    )?;
    validate_usize(
        "agent_diff_max_output_bytes",
        settings.agent_diff_max_output_bytes,
        4_096,
        268_435_456,
    )?;
    validate_usize(
        "process_subscribe_preview_bytes",
        settings.process_subscribe_preview_bytes,
        50,
        100_000,
    )?;
    validate_usize(
        "plan_checkpoint_delta_threshold",
        settings.plan_checkpoint_delta_threshold,
        1,
        10_000,
    )?;
    validate_usize(
        "plan_projection_max_chars",
        settings.plan_projection_max_chars,
        1_024,
        1_048_576,
    )?;
    validate_u64(
        "verification_evidence_timeout_secs",
        settings.verification_evidence_timeout_secs,
        10,
        86_400,
    )?;
    validate_usize(
        "verification_evidence_output_cap_bytes",
        settings.verification_evidence_output_cap_bytes,
        256,
        8_388_608,
    )?;
    validate_usize(
        "goal_sub_goal_max_depth",
        settings.goal_sub_goal_max_depth,
        1,
        32,
    )?;
    validate_usize(
        "goal_auto_sub_goal_lane_cap",
        settings.goal_auto_sub_goal_lane_cap,
        1,
        4_096,
    )?;
    validate_usize(
        "goal_sub_goal_max_fan_out",
        settings.goal_sub_goal_max_fan_out,
        1,
        256,
    )?;
    validate_usize(
        "verification_evidence_cache_max_entries",
        settings.verification_evidence_cache_max_entries,
        1,
        100_000,
    )?;
    validate_usize(
        "verification_evidence_cache_max_bytes",
        settings.verification_evidence_cache_max_bytes,
        1_024,
        268_435_456,
    )?;
    validate_u64(
        "verification_evidence_cache_ttl_secs",
        settings.verification_evidence_cache_ttl_secs,
        60,
        604_800,
    )?;
    validate_coordination(&settings.coordination)
}

/// Live cap on lanes opened automatically for spawned children.
pub fn auto_sub_goal_lane_cap() -> usize {
    current().goal_auto_sub_goal_lane_cap
}

/// Live depth and fan-out caps for the sub-goal DAG.
pub fn sub_goal_limits() -> refact_chat_api::SubGoalLimits {
    let settings = current();
    refact_chat_api::SubGoalLimits {
        max_depth: settings.goal_sub_goal_max_depth,
        max_fan_out: settings.goal_sub_goal_max_fan_out,
    }
}

/// Live bounds for the deterministic hidden plan/goal projection.
pub fn plan_projection_limits() -> refact_chat_api::role_projection::ProjectionLimits {
    let settings = current();
    refact_chat_api::role_projection::ProjectionLimits {
        checkpoint_after_deltas: settings.plan_checkpoint_delta_threshold,
        max_chars: settings.plan_projection_max_chars,
    }
}

/// Range-check every coordination leaf against the published bounds table, then
/// hand the value to the crate for the invariants only it can express.
pub fn validate_coordination(coordination: &CoordinationSettings) -> Result<(), String> {
    let rendered = serde_json::to_value(coordination)
        .map_err(|error| format!("cannot inspect coordination settings: {error}"))?;
    let object = rendered
        .as_object()
        .ok_or_else(|| "coordination settings must serialize as an object".to_string())?;
    for bound in coordination_field_bounds() {
        let value = object.get(bound.name).ok_or_else(|| {
            format!(
                "{} is bounded but absent from the coordination settings",
                coordination_field_path(bound.name)
            )
        })?;
        if bound.value_type == "integer_map" {
            validate_coordination_integer_map(bound, value)?;
            continue;
        }
        if bound.value_type == "string_enum" {
            validate_coordination_string_enum(bound, value)?;
            continue;
        }
        let (minimum, maximum) = match (bound.minimum, bound.maximum) {
            (Some(minimum), Some(maximum)) => (minimum, maximum),
            _ => {
                if !value.is_boolean() {
                    return Err(format!(
                        "{} must be true or false",
                        coordination_field_path(bound.name)
                    ));
                }
                continue;
            }
        };
        let number = value.as_u64().ok_or_else(|| {
            format!(
                "{} must be a whole number",
                coordination_field_path(bound.name)
            )
        })?;
        validate_u64(
            &coordination_field_path(bound.name),
            number,
            minimum,
            maximum,
        )?;
    }
    let bounded: std::collections::BTreeSet<&str> = coordination_field_bounds()
        .iter()
        .map(|bound| bound.name)
        .collect();
    if let Some(missing) = object.keys().find(|name| !bounded.contains(name.as_str())) {
        return Err(format!(
            "{} has no published range; add it to the coordination bounds table",
            coordination_field_path(missing)
        ));
    }
    coordination
        .validate()
        .map_err(|error| format!("coordination: {error}"))
}

/// A sparse per-project override: only the coordination leaves the project
/// actually pins are present, everything else stays inherited.
pub type CoordinationOverride = std::collections::BTreeMap<String, serde_json::Value>;

fn validate_coordination_string_enum(
    bound: &CoordinationFieldBound,
    value: &serde_json::Value,
) -> Result<(), String> {
    let allowed = bound.allowed.unwrap_or(&[]);
    let chosen = value.as_str().filter(|chosen| allowed.contains(chosen));
    if chosen.is_none() {
        return Err(format!(
            "{} must be one of {}",
            coordination_field_path(bound.name),
            allowed.join(", ")
        ));
    }
    Ok(())
}

fn validate_coordination_integer_map(
    bound: &CoordinationFieldBound,
    value: &serde_json::Value,
) -> Result<(), String> {
    let map = value.as_object().ok_or_else(|| {
        format!(
            "{} must map root IDs to whole numbers",
            coordination_field_path(bound.name)
        )
    })?;
    for number in map.values() {
        let number = number.as_u64().ok_or_else(|| {
            format!(
                "{} weights must be whole numbers",
                coordination_field_path(bound.name)
            )
        })?;
        validate_u64(
            &coordination_field_path(bound.name),
            number,
            bound.minimum.unwrap_or(1),
            bound.maximum.unwrap_or(u64::MAX),
        )?;
    }
    Ok(())
}

/// Where a resolved coordination value came from.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationValueSource {
    Global,
    Project,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CoordinationEffectiveField {
    pub name: String,
    pub value: serde_json::Value,
    pub global_value: serde_json::Value,
    pub source: CoordinationValueSource,
    pub inherited: bool,
}

pub fn project_coordination_path(project_root: &Path) -> PathBuf {
    project_root.join(".refact").join("coordination.yaml")
}

type RecoveryPolicyWithSource = (
    refact_core::recovery::RecoveryPolicy,
    refact_core::recovery::RecoveryPolicySource,
);

/// The state of a project file as one read saw it: identity, size and timestamps. A read holds
/// still when this is the same before and after it and at the file's path when it ends.
/// Stamps detect change during a read; they never order two observations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileRevision {
    changed_ns: i128,
    modified_ns: i128,
    len: u64,
    dev: u64,
    ino: u64,
}

impl FileRevision {
    #[cfg(not(windows))]
    fn of(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ns =
                |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
            Some(Self {
                changed_ns: ns(meta.ctime(), meta.ctime_nsec()),
                modified_ns: ns(meta.mtime(), meta.mtime_nsec()),
                len: meta.size(),
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            None // Size and mtime alone do not establish identity.
        }
    }

    #[cfg(windows)]
    fn of_handle(file: &std::fs::File) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO,
        };

        let handle = file.as_raw_handle();
        let mut identity = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(handle, &mut identity) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut times = FILE_BASIC_INFO::default();
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut times as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let combine = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        Ok(Self {
            changed_ns: i128::from(times.ChangeTime) * 100,
            modified_ns: i128::from(times.LastWriteTime) * 100,
            len: combine(identity.nFileSizeHigh, identity.nFileSizeLow),
            dev: u64::from(identity.dwVolumeSerialNumber),
            ino: combine(identity.nFileIndexHigh, identity.nFileIndexLow),
        })
    }

    #[cfg(windows)]
    async fn for_handle(file: &tokio::fs::File) -> std::io::Result<Option<Self>> {
        let file = file.try_clone().await?.into_std().await;
        tokio::task::spawn_blocking(move || Self::of_handle(&file).map(Some)).await?
    }

    #[cfg(not(windows))]
    async fn for_handle(file: &tokio::fs::File) -> std::io::Result<Option<Self>> {
        Ok(Self::of(&file.metadata().await?))
    }

    #[cfg(windows)]
    async fn at_path(path: &Path) -> std::io::Result<Option<Self>> {
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            use std::os::windows::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path)?;
            Self::of_handle(&file).map(Some)
        })
        .await?
    }

    #[cfg(not(windows))]
    async fn at_path(path: &Path) -> std::io::Result<Option<Self>> {
        Ok(Self::of(&tokio::fs::metadata(path).await?))
    }
}

/// A caller retries only its own I/O if the file changes or a conflicting read commits.
const PROJECT_READS: usize = 3;

#[derive(Clone, Debug, PartialEq)]
enum ProjectReadError {
    Unavailable(String),
    Ambiguous(String),
    Invalid(String),
}

impl ProjectReadError {
    fn detail(&self) -> &str {
        match self {
            Self::Ambiguous(detail) | Self::Unavailable(detail) | Self::Invalid(detail) => detail,
        }
    }

    fn fail_closed(&self) -> String {
        match self {
            Self::Ambiguous(_) => "project coordination settings changed during read".into(),
            Self::Unavailable(_) => "project coordination settings unavailable".into(),
            Self::Invalid(_) => "project coordination settings invalid".into(),
        }
    }
}

/// What one read found at a project file's path.
#[derive(Clone, Debug, PartialEq)]
enum Held {
    /// No file.
    Absent,
    /// These sparse overrides (an empty file holds none).
    Valid(CoordinationOverride),
    /// A file that cannot be used, and why.
    Invalid(ProjectReadError),
}

/// One project file as a read found it.
struct ProjectFileRead {
    held: Held,
    /// Whether the read held still: the same file, unchanged, from its open to its end. An
    /// in-place write of the same size within one filesystem tick can go unnoticed; the next
    /// stable read observes the current content.
    stable: bool,
}

/// Versioned by publications, never by when an async read was scheduled.
#[derive(Default)]
struct ProjectObservation {
    version: u64,
    held: Option<Held>,
    last_valid: Option<CoordinationOverride>,
}

type ProjectObservations = std::sync::Mutex<std::collections::HashMap<PathBuf, ProjectObservation>>;

static PROJECT_COORDINATION_OBSERVATIONS: LazyLock<ProjectObservations> =
    LazyLock::new(Default::default);

fn project_observations(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<PathBuf, ProjectObservation>> {
    PROJECT_COORDINATION_OBSERVATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ProjectCoordination {
    current: Result<CoordinationOverride, ProjectReadError>,
    last_valid: Option<CoordinationOverride>,
}

/// Optimistic publication: the lock spans only a comparison and in-memory updates. If another
/// reader published during our I/O we cannot order two different results; read again rather
/// than choose by start time, finish time, or mtime. Matching observations can share a result.
fn publish(path: &Path, version: u64, held: Held) -> Option<ProjectCoordination> {
    let mut observations = project_observations();
    let entry = observations.entry(path.to_owned()).or_default();
    if version != entry.version && entry.held.as_ref() != Some(&held) {
        // A conflicting valid file (or deletion) may have superseded the cached fallback. Do
        // not revive it if the retry finds a malformed/unreadable file instead of a valid one.
        if match &held {
            Held::Valid(value) => entry.last_valid.as_ref().is_some_and(|last| last != value),
            Held::Absent => entry.last_valid.is_some(),
            Held::Invalid(_) => false,
        } {
            entry.last_valid = None;
            entry.held = None;
            entry.version += 1;
        }
        return None;
    }
    entry.version += 1;
    entry.held = Some(held.clone());
    let current = match held {
        Held::Absent => {
            entry.last_valid = None;
            Ok(CoordinationOverride::new())
        }
        Held::Valid(value) => {
            entry.last_valid = Some(value.clone());
            Ok(value)
        }
        Held::Invalid(error) => Err(error),
    };
    Some(ProjectCoordination {
        current,
        last_valid: entry.last_valid.clone(),
    })
}

/// Reads a project file, commits a read that held still, and returns what is committed. A
/// read that saw the file change is made again; readers never wait for one another.
async fn read_project_coordination(
    path: &Path,
    global: &CoordinationSettings,
) -> ProjectCoordination {
    for attempt in 0..PROJECT_READS {
        let version = project_observations()
            .get(path)
            .map_or(0, |entry| entry.version);
        let read = match read_project_coordination_file(path, attempt == 0).await {
            Ok(read) => read,
            Err(error) => {
                return ProjectCoordination {
                    // An open or stat failed before we could verify the handle and its path.
                    current: Err(ProjectReadError::Ambiguous(error)),
                    last_valid: project_observations()
                        .get(path)
                        .and_then(|e| e.last_valid.clone()),
                };
            }
        };
        if !read.stable {
            continue;
        }
        let held = match read.held {
            Held::Valid(overrides) => match resolve_coordination(global, &overrides) {
                Ok(_) => Held::Valid(overrides),
                Err(error) => Held::Invalid(ProjectReadError::Invalid(error)),
            },
            held => held,
        };
        #[cfg(any(test, feature = "test-support"))]
        if attempt == 0 {
            if let Ok((entered, release)) = COORDINATION_BEFORE_PUBLISH_GATE.try_with(Clone::clone)
            {
                entered.notify_one();
                release.notified().await;
            }
        }
        if let Some(result) = publish(path, version, held) {
            if result.current.is_ok() {
                logged_fallbacks().remove(path);
            }
            return result;
        }
    }
    ProjectCoordination {
        current: Err(ProjectReadError::Ambiguous(format!(
            "{} changed during coordination settings reads",
            path.display()
        ))),
        // Recovery may report and use last-known settings. An ambiguous read is never Python
        // authority, even when this exact path once allowed it.
        last_valid: project_observations()
            .get(path)
            .and_then(|e| e.last_valid.clone()),
    }
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Parks a read before it opens the file.
    pub static COORDINATION_BEFORE_READ_GATE: (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    /// Parks a read after it opened the file, before it takes the file's revision.
    pub static COORDINATION_OPENED_GATE: (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    /// Parks a read in the middle of reading its file.
    pub(crate) static COORDINATION_IN_READ_GATE: (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    /// Parks a read after it read its file, before it publishes what it saw.
    pub(crate) static COORDINATION_BEFORE_PUBLISH_GATE: (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    /// Every read observes these stamps, as with copies that keep their stamps, coarse clocks or
    /// a clock stepped back.
    static COORDINATION_REVISION: FileRevision;
}

/// The error each file's fallback last logged: once per error, until the file is valid again.
static LOGGED_FALLBACKS: LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, String>>> =
    LazyLock::new(Default::default);

fn logged_fallbacks() -> std::sync::MutexGuard<'static, std::collections::HashMap<PathBuf, String>>
{
    LOGGED_FALLBACKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The notice for a fallback from an unusable project file; logged once per file and error.
fn report_fallback(path: &Path, error: &str, fallback: &str) -> String {
    let shown = path.display().to_string();
    let file = if error.contains(&shown) {
        String::new()
    } else {
        format!(" in {shown}")
    };
    let notice =
        format!("Coordination settings{file} were not applied: {error}. Using {fallback}.");
    let mut logged = logged_fallbacks();
    if logged.get(path).map(String::as_str) != Some(error) {
        logged.insert(path.to_path_buf(), error.to_string());
        tracing::warn!("{notice}");
    }
    notice
}

/// Resolve live global settings and the selected project's sparse overrides.
#[cfg(test)]
async fn effective_recovery_policy(
    project_root: Option<&Path>,
) -> Result<RecoveryPolicyWithSource, String> {
    let global = current().coordination;
    let overrides = match project_root {
        Some(root) => load_project_coordination_override(&project_coordination_path(root)).await?,
        None => CoordinationOverride::new(),
    };
    recovery_policy_with(&global, &overrides)
}

/// A turn start never fails on an unusable project file: it keeps what that file last held
/// while valid (or the global settings) and returns a notice saying why.
pub async fn turn_recovery_policy(
    project_root: Option<&Path>,
) -> Result<(RecoveryPolicyWithSource, Option<String>), String> {
    let global = current().coordination;
    let Some(root) = project_root else {
        return Ok((
            recovery_policy_with(&global, &CoordinationOverride::new())?,
            None,
        ));
    };
    let path = project_coordination_path(root);
    let coordination = read_project_coordination(&path, &global).await;
    let error = match coordination
        .current
        .map(|overrides| recovery_policy_with(&global, &overrides))
    {
        Ok(Ok(policy)) => return Ok((policy, None)),
        Ok(Err(error)) => ProjectReadError::Invalid(error),
        Err(error) => error,
    };
    let previous = coordination.last_valid.unwrap_or_default();
    let resolved = match recovery_policy_with(&global, &previous) {
        Ok(resolved) => resolved,
        Err(_) => recovery_policy_with(&global, &CoordinationOverride::new())?,
    };
    let fallback = match resolved.1 {
        refact_core::recovery::RecoveryPolicySource::Project => "the last valid project settings",
        _ => "the global recovery settings",
    };
    Ok((
        resolved,
        Some(report_fallback(&path, error.detail(), fallback)),
    ))
}

fn recovery_policy_with(
    global: &CoordinationSettings,
    overrides: &CoordinationOverride,
) -> Result<RecoveryPolicyWithSource, String> {
    use refact_core::recovery::{RecoveryMode, RecoveryPolicy, RecoveryPolicySource};
    let project_policy = [
        "recovery_auto_retry_enabled",
        "recovery_max_retries",
        "recovery_delay_ms",
        "recovery_total_timeout_ms",
    ]
    .iter()
    .any(|key| overrides.contains_key(*key));
    let settings = resolve_coordination(global, overrides)?;
    Ok((
        RecoveryPolicy {
            mode: if settings.recovery_auto_retry_enabled {
                RecoveryMode::Transient
            } else {
                RecoveryMode::Off
            },
            max_retries: settings.recovery_max_retries,
            delay_ms: settings.recovery_delay_ms,
            total_timeout_ms: settings.recovery_total_timeout_ms,
        },
        if project_policy {
            RecoveryPolicySource::Project
        } else {
            RecoveryPolicySource::Global
        },
    ))
}

/// Only the Python tool and its engine context use this fallback (X2): an unusable project file
/// keeps what this exact file last held while valid, with a notice. Without that it fails
/// closed, so the project's Python switches never fall back to global values.
pub async fn python_coordination_for_project(
    project_root: &Path,
) -> Result<(CoordinationSettings, Option<String>), String> {
    let global = current().coordination;
    let path = project_coordination_path(project_root);
    let coordination = read_project_coordination(&path, &global).await;
    let error = match coordination
        .current
        .map(|overrides| resolve_coordination(&global, &overrides))
    {
        Ok(Ok(settings)) => return Ok((settings, None)),
        Ok(Err(error)) => ProjectReadError::Invalid(error),
        Err(error) => error,
    };
    if matches!(error, ProjectReadError::Ambiguous(_)) {
        return Err(error.fail_closed());
    }
    let previous = coordination.last_valid.ok_or_else(|| error.fail_closed())?;
    let settings = resolve_coordination(&global, &previous).map_err(|_| error.fail_closed())?;
    let notice = report_fallback(&path, error.detail(), "the last valid project settings");
    Ok((settings, Some(notice)))
}

/// Every other reader keeps the base rule: an unusable project file fails closed.
pub async fn coordination_for_project(project_root: &Path) -> Result<CoordinationSettings, String> {
    let global = current().coordination;
    let coordination =
        read_project_coordination(&project_coordination_path(project_root), &global).await;
    match coordination.current {
        Ok(overrides) => resolve_coordination(&global, &overrides)
            .map_err(|error| ProjectReadError::Invalid(error).fail_closed()),
        Err(error) => Err(error.fail_closed()),
    }
}

/// The project file at `path` read raw, for settings and admin callers that display it: nothing
/// is committed and no policy is decided from it.
pub async fn load_project_coordination_override(
    path: &Path,
) -> Result<CoordinationOverride, String> {
    let read = read_project_coordination_file(path, true).await?;
    if !read.stable {
        return Err(format!("{} changed while it was read", path.display()));
    }
    match read.held {
        Held::Absent => Ok(CoordinationOverride::new()),
        Held::Valid(overrides) => Ok(overrides),
        Held::Invalid(error) => Err(error.detail().to_string()),
    }
}

/// A project file as one read found it, and whether it held still.
async fn read_project_coordination_file(
    path: &Path,
    _first: bool,
) -> Result<ProjectFileRead, String> {
    use tokio::io::AsyncReadExt;
    let unreadable = |error: std::io::Error| {
        format!(
            "cannot read coordination overrides {}: {error}",
            path.display()
        )
    };
    #[cfg(any(test, feature = "test-support"))]
    if _first {
        if let Ok((entered, release)) = COORDINATION_BEFORE_READ_GATE.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
    }
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        // A missing file is an observation too: nothing was at the path when it was opened.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProjectFileRead {
                held: Held::Absent,
                stable: true,
            });
        }
        Err(error) => return Err(unreadable(error)),
    };
    #[cfg(any(test, feature = "test-support"))]
    if _first {
        if let Ok((entered, release)) = COORDINATION_OPENED_GATE.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
    }
    let before = FileRevision::for_handle(&file).await.map_err(unreadable)?;
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, release)) = COORDINATION_IN_READ_GATE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let mut raw = String::new();
    // A failed read needs the same stability check as successful content. E.g. invalid
    // UTF-8 on an unlinked handle says nothing about the file now at this path.
    let read = file.read_to_string(&mut raw).await;
    let after = FileRevision::for_handle(&file).await.map_err(unreadable)?;
    // The path must still name the file the read saw, as it saw it: a file replaced during the
    // read is someone else's state.
    let at_path = match FileRevision::at_path(path).await {
        Ok(revision) => revision,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(unreadable(error)),
    };
    #[cfg(any(test, feature = "test-support"))]
    let (before, after, at_path) = match COORDINATION_REVISION.try_with(|revision| *revision) {
        Ok(revision) => (Some(revision), Some(revision), Some(revision)),
        Err(_) => (before, after, at_path),
    };
    let stable = before.is_some() && before == after && after == at_path;
    let held = if let Err(error) = read {
        let detail = unreadable(error);
        if !stable {
            // A concurrent rewrite can make this read fail *and* leave invalid bytes for a
            // retry. That must not turn this failed, unverified read into permission.
            return Err(detail);
        }
        Held::Invalid(ProjectReadError::Unavailable(detail))
    } else if raw.trim().is_empty() {
        Held::Valid(CoordinationOverride::new())
    } else {
        match serde_yaml::from_str::<CoordinationOverride>(&raw) {
            Ok(parsed) => match normalize_persisted_coordination_override(parsed) {
                Ok(overrides) => Held::Valid(overrides),
                Err(error) => Held::Invalid(ProjectReadError::Invalid(error)),
            },
            Err(error) => Held::Invalid(ProjectReadError::Invalid(format!(
                "invalid coordination overrides in {}: {error}",
                path.display()
            ))),
        }
    };
    Ok(ProjectFileRead {
        held,
        stable,
    })
}

fn normalize_persisted_coordination_override(
    mut raw: CoordinationOverride,
) -> Result<CoordinationOverride, String> {
    if let Some(value) = raw.remove("python_tool_enabled") {
        if !value.is_boolean() {
            return Err("coordination.python_tool_enabled must be true or false".into());
        }
    }
    normalize_coordination_override(raw)
}

/// Accept only published coordination leaves, each already inside its range, so
/// a project file can never widen a bound the global surface enforces.
pub fn normalize_coordination_override(
    raw: CoordinationOverride,
) -> Result<CoordinationOverride, String> {
    let mut normalized = CoordinationOverride::new();
    for (name, value) in raw {
        if RETIRED_COORDINATION_SETTINGS.contains(&name.as_str()) {
            continue;
        }
        let bound = coordination_field_bounds()
            .iter()
            .find(|bound| bound.name == name)
            .ok_or_else(|| format!("unknown coordination setting '{name}'"))?;
        if bound.value_type == "integer_map" {
            validate_coordination_integer_map(bound, &value)?;
            normalized.insert(name, value);
            continue;
        }
        if bound.value_type == "string_enum" {
            validate_coordination_string_enum(bound, &value)?;
            normalized.insert(name, value);
            continue;
        }
        match (bound.minimum, bound.maximum) {
            (Some(minimum), Some(maximum)) => {
                let number = value.as_u64().ok_or_else(|| {
                    format!(
                        "{} must be a whole number",
                        coordination_field_path(bound.name)
                    )
                })?;
                validate_u64(
                    &coordination_field_path(bound.name),
                    number,
                    minimum,
                    maximum,
                )?;
            }
            _ => {
                if !value.is_boolean() {
                    return Err(format!(
                        "{} must be true or false",
                        coordination_field_path(bound.name)
                    ));
                }
            }
        }
        normalized.insert(name, value);
    }
    Ok(normalized)
}

/// Switches a project file can only turn off: the effective value is global AND project.
pub const NARROW_ONLY_COORDINATION_SETTINGS: &[&str] = &[
    "python_engine_read_enabled",
    "python_engine_change_enabled",
    "python_engine_risky_enabled",
    "python_engine_change_with_auto_commands",
];

/// Merge a sparse project override onto the global coordination settings.
pub fn resolve_coordination(
    global: &CoordinationSettings,
    overrides: &CoordinationOverride,
) -> Result<CoordinationSettings, String> {
    let overrides = normalize_coordination_override(overrides.clone())?;
    let mut rendered = serde_json::to_value(global)
        .map_err(|error| format!("cannot inspect coordination settings: {error}"))?;
    let object = rendered
        .as_object_mut()
        .ok_or_else(|| "coordination settings must serialize as an object".to_string())?;
    for (name, value) in overrides {
        if NARROW_ONLY_COORDINATION_SETTINGS.contains(&name.as_str()) {
            let narrowed = object.get(&name).and_then(serde_json::Value::as_bool) == Some(true)
                && value.as_bool() == Some(true);
            object.insert(name, serde_json::Value::Bool(narrowed));
            continue;
        }
        object.insert(name, value);
    }
    let resolved: CoordinationSettings = serde_json::from_value(rendered)
        .map_err(|error| format!("invalid coordination overrides: {error}"))?;
    validate_coordination(&resolved)?;
    Ok(resolved)
}

/// The resolved view the Settings surface renders: every leaf, its effective
/// value, the inherited global value, and whether the project pinned it.
pub fn coordination_effective_view(
    global: &CoordinationSettings,
    overrides: &CoordinationOverride,
) -> Result<Vec<CoordinationEffectiveField>, String> {
    let resolved = resolve_coordination(global, overrides)?;
    let resolved_json = serde_json::to_value(&resolved)
        .map_err(|error| format!("cannot inspect coordination settings: {error}"))?;
    let global_json = serde_json::to_value(global)
        .map_err(|error| format!("cannot inspect coordination settings: {error}"))?;
    Ok(coordination_field_bounds()
        .iter()
        .map(|bound| {
            let overridden = overrides.contains_key(bound.name);
            CoordinationEffectiveField {
                name: bound.name.to_string(),
                value: resolved_json
                    .get(bound.name)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
                global_value: global_json
                    .get(bound.name)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
                source: if overridden {
                    CoordinationValueSource::Project
                } else {
                    CoordinationValueSource::Global
                },
                inherited: !overridden,
            }
        })
        .collect())
}

fn validate_usize(name: &str, value: usize, minimum: usize, maximum: usize) -> Result<(), String> {
    if !(minimum..=maximum).contains(&value) {
        return Err(format!(
            "{name} must be between {minimum} and {maximum}; got {value}"
        ));
    }
    Ok(())
}

fn validate_u64(name: &str, value: u64, minimum: u64, maximum: u64) -> Result<(), String> {
    if !(minimum..=maximum).contains(&value) {
        return Err(format!(
            "{name} must be between {minimum} and {maximum}; got {value}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[tokio::test]
    async fn legacy_trajectory_enrichment_setting_loads_and_is_not_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        tokio::fs::write(
            &path,
            "max_queue_size: 7\nauto_enrichment_trajectory_top_n: 2\n",
        )
        .await
        .unwrap();
        let loaded = load_from_path(&path).await.unwrap();
        assert_eq!(loaded.max_queue_size, 7);
        let serialized = serde_yaml::to_string(&loaded).unwrap();
        assert!(!serialized.contains("auto_enrichment_trajectory_top_n"));
        assert!(
            parse_persisted(b"max_queue_size: 0\nauto_enrichment_trajectory_top_n: 2\n").is_err()
        );
    }

    #[test]
    fn persisted_vecdb_settings_are_ignored_and_not_written_back() {
        let loaded = parse_persisted(
            b"max_queue_size: 7\nvecdb_path_coalescing_enabled: true\nvecdb_trajectory_split_bytes: 1\n",
        )
        .unwrap();
        assert_eq!(loaded.max_queue_size, 7);
        let serialized = serde_json::to_value(loaded).unwrap();
        assert!(serialized.get("vecdb_path_coalescing_enabled").is_none());
        assert!(serialized.get("vecdb_trajectory_split_bytes").is_none());
        assert!(parse_persisted(b"max_queue_size: 0\nvecdb_trajectory_split_bytes: 1\n").is_err());
    }

    #[tokio::test]
    async fn retired_python_switch_is_read_only_compatibility() {
        for value in ["true", "false"] {
            let global = parse_persisted(
                format!("coordination:\n  python_tool_enabled: {value}\n").as_bytes(),
            )
            .unwrap();
            assert_eq!(global.coordination, CoordinationSettings::default());
            assert!(serde_json::to_value(global.coordination)
                .unwrap()
                .get("python_tool_enabled")
                .is_none());
            let dir = tempfile::tempdir().unwrap();
            let input = format!("python_tool_enabled: {value}\nrecovery_max_retries: 4\n");
            let path = write_project_coordination(dir.path(), &input).await;
            let overrides = load_project_coordination_override(&path).await.unwrap();
            assert!(!overrides.contains_key("python_tool_enabled"));
            assert_eq!(overrides["recovery_max_retries"], 4);
            assert!(
                normalize_coordination_override(serde_yaml::from_str(&input).unwrap()).is_err()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = write_project_coordination(dir.path(), "python_tool_enabled: maybe\n").await;
        assert!(load_project_coordination_override(&path)
            .await
            .unwrap_err()
            .contains("must be true or false"));
        assert!(
            parse_persisted(b"coordination:\n  python_tool_enabled: maybe\n")
                .unwrap_err()
                .contains("must be true or false")
        );
    }

    #[test]
    fn coordination_field_bounds_include_python_fields() {
        let global = CoordinationSettings::default();
        for name in [
            "python_engine_read_enabled",
            "python_engine_change_enabled",
            "python_engine_risky_enabled",
        ] {
            let bound = coordination_field_bounds()
                .iter()
                .find(|bound| bound.name == name)
                .unwrap_or_else(|| panic!("{name} has no bounds entry"));
            assert_eq!(bound.value_type, "boolean");
            let overrides: CoordinationOverride =
                serde_yaml::from_str(&format!("{name}: false\n")).unwrap();
            let resolved = serde_json::to_value(
                resolve_coordination(&CoordinationSettings::default(), &overrides).unwrap(),
            )
            .unwrap();
            assert_eq!(resolved[name], false);
            let bad: CoordinationOverride = serde_yaml::from_str(&format!("{name}: 1\n")).unwrap();
            assert!(normalize_coordination_override(bad).is_err());
        }
        for (name, minimum, maximum) in [
            ("python_max_run_ms", 1_000u64, 86_400_000u64),
            ("python_max_compute_ms", 100u64, 7_200_000u64),
            ("python_max_memory_bytes", 16_777_216u64, 17_179_869_184u64),
            ("python_max_nested_calls", 1u64, 100_000u64),
            ("python_max_parallel_calls", 1u64, 64u64),
            ("python_max_live_sessions", 1u64, 128u64),
            (
                "python_disk_quota_bytes",
                104_857_600u64,
                1_099_511_627_776u64,
            ),
            ("python_max_state_bytes", 1_048_576u64, 17_179_869_184u64),
            ("python_max_result_chars", 1_000u64, 1_000_000u64),
            ("python_max_catalog_chars", 10_000u64, 2_000_000u64),
            ("python_max_nested_result_bytes", 65_536u64, 268_435_456u64),
            ("python_max_llm_calls", 0u64, 100_000u64),
            ("python_max_llm_tokens", 1_000u64, 1_000_000_000u64),
        ] {
            let bound = coordination_field_bounds()
                .iter()
                .find(|bound| bound.name == name)
                .unwrap();
            assert_eq!(bound.value_type, "integer");
            assert_eq!(
                (bound.minimum, bound.maximum),
                (Some(minimum), Some(maximum))
            );
            for value in [minimum, maximum, minimum.saturating_sub(1), maximum + 1] {
                let overrides =
                    CoordinationOverride::from([(name.into(), serde_json::json!(value))]);
                let result = resolve_coordination(&global, &overrides);
                if (minimum..=maximum).contains(&value) {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().contains(name));
                }
            }
        }
    }

    #[test]
    fn persisted_settings_with_retired_code_mode_keys_load_and_drop_them() {
        let loaded = parse_persisted(
            b"coordination: {code_mode_enabled: true, code_mode_timeout_ms: 5, code_mode_max_host_calls: 1, code_mode_max_intermediate_bytes: 1}\n",
        )
        .unwrap();
        let serialized = serde_json::to_value(&loaded).unwrap();
        assert!(serialized["coordination"]
            .as_object()
            .unwrap()
            .keys()
            .all(|key| !key.starts_with("code_mode")));
    }

    #[tokio::test]
    async fn project_override_with_retired_code_mode_keys_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            "code_mode_enabled: true\ncode_mode_timeout_ms: 5\ncode_mode_max_host_calls: 1\ncode_mode_max_intermediate_bytes: 1\n",
        )
        .await
        .unwrap();
        let loaded = load_project_coordination_override(&path).await.unwrap();
        assert!(loaded.is_empty());
        assert!(resolve_coordination(&CoordinationSettings::default(), &loaded).is_ok());
    }

    const RETIRED_PROVIDER_PRESSURE_KEYS: [&str; 15] = [
        "provider_pressure_enabled",
        "provider_max_concurrency",
        "provider_min_concurrency",
        "provider_initial_concurrency",
        "provider_interactive_reserved_slots",
        "provider_aimd_increase_after_successes",
        "provider_aimd_decrease_cooldown_ms",
        "provider_retry_max_attempts",
        "provider_retry_base_backoff_ms",
        "provider_retry_max_backoff_ms",
        "provider_retry_jitter_per_mille",
        "provider_breaker_failure_threshold",
        "provider_breaker_cooldown_ms",
        "provider_max_retry_after_ms",
        "provider_pressure_max_buckets",
    ];

    fn legacy_provider_pressure_yaml(indent: &str) -> String {
        RETIRED_PROVIDER_PRESSURE_KEYS
            .iter()
            .map(|key| match *key {
                "provider_pressure_enabled" => format!("{indent}{key}: true\n"),
                _ => format!("{indent}{key}: 4\n"),
            })
            .collect()
    }

    #[test]
    fn persisted_settings_with_retired_provider_pressure_keys_load_and_drop_them() {
        let yaml = format!(
            "coordination:\n  recovery_max_retries: 7\n{}",
            legacy_provider_pressure_yaml("  ")
        );
        let loaded = parse_persisted(yaml.as_bytes()).unwrap();
        assert_eq!(loaded.coordination.recovery_max_retries, 7);
        let persisted = serde_json::to_value(&loaded.coordination).unwrap();
        for key in RETIRED_PROVIDER_PRESSURE_KEYS {
            assert!(persisted.get(key).is_none(), "{key} persisted");
            assert!(
                !coordination_field_bounds()
                    .iter()
                    .any(|bound| bound.name == key),
                "{key} advertised"
            );
        }
    }

    #[tokio::test]
    async fn project_override_with_retired_provider_pressure_keys_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, legacy_provider_pressure_yaml(""))
            .await
            .unwrap();
        let loaded = load_project_coordination_override(&path).await.unwrap();
        assert!(loaded.is_empty());
        assert!(resolve_coordination(&CoordinationSettings::default(), &loaded).is_ok());
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn recovery_policy_uses_sparse_project_and_live_global_settings() {
        use refact_core::recovery::{RecoveryMode, RecoveryPolicySource};
        reset_for_test();
        let mut global = TrajectoryRuntimeSettings::default();
        global.coordination.recovery_delay_ms = 123;
        install_live(&global);
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        let (policy, source) = effective_recovery_policy(Some(dir.path())).await.unwrap();
        assert_eq!(source, RecoveryPolicySource::Global);
        assert_eq!(policy.delay_ms, 123);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            "recovery_auto_retry_enabled: false\nrecovery_max_retries: 0\n",
        )
        .await
        .unwrap();
        let (policy, source) = effective_recovery_policy(Some(dir.path())).await.unwrap();
        assert_eq!(source, RecoveryPolicySource::Project);
        assert_eq!(policy.mode, RecoveryMode::Off);
        assert_eq!(policy.max_retries, 0);
        assert_eq!(policy.delay_ms, 123);
        tokio::fs::write(&path, "recovery_max_retries: 101\n")
            .await
            .unwrap();
        assert!(effective_recovery_policy(Some(dir.path())).await.is_err());
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn turn_recovery_policy_keeps_the_last_valid_project_value() {
        use refact_core::recovery::RecoveryPolicySource;
        reset_for_test();
        let mut global = TrajectoryRuntimeSettings::default();
        global.coordination.recovery_delay_ms = 123;
        install_live(&global);
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, "recovery_max_retries: 101\n")
            .await
            .unwrap();
        let ((policy, source), notice) = turn_recovery_policy(Some(dir.path())).await.unwrap();
        assert_eq!(source, RecoveryPolicySource::Global);
        assert_eq!(policy.delay_ms, 123);
        let notice = notice.expect("an unusable file is reported");
        assert!(
            notice.contains("recovery_max_retries") && notice.contains("global"),
            "{notice}"
        );

        tokio::fs::write(&path, "recovery_max_retries: 7\n")
            .await
            .unwrap();
        let ((policy, source), notice) = turn_recovery_policy(Some(dir.path())).await.unwrap();
        assert_eq!(
            (policy.max_retries, source, notice),
            (7, RecoveryPolicySource::Project, None)
        );

        let broken = [
            "recovery_max_retries: [\n",
            "unknown_key: 1\n",
            "recovery_delay_ms: x\n",
        ];
        for broken in broken {
            tokio::fs::write(&path, broken).await.unwrap();
            let ((policy, source), notice) = turn_recovery_policy(Some(dir.path())).await.unwrap();
            assert_eq!(source, RecoveryPolicySource::Project, "{broken}");
            assert_eq!((policy.max_retries, policy.delay_ms), (7, 123), "{broken}");
            assert!(
                notice.is_some_and(|notice| notice.contains("last valid")),
                "{broken}"
            );
            assert!(
                effective_recovery_policy(Some(dir.path())).await.is_err(),
                "{broken}"
            );
        }
        tokio::fs::remove_file(&path).await.unwrap();
        tokio::fs::create_dir(&path).await.unwrap();
        let ((policy, _), notice) = turn_recovery_policy(Some(dir.path())).await.unwrap();
        assert_eq!(policy.max_retries, 7);
        assert!(
            notice.is_some(),
            "a read error other than NotFound is reported"
        );

        let other_path = project_coordination_path(other.path());
        tokio::fs::create_dir_all(other_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&other_path, "recovery_max_retries: 101\n")
            .await
            .unwrap();
        let ((policy, source), notice) = turn_recovery_policy(Some(other.path())).await.unwrap();
        assert_eq!(
            source,
            RecoveryPolicySource::Global,
            "another project's value never applies"
        );
        assert_eq!(policy.max_retries, global.coordination.recovery_max_retries);
        assert!(notice.is_some());
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn settings_fallback_notice_names_the_file_once() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, "recovery_max_retries: [\n")
            .await
            .unwrap();
        let (_, notice) = turn_recovery_policy(Some(dir.path())).await.unwrap();
        let notice = notice.expect("an unusable file is reported");
        assert_eq!(
            notice.matches(&path.display().to_string()).count(),
            1,
            "{notice}"
        );
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn python_fallback_keeps_the_last_valid_value_and_fails_closed_cold() {
        reset_for_test();
        let (dir, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            "python_engine_read_enabled: false\nrecovery_max_retries: 4\n",
        )
        .await
        .unwrap();
        assert!(
            !coordination_for_project(dir.path())
                .await
                .unwrap()
                .python_engine_read_enabled
        );
        tokio::fs::write(&path, "python_engine_read_enabled: maybe\n")
            .await
            .unwrap();
        assert!(
            coordination_for_project(dir.path()).await.is_err(),
            "other readers fail closed"
        );
        let (settings, notice) = python_coordination_for_project(dir.path())
            .await
            .expect("the last valid project value applies");
        assert!(
            !settings.python_engine_read_enabled,
            "a switch keeps its last valid project value"
        );
        assert_eq!(settings.recovery_max_retries, 4);
        assert!(notice.is_some());
        let cold_path = project_coordination_path(cold.path());
        tokio::fs::create_dir_all(cold_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&cold_path, "python_engine_read_enabled: maybe\n")
            .await
            .unwrap();
        assert!(
            python_coordination_for_project(cold.path()).await.is_err(),
            "a never-valid file has no global fallback for its switches"
        );
        reset_for_test();
    }

    async fn write_project_coordination(root: &Path, yaml: &str) -> PathBuf {
        let path = project_coordination_path(root);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, yaml).await.unwrap();
        path
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn file_revision_distinguishes_a_same_size_replacement_from_an_open_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.yaml");
        let saved = dir.path().join("saved.yaml");
        tokio::fs::write(&path, "same length A").await.unwrap();
        let held = tokio::fs::File::open(&path).await.unwrap();
        let first = FileRevision::for_handle(&held).await.unwrap().unwrap();
        assert_eq!(FileRevision::at_path(&path).await.unwrap(), Some(first));

        tokio::fs::rename(&path, &saved).await.unwrap();
        tokio::fs::write(&path, "same length B").await.unwrap();
        let renamed = FileRevision::for_handle(&held).await.unwrap().unwrap();
        let replacement = FileRevision::at_path(&path).await.unwrap().unwrap();

        assert_eq!((renamed.dev, renamed.ino), (first.dev, first.ino));
        assert_eq!(renamed.len, replacement.len);
        assert_ne!(
            (renamed.dev, renamed.ino),
            (replacement.dev, replacement.ino)
        );
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_read_parked_in_its_file_never_delays_another_reader() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        write_project_coordination(dir.path(), "recovery_max_retries: 3\n").await;
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let root = dir.path().to_path_buf();
        let parked = tokio::spawn(
            COORDINATION_IN_READ_GATE.scope((entered.clone(), release.clone()), async move {
                coordination_for_project(&root).await
            }),
        );
        entered.notified().await;
        let read =
            tokio::time::timeout(Duration::from_secs(2), coordination_for_project(dir.path()))
                .await
                .expect("a read waited for another reader's file I/O");
        assert_eq!(read.unwrap().recovery_max_retries, 3);
        let turn = tokio::time::timeout(
            Duration::from_secs(2),
            turn_recovery_policy(Some(dir.path())),
        )
        .await
        .expect("a turn start waited for another reader's file I/O");
        assert_eq!(turn.unwrap().0 .0.max_retries, 3);
        release.notify_one();
        assert_eq!(parked.await.unwrap().unwrap().recovery_max_retries, 3);
        reset_for_test();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r10_failed_read_of_a_replaced_file_cannot_reuse_a_prior_allow() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = write_project_coordination(root, "python_engine_read_enabled: true\n").await;
        assert!(
            python_coordination_for_project(root)
                .await
                .unwrap()
                .0
                .python_engine_read_enabled
        );
        // A stable invalid document and a stable unreadable (non-UTF8) file both have an
        // exact project fallback, and neither can be used without reporting it.
        for bytes in [&b"python_engine_read_enabled: [\n"[..], &[0xff][..]] {
            tokio::fs::write(&path, bytes).await.unwrap();
            let (settings, notice) = python_coordination_for_project(root).await.unwrap();
            assert!(settings.python_engine_read_enabled);
            assert!(notice.is_some_and(|s| s.contains("last valid project")));
        }
        let deny = path.with_extension("staged");
        tokio::fs::write(&deny, "python_engine_read_enabled: false\n")
            .await
            .unwrap();
        let (opened, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let read = COORDINATION_OPENED_GATE.scope(
            (opened.clone(), release.clone()),
            python_coordination_for_project(root),
        );
        let replace = async {
            opened.notified().await;
            tokio::fs::rename(&deny, &path).await.unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(read, replace);
        assert!(
            !result.is_ok_and(|(s, _)| s.python_engine_read_enabled),
            "the failed read of the replaced file resurrected an allow"
        );
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r10_in_place_rewrite_that_breaks_a_read_cannot_reuse_a_prior_allow() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let dir = tempfile::tempdir().unwrap();
        let path =
            write_project_coordination(dir.path(), "python_engine_read_enabled: true\n").await;
        assert!(
            python_coordination_for_project(dir.path())
                .await
                .unwrap()
                .0
                .python_engine_read_enabled
        );
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let read = COORDINATION_IN_READ_GATE.scope(
            (entered.clone(), release.clone()),
            python_coordination_for_project(dir.path()),
        );
        let rewrite = async {
            entered.notified().await;
            tokio::fs::write(&path, [0xff]).await.unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(read, rewrite)
        })
        .await
        .expect("an unverified I/O error was retried");
        assert!(
            result.is_err(),
            "a rewrite that broke the read resurrected an allow"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r10_unstamped_open_failure_cannot_reuse_a_prior_allow() {
        let dir = tempfile::tempdir().unwrap();
        let path =
            write_project_coordination(dir.path(), "python_engine_read_enabled: true\n").await;
        assert!(
            python_coordination_for_project(dir.path())
                .await
                .unwrap()
                .0
                .python_engine_read_enabled
        );
        tokio::fs::remove_file(&path).await.unwrap();
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(
            python_coordination_for_project(dir.path()).await.is_err(),
            "no handle or path stamp established what failed to open"
        );
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r9_exhausted_reads_do_not_authorize_prior_allow() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        write_project_coordination(
            dir.path(),
            "python_engine_read_enabled: true\nrecovery_max_retries: 3\n",
        )
        .await;
        coordination_for_project(dir.path()).await.unwrap();
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let root = dir.path().to_path_buf();
        let reader = tokio::spawn(
            COORDINATION_IN_READ_GATE.scope((entered.clone(), release.clone()), async move {
                python_coordination_for_project(&root).await
            }),
        );
        // The file changes (and grows) during every read that reader makes of it.
        let mut changed =
            String::from("python_engine_read_enabled: false\nrecovery_max_retries: 15\n");
        for _ in 0..PROJECT_READS {
            entered.notified().await;
            write_project_coordination(dir.path(), &changed).await;
            changed.push('\n');
            release.notify_one();
        }
        assert!(
            reader.await.unwrap().is_err(),
            "unstable file reauthorized a prior allow"
        );
        // A subsequent stable malformed file legitimately uses the exact project's last valid
        // overrides, not the content of an unstable read, and reports that it did so.
        write_project_coordination(dir.path(), "recovery_max_retries: [\n").await;
        let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
        assert_eq!(
            settings.recovery_max_retries, 3,
            "a read that saw the file change was published"
        );
        assert!(settings.python_engine_read_enabled);
        assert!(notice.is_some_and(|s| s.contains("last valid project")));
        let cold = tempfile::tempdir().unwrap();
        write_project_coordination(cold.path(), "python_engine_read_enabled: maybe\n").await;
        assert!(python_coordination_for_project(cold.path()).await.is_err());
        reset_for_test();
    }

    /// A unix editor replaces a file by renaming over it, even while a reader holds it open.
    #[cfg(unix)]
    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_read_of_a_replaced_file_never_authorizes_its_old_content() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let staged = path.with_extension("yaml.staged");
        let deny = "python_engine_read_enabled: false\nrecovery_max_retries: 5\n";
        tokio::fs::write(&staged, deny).await.unwrap();
        let allow = "python_engine_read_enabled: true\nrecovery_max_retries: 3\n";
        write_project_coordination(dir.path(), allow).await;
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let root = dir.path().to_path_buf();
        let replaced = tokio::spawn(
            COORDINATION_OPENED_GATE.scope((entered.clone(), release.clone()), async move {
                coordination_for_project(&root).await
            }),
        );
        // That read holds the allow open while the deny replaces it at the path.
        entered.notified().await;
        tokio::fs::rename(&staged, &path).await.unwrap();
        assert!(
            !coordination_for_project(dir.path())
                .await
                .unwrap()
                .python_engine_read_enabled
        );
        // That read and any read of its own after it go on.
        let releaser = tokio::spawn(async move {
            loop {
                release.notify_one();
                entered.notified().await;
            }
        });
        // Its caller acts on the newest observation, the deny, never on the allow it read.
        let replaced = replaced.await.unwrap().unwrap();
        releaser.abort();
        assert!(
            !replaced.python_engine_read_enabled,
            "the replaced allow authorized its caller"
        );
        assert_eq!(replaced.recovery_max_retries, 5);

        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "a read of the replaced file brought back its allow"
        );
        assert_eq!(settings.recovery_max_retries, 5);
        assert!(notice.is_some());
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_valid_read_lets_the_next_fallback_log_again() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = write_project_coordination(dir.path(), "recovery_max_retries: 101\n").await;
        assert!(turn_recovery_policy(Some(dir.path()))
            .await
            .unwrap()
            .1
            .is_some());
        assert!(logged_fallbacks().contains_key(&path));
        write_project_coordination(dir.path(), "recovery_max_retries: 2\n").await;
        coordination_for_project(dir.path()).await.unwrap();
        assert!(
            !logged_fallbacks().contains_key(&path),
            "a valid read kept the earlier failure muted"
        );
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r9_allow_read_first_then_rename_before_open() {
        read_deny_after_allow(true).await;
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn r9_allow_read_first_then_rewrite_open_inode() {
        read_deny_after_allow(false).await;
    }

    async fn read_deny_after_allow(before_open: bool) {
        use std::sync::Arc;
        use tokio::sync::Notify;
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path =
            write_project_coordination(dir.path(), "python_engine_read_enabled: true\n").await;
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let root = dir.path().to_path_buf();
        let gate = if before_open {
            &COORDINATION_BEFORE_READ_GATE
        } else {
            &COORDINATION_OPENED_GATE
        };
        let earlier = tokio::spawn(gate.scope((entered.clone(), release.clone()), async move {
            python_coordination_for_project(&root).await
        }));
        entered.notified().await;
        let (allow, notice) = tokio::time::timeout(
            Duration::from_secs(2),
            python_coordination_for_project(dir.path()),
        )
        .await
        .expect("independent reader blocked")
        .unwrap();
        assert!(allow.python_engine_read_enabled && notice.is_none());
        let deny = "python_engine_read_enabled: false\nrecovery_max_retries: 5\n";
        if before_open {
            let replacement = path.with_extension("tmp");
            tokio::fs::write(&replacement, deny).await.unwrap();
            tokio::fs::rename(&replacement, &path).await.unwrap();
        } else {
            tokio::fs::write(&path, deny).await.unwrap();
        }
        release.notify_one();
        let (observed, notice) = earlier.await.unwrap().unwrap();
        assert!(
            !observed.python_engine_read_enabled,
            "stable, later-observed deny discarded"
        );
        assert!(notice.is_none());
        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "later fallback revived displaced allow"
        );
        assert_eq!(settings.recovery_max_retries, 5);
        assert!(notice.is_some_and(|s| s.contains("last valid project")));
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn conflicting_valid_observations_then_invalid_file_cannot_restore_allow() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        let dir = tempfile::tempdir().unwrap();
        write_project_coordination(dir.path(), "python_engine_read_enabled: true\n").await;
        let before = Arc::new(Notify::new());
        let open = Arc::new(Notify::new());
        let read = Arc::new(Notify::new());
        let publish = Arc::new(Notify::new());
        let root = dir.path().to_owned();
        let deny = tokio::spawn(COORDINATION_BEFORE_READ_GATE.scope(
            (before.clone(), open.clone()),
            COORDINATION_BEFORE_PUBLISH_GATE.scope((read.clone(), publish.clone()), async move {
                python_coordination_for_project(&root).await
            }),
        ));
        before.notified().await;
        assert!(
            python_coordination_for_project(dir.path())
                .await
                .unwrap()
                .0
                .python_engine_read_enabled
        );
        write_project_coordination(dir.path(), "python_engine_read_enabled: false\n").await;
        open.notify_one();
        read.notified().await;
        // Neither conflicting observation proves which came last. A malformed reread must
        // not revive the earlier allow via last-valid fallback.
        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        publish.notify_one();
        assert!(deny.await.unwrap().is_err());
        assert!(python_coordination_for_project(dir.path()).await.is_err());
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn an_older_read_published_late_never_replaces_a_newer_deny() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let allow = "python_engine_read_enabled: true\nrecovery_max_retries: 3\n";
        write_project_coordination(dir.path(), allow).await;
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let root = dir.path().to_path_buf();
        let older = tokio::spawn(
            COORDINATION_BEFORE_PUBLISH_GATE
                .scope((entered.clone(), release.clone()), async move {
                    coordination_for_project(&root).await
                }),
        );
        // The older read has read the allow whole and not published it yet; the newer read
        // publishes the deny without waiting for it.
        entered.notified().await;
        let deny = "python_engine_read_enabled: false\nrecovery_max_retries: 5\n";
        write_project_coordination(dir.path(), deny).await;
        let newer =
            tokio::time::timeout(Duration::from_secs(2), coordination_for_project(dir.path()))
                .await
                .expect("a read waited for another reader");
        assert!(!newer.unwrap().python_engine_read_enabled);
        // The older read publishes last; its caller acts on the newer deny.
        release.notify_one();
        let older = older.await.unwrap().unwrap();
        assert!(
            !older.python_engine_read_enabled,
            "an older read published late authorized its caller"
        );
        assert_eq!(older.recovery_max_retries, 5);

        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "an older read published late brought back the allow the deny replaced"
        );
        assert_eq!(settings.recovery_max_retries, 5);
        assert!(notice.is_some());
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn an_older_allow_with_the_same_stamps_never_replaces_a_deny() {
        use std::sync::Arc;
        use tokio::sync::Notify;
        // The allow and the deny that replaced it land within one coarse tick: every read
        // sees the same stamps, so a conflicting publication requires an independent reread.
        let tick = FileRevision {
            changed_ns: 1,
            modified_ns: 1,
            len: 1,
            dev: 1,
            ino: 1,
        };
        let allow = "python_engine_read_enabled: true\nrecovery_max_retries: 3\n";
        let deny = "python_engine_read_enabled: false\nrecovery_max_retries: 5\n";
        // `true`: the older allow is published after the deny; `false`: before it.
        for allow_last in [true, false] {
            reset_for_test();
            let dir = tempfile::tempdir().unwrap();
            write_project_coordination(dir.path(), allow).await;
            let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let root = dir.path().to_path_buf();
            let mut older = Some(tokio::spawn(
                COORDINATION_REVISION.scope(
                    tick,
                    COORDINATION_BEFORE_PUBLISH_GATE
                        .scope((entered.clone(), release.clone()), async move {
                            python_coordination_for_project(&root).await
                        }),
                ),
            ));
            // The older read has read the allow and not published it yet.
            entered.notified().await;
            if !allow_last {
                release.notify_one();
                older.take().unwrap().await.unwrap().unwrap();
            }
            write_project_coordination(dir.path(), deny).await;
            let (newer, _) = COORDINATION_REVISION
                .scope(tick, python_coordination_for_project(dir.path()))
                .await
                .unwrap();
            assert!(
                !newer.python_engine_read_enabled,
                "allow last: {allow_last}"
            );
            if let Some(older) = older.take() {
                release.notify_one();
                let (older, _) = older.await.unwrap().unwrap();
                assert!(
                    !older.python_engine_read_enabled,
                    "an older allow published after the deny authorized its caller"
                );
            }

            write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
            let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
            assert!(
                !settings.python_engine_read_enabled,
                "allow last: {allow_last}: a malformed edit fell back to the allow"
            );
            assert_eq!(settings.recovery_max_retries, 5, "allow last: {allow_last}");
            assert!(notice.is_some());
        }
        reset_for_test();
    }

    /// Stamps a read observes: the hook stands in for a filesystem whose copies keep their
    /// stamps (Windows, FAT) or a clock stepped back.
    fn stamped(nanos: i128) -> FileRevision {
        FileRevision {
            changed_ns: nanos,
            modified_ns: nanos,
            len: 1,
            dev: 1,
            ino: 1,
        }
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_deny_copied_over_with_older_stamps_is_acted_on() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let allow = "python_engine_read_enabled: true\nrecovery_max_retries: 3\n";
        let path = write_project_coordination(dir.path(), allow).await;
        let (warm, _) = COORDINATION_REVISION
            .scope(stamped(2_000), python_coordination_for_project(dir.path()))
            .await
            .unwrap();
        assert!(warm.python_engine_read_enabled);
        // A deny copied over the file keeps the older stamps it was written with.
        let staged = dir.path().join("deny.yaml");
        std::fs::write(
            &staged,
            "python_engine_read_enabled: false\nrecovery_max_retries: 5\n",
        )
        .unwrap();
        std::fs::copy(&staged, &path).unwrap();
        let (settings, _) = COORDINATION_REVISION
            .scope(stamped(1_000), python_coordination_for_project(dir.path()))
            .await
            .unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "a deny with older stamps was ignored"
        );
        assert_eq!(settings.recovery_max_retries, 5);
        reset_for_test();
    }

    /// The same without the hook: a Windows copy keeps the source's last write time.
    #[cfg(windows)]
    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_deny_copied_over_with_its_older_write_time_is_acted_on() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let allow = "python_engine_read_enabled: true\nrecovery_max_retries: 3\n";
        let path = write_project_coordination(dir.path(), allow).await;
        let (warm, _) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(warm.python_engine_read_enabled);
        let staged = dir.path().join("deny.yaml");
        std::fs::write(
            &staged,
            "python_engine_read_enabled: false\nrecovery_max_retries: 5\n",
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
        std::fs::copy(&staged, &path).unwrap();
        let (settings, _) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "a deny with an older write time was ignored"
        );
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn a_prepopulated_directory_moved_into_place_is_acted_on() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let prepared = elsewhere.path().join(".refact");
        std::fs::create_dir_all(&prepared).unwrap();
        std::fs::write(
            prepared.join("coordination.yaml"),
            "python_engine_read_enabled: false\nrecovery_max_retries: 5\n",
        )
        .unwrap();
        // The project has no settings yet: its absence is committed.
        let (absent, _) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(absent.python_engine_read_enabled);
        // The prepared directory moves into place; its file keeps its older stamps.
        std::fs::rename(&prepared, dir.path().join(".refact")).unwrap();
        let (settings, _) = COORDINATION_REVISION
            .scope(stamped(1), python_coordination_for_project(dir.path()))
            .await
            .unwrap();
        assert!(
            !settings.python_engine_read_enabled,
            "a deny moved into place was ignored"
        );
        assert_eq!(settings.recovery_max_retries, 5);
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn an_absent_file_never_seeds_the_python_switches() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        // Catalog and prompt warm-up read the project while it has no file.
        coordination_for_project(dir.path()).await.unwrap();
        assert!(python_coordination_for_project(dir.path())
            .await
            .unwrap()
            .1
            .is_none());
        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        assert!(
            python_coordination_for_project(dir.path()).await.is_err(),
            "an absent file seeded the Python switches"
        );

        // A deleted file ends what it last held.
        let path =
            write_project_coordination(dir.path(), "python_engine_read_enabled: false\n").await;
        assert!(
            !python_coordination_for_project(dir.path())
                .await
                .unwrap()
                .0
                .python_engine_read_enabled
        );
        tokio::fs::remove_file(&path).await.unwrap();
        coordination_for_project(dir.path()).await.unwrap();
        write_project_coordination(dir.path(), "python_engine_read_enabled: maybe\n").await;
        assert!(
            python_coordination_for_project(dir.path()).await.is_err(),
            "a deleted file's old content came back"
        );
        reset_for_test();
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn other_project_readers_stay_fail_closed_after_a_valid_file() {
        reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        write_project_coordination(
            dir.path(),
            "python_engine_read_enabled: false\nrecovery_max_retries: 4\nlaunch_source_bytes: 4096\n",
        )
        .await;
        assert_eq!(
            coordination_for_project(dir.path())
                .await
                .unwrap()
                .launch_source_bytes,
            4096
        );
        write_project_coordination(dir.path(), "launch_source_bytes: 0\n").await;
        assert!(
            coordination_for_project(dir.path()).await.is_err(),
            "a launch limit fell back to the last valid file"
        );
        // Only the decided Python paths keep the exact file's last valid value.
        let (settings, notice) = python_coordination_for_project(dir.path()).await.unwrap();
        assert!(!settings.python_engine_read_enabled);
        assert_eq!(settings.recovery_max_retries, 4);
        assert!(notice.is_some_and(|notice| notice.contains("last valid")));
        reset_for_test();
    }

    /// Every crate-backed limit, tweaked away from its default so a stale
    /// installer cannot pass by accident.
    fn tweaked() -> TrajectoryRuntimeSettings {
        TrajectoryRuntimeSettings {
            pp_max_tool_budget_tokens: 262_144,
            pp_max_per_file_budget_tokens: 65_536,
            pp_max_line_length_chars: 4_096,
            tool_max_line_chars: 2_048,
            pp_tokens_for_text_percent: 42,
            git_intel_max_commits: 1_234,
            git_intel_deep_walk_limit: 23_456,
            git_intel_max_files_per_commit_cochange: 321,
            git_intel_max_files_per_commit_entropy: 77,
            codegraph_dead_code_max_results: 654,
            codegraph_exec_flow_max_nodes: 987,
            coordination: CoordinationSettings {
                max_work_views: 512,
                lock_timeout_secs: 17,
                ..CoordinationSettings::default()
            },
            ..TrajectoryRuntimeSettings::default()
        }
    }

    fn assert_crate_limits_match(settings: &TrajectoryRuntimeSettings) {
        let pp = refact_postprocessing::config::limits();
        assert_eq!(
            pp.max_tool_budget_tokens,
            settings.pp_max_tool_budget_tokens
        );
        assert_eq!(
            pp.max_per_file_budget_tokens,
            settings.pp_max_per_file_budget_tokens
        );
        assert_eq!(pp.max_line_length_chars, settings.pp_max_line_length_chars);
        assert_eq!(pp.tool_max_line_chars, settings.tool_max_line_chars);
        assert_eq!(
            pp.tokens_for_text_percent,
            settings.pp_tokens_for_text_percent
        );

        let git = refact_git_intel::config::limits();
        assert_eq!(git.max_commits, settings.git_intel_max_commits);
        assert_eq!(git.deep_walk_limit, settings.git_intel_deep_walk_limit);
        assert_eq!(
            git.max_files_per_commit_for_cochange,
            settings.git_intel_max_files_per_commit_cochange
        );
        assert_eq!(
            git.max_files_per_commit_for_entropy,
            settings.git_intel_max_files_per_commit_entropy
        );

        let cg = refact_codegraph::config::limits();
        assert_eq!(
            cg.dead_code_max_results,
            settings.codegraph_dead_code_max_results
        );
        assert_eq!(
            cg.exec_flow_max_nodes,
            settings.codegraph_exec_flow_max_nodes
        );
    }

    #[test]
    #[serial(runtime_settings)]
    fn install_startup_propagates_every_crate_backed_limit() {
        let settings = tweaked();
        assert!(validate(&settings).is_ok());
        install_startup(settings.clone());
        assert_crate_limits_match(&settings);
        assert_eq!(
            current().pp_max_tool_budget_tokens,
            settings.pp_max_tool_budget_tokens
        );
        reset_for_test();
    }

    #[test]
    #[serial(runtime_settings)]
    fn install_live_propagates_every_crate_backed_limit_without_restart() {
        reset_for_test();
        let settings = tweaked();
        install_live(&settings);
        assert_crate_limits_match(&settings);
        // None of the new limits are carved out as restart-required, so the
        // active snapshot must reflect them immediately.
        assert_eq!(current(), settings);
        reset_for_test();
    }

    #[test]
    fn old_yaml_without_new_keys_loads_with_new_defaults() {
        let legacy = "\
internal_traces_keep_per_folder: 25
session_idle_timeout_secs: 120
max_queue_size: 7
";
        let loaded: TrajectoryRuntimeSettings = serde_yaml::from_str(legacy).unwrap();
        let defaults = TrajectoryRuntimeSettings::default();
        assert_eq!(loaded.internal_traces_keep_per_folder, 25);
        assert_eq!(loaded.session_idle_timeout_secs, 120);
        assert_eq!(loaded.max_queue_size, 7);
        assert_eq!(
            loaded.pp_max_tool_budget_tokens,
            defaults.pp_max_tool_budget_tokens
        );
        assert_eq!(loaded.git_intel_max_commits, defaults.git_intel_max_commits);
        assert_eq!(
            loaded.codegraph_exec_flow_max_nodes,
            defaults.codegraph_exec_flow_max_nodes
        );
        assert_eq!(loaded.cat_max_input_paths, defaults.cat_max_input_paths);
        assert!(validate(&loaded).is_ok());
    }

    #[test]
    fn legacy_yaml_with_retired_parallel_tool_cap_loads_and_drops_it() {
        for legacy_value in ["null", "0", "4", "99999999"] {
            let legacy = format!(
                "max_queue_size: 7\nmax_parallel_tools: {legacy_value}\nmax_images_per_message: 9\n"
            );
            let loaded = parse_persisted(legacy.as_bytes()).unwrap();
            assert_eq!(loaded.max_queue_size, 7);
            assert_eq!(loaded.max_images_per_message, 9);
            let rendered = serde_yaml::to_value(&loaded).unwrap();
            let mapping = rendered.as_mapping().unwrap();
            assert!(!mapping.contains_key(serde_yaml::Value::String("max_parallel_tools".into())));
            assert!(mapping.contains_key(serde_yaml::Value::String("max_queue_size".into())));
        }
    }

    #[test]
    fn retired_execution_caps_are_ignored_and_not_advertised_or_persisted() {
        let keys = [
            "max_active_engine",
            "max_active_project",
            "max_active_root",
            "max_pending",
            "max_outstanding",
            "agent_wait_max_ms",
            "agent_wait_max_agents",
        ];
        let mut raw = serde_yaml::Mapping::new();
        for key in keys {
            raw.insert(
                serde_yaml::Value::String(key.into()),
                serde_yaml::Value::from(1),
            );
        }
        let input = serde_yaml::to_string(&serde_yaml::Mapping::from_iter([(
            serde_yaml::Value::String("coordination".into()),
            serde_yaml::Value::Mapping(raw),
        )]))
        .unwrap();
        let loaded = parse_persisted(input.as_bytes()).unwrap();
        assert_eq!(loaded.coordination.max_active_engine, usize::MAX);
        assert_eq!(loaded.coordination.max_pending, usize::MAX);
        let persisted = serde_json::to_value(&loaded.coordination).unwrap();
        for key in keys {
            assert!(persisted.get(key).is_none(), "{key} persisted");
            assert!(!coordination_field_bounds()
                .iter()
                .any(|bound| bound.name == key));
        }
        let overrides =
            CoordinationOverride::from_iter(keys.map(|key| (key.into(), serde_json::json!(1))));
        assert!(normalize_coordination_override(overrides)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn the_bounds_table_covers_exactly_the_serialized_coordination_leaves() {
        let rendered = serde_json::to_value(CoordinationSettings::default()).unwrap();
        let serialized: std::collections::BTreeSet<String> =
            rendered.as_object().unwrap().keys().cloned().collect();
        let bounded: std::collections::BTreeSet<String> = coordination_field_bounds()
            .iter()
            .map(|bound| bound.name.to_string())
            .collect();
        let unregistered: Vec<&String> = serialized.difference(&bounded).collect();
        assert!(
            unregistered.is_empty(),
            "coordination settings absent from COORDINATION_FIELD_BOUNDS: {unregistered:?}"
        );
        let unknown: Vec<&String> = bounded.difference(&serialized).collect();
        assert!(
            unknown.is_empty(),
            "COORDINATION_FIELD_BOUNDS names fields CoordinationSettings no longer has: {unknown:?}"
        );
        for bound in coordination_field_bounds() {
            match (bound.minimum, bound.maximum) {
                (Some(minimum), Some(maximum)) => {
                    assert!(matches!(bound.value_type, "integer" | "integer_map"));
                    assert!(minimum <= maximum, "{} has an empty range", bound.name);
                    assert!(bound.allowed.is_none());
                }
                _ => match bound.value_type {
                    "string_enum" => assert!(
                        bound.allowed.is_some_and(|allowed| !allowed.is_empty()),
                        "{} publishes no accepted values",
                        bound.name
                    ),
                    other => assert_eq!(other, "boolean"),
                },
            }
        }
    }

    #[test]
    fn a_priority_class_outside_the_published_ladder_is_refused() {
        let rendered = serde_json::to_value(CoordinationSettings::default()).unwrap();
        assert_eq!(rendered["default_priority"], "normal");
        for rejected in [
            serde_json::json!("urgent"),
            serde_json::json!("Normal"),
            serde_json::json!(1),
        ] {
            let error = normalize_coordination_override(CoordinationOverride::from([(
                "default_priority".to_string(),
                rejected.clone(),
            )]))
            .unwrap_err();
            assert!(
                error.contains("coordination.default_priority") && error.contains("user_blocking"),
                "unexpected error for {rejected}: {error}"
            );
        }
        let accepted = resolve_coordination(
            &CoordinationSettings::default(),
            &CoordinationOverride::from([(
                "default_priority".to_string(),
                serde_json::json!("user_blocking"),
            )]),
        )
        .unwrap();
        assert_eq!(
            accepted.default_priority,
            refact_work_core::WorkPriority::UserBlocking
        );
    }

    #[test]
    fn every_coordination_store_setting_is_bounded_and_rejects_out_of_range_values() {
        for (name, below, above) in [
            ("store_busy_timeout_ms", 0u64, 600_001u64),
            ("store_max_engine_instances", 0, 100_001),
            ("store_max_run_intents", 0, 4_000_001),
            ("store_max_queued_work", 0, 4_000_001),
            ("store_max_leases", 0, 4_000_001),
            ("store_max_outbox_messages", 0, 4_000_001),
            ("store_max_activity_observations", 0, 16_000_001),
        ] {
            let bound = coordination_field_bounds()
                .iter()
                .find(|bound| bound.name == name)
                .unwrap_or_else(|| panic!("{name} is missing from the coordination bounds table"));
            assert_eq!(bound.value_type, "integer");
            for value in [below, above] {
                let overrides =
                    CoordinationOverride::from([(name.to_string(), serde_json::json!(value))]);
                let error = normalize_coordination_override(overrides).unwrap_err();
                assert!(error.contains(name), "unexpected error: {error}");
            }
        }
        let flag = coordination_field_bounds()
            .iter()
            .find(|bound| bound.name == "store_allow_non_local_filesystem")
            .unwrap();
        assert_eq!(flag.value_type, "boolean");
        assert!(
            normalize_coordination_override(CoordinationOverride::from([(
                "store_allow_non_local_filesystem".to_string(),
                serde_json::json!(7)
            )]))
            .is_err()
        );

        let resolved = resolve_coordination(
            &CoordinationSettings::default(),
            &CoordinationOverride::from([
                ("store_max_leases".to_string(), serde_json::json!(4_096)),
                (
                    "store_allow_non_local_filesystem".to_string(),
                    serde_json::json!(true),
                ),
            ]),
        )
        .unwrap();
        assert_eq!(resolved.store_max_leases, 4_096);
        assert!(resolved.store_allow_non_local_filesystem);
    }

    #[test]
    fn out_of_range_and_invariant_violating_coordination_values_are_rejected() {
        let mut settings = TrajectoryRuntimeSettings::default();
        settings.coordination.max_subchat_depth = 0;
        let error = validate(&settings).unwrap_err();
        assert!(
            error.contains("coordination.max_subchat_depth"),
            "unexpected error: {error}"
        );

        let mut relational = TrajectoryRuntimeSettings::default();
        relational.coordination.max_active_project = 64;
        relational.coordination.max_active_engine = 32;
        let error = validate(&relational).unwrap_err();
        assert!(
            error.contains("max_active_project"),
            "unexpected error: {error}"
        );

        let mut too_big = TrajectoryRuntimeSettings::default();
        too_big.coordination.capsule_max_rows = 100_000;
        assert!(validate(&too_big).is_err());
    }

    #[test]
    fn a_sparse_project_override_resolves_over_the_global_settings() {
        let global = CoordinationSettings {
            capsule_max_rows: 24,
            ..CoordinationSettings::default()
        };
        let mut overrides = CoordinationOverride::new();
        overrides.insert("capsule_max_rows".to_string(), serde_json::json!(8));
        overrides.insert("auto_inject_enabled".to_string(), serde_json::json!(false));

        let resolved = resolve_coordination(&global, &overrides).unwrap();
        assert_eq!(resolved.capsule_max_rows, 8);
        assert!(!resolved.auto_inject_enabled);
        assert_eq!(resolved.max_active_engine, global.max_active_engine);
        assert_eq!(resolved.max_pending, global.max_pending);

        let view = coordination_effective_view(&global, &overrides).unwrap();
        let capsule = view
            .iter()
            .find(|field| field.name == "capsule_max_rows")
            .unwrap();
        assert_eq!(capsule.value, serde_json::json!(8));
        assert_eq!(capsule.global_value, serde_json::json!(24));
        assert_eq!(capsule.source, CoordinationValueSource::Project);
        assert!(!capsule.inherited);

        let engine = view
            .iter()
            .find(|field| field.name == "max_subchat_depth")
            .unwrap();
        assert_eq!(engine.source, CoordinationValueSource::Global);
        assert!(engine.inherited);
        assert_eq!(view.len(), coordination_field_bounds().len());
    }

    #[test]
    fn project_overrides_cannot_introduce_unknown_or_out_of_range_values() {
        let mut unknown = CoordinationOverride::new();
        unknown.insert("not_a_setting".to_string(), serde_json::json!(1));
        let error = normalize_coordination_override(unknown).unwrap_err();
        assert!(error.contains("not_a_setting"), "unexpected error: {error}");

        let mut widened = CoordinationOverride::new();
        widened.insert(
            "max_subchat_depth".to_string(),
            serde_json::json!(1_000_000),
        );
        let error = normalize_coordination_override(widened).unwrap_err();
        assert!(
            error.contains("coordination.max_subchat_depth"),
            "unexpected error: {error}"
        );

        let mut wrong_type = CoordinationOverride::new();
        wrong_type.insert("enabled".to_string(), serde_json::json!(3));
        assert!(normalize_coordination_override(wrong_type).is_err());

        let mut breaks_invariant = CoordinationOverride::new();
        breaks_invariant.insert("overview_default_rows".to_string(), serde_json::json!(900));
        let error =
            resolve_coordination(&CoordinationSettings::default(), &breaks_invariant).unwrap_err();
        assert!(
            error.contains("overview_default_rows"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn root_weights_are_validated_in_global_and_sparse_project_settings() {
        let mut settings = CoordinationSettings::default();
        settings.root_weights.insert("root".into(), 2);
        validate_coordination(&settings).unwrap();
        let overrides =
            CoordinationOverride::from([("root_weights".into(), serde_json::json!({"other": 3}))]);
        let resolved = resolve_coordination(&settings, &overrides).unwrap();
        assert_eq!(resolved.root_quantum("other"), 3);
        assert_eq!(resolved.root_quantum("root"), 1);
        for value in [
            serde_json::json!({"root": 0}),
            serde_json::json!({"root": 1025}),
            serde_json::json!([]),
            serde_json::json!({"root": "2"}),
        ] {
            assert!(
                normalize_coordination_override(CoordinationOverride::from([(
                    "root_weights".into(),
                    value
                )]))
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn a_missing_or_empty_project_override_file_reads_as_no_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = project_coordination_path(dir.path());
        assert!(load_project_coordination_override(&path)
            .await
            .unwrap()
            .is_empty());

        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, "").await.unwrap();
        assert!(load_project_coordination_override(&path)
            .await
            .unwrap()
            .is_empty());

        tokio::fs::write(&path, "capsule_max_rows: 8\n")
            .await
            .unwrap();
        let loaded = load_project_coordination_override(&path).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["capsule_max_rows"], serde_json::json!(8));

        tokio::fs::write(&path, "capsule_max_rows: 100000\n")
            .await
            .unwrap();
        assert!(load_project_coordination_override(&path).await.is_err());
    }

    #[test]
    #[serial(runtime_settings)]
    fn coordination_settings_reach_the_crate_snapshot_live() {
        reset_for_test();
        assert_eq!(
            refact_work_core::coordination_settings(),
            CoordinationSettings::default()
        );
        let settings = tweaked();
        install_live(&settings);
        assert_eq!(
            refact_work_core::coordination_settings(),
            settings.coordination
        );
        assert_eq!(current().coordination, settings.coordination);
        reset_for_test();
        assert_eq!(
            refact_work_core::coordination_settings(),
            CoordinationSettings::default()
        );
    }
}
