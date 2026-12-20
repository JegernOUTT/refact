import {
  isPythonRunUpdate,
  normalizePythonCallRecord,
  normalizePythonDisplay,
  normalizePythonDisplays,
  normalizePythonApprovalRequest,
  isPythonApprovalDecisionKind,
  isPythonRunSnapshot,
  type PythonRunUpdate,
  type PythonApprovalRequest,
  type PythonApprovalDecisionKind,
  type PythonRunSnapshot,
} from "./types";
import type {
  BackgroundAgentSummary,
  ChatMessage,
  MessageAuthor,
  HandoffGap,
  HandoffGapCategory,
  HandoffReport,
  GoalSnapshot,
  PendingQuestionSet,
  GoalStatus,
} from "./types";
import type { Usage } from "./chat";
import type { ExecStatus } from "./exec";
import type { WorktreeMeta } from "./worktrees";

export type SessionState =
  | "idle"
  | "generating"
  | "executing_tools"
  | "paused"
  | "waiting_ide"
  | "waiting_user_input"
  | "interrupted"
  | "completed"
  | "error";

export type BoardInterruption = {
  condition: string;
  expected?: string | null;
  actual?: string | null;
  owner_chat_id?: string | null;
  at?: string | null;
};

export type CompressionPhase =
  | "checking"
  | "running"
  | "applied"
  | "skipped"
  | "failed";

export type CompressionReason =
  | "auto_compact_disabled"
  | "session_compaction_disabled"
  | "max_attempts_reached"
  | "pending_tool_calls"
  | "no_eligible_segment"
  | "effective_context_unknown"
  | "provider_length_stop"
  | "context_length_stop"
  | "pressure_low"
  | "insufficient_savings"
  | "no_summary_model"
  | "input_too_large"
  | "transient_failure"
  | "source_changed"
  | "pre_compact_denied";

export type RecoveryPolicy = {
  mode: "off" | "transient";
  max_retries: number;
  delay_ms: number;
  total_timeout_ms: number;
};
export type RecoveryPolicyOverrides = {
  [K in keyof RecoveryPolicy]?: RecoveryPolicy[K] | null;
};
export type RecoveryError = {
  category: string;
  title: string;
  explanation: string;
  suggested_action: string;
  is_retryable: boolean;
  raw_error: string;
};
export type RecoveryRecord = {
  operation_id: string;
  run_id: string;
  revision: number;
  state:
    | "waiting"
    | "attempting"
    | "needs_action"
    | "exhausted"
    | "cancelled"
    | "succeeded";
  policy: RecoveryPolicy;
  policy_source: "global" | "project" | "thread";
  manual: boolean;
  retries_used: number;
  latest_error: RecoveryError;
  next_retry_at_ms?: number | null;
  deadline_at_ms?: number | null;
  terminal_reason?: string | null;
  attempts: {
    at_ms: number;
    retry_number: number;
    error?: RecoveryError | null;
    outcome: string;
  }[];
};

export function isRecoveryRecord(value: unknown): value is RecoveryRecord {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const v = value as Record<string, unknown>;
  const p = v.policy;
  const e = v.latest_error;
  if (!p || typeof p !== "object" || !e || typeof e !== "object") return false;
  const policy = p as Record<string, unknown>;
  const error = e as Record<string, unknown>;
  const nonnegative = (x: unknown) =>
    typeof x === "number" && Number.isSafeInteger(x) && x >= 0;
  const validError = (x: unknown) => {
    if (!x || typeof x !== "object") return false;
    const e = x as Record<string, unknown>;
    return (
      typeof e.category === "string" &&
      typeof e.title === "string" &&
      typeof e.explanation === "string" &&
      typeof e.suggested_action === "string" &&
      typeof e.is_retryable === "boolean" &&
      typeof e.raw_error === "string"
    );
  };
  const optionalTime = (x: unknown) =>
    x == null || (typeof x === "number" && Number.isFinite(x));
  return (
    typeof v.operation_id === "string" &&
    typeof v.run_id === "string" &&
    nonnegative(v.revision) &&
    [
      "waiting",
      "attempting",
      "needs_action",
      "exhausted",
      "cancelled",
      "succeeded",
    ].includes(String(v.state)) &&
    ["global", "project", "thread"].includes(String(v.policy_source)) &&
    typeof v.manual === "boolean" &&
    nonnegative(v.retries_used) &&
    (policy.mode === "off" || policy.mode === "transient") &&
    nonnegative(policy.max_retries) &&
    nonnegative(policy.delay_ms) &&
    nonnegative(policy.total_timeout_ms) &&
    typeof error.category === "string" &&
    typeof error.title === "string" &&
    typeof error.explanation === "string" &&
    typeof error.suggested_action === "string" &&
    typeof error.is_retryable === "boolean" &&
    typeof error.raw_error === "string" &&
    optionalTime(v.next_retry_at_ms) &&
    optionalTime(v.deadline_at_ms) &&
    (v.terminal_reason == null || typeof v.terminal_reason === "string") &&
    Array.isArray(v.attempts) &&
    v.attempts.every(
      (attempt: unknown) =>
        !!attempt &&
        typeof attempt === "object" &&
        nonnegative((attempt as Record<string, unknown>).at_ms) &&
        nonnegative((attempt as Record<string, unknown>).retry_number) &&
        typeof (attempt as Record<string, unknown>).outcome === "string" &&
        ((attempt as Record<string, unknown>).error == null ||
          validError((attempt as Record<string, unknown>).error)),
    )
  );
}

