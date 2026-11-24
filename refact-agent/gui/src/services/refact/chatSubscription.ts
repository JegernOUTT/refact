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
import { buildApiUrl, type EngineApiConfig } from "./apiUrl";
import { SseFramer } from "./sseFramer";
import { subscribeGuiSlot, usesGuiSubscription } from "./guiSubscription";
import type {
  BackgroundAgentSummary,
  ChatMessage,
  HandoffGap,
  HandoffGapCategory,
  HandoffReport,
  GoalSnapshot,
  PendingQuestionSet,
  GoalStatus,
} from "./types";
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
  retry_not_before_ms?: number | null;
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
    optionalTime(v.retry_not_before_ms) &&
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
  boost_reasoning: boolean;
  context_tokens_cap: number | null;
  auto_compression_cap?: number | null;
  include_project_info: boolean;
  checkpoints_enabled: boolean;
  is_title_generated: boolean;
  use_compression?: boolean;
  auto_approve_editing_tools?: boolean;
  auto_approve_dangerous_commands?: boolean;
  reasoning_effort?: string | null;
  thinking_budget?: number | null;
  temperature?: number | null;
  frequency_penalty?: number | null;
  max_tokens?: number | null;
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
      type: "snapshot";
      thread: ThreadParams;
      runtime: RuntimeState;
      messages: ChatMessage[];
      background_agents: BackgroundAgentSummary[];
      snapshot_chunked?: boolean;
      chunk_count?: number;
      message_count?: number;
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
    }
  | {
      chat_id: string;
      seq: string;
      type: "message_removed";
      message_id: string;
    }
  | {
      chat_id: string;
      seq: string;
      type: "messages_truncated";
      from_index: number;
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

export type ChatEventType = EventEnvelope["type"];

export type ChatSubscriptionCallbacks = {
  onEvent: (event: EventEnvelope) => void;
  onError: (error: Error) => void;
  onConnected?: () => void;
  onDisconnected?: () => void;
  onActivity?: () => void;
  onAgentRosterDenied?: (event: EventEnvelope) => void;
};

export type SubscriptionOptions = {
  connectTimeoutMs?: number;
  idleTimeoutMs?: number;
};

const DEFAULT_CONNECT_TIMEOUT_MS = 15_000;
const DEFAULT_IDLE_TIMEOUT_MS = 45_000;
const REBUILD_COALESCE_MS = 80;
const PARKED_MAX_EVENTS = 256;
const PARKED_MAX_BYTES = 8 * 1024 * 1024;
const PARKED_MAX_TOTAL_BYTES = 32 * 1024 * 1024;

/** A failure of one chat on the shared stream; other chats are unaffected. */
export class ChatScopedSubscriptionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ChatScopedSubscriptionError";
  }
}

export class ChatSubscriptionClosedError extends ChatScopedSubscriptionError {
  readonly reason: string;
  readonly retryable: boolean;
  constructor(message: string, reason: string, retryable: boolean) {
    super(message);
    this.name = "ChatSubscriptionClosedError";
    this.reason = reason;
    this.retryable = retryable;
  }
}

type SubscriptionClosedEnvelope = {
  chat_id: string;
  type: "subscription_closed";
  reason?: unknown;
  retryable?: unknown;
  message?: unknown;
};

function isSubscriptionClosedEnvelope(
  data: unknown,
): data is SubscriptionClosedEnvelope {
  if (typeof data !== "object" || data === null) return false;
  const obj = data as Record<string, unknown>;
  return obj.type === "subscription_closed" && typeof obj.chat_id === "string";
}

function subscriptionClosedError(
  event: SubscriptionClosedEnvelope,
): ChatSubscriptionClosedError {
  const message =
    typeof event.message === "string" && event.message.trim()
      ? event.message
      : "Chat subscription closed";
  const reason = typeof event.reason === "string" ? event.reason : "ended";
  return new ChatSubscriptionClosedError(
    message,
    reason,
    event.retryable !== false,
  );
}

type SnapshotEnvelope = Extract<EventEnvelope, { type: "snapshot" }>;

type StreamCallbacks = ChatSubscriptionCallbacks & {
  onChatError?: (chatId: string, error: Error) => void;
  onBootstrap?: (snapshot: SnapshotEnvelope) => void;
};

type StreamHandle = {
  stop: () => void;
  attachable: (chatId: string) => boolean;
  closed: (chatId: string) => boolean;
  rearm: (chatId: string) => void;
};

