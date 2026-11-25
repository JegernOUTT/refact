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
    coordination_bool("python_tool_enabled"),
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
    LazyLock::new(|| tokio::sync::watch::channel((
        refact_chat_api::stream_total_timeout(), refact_chat_api::stream_idle_timeout(),
    )).0);

pub(crate) fn subscribe_stream_timeouts() -> tokio::sync::watch::Receiver<(Duration, Duration)> {
    STREAM_TIMEOUTS.subscribe()
}

fn publish_stream_timeouts(settings: &TrajectoryRuntimeSettings) {
    STREAM_TIMEOUTS.send_if_modified(|current| {
        let new = (Duration::from_secs(settings.stream_total_timeout_secs), Duration::from_secs(settings.stream_idle_timeout_secs));
        if *current == new { return false; }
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

#[cfg(test)]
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

/// Resolve live global settings and the selected project's sparse overrides.
pub async fn effective_recovery_policy(
    project_root: Option<&Path>,
) -> Result<
    (
        refact_core::recovery::RecoveryPolicy,
        refact_core::recovery::RecoveryPolicySource,
    ),
    String,
> {
    use refact_core::recovery::{RecoveryMode, RecoveryPolicy, RecoveryPolicySource};
    let global = current().coordination;
    let overrides = match project_root {
        Some(root) => load_project_coordination_override(&project_coordination_path(root)).await?,
        None => CoordinationOverride::new(),
    };
    let project_policy = [
        "recovery_auto_retry_enabled",
        "recovery_max_retries",
        "recovery_delay_ms",
        "recovery_total_timeout_ms",
    ]
    .iter()
    .any(|key| overrides.contains_key(*key));
    let settings = resolve_coordination(&global, &overrides)?;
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

pub async fn coordination_for_project(project_root: &Path) -> Result<CoordinationSettings, String> {
    let overrides = load_project_coordination_override(&project_coordination_path(project_root))
        .await
        .map_err(|_| "project coordination settings unavailable")?;
    resolve_coordination(&current().coordination, &overrides)
        .map_err(|_| "project coordination settings invalid".to_string())
}

pub async fn load_project_coordination_override(
    path: &Path,
) -> Result<CoordinationOverride, String> {
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CoordinationOverride::new())
        }
        Err(error) => {
            return Err(format!(
                "cannot read coordination overrides {}: {error}",
                path.display()
            ))
        }
    };
    if raw.trim().is_empty() {
        return Ok(CoordinationOverride::new());
    }
    let parsed: CoordinationOverride = serde_yaml::from_str(&raw).map_err(|error| {
        format!(
            "invalid coordination overrides in {}: {error}",
            path.display()
        )
    })?;
    normalize_coordination_override(parsed)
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
    "python_tool_enabled",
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

    #[test]
    fn coordination_field_bounds_include_python_fields() {
        let flag = coordination_field_bounds()
            .iter()
            .find(|bound| bound.name == "python_tool_enabled")
            .unwrap();
        assert_eq!(flag.value_type, "boolean");
        assert_eq!((flag.minimum, flag.maximum), (None, None));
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
        let global = CoordinationSettings::default();
        let overrides: CoordinationOverride =
            serde_yaml::from_str("python_tool_enabled: false\n").unwrap();
        let resolved = resolve_coordination(&global, &overrides).unwrap();
        let mut expected = serde_json::to_value(&global).unwrap();
        expected["python_tool_enabled"] = serde_json::json!(false);
        assert_eq!(serde_json::to_value(resolved).unwrap(), expected);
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