export type ReviewReadiness =
  | {
      status: "pending";
      turn_nonce: string;
      receipt: import("./toolJobs").ToolJobReceipt;
    }
  | { status: "ready" | "unavailable"; turn_nonce: string };

export type ThreadParams = {
  review_readiness?: ReviewReadiness | null;
  recovery_policy?: RecoveryPolicyOverrides | null;
  app_workspace?: unknown;
  id: string;
  title: string;
  model: string;
  mode: string;
  tool_use: string;
  boost_reasoning?: boolean;
  context_tokens_cap: number | null;
  auto_compression_cap?: number | null;
  include_project_info: boolean;
  is_title_generated: boolean;
  use_compression?: boolean;
  auto_approve_editing_tools?: boolean;
  auto_approve_dangerous_commands?: boolean;
  reasoning_effort?: string | null;
  thinking_budget?: number | null;
  temperature?: number | null;
  frequency_penalty?: number | null;
  max_tokens?: number | null;
  top_p?: number | null;
  generation_baseline?:
    | import("./chatCommands").EffectiveGenerationSettings
    | null;
  parallel_tool_calls?: boolean | null;
  task_meta?: {
    task_id: string;
    role: string;
    agent_id?: string;
    card_id?: string;
  };

  previous_response_id?: string;
  auto_enrichment_enabled?: boolean | null;
  code_mode_enabled?: boolean | null;
  auto_compact_enabled?: boolean | null;
  reactive_compact_attempts?: number | null;
  worktree?: WorktreeMeta | null;
  parent_id?: string | null;
  link_type?: string | null;
  root_chat_id?: string | null;
};

export type PauseReason = {
  type: string;
  tool_name: string;
  command: string;
  rule: string;
  tool_call_id: string;
  integr_config_path: string | null;
};

/** Delivery placement for a queued item: A (preempt), B (append), C (when idle). */
export type PushMode = "preempt" | "append" | "when_idle";

export type QueuedEvent = {
  subkind?: string;
  source?: string;
  payload?: unknown;
};

export type QueuedItem = {
  author?: MessageAuthor;
  client_request_id: string;
  priority: boolean;
  command_type: string;
  preview: string;
  content?: string;
  push?: PushMode;
  source?: string;
  event?: QueuedEvent;
  enqueued_at_ms?: number;
};

export function isPushMode(value: unknown): value is PushMode {
  return value === "preempt" || value === "append" || value === "when_idle";
}

export type CodeModeStatus = { active: boolean; reason: string | null };

export type RuntimeState = {
  python_runs?: PythonRunSnapshot[];
  python_approvals?: PythonApprovalRequest[];
  code_mode?: CodeModeStatus | null;
  recovery?: RecoveryRecord | null;
  waiting_interruptible?: boolean;
  state: SessionState;
  paused: boolean;
  error: string | null;
  interruption?: BoardInterruption | null;
  queue_size: number;
  goal_active?: boolean;
  goal_status?: GoalStatus | null;
  goal_turns_used?: number;
  goal_tokens_used?: number;
  goal_no_progress_turns?: number;
  pause_reasons: PauseReason[];
  queued_items: QueuedItem[];
  is_compressing?: boolean;
  compression_phase?: CompressionPhase | null;
  compression_reason?: CompressionReason | null;
};

type BackgroundAgentSummaryWithDefaults = Omit<
  BackgroundAgentSummary,
  | "target_files"
  | "edited_files"
  | "step_count"
  | "change_seq"
  | "model"
  | "model_type"
  | "current_tool"
  | "goal_summary"
  | "plan_present"
  | "worktree_branch"
  | "merge_status"
  | "pending_questions"
  | "questions"
  | "tokens_used"
  | "cost_usd"
  | "title"
  | "deliverable"
  | "deliverable_status"
  | "handoff"
> & {
  target_files?: unknown;
  edited_files?: unknown;
  step_count?: unknown;
  change_seq?: unknown;
  model?: unknown;
  model_type?: unknown;
  current_tool?: unknown;
  goal_summary?: unknown;
  plan_present?: unknown;
  worktree_branch?: unknown;
  merge_status?: unknown;
  pending_questions?: unknown;
  questions?: unknown;
  tokens_used?: unknown;
  cost_usd?: unknown;
  title?: unknown;
  deliverable?: unknown;
  deliverable_status?: unknown;
  handoff?: unknown;
};

export type BackgroundAgentSummaryWire =
  | BackgroundAgentSummaryWithDefaults
  | BackgroundAgentSummaryCamelCase;

type BackgroundAgentSummaryCamelCase = {
  agentId: string;
  parentChatId: string;
  childChatId: string | null;
  kind: BackgroundAgentSummary["kind"];
  status: BackgroundAgentSummary["status"];
  title?: unknown;
  progress: string | null;
  stepCount?: number | null;
  lastActivity: string | null;
  targetFiles?: string[] | null;
  editedFiles?: string[] | null;
  diffSummary: string | null;
  conflictSummary: string | null;
  resultSummary: string | null;
  error: string | null;
  startedAt: string | null;
  finishedAt: string | null;
  changeSeq?: number | null;
  model?: string | null;
  modelType?: string | null;
  currentTool?: string | null;
  goalSummary?: string | null;
  planPresent?: boolean;
  worktreeBranch?: string | null;
  mergeStatus?: string | null;
  pendingQuestions?: number;
  questions?: unknown;
  tokensUsed?: number;
  costUsd?: number | null;
  deliverable?: unknown;
  deliverableStatus?: unknown;
  handoff?: unknown;
};