export function subscribeToChatEvents(
  chatId: string,
  config: EngineApiConfig,
  callbacks: ChatSubscriptionCallbacks,
  apiKey?: string,
  options: SubscriptionOptions = {},
): () => void {
  return subscribeToEvents([chatId], config, callbacks, apiKey, options, false)
    .stop;
}

function subscribeToEvents(
  chatIds: string[],
  config: EngineApiConfig,
  callbacks: StreamCallbacks,
  apiKey: string | undefined,
  options: SubscriptionOptions,
  multiplex: boolean,
  read?: (signal: AbortSignal) => Promise<Response>,
): StreamHandle {
  if (multiplex && !read && usesGuiSubscription(config)) {
    let current: StreamHandle | undefined;
    const stop = subscribeGuiSlot(
      apiKey ?? null,
      { source: "chats", chat_ids: chatIds },
      (fetchResponse) => {
        const handle = subscribeToEvents(
          chatIds,
          config,
          callbacks,
          apiKey,
          options,
          multiplex,
          fetchResponse,
        );
        current = handle;
        return () => {
          current = undefined;
          handle.stop();
        };
      },
    );
    return {
      stop,
      attachable: (id) => current?.attachable(id) ?? false,
      closed: (id) => current?.closed(id) ?? false,
      rearm: (id) => current?.rearm(id),
    };
  }
  const url = multiplex
    ? buildApiUrl(config, "/v1/chats/subscribe-many", {
        chat_ids: JSON.stringify(chatIds),
        snapshot_chunks: 1,
        per_chat_close: 1,
      })
    : buildApiUrl(config, "/v1/chats/subscribe", {
        chat_id: chatIds[0],
        snapshot_chunks: 1,
      });
  const acceptedIds = new Set(chatIds);
  const pendingBootstrap = new Set(multiplex ? chatIds : []);
  const closedChats = new Set<string>();
  const failedBootstrap = new Set<string>();
  const chatTimers = new Map<string, ReturnType<typeof setTimeout>>();

  const connectTimeoutMs =
    options.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS;
  const idleTimeoutMs = options.idleTimeoutMs ?? DEFAULT_IDLE_TIMEOUT_MS;

  const abortController = new AbortController();
  const isAborted = () => abortController.signal.aborted;
  const state = { connected: false };
  let abortReason: string | null = null;
  let terminalErrorEmitted = false;
  let connectTimer: ReturnType<typeof setTimeout> | null = null;
  let idleTimer: ReturnType<typeof setTimeout> | null = null;
  let chunkedSnapshot:
    | {
        snapshot: Extract<EventEnvelope, { type: "snapshot" }>;
        chunks: ChatMessage[][];
        chunkCount: number;
        messageCount: number;
        receivedMessageCount: number;
      }
    | undefined;
  const snapshots = new Map<string, NonNullable<typeof chunkedSnapshot>>();

  const headers: Record<string, string> = {};
  if (apiKey) {
    headers.Authorization = `Bearer ${apiKey}`;
  }

  const clearChatTimer = (chatId: string) => {
    const timer = chatTimers.get(chatId);
    if (timer !== undefined) clearTimeout(timer);
    chatTimers.delete(chatId);
  };

  const clearTimers = () => {
    if (connectTimer) {
      clearTimeout(connectTimer);
      connectTimer = null;
    }
    if (idleTimer) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
    for (const timer of chatTimers.values()) clearTimeout(timer);
    chatTimers.clear();
  };

  const armIdleTimer = () => {
    if (idleTimer) clearTimeout(idleTimer);
    idleTimer = setTimeout(() => {
      abortReason = abortReason ?? "SSE idle timeout";
      emitTerminalError(abortReason);
      abortController.abort();
      disconnect(false);
    }, idleTimeoutMs);
  };

  const disconnect = (notify: boolean) => {
    if (state.connected) {
      state.connected = false;
      if (notify) callbacks.onDisconnected?.();
    }
  };

  const emitTerminalError = (message: string) => {
    if (terminalErrorEmitted) return;
    terminalErrorEmitted = true;
    callbacks.onError(new Error(message));
  };

  const abortWithTerminalError = (message: string): never => {
    abortReason = message;
    abortController.abort();
    throw new Error(message);
  };

  const failConnect = () => {
    abortReason = abortReason ?? "SSE connect timeout";
    clearTimers();
    emitTerminalError(abortReason);
    abortController.abort();
  };

  const failBootstrap = (chatId: string) => {
    if (!pendingBootstrap.has(chatId) || closedChats.has(chatId)) return;
    failedBootstrap.add(chatId);
    callbacks.onChatError?.(
      chatId,
      new ChatScopedSubscriptionError("SSE chat snapshot timeout"),
    );
  };

  const armChatTimer = (chatId: string) => {
    clearChatTimer(chatId);
    chatTimers.set(
      chatId,
      setTimeout(() => {
        chatTimers.delete(chatId);
        if (!isAborted() && state.connected) failBootstrap(chatId);
      }, connectTimeoutMs),
    );
  };

  const markBootstrapped = (chatId: string) => {
    pendingBootstrap.delete(chatId);
    failedBootstrap.delete(chatId);
    clearChatTimer(chatId);
  };

  const deliverSnapshot = (snapshot: SnapshotEnvelope) => {
    const first = pendingBootstrap.has(snapshot.chat_id);
    markBootstrapped(snapshot.chat_id);
    if (first && callbacks.onBootstrap) callbacks.onBootstrap(snapshot);
    else callbacks.onEvent(snapshot);
  };

  const closeChat = (event: SubscriptionClosedEnvelope) => {
    const chatId = event.chat_id;
    if (!acceptedIds.has(chatId) || closedChats.has(chatId)) return;
    closedChats.add(chatId);
    markBootstrapped(chatId);
    snapshots.delete(chatId);
    callbacks.onChatError?.(chatId, subscriptionClosedError(event));
  };

  connectTimer = setTimeout(() => {
    connectTimer = null;
    if (!isAborted() && !state.connected) failConnect();
  }, connectTimeoutMs);

  const response = read
    ? read(abortController.signal)
    : fetch(url, {
        method: "GET",
        headers,
        signal: abortController.signal,
      });
  void response
    .then(async (response) => {
      if (isAborted()) return;
      if (!response.ok) {
        throw new Error(`SSE connection failed: ${response.status}`);
      }

      if (!response.body) {
        throw new Error("Response body is null");
      }

      clearTimers();
      state.connected = true;
      if (multiplex)
        for (const chatId of pendingBootstrap) armChatTimer(chatId);
      else callbacks.onConnected?.();
      armIdleTimer();

      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      const framer = new SseFramer();

      for (;;) {
        const { done, value } = await reader.read();
        if (isAborted()) return;
        if (done) break;

        armIdleTimer();
        callbacks.onActivity?.();
        const chunk = decoder.decode(value, { stream: true });

        for (const block of framer.push(chunk)) {
          if (isAborted()) return;
          const trimmed = block.trim();
          if (!trimmed) continue;
          if (trimmed.startsWith(":")) continue;

          const dataLines: string[] = [];
          for (const rawLine of block.split("\n")) {
            if (!rawLine.startsWith("data:")) continue;
            dataLines.push(rawLine.slice(5).replace(/^\s*/, ""));
          }

          if (dataLines.length === 0) continue;

          const dataStr = dataLines.join("\n");
          if (dataStr === "[DONE]") continue;

          try {
            const parsed = JSON.parse(dataStr) as unknown;
            if (multiplex && isSubscriptionClosedEnvelope(parsed)) {
              chunkedSnapshot = undefined;
              closeChat(parsed);
              continue;
            }
            if (!isValidChatEventBasic(parsed)) {
              if (process.env.NODE_ENV === "development") {
                // eslint-disable-next-line no-console
                console.warn(
                  "[SSE] Invalid event structure:",
                  dataStr.slice(0, 200),
                );
              }
              continue;
            }
            if (
              parsed.type === "recovery_updated" &&
              parsed.recovery !== null &&
              !isRecoveryRecord(parsed.recovery)
            )
              continue;
            if (
              parsed.type === "snapshot" &&
              // Older snapshots may omit runtime.
              // eslint-disable-next-line @typescript-eslint/no-unnecessary-condition
              parsed.runtime?.recovery != null &&
              !isRecoveryRecord(parsed.runtime.recovery)
            )
              continue;
            normalizeSeq(parsed);
            if (
              !acceptedIds.has(parsed.chat_id) ||
              closedChats.has(parsed.chat_id)
            ) {
              continue;
            }
            chunkedSnapshot = snapshots.get(parsed.chat_id);
            try {
              if (parsed.type === "snapshot" && parsed.snapshot_chunked) {
                const chunkCount = parsed.chunk_count;
                const messageCount = parsed.message_count;
                if (
                  chunkedSnapshot !== undefined ||
                  typeof chunkCount !== "number" ||
                  !Number.isSafeInteger(chunkCount) ||
                  chunkCount < 0 ||
                  typeof messageCount !== "number" ||
                  !Number.isSafeInteger(messageCount) ||
                  messageCount < 0
                ) {
                  throw new Error("Invalid chunked snapshot metadata");
                }
                if (!normalizeBackgroundAgentFields(parsed))
                  callbacks.onAgentRosterDenied?.(parsed);
                chunkedSnapshot = {
                  snapshot: { ...parsed, messages: [] },
                  chunks: [],
                  chunkCount,
                  messageCount,
                  receivedMessageCount: 0,
                };
                continue;
              }
              if (parsed.type === "snapshot_chunk") {
                if (
                  !chunkedSnapshot ||
                  parsed.seq !== chunkedSnapshot.snapshot.seq ||
                  parsed.chunk_count !== chunkedSnapshot.chunkCount ||
                  parsed.chunk_index !== chunkedSnapshot.chunks.length ||
                  !Array.isArray(parsed.messages) ||
                  chunkedSnapshot.receivedMessageCount +
                    parsed.messages.length >
                    chunkedSnapshot.messageCount
                ) {
                  throw new Error("Invalid snapshot chunk sequence");
                }
                chunkedSnapshot.chunks.push(parsed.messages);
                chunkedSnapshot.receivedMessageCount += parsed.messages.length;
                continue;
              }
              if (parsed.type === "snapshot_end") {
                if (
                  !chunkedSnapshot ||
                  parsed.seq !== chunkedSnapshot.snapshot.seq ||
                  parsed.chunk_count !== chunkedSnapshot.chunkCount ||
                  parsed.message_count !== chunkedSnapshot.messageCount ||
                  chunkedSnapshot.chunks.length !==
                    chunkedSnapshot.chunkCount ||
                  chunkedSnapshot.receivedMessageCount !==
                    chunkedSnapshot.messageCount
                ) {
                  throw new Error("Invalid snapshot end marker");
                }
                const messages = chunkedSnapshot.chunks.flat();
                if (messages.length !== chunkedSnapshot.messageCount) {
                  throw new Error("Chunked snapshot message count mismatch");
                }
                const snapshot = {
                  ...chunkedSnapshot.snapshot,
                  messages,
                };
                chunkedSnapshot = undefined;
                deliverSnapshot(snapshot);
                continue;
              }
              if (chunkedSnapshot !== undefined) {
                throw new Error("Unexpected event during chunked snapshot");
              }
              if (!normalizeBackgroundAgentFields(parsed)) {
                callbacks.onAgentRosterDenied?.(parsed);
                if (parsed.type === "background_agent_updated") continue;
              }
              normalizeExecProcessSpawnedFields(parsed);
              if (parsed.type === "snapshot") deliverSnapshot(parsed);
              else callbacks.onEvent(parsed);
            } finally {
              if (chunkedSnapshot)
                snapshots.set(parsed.chat_id, chunkedSnapshot);
              else snapshots.delete(parsed.chat_id);
            }
          } catch (e) {
            if (
              chunkedSnapshot !== undefined ||
              dataStr.includes('"type":"snapshot_chunk"') ||
              dataStr.includes('"type":"snapshot_end"')
            ) {
              throw e;
            }
            if (process.env.NODE_ENV === "development") {
              // eslint-disable-next-line no-console
              console.warn("[SSE] Parse error:", e, dataStr.slice(0, 200));
            }
            continue;
          }
        }
      }

      if (
        [...snapshots.keys()].some((chatId) => !failedBootstrap.has(chatId))
      ) {
        abortWithTerminalError(
          "SSE stream ended before chunked snapshot completed; reconnecting",
        );
      }
      clearTimers();
      if (isAborted()) {
        if (abortReason) {
          emitTerminalError(abortReason);
        }
        abortReason = null;
        disconnect(false);
        return;
      }
      disconnect(true);
    })
    .catch((err: unknown) => {
      clearTimers();
      if (abortController.signal.aborted && !abortReason) return;
      const error = err as Error;

      if (error.name === "AbortError") {
        if (abortReason) {
          emitTerminalError(abortReason);
          abortReason = null;
          disconnect(false);
          return;
        }
        abortReason = null;
        disconnect(true);
        return;
      }

      if (abortReason) {
        emitTerminalError(abortReason);
        abortReason = null;
        disconnect(false);
        return;
      }

      callbacks.onError(error);
      disconnect(false);
    });

  return {
    stop: () => {
      abortReason = null;
      clearTimers();
      abortController.abort();
      disconnect(false);
    },
    attachable: (chatId) =>
      !isAborted() &&
      acceptedIds.has(chatId) &&
      pendingBootstrap.has(chatId) &&
      !closedChats.has(chatId),
    closed: (chatId) => isAborted() || closedChats.has(chatId),
    rearm: (chatId) => {
      if (isAborted() || !pendingBootstrap.has(chatId)) return;
      failedBootstrap.delete(chatId);
      if (state.connected) armChatTimer(chatId);
    },
  };
}