export type DeltaOp =
  | { op: "append_content"; text: string }
  | { op: "append_reasoning"; text: string }
  | { op: "set_reasoning"; text: string }
  | { op: "set_tool_calls"; tool_calls: unknown[] }
  | { op: "set_thinking_blocks"; blocks: unknown[] }
  | { op: "add_citation"; citation: unknown }
  | { op: "add_server_content_block"; block: unknown }
  | { op: "set_usage"; usage: unknown }
  | { op: "merge_extra"; extra: Record<string, unknown> };

export type ExecProcessSpawn = {
  process_id: string;
  command_preview: string;
  mode: "foreground" | "background" | "service" | "interactive";
  tty: boolean;
  status: ExecStatus;
  started_at: number;
};

const TURN_PROGRESS_STAGES = [
  "queued",
  "preparing",
  "waiting_for_startup_model",
  "explicit_context",
  "automatic_enrichment",
  "privacy",
  "hooks",
  "provider",
  "first_output",
  "completed",
  "failed",
  "cancelled",
  "blocked",
] as const;

export type TurnProgressStage = (typeof TURN_PROGRESS_STAGES)[number];

export type TurnProgress = {
  version: 1;
  turn_id: number;
  stage: TurnProgressStage;
};

function isTurnProgress(value: unknown): value is TurnProgress {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const { stage, turn_id, version } = value as Record<string, unknown>;
  return (
    Object.keys(value).length === 3 &&
    version === 1 &&
    typeof turn_id === "number" &&
    Number.isInteger(turn_id) &&
    turn_id > 0 &&
    turn_id <= 0xffff_ffff &&
    TURN_PROGRESS_STAGES.some((knownStage) => stage === knownStage)
  );
}

export type EventEnvelope =
  | {
      chat_id: string;
      seq: string;
      type: "python_run_update";
      tool_call_id: string;
      run_id: string;
      update: PythonRunUpdate;
    }
  | {
      chat_id: string;
      seq: string;
      type: "python_approval_requested";
      request: PythonApprovalRequest;
    }
  | {
      chat_id: string;
      seq: string;
      type: "python_approval_resolved";
      request_id: string;
      decision: PythonApprovalDecisionKind;
    }
  | {
      chat_id: string;
      seq: string;
      type: "recovery_updated";
      recovery: RecoveryRecord | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "turn_progress_updated";
      turn_progress: TurnProgress;
    }
  | {
      chat_id: string;
      seq: string;
      type: "feed_updated";
      /** The changed feed, or empty when any automation state may have changed. */
      id: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "snapshot";
      thread: ThreadParams;
      runtime: RuntimeState;
      messages: ChatMessage[];
      background_agents: BackgroundAgentSummary[];
      settings_revision?: string;
      engine_instance_id?: string;
      history?: ChatHistoryCursor;
      context_rebuild_reason?: ContextRebuildReason | null;
      snapshot_chunked?: boolean;
      chunk_count?: number;
      message_count?: number;
      turn_progress?: TurnProgress;
      pending_questions?: PendingQuestionSet[];
      app_workspace?:
        | import("../../features/Apps/appWorkspace").AppWorkspace
        | null;
      goal?: GoalSnapshot | null;
      browser?: {
        runtime_id: string;
        connected: boolean;
        active_tab?: string | null;
        url?: string | null;
        title?: string | null;
        tabs?: { tab_id: string; url: string; title: string }[];
      } | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "snapshot_chunk";
      chunk_index: number;
      chunk_count: number;
      messages: ChatMessage[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "snapshot_end";
      chunk_count: number;
      message_count: number;
    }
  | {
      chat_id: string;
      seq: string;
      type: "background_agent_updated";
      agent: BackgroundAgentSummary;
    }
  | {
      chat_id: string;
      seq: string;
      type: "exec_process_spawned";
      process: ExecProcessSpawn;
    }
  | {
      chat_id: string;
      seq: string;
      type: "thread_updated";
      settings_revision?: string;
      code_mode_enabled?: boolean | null;
      worktree?: WorktreeMeta | null;
      [key: string]: unknown;
    }
  | {
      chat_id: string;
      seq: string;
      type: "message_added";
      message: ChatMessage;
      index: number;
      history_revision?: string;
      context_rebuild_reason?: ContextRebuildReason | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "process_completed";
      process_id: string;
      status: string;
      exit_code: number | null;
      short_description: string;
      mode: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "message_updated";
      message_id: string;
      message: ChatMessage;
      index?: number;
      history_revision?: string;
      context_rebuild_reason?: ContextRebuildReason | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "message_removed";
      message_id: string;
      history_revision?: string;
      context_rebuild_reason?: ContextRebuildReason | null;
      index?: number;
    }
  | {
      chat_id: string;
      seq: string;
      type: "messages_truncated";
      from_index: number;
      history_revision?: string;
      context_rebuild_reason?: ContextRebuildReason | null;
      usage_before?: Usage;
    }
  | {
      chat_id: string;
      seq: string;
      type: "stream_started";
      message_id: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "stream_delta";
      message_id: string;
      ops: DeltaOp[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "stream_finished";
      message_id: string;
      finish_reason: string | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "pause_required";
      reasons: PauseReason[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "pause_cleared";
    }
  | {
      chat_id: string;
      seq: string;
      type: "ide_tool_required";
      tool_call_id: string;
      tool_name: string;
      args: unknown;
    }
  | {
      chat_id: string;
      seq: string;
      type: "subchat_update";
      tool_call_id: string;
      subchat_id: string;
      attached_files?: string[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "ack";
      client_request_id: string;
      accepted: boolean;
      result: unknown;
    }
  | {
      chat_id: string;
      seq: string;
      type: "queue_updated";
      queue_size: number;
      queued_items: QueuedItem[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "runtime_updated";
      code_mode?: CodeModeStatus | null;
      waiting_interruptible?: boolean;
      state: string;
      error?: string;
      interruption?: BoardInterruption | null;
      goal_active?: boolean;
      goal_status?: GoalStatus | null;
      goal_turns_used?: number;
      goal_tokens_used?: number;
      goal_no_progress_turns?: number;
      goal_projection?: { goal: GoalSnapshot | null };
      is_compressing?: boolean;
      compression_phase?: CompressionPhase | null;
      compression_reason?: CompressionReason | null;
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_context_oversize";
      total_bytes: number;
      action_count: number;
      action_bytes: number;
      console_count: number;
      console_bytes: number;
      network_count: number;
      network_bytes: number;
      mutation_bytes: number;
      pending_message_id: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_frame";
      tab_id: string;
      mime: string;
      data: string;
      diff_boxes?: { x: number; y: number; width: number; height: number }[];
      changed_text?: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_status";
      runtime_id: string;
      connected: boolean;
      active_tab?: string | null;
      url?: string | null;
      title?: string | null;
      tabs?: { tab_id: string; url: string; title: string }[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_closed";
      runtime_id: string;
      reason: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_timeline";
      events: {
        timestamp: string;
        source: string;
        type: string;
        summary: string;
        details?: Record<string, unknown>;
      }[];
    }
  | {
      chat_id: string;
      seq: string;
      type: "browser_toolbar_action";
      action: string;
    };

export type ChatEventEnvelope = EventEnvelope;

export type ContextRebuildReason =
  | "legacy_rebuild_required"
  | "unsupported_schema_version"
  | "malformed_payload";

export type ChatHistoryCursor = {
  start: number;
  revision: string;
  usage_before?: Usage;
};

function isUsageTotals(value: unknown): value is Usage {
  return (
    value !== null &&
    typeof value === "object" &&
    "prompt_tokens" in value &&
    typeof value.prompt_tokens === "number" &&
    "completion_tokens" in value &&
    typeof value.completion_tokens === "number" &&
    "total_tokens" in value &&
    typeof value.total_tokens === "number" &&
    (!("metering_usd" in value) ||
      value.metering_usd === undefined ||
      (value.metering_usd !== null &&
        typeof value.metering_usd === "object" &&
        "prompt_usd" in value.metering_usd &&
        typeof value.metering_usd.prompt_usd === "number" &&
        "generated_usd" in value.metering_usd &&
        typeof value.metering_usd.generated_usd === "number" &&
        "total_usd" in value.metering_usd &&
        typeof value.metering_usd.total_usd === "number"))
  );
}

export function isChatHistoryCursor(
  value: unknown,
): value is ChatHistoryCursor {
  return (
    value !== null &&
    typeof value === "object" &&
    "start" in value &&
    typeof value.start === "number" &&
    Number.isSafeInteger(value.start) &&
    value.start >= 0 &&
    "revision" in value &&
    typeof value.revision === "string" &&
    value.revision.length > 0
  );
}

export type ChatEventType = EventEnvelope["type"];

export type DecodedChatEvent = {
  envelope: ChatEventEnvelope;
  rosterValid: boolean;
};

export function decodeChatThreadEvent(
  payload: unknown,
  chatId: string,
  frameType: "snapshot" | "delta",
): DecodedChatEvent | null {
  if (payload === null || typeof payload !== "object" || Array.isArray(payload))
    return null;
  const wire = { ...payload } as Record<string, unknown>;
  if (wire.chat_id !== chatId) return null;
  const isSnapshot = wire.type === "snapshot";
  if (isSnapshot !== (frameType === "snapshot")) return null;
  if (wire.type === "snapshot_chunk" || wire.type === "snapshot_end")
    return null;
  if (
    isSnapshot &&
    (wire.snapshot_chunked === true ||
      (wire.history !== undefined && !isChatHistoryCursor(wire.history)) ||
      !Array.isArray(wire.messages) ||
      !wire.thread ||
      typeof wire.thread !== "object" ||
      !("id" in wire.thread) ||
      wire.thread.id !== chatId ||
      !("model" in wire.thread) ||
      typeof wire.thread.model !== "string" ||
      !wire.runtime ||
      typeof wire.runtime !== "object" ||
      Array.isArray(wire.runtime))
  )
    return null;
  if (isSnapshot) wire.runtime = { ...(wire.runtime as object) };
  if (
    isSnapshot &&
    isChatHistoryCursor(wire.history) &&
    wire.history.usage_before !== undefined &&
    !isUsageTotals(wire.history.usage_before)
  ) {
    wire.history = {
      start: wire.history.start,
      revision: wire.history.revision,
    };
  }
  if (
    wire.type === "messages_truncated" &&
    wire.usage_before !== undefined &&
    !isUsageTotals(wire.usage_before)
  )
    delete wire.usage_before;
  if (wire.type === "python_run_update" && typeof wire.update === "object")
    wire.update = { ...wire.update };
  if (!isValidChatEventBasic(wire)) return null;
  if (
    wire.type === "recovery_updated" &&
    wire.recovery !== null &&
    !isRecoveryRecord(wire.recovery)
  )
    return null;
  if (
    wire.type === "snapshot" &&
    wire.runtime.recovery != null &&
    !isRecoveryRecord(wire.runtime.recovery)
  )
    return null;
  if (wire.type === "stream_delta" && !Array.isArray(wire.ops)) return null;
  try {
    normalizeSeq(wire);
    normalizeExecProcessSpawnedFields(wire);
  } catch {
    return null;
  }
  return { envelope: wire, rosterValid: normalizeBackgroundAgentFields(wire) };
}

function isValidChatEventBasic(data: unknown): data is EventEnvelope {
  if (typeof data !== "object" || data === null) return false;
  const obj = data as Record<string, unknown>;
  if (typeof obj.chat_id !== "string") return false;
  if (typeof obj.seq !== "string" && typeof obj.seq !== "number") return false;
  if (typeof obj.type !== "string") return false;
  switch (obj.type) {
    case "python_run_update": {
      const update = obj.update;
      if (
        update &&
        typeof update === "object" &&
        "kind" in update &&
        (update.kind === "call_started" || update.kind === "call_finished") &&
        "record" in update
      ) {
        update.record = normalizePythonCallRecord(update.record);
      }
      if (
        update &&
        typeof update === "object" &&
        "kind" in update &&
        update.kind === "display" &&
        "display" in update
      ) {
        update.display = normalizePythonDisplay(update.display);
      }
      return (
        typeof obj.tool_call_id === "string" &&
        typeof obj.run_id === "string" &&
        isPythonRunUpdate(obj.update)
      );
    }
    case "python_approval_requested": {
      const request = normalizePythonApprovalRequest(obj.request);
      if (!request) return false;
      obj.request = request;
      return true;
    }
    case "python_approval_resolved":
      return (
        typeof obj.request_id === "string" &&
        isPythonApprovalDecisionKind(obj.decision)
      );
    case "feed_updated":
      return typeof obj.id === "string";
    case "turn_progress_updated":
      return (
        Object.keys(obj).length === 4 &&
        (typeof obj.seq === "string"
          ? /^\d+$/.test(obj.seq)
          : Number.isSafeInteger(obj.seq) && obj.seq >= 0) &&
        isTurnProgress(obj.turn_progress)
      );
    case "snapshot": {
      if (
        typeof obj.engine_instance_id !== "string" ||
        !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(
          obj.engine_instance_id,
        )
      )
        delete obj.engine_instance_id;
      if (!isTurnProgress(obj.turn_progress)) delete obj.turn_progress;
      const runtime = obj.runtime;
      if (runtime === undefined) return true;
      if (!runtime || typeof runtime !== "object" || Array.isArray(runtime))
        return false;
      const fields = runtime as Record<string, unknown>;
      fields.python_runs = Array.isArray(fields.python_runs)
        ? fields.python_runs.flatMap((value: unknown) => {
            if (!value || typeof value !== "object" || Array.isArray(value))
              return [];
            const run = value as Record<string, unknown>;
            const normalized = {
              ...run,
              calls: Array.isArray(run.calls)
                ? run.calls.flatMap((call: unknown) => {
                    const record = normalizePythonCallRecord(call);
                    return record ? [record] : [];
                  })
                : run.calls,
              displays:
                run.displays === undefined
                  ? undefined
                  : normalizePythonDisplays(run.displays),
            };
            return isPythonRunSnapshot(normalized) ? [normalized] : [];
          })
        : [];
      fields.python_approvals = Array.isArray(fields.python_approvals)
        ? fields.python_approvals.flatMap((value: unknown) => {
            const request = normalizePythonApprovalRequest(value);
            return request ? [request] : [];
          })
        : [];
      return true;
    }
    default:
      return true;
  }
}

function normalizeSeq(obj: EventEnvelope): void {
  const s = obj.seq as string | number;
  if (typeof s === "string") {
    const trimmed = s.trim();
    if (!/^\d+$/.test(trimmed)) {
      throw new Error("Invalid seq string");
    }
    (obj as { seq: string }).seq = trimmed;
    return;
  }
  if (typeof s === "number") {
    if (!Number.isSafeInteger(s) || s < 0) {
      throw new Error("Invalid seq number");
    }
    (obj as { seq: string }).seq = String(s);
    return;
  }
  throw new Error("Missing/invalid seq");
}

function normalizeBackgroundAgentFields(obj: EventEnvelope): boolean {
  if (obj.type === "background_agent_updated") {
    if (!isValidBackgroundAgent(obj.agent)) {
      return false;
    }
    obj.agent = normalizeBackgroundAgentSummary(obj.agent);
    return true;
  }
  if (obj.type === "snapshot") {
    const agents: unknown = obj.background_agents;
    if (agents === undefined) obj.background_agents = [];
    if (
      agents !== undefined &&
      (!Array.isArray(agents) || !agents.every(isValidBackgroundAgent))
    ) {
      obj.background_agents = [];
      return false;
    }
    obj.background_agents = obj.background_agents.map(
      normalizeBackgroundAgentSummary,
    );
  }
  return true;
}

function normalizeExecProcessSpawnedFields(obj: EventEnvelope): void {
  if (obj.type !== "exec_process_spawned") return;
  const process = obj.process as unknown as Record<string, unknown>;
  const processId =
    process.process_id === undefined ? process.processId : process.process_id;
  const commandPreview =
    process.command_preview === undefined
      ? process.commandPreview
      : process.command_preview;
  const startedAt =
    process.started_at === undefined ? process.startedAt : process.started_at;
  if (
    typeof processId !== "string" ||
    processId.trim().length === 0 ||
    typeof commandPreview !== "string" ||
    !isExecMode(process.mode) ||
    typeof process.tty !== "boolean" ||
    !isExecStatus(process.status) ||
    typeof startedAt !== "number" ||
    !Number.isSafeInteger(startedAt) ||
    startedAt < 0
  ) {
    throw new Error("Invalid exec process spawn");
  }
  obj.process = {
    process_id: processId,
    command_preview: commandPreview,
    mode: process.mode,
    tty: process.tty,
    status: process.status,
    started_at: startedAt,
  };
}

function isExecMode(value: unknown): value is ExecProcessSpawn["mode"] {
  return (
    value === "foreground" ||
    value === "background" ||
    value === "service" ||
    value === "interactive"
  );
}

function isExecStatus(value: unknown): value is ExecStatus {
  return (
    value === "starting" ||
    value === "running" ||
    value === "exited" ||
    value === "failed" ||
    value === "killed" ||
    value === "timed_out"
  );
}

export function isValidBackgroundAgent(
  agent: unknown,
): agent is BackgroundAgentSummaryWire {
  if (agent === null || typeof agent !== "object") return false;
  const fields = agent as Record<string, unknown>;
  if (typeof fields.kind !== "string") return false;
  if (typeof fields.status !== "string") return false;
  if ("agent_id" in fields) {
    return (
      typeof fields.agent_id === "string" &&
      typeof fields.parent_chat_id === "string"
    );
  }
  return (
    typeof fields.agentId === "string" &&
    typeof fields.parentChatId === "string"
  );
}

function isStringArray(value: unknown): value is string[] {
  return (
    Array.isArray(value) && value.every((item) => typeof item === "string")
  );
}

function normalizeNullableString(value: unknown): string | null | undefined {
  if (typeof value === "string" || value === null) return value;
  return undefined;
}

function isOptionalString(value: unknown): value is string | undefined {
  return value === undefined || typeof value === "string";
}

function isOptionalNullableString(
  value: unknown,
): value is string | null | undefined {
  return value === undefined || value === null || typeof value === "string";
}

function normalizeNonNegativeNumber(
  value: unknown,
  integer = false,
): number | undefined {
  if (typeof value !== "number" || !Number.isFinite(value)) return undefined;
  const normalized = Math.min(Math.max(value, 0), Number.MAX_SAFE_INTEGER);
  return integer ? Math.floor(normalized) : normalized;
}

function normalizeMergeStatus(
  value: unknown,
): BackgroundAgentSummary["merge_status"] {
  if (value === undefined) return undefined;
  if (value === null) return null;
  if (
    value === "pending" ||
    value === "merged" ||
    value === "conflict" ||
    value === "skipped" ||
    value === "failed"
  ) {
    return value;
  }
  return null;
}

function normalizeQuestion(
  value: unknown,
): NonNullable<BackgroundAgentSummary["questions"]>[number] | undefined {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return undefined;
  }
  const question = value as Record<string, unknown>;
  if (typeof question.id !== "string" || typeof question.text !== "string") {
    return undefined;
  }

  const askedAt =
    question.asked_at === undefined ? question.askedAt : question.asked_at;
  const answeredAt =
    question.answered_at === undefined
      ? question.answeredAt
      : question.answered_at;
  if (!isOptionalNullableString(question.answer)) return undefined;
  if (!isOptionalString(askedAt)) return undefined;
  if (!isOptionalNullableString(answeredAt)) {
    return undefined;
  }

  return {
    id: question.id,
    text: question.text,
    ...(question.answer === undefined ? {} : { answer: question.answer }),
    ...(askedAt === undefined ? {} : { asked_at: askedAt }),
    ...(answeredAt === undefined ? {} : { answered_at: answeredAt }),
  };
}

function normalizeQuestions(
  value: unknown,
): BackgroundAgentSummary["questions"] {
  if (value === undefined) return undefined;
  if (!Array.isArray(value)) return [];
  return value.flatMap((question) => {
    const normalized = normalizeQuestion(question);
    return normalized === undefined ? [] : [normalized];
  });
}

function isStringList(value: unknown): value is string[] {
  return (
    Array.isArray(value) && value.every((entry) => typeof entry === "string")
  );
}

function normalizeDeliverable(
  value: unknown,
): BackgroundAgentSummary["deliverable"] {
  if (value === undefined) return undefined;
  if (typeof value !== "object" || value === null) return null;
  const row = value as Record<string, unknown>;
  const sections = row.required_sections ?? [];
  if (
    !isStringList(sections) ||
    (row.output_schema !== undefined &&
      row.output_schema !== null &&
      (typeof row.output_schema !== "object" ||
        Array.isArray(row.output_schema))) ||
    (row.evidence_required !== undefined &&
      typeof row.evidence_required !== "boolean")
  ) {
    return null;
  }
  return {
    required_sections: sections,
    output_schema:
      row.output_schema === undefined
        ? null
        : (row.output_schema as Record<string, unknown> | null),
    evidence_required: row.evidence_required === true,
  };
}

function normalizeDeliverableStatus(
  value: unknown,
): BackgroundAgentSummary["deliverable_status"] {
  if (value === undefined) return undefined;
  if (typeof value !== "object" || value === null) return null;
  const row = value as Record<string, unknown>;
  const missing = row.missing_sections ?? [];
  if (
    typeof row.check !== "string" ||
    typeof row.met !== "boolean" ||
    !isStringList(missing) ||
    (row.schema_error !== undefined &&
      row.schema_error !== null &&
      typeof row.schema_error !== "string") ||
    (row.evidence_missing !== undefined &&
      typeof row.evidence_missing !== "boolean")
  ) {
    return null;
  }
  return {
    check: row.check,
    met: row.met,
    missing_sections: missing,
    schema_error:
      typeof row.schema_error === "string" ? row.schema_error : null,
    evidence_missing: row.evidence_missing === true,
  };
}

const HANDOFF_GAP_CATEGORIES: readonly HandoffGapCategory[] = [
  "missing_file",
  "missing_decision",
  "missing_message_context",
  "ambiguous_requirement",
  "missing_verification_command",
  "expected_discovery",
  "other",
];

function normalizeHandoffGap(value: unknown): HandoffGap | undefined {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return undefined;
  }
  const row = value as Record<string, unknown>;
  if (
    typeof row.category !== "string" ||
    !HANDOFF_GAP_CATEGORIES.includes(row.category as HandoffGapCategory) ||
    typeof row.detail !== "string" ||
    (row.path !== undefined &&
      row.path !== null &&
      typeof row.path !== "string") ||
    (row.extra_steps !== undefined &&
      row.extra_steps !== null &&
      (typeof row.extra_steps !== "number" ||
        !Number.isSafeInteger(row.extra_steps) ||
        row.extra_steps < 0))
  ) {
    return undefined;
  }
  return {
    category: row.category as HandoffGapCategory,
    detail: Array.from(row.detail).slice(0, 300).join(""),
    ...(typeof row.path === "string"
      ? { path: Array.from(row.path).slice(0, 300).join("") }
      : {}),
    ...(typeof row.extra_steps === "number"
      ? { extra_steps: row.extra_steps }
      : {}),
  };
}

function normalizeHandoff(value: unknown): HandoffReport | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "object" || Array.isArray(value)) return undefined;
  const row = value as Record<string, unknown>;
  if (
    (row.sufficiency !== "unknown" &&
      row.sufficiency !== "sufficient" &&
      row.sufficiency !== "gaps_reported") ||
    typeof row.source !== "string" ||
    typeof row.claimed_by !== "string" ||
    typeof row.claimed_at_ms !== "number" ||
    !Number.isSafeInteger(row.claimed_at_ms) ||
    !Array.isArray(row.gaps) ||
    row.gaps.length > 100 ||
    (row.notes !== undefined &&
      (!Array.isArray(row.notes) ||
        row.notes.length > 100 ||
        !row.notes.every((note) => typeof note === "string")))
  ) {
    return undefined;
  }
  const notes = row.notes ?? [];
  const gaps: HandoffGap[] = [];
  for (const value of row.gaps) {
    const gap = normalizeHandoffGap(value);
    if (gap === undefined) return undefined;
    gaps.push(gap);
  }
  return {
    sufficiency: row.sufficiency,
    source: row.source,
    claimed_by: row.claimed_by,
    claimed_at_ms: row.claimed_at_ms,
    gaps,
    notes: notes.map((note) => Array.from(note).slice(0, 300).join("")),
  };
}

function safeAgent(agent: BackgroundAgentSummaryWire): BackgroundAgentSummary {
  if (!("agent_id" in agent)) {
    return safeAgent({
      agent_id: agent.agentId,
      parent_chat_id: agent.parentChatId,
      child_chat_id: agent.childChatId,
      kind: agent.kind,
      status: agent.status,
      title: agent.title,
      progress: agent.progress,
      step_count: agent.stepCount,
      last_activity: agent.lastActivity,
      target_files: agent.targetFiles,
      edited_files: agent.editedFiles,
      diff_summary: agent.diffSummary,
      conflict_summary: agent.conflictSummary,
      result_summary: agent.resultSummary,
      error: agent.error,
      started_at: agent.startedAt,
      finished_at: agent.finishedAt,
      change_seq: agent.changeSeq,
      model: agent.model,
      model_type: agent.modelType,
      current_tool: agent.currentTool,
      goal_summary: agent.goalSummary,
      plan_present: agent.planPresent,
      worktree_branch: agent.worktreeBranch,
      merge_status: agent.mergeStatus,
      pending_questions: agent.pendingQuestions,
      questions: agent.questions,
      tokens_used: agent.tokensUsed,
      cost_usd: agent.costUsd,
      deliverable: agent.deliverable,
      deliverable_status: agent.deliverableStatus,
      handoff: agent.handoff,
    });
  }

  return {
    agent_id: agent.agent_id,
    parent_chat_id: agent.parent_chat_id,
    child_chat_id: agent.child_chat_id,
    kind: agent.kind,
    status: agent.status,
    title: typeof agent.title === "string" ? agent.title : "",
    progress: normalizeNullableString(agent.progress) ?? null,
    step_count: normalizeNonNegativeNumber(agent.step_count, true) ?? 0,
    last_activity: normalizeNullableString(agent.last_activity) ?? null,
    target_files: isStringArray(agent.target_files) ? agent.target_files : [],
    edited_files: isStringArray(agent.edited_files) ? agent.edited_files : [],
    diff_summary: normalizeNullableString(agent.diff_summary) ?? null,
    conflict_summary: normalizeNullableString(agent.conflict_summary) ?? null,
    result_summary: normalizeNullableString(agent.result_summary) ?? null,
    error: normalizeNullableString(agent.error) ?? null,
    started_at: normalizeNullableString(agent.started_at) ?? null,
    finished_at: normalizeNullableString(agent.finished_at) ?? null,
    // Unknown sequences default to 0, so they cannot replace known positive updates.
    change_seq: normalizeNonNegativeNumber(agent.change_seq, true) ?? 0,
    model: normalizeNullableString(agent.model),
    model_type: normalizeNullableString(agent.model_type),
    current_tool: normalizeNullableString(agent.current_tool),
    goal_summary: normalizeNullableString(agent.goal_summary),
    plan_present:
      typeof agent.plan_present === "boolean" ? agent.plan_present : false,
    worktree_branch: normalizeNullableString(agent.worktree_branch),
    merge_status: normalizeMergeStatus(agent.merge_status),
    pending_questions: normalizeNonNegativeNumber(
      agent.pending_questions,
      true,
    ),
    questions: normalizeQuestions(agent.questions),
    tokens_used: normalizeNonNegativeNumber(agent.tokens_used, true),
    cost_usd:
      agent.cost_usd === null
        ? null
        : normalizeNonNegativeNumber(agent.cost_usd),
    deliverable: normalizeDeliverable(agent.deliverable),
    deliverable_status: normalizeDeliverableStatus(agent.deliverable_status),
    handoff: normalizeHandoff(agent.handoff),
  };
}

export function normalizeBackgroundAgentSummary(
  agent: BackgroundAgentSummaryWire,
): BackgroundAgentSummary {
  return safeAgent(agent);
}

export function applyDeltaOps(
  message: ChatMessage,
  ops: DeltaOp[],
): ChatMessage {
  if (ops.length === 0) return message;

  const updated = { ...message } as ChatMessage & {
    content?: string;
    reasoning_content?: string;
    tool_calls?: unknown[];
    thinking_blocks?: unknown[];
    citations?: unknown[];
    server_content_blocks?: unknown[];
    usage?: unknown;
    extra?: Record<string, unknown>;
  };

  // Two-pass: accumulate all chunks first, apply once — avoids O(n²)
  // string concatenation and repeated array spreading.
  const contentChunks: string[] = [];
  const reasoningChunks: string[] = [];
  let reasoningReplacement: string | undefined;
  const newCitations: unknown[] = [];
  const newServerBlocks: unknown[] = [];
  let lastToolCalls: unknown[] | undefined;
  let lastThinkingBlocks: unknown[] | undefined;
  let lastUsage: unknown;
  let mergedExtra: Record<string, unknown> | undefined;

  for (const op of ops) {
    switch (op.op) {
      case "append_content":
        contentChunks.push(op.text);
        break;
      case "append_reasoning":
        reasoningChunks.push(op.text);
        break;
      case "set_reasoning":
        reasoningReplacement = op.text;
        reasoningChunks.length = 0;
        break;
      case "set_tool_calls":
        lastToolCalls = op.tool_calls;
        break;
      case "set_thinking_blocks":
        lastThinkingBlocks = op.blocks;
        break;
      case "add_citation":
        newCitations.push(op.citation);
        break;
      case "add_server_content_block":
        newServerBlocks.push(op.block);
        break;
      case "set_usage":
        lastUsage = op.usage;
        break;
      case "merge_extra":
        if (mergedExtra) {
          Object.assign(mergedExtra, op.extra);
        } else {
          mergedExtra = { ...op.extra };
        }
        break;
    }
  }

  if (contentChunks.length > 0) {
    const appended = contentChunks.join("");
    updated.content =
      typeof updated.content === "string"
        ? updated.content + appended
        : appended;
  }

  if (reasoningReplacement !== undefined) {
    updated.reasoning_content = reasoningReplacement + reasoningChunks.join("");
  } else if (reasoningChunks.length > 0) {
    updated.reasoning_content =
      (updated.reasoning_content ?? "") + reasoningChunks.join("");
  }

  if (lastToolCalls !== undefined) {
    updated.tool_calls = lastToolCalls;
  }

  if (lastThinkingBlocks !== undefined) {
    updated.thinking_blocks = lastThinkingBlocks;
  }

  if (newCitations.length > 0) {
    const existing = updated.citations ?? [];
    updated.citations = existing.concat(newCitations);
  }

  if (newServerBlocks.length > 0) {
    const existing = updated.server_content_blocks ?? [];
    updated.server_content_blocks = existing.concat(newServerBlocks);
  }

  if (lastUsage !== undefined) {
    updated.usage = lastUsage;
  }

  if (mergedExtra) {
    updated.extra = updated.extra
      ? Object.assign({}, updated.extra, mergedExtra)
      : mergedExtra;
  }

  return updated;
}