type ParkedEntry =
  | { kind: "event"; event: EventEnvelope }
  | { kind: "denied"; event: EventEnvelope };

type ParkedChat = { entries: ParkedEntry[]; bytes: number };

function envelopeBytes(event: EventEnvelope): number {
  try {
    return JSON.stringify(event).length;
  } catch {
    return PARKED_MAX_BYTES + 1;
  }
}

/** One transport per owner; logical consumers retain independent lifecycle state. */
export function createChatEventMultiplexer(
  config: EngineApiConfig,
  apiKey?: string,
  options: SubscriptionOptions = {},
) {
  const consumers = new Map<string, Set<ChatSubscriptionCallbacks>>();
  // Consumers waiting for the next rebuild must not see events from the live stream.
  const awaiting = new Set<ChatSubscriptionCallbacks>();
  // First snapshots that completed with no consumer attached, kept for the next one.
  const parked = new Map<string, ParkedChat>();
  let parkedBytes = 0;
  let live: { handle: StreamHandle; ids: Set<string> } | undefined;
  let scheduled: ReturnType<typeof setTimeout> | undefined;
  let generation = 0;
  const attached = (chatId: string) =>
    [...(consumers.get(chatId) ?? [])].filter((c) => !awaiting.has(c));
  const all = () =>
    Array.from(consumers.values())
      .flatMap((set) => [...set])
      .filter((c) => !awaiting.has(c));
  const detach = (retired: ChatSubscriptionCallbacks[]) => {
    for (const [chatId, set] of consumers) {
      for (const consumer of retired) set.delete(consumer);
      if (set.size === 0) consumers.delete(chatId);
    }
  };
  const releaseParked = (chatId: string) => {
    const entry = parked.get(chatId);
    if (!entry) return;
    parked.delete(chatId);
    parkedBytes -= entry.bytes;
  };
  const clearParked = () => {
    parked.clear();
    parkedBytes = 0;
  };
  const rebuildFor = (chatId: string) => {
    const waiting = attached(chatId);
    if (!waiting.length) return;
    for (const consumer of waiting) awaiting.add(consumer);
    schedule();
  };
  const dropParked = (chatId: string) => {
    releaseParked(chatId);
    rebuildFor(chatId);
  };
  const park = (chatId: string, entry: ParkedEntry) => {
    const current = parked.get(chatId) ?? { entries: [], bytes: 0 };
    const bytes = envelopeBytes(entry.event);
    if (
      current.entries.length + 1 > PARKED_MAX_EVENTS ||
      current.bytes + bytes > PARKED_MAX_BYTES ||
      parkedBytes + bytes > PARKED_MAX_TOTAL_BYTES
    ) {
      dropParked(chatId);
      return;
    }
    current.entries.push(entry);
    current.bytes += bytes;
    parkedBytes += bytes;
    parked.set(chatId, current);
  };
  const deliver = (entry: ParkedEntry) => {
    for (const consumer of attached(entry.event.chat_id)) {
      if (entry.kind === "denied") {
        consumer.onAgentRosterDenied?.(entry.event);
        continue;
      }
      if (entry.event.type === "snapshot") consumer.onConnected?.();
      consumer.onEvent(entry.event);
    }
  };
  const flushParked = (chatId: string) => {
    const current = generation;
    queueMicrotask(() => {
      if (current !== generation) return;
      const entry = parked.get(chatId);
      if (!entry || attached(chatId).length === 0) return;
      releaseParked(chatId);
      try {
        for (const item of entry.entries) {
          if (current !== generation) return;
          deliver(item);
        }
      } catch {
        if (current === generation) rebuildFor(chatId);
      }
    });
  };
  const stopAll = () => {
    generation++;
    if (scheduled !== undefined) clearTimeout(scheduled);
    scheduled = undefined;
    awaiting.clear();
    clearParked();
    const previous = live;
    live = undefined;
    previous?.handle.stop();
  };
  const dropLive = () => {
    generation++;
    clearParked();
    const previous = live;
    live = undefined;
    previous?.handle.stop();
    if (consumers.size && scheduled === undefined) schedule();
  };
  const rebuild = () => {
    scheduled = undefined;
    const ids = [...consumers.keys()];
    if (!ids.length) {
      stopAll();
      return;
    }
    const current = ++generation;
    const active = () => current === generation;
    awaiting.clear();
    clearParked();
    const previous = live;
    previous?.handle.stop();
    const handle = subscribeToEvents(
      ids,
      config,
      {
        onEvent: (event) => {
          if (!active()) return;
          if (parked.has(event.chat_id)) {
            park(event.chat_id, { kind: "event", event });
            return;
          }
          deliver({ kind: "event", event });
        },
        onBootstrap: (snapshot) => {
          if (!active()) return;
          if (attached(snapshot.chat_id).length > 0)
            deliver({ kind: "event", event: snapshot });
          else park(snapshot.chat_id, { kind: "event", event: snapshot });
        },
        onAgentRosterDenied: (event) => {
          if (!active()) return;
          if (parked.has(event.chat_id)) {
            park(event.chat_id, { kind: "denied", event });
            return;
          }
          deliver({ kind: "denied", event });
        },
        onActivity: () => {
          if (active()) for (const consumer of all()) consumer.onActivity?.();
        },
        onChatError: (chatId, error) => {
          if (!active()) return;
          releaseParked(chatId);
          const retired = attached(chatId);
          detach(retired);
          if (consumers.size === 0) stopAll();
          for (const consumer of retired) consumer.onError(error);
        },
        onError: (error) => {
          if (!active()) return;
          const retired = all();
          detach(retired);
          dropLive();
          for (const consumer of retired) consumer.onError(error);
        },
        onDisconnected: () => {
          if (!active()) return;
          const retired = all();
          detach(retired);
          generation++;
          clearParked();
          const previous = live;
          live = undefined;
          previous?.handle.stop();
          if (consumers.size && scheduled === undefined) schedule();
          for (const consumer of retired) consumer.onDisconnected?.();
        },
      },
      apiKey,
      options,
      true,
    );
    live = { handle, ids: new Set(ids) };
  };
  const schedule = () => {
    if (scheduled !== undefined) return;
    scheduled = setTimeout(rebuild, live ? REBUILD_COALESCE_MS : 0);
  };
  const cancelNeedlessRebuild = () => {
    if (scheduled === undefined || !live || awaiting.size > 0) return;
    const current = live;
    const ids = [...consumers.keys()];
    if (
      ids.length !== current.ids.size ||
      ids.some((id) => !current.ids.has(id) || current.handle.closed(id))
    )
      return;
    clearTimeout(scheduled);
    scheduled = undefined;
  };
  return {
    subscribe(
      chatId: string,
      callbacks: ChatSubscriptionCallbacks,
    ): () => void {
      let set = consumers.get(chatId);
      const isNewChat = !set;
      if (!set) {
        if (consumers.size >= 128) {
          const timeout = setTimeout(() => {
            callbacks.onError(new Error("Too many visible chat subscriptions"));
          }, 0);
          return () => clearTimeout(timeout);
        }
        set = new Set();
        consumers.set(chatId, set);
      }
      set.add(callbacks);
      if (live?.ids.has(chatId) && parked.has(chatId)) {
        flushParked(chatId);
        cancelNeedlessRebuild();
      } else if (live?.ids.has(chatId) && live.handle.attachable(chatId)) {
        if (isNewChat) live.handle.rearm(chatId);
        cancelNeedlessRebuild();
      } else {
        if (live) awaiting.add(callbacks);
        schedule();
      }
      return () => {
        awaiting.delete(callbacks);
        const current = consumers.get(chatId);
        if (!current?.delete(callbacks)) return;
        if (current.size === 0) consumers.delete(chatId);
        if (consumers.size === 0) stopAll();
        else if (current.size === 0 && live?.ids.has(chatId)) schedule();
        else cancelNeedlessRebuild();
      };
    },
  };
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
    case "snapshot": {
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
    if (!Number.isFinite(s) || !Number.isInteger(s) || s < 0) {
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
