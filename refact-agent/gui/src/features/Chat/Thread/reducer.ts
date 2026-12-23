import {
  accountChanged,
  chatAccessDenied,
  taskAccessDenied,
} from "../../../services/refact/eventBus/account";
import {
  eventBusSlice,
  workerChatsInvalidated,
  requestBusTopicReset,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import {
  adoptFreshChat,
  finishFreshChatSend,
  invalidateDraftCreation,
  isLocalDraftChatId,
  replaceDraftSettings,
  setFreshSendUnknown,
} from "./draftSettings";
import { isAppWorkspace } from "../../Apps/appWorkspace";
import { sharedWorkspacesReceived } from "../../Workspace/sharedWorkspaceStatus";
import {
  setSseStatus,
  removeSseConnection,
  clearAllSseConnections,
} from "../../Connection";
import { createReducer, Draft, type UnknownAction } from "@reduxjs/toolkit";
import {
  Chat,
  ChatThread,
  ChatThreadRuntime,
  IntegrationMeta,
  ToolUse,
  ChatModeId,
  isToolUse,
  normalizeLegacyMode,
  isReasoningEffort,
  chatModelPatch,
} from "./types";
import { v4 as uuidv4 } from "uuid";
import { getLastThreadParams } from "../../../utils/threadStorage";
import { MAX_ATTACHED_IMAGES } from "../../../utils/attachmentFiles";
import { normalizeRecoveryErrorMetadata } from "../../../services/refact/recoveryPresentation";
import {
  isSettingsRevision,
  revisionPrecedes,
} from "../../../services/refact/chatCommands";
import { parseToolJobReceipt } from "../../../services/refact/toolJobs";
import type { ReviewReadiness } from "../../../services/refact/chatSubscription";
import {
  setToolUse,
  clearPythonLiveState,
  removePythonApproval,
  setThreadMode,
  setThreadWorktree,
  enableSend,
  clearChatError,
  setChatModel,
  setSystemPrompt,
  newChatAction,
  createChatWithId,
  backUpMessages,
  removeChatFromCache,
  restoreChat,
  setPreventSend,
  saveTitle,
  newIntegrationChat,
  setSendImmediately,
  setChatMode,
  setIntegrationData,
  setIsWaitingForResponse,
  markThreadSseError,
  clearThreadSubscriptionFailure,
  setMaxNewTokens,
  setAutoApproveEditingTools,
  setAutoApproveDangerousCommands,
  setLastUserMessageId,
  setBoostReasoning,
  fixBrokenToolMessages,
  setIsNewChatSuggested,
  setIsNewChatSuggestionRejected,
  upsertToolCall,
  setIncreaseMaxTokens,
  setAreFollowUpsEnabled,
  setIncludeProjectInfo,
  setReasoningEffort,
  setThinkingBudget,
  setTemperature,
  setFrequencyPenalty,
  setMaxTokens,
  setAutoCompressionCap,
  setContextTokensCap,
  setParallelToolCalls,
  closeThread,
  switchToThread,
  updateOpenThread,
  updateChatRuntimeFromSessionState,
  setThreadPauseReasons,
  clearThreadPauseReasons,
  setThreadConfirmationStatus,
  addThreadAttachment,
  removeThreadAttachments,
  addThreadImage,
  removeThreadImageByIndex,
  resetThreadImages,
  addThreadTextFile,
  removeThreadTextFileByIndex,
  resetThreadTextFiles,
  applyChatEvent,
  prependChatHistory,
  observeChatSettingsHeader,
  observeSubmissionReceipt,
  observeSubmissionSnapshot,
  bindSubmissionIncarnation,
  decodeSubmissionReceipt,
  beginChatSettingsStream,
  clearChatSettingsConnection,
  replaceChatSettingsIntent,
  requestSseRefresh,
  markQueuedCommandCancelled,
  clearSseRefreshRequest,
  setTaskWidgetExpanded,
  setTaskGoalExpanded,
  setAutoEnrichmentEnabled,
  setAutoCompactEnabled,
  markMemoryEnrichmentUserTouched,
  setManualPreviewItems,
  removeManualPreviewItem,
  clearManualPreviewItems,
  openBuddyChat,
  newBuddyChatAction,
  hydratePersistedChatTabs,
  reorderOpenThreads,
} from "./actions";
import {
  preserveVisibleOrdinaryIntent,
  reconcileSettingsObservation,
} from "./versionedSettings";
import {
  applyDeltaOps,
  type CompressionPhase,
  type CompressionReason,
  type RuntimeState,
} from "../../../services/refact/chatSubscription";
import type { WorktreeMeta } from "../../../services/refact/worktrees";
import { loadPersistedChatTabs } from "../../../utils/chatUiPersistence";
import {
  AssistantMessage,
  ChatMessages,
  commandsApi,
  isAssistantMessage,
  isDiffMessage,
  isToolCallMessage,
  isToolMessage,
  ToolCall,
  ToolConfirmationPauseReason,
  ToolMessage,
  validateToolCall,
  DiffChunk,
  isPythonRunExtra,
} from "../../../services/refact";
import { capsModelSnapshotReceived } from "../../../services/refact/caps";

import { createThreadMetadata, refreshThreadMetadata } from "./metadata";

const createChatThread = (
  tool_use: ToolUse,
  integration?: IntegrationMeta | null,
  mode?: ChatModeId,
): ChatThread => {
  return {
    id: uuidv4(),
    messages: [],
    title: "",
    model: "",
    last_user_message_id: "",
    tool_use,
    integration,
    mode,
    new_chat_suggested: { wasSuggested: false },
    boost_reasoning: false,
    increase_max_tokens: false,
    include_project_info: true,
    context_tokens_cap: undefined,
    auto_enrichment_enabled: true,
  };
};

function syncThreadContextLimitToModelMax(
  thread: Draft<ChatThread>,
  modelMaxContextTokens: number,
): void {
  thread.modelMaximumContextTokens = modelMaxContextTokens;
  thread.currentMaximumContextTokens = modelMaxContextTokens;
}

const createThreadRuntime = (
  tool_use: ToolUse,
  integration?: IntegrationMeta | null,
  mode?: ChatModeId,
): ChatThreadRuntime => {
  return {
    thread: createChatThread(tool_use, integration, mode),
    streaming: false,
    waiting_for_response: false,
    prevent_send: false,
    error: null,
    queued_items: [],
    command_acks: {},
    send_immediately: false,
    attached_images: [],
    attached_text_files: [],
    background_agents: {},
    pythonRuns: {},
    pythonApprovals: {},
    confirmation: {
      pause: false,
      pause_reasons: [],
      status: {
        wasInteracted: false,
        confirmationStatus: true,
      },
    },
    snapshot_received: false,
    task_widget_expanded: false,
    task_goal_expanded: false,
    memory_enrichment_user_touched: false,
    manual_preview_items: [],
    manual_preview_ran: false,
  };
};

function createOrdinaryDraft({
  mode,
  model,
  title,
}: Pick<Partial<ChatThread>, "mode" | "model" | "title">): ChatThreadRuntime {
  const draft = createThreadRuntime("agent", null, mode);
  draft.locally_created = true;
  draft.draft_settings = {
    seed: {
      ...(mode ? { mode } : {}),
      ...(model ? { model } : {}),
    },
  };
  if (model) draft.thread.model = model;
  draft.thread.title = title ?? "";
  draft.thread.boost_reasoning = undefined;
  draft.thread.include_project_info = undefined;
  draft.thread.auto_enrichment_enabled = undefined;
  draft.thread.id = `draft:${draft.thread.id}`;
  return draft;
}

function createPersistedThreadRuntime(
  tab: ReturnType<typeof loadPersistedChatTabs>["tabs"][number],
  fallbackToolUse: ToolUse,
): ChatThreadRuntime {
  if (isLocalDraftChatId(tab.id)) {
    const draft = createOrdinaryDraft({
      mode: tab.mode,
      model: tab.draftModel,
      title: tab.title,
    });
    draft.thread.id = tab.id;
    return draft;
  }
  const toolUse = tab.tool_use ?? fallbackToolUse;
  const runtime = createThreadRuntime(
    toolUse,
    null,
    normalizeLegacyMode(tab.mode),
  );

  runtime.thread.id = tab.id;
  runtime.thread.title = tab.title ?? "New Chat";
  runtime.thread.tool_use = toolUse;
  runtime.thread.mode = normalizeLegacyMode(tab.mode);
  runtime.session_state = tab.session_state;

  if (tab.is_buddy_chat) {
    runtime.thread.buddy_meta = {
      is_buddy_chat: true,
      buddy_chat_kind: "conversation",
      workflow_id: null,
    };
  }
  if (tab.is_task_chat) {
    runtime.thread.is_task_chat = true;
  }

  return runtime;
}

const getThreadMode = ({
  integration,
}: {
  integration?: IntegrationMeta | null;
}) => {
  if (integration) return "configurator";
  return "agent";
};

const FLATTENED_EXTRA_KEYS = ["tool_job_result", "delivery"] as const;

/**
 * Python run metadata (`extra.python`) arrives flattened, but only tool
 * results and `tool_job_result` deliveries may carry it. A stray top-level
 * `python` key on any other message is dropped, never lifted into state.
 */
function carriesFlattenedPython(msg: ChatMessages[number]): boolean {
  return "python" in msg && (msg.role === "tool" || "tool_job_result" in msg);
}

export const normalizeMessage = (
  msg: ChatMessages[number],
): ChatMessages[number] => {
  if ("tool_job" in msg) {
    const { tool_job, ...rest } = msg;
    // ChatMessage.extra is flattened by serde on the wire. Keep the canonical
    // message (including its identity/content) and normalize metadata only.
    const receipt = parseToolJobReceipt(tool_job);
    msg = {
      ...rest,
      extra: { ...msg.extra, ...(receipt ? { tool_job: receipt } : {}) },
    } as ChatMessages[number];
  }
  if ("python" in msg && !carriesFlattenedPython(msg)) {
    const { python: _dropped, ...rest } = msg;
    msg = rest as ChatMessages[number];
  }
  const flatExtra: string[] = FLATTENED_EXTRA_KEYS.filter((key) => key in msg);
  if (msg.role === "user" && "history_edit_request_id" in msg)
    flatExtra.push("history_edit_request_id");
  if (msg.role === "plain_text" && "goal_completion" in msg)
    flatExtra.push("goal_completion");
  if ("python" in msg) flatExtra.push("python");
  if (flatExtra.length > 0) {
    const keys = new Set<string>(flatExtra);
    const entries = Object.entries(msg);
    const lifted = Object.fromEntries(
      entries.filter(([key, value]) => keys.has(key) && value !== undefined),
    );
    const rest = Object.fromEntries(entries.filter(([key]) => !keys.has(key)));
    msg = {
      ...rest,
      extra: { ...lifted, ...msg.extra },
    } as ChatMessages[number];
  }
  if ((msg.role === "assistant" || msg.role === "user") && "review" in msg) {
    const { review, ...rest } = msg;
    msg = { ...rest, extra: { ...msg.extra, review } };
  }
  if (msg.role === "error") {
    return normalizeRecoveryErrorMetadata(msg);
  }
  if (msg.role === "diff" && typeof msg.content === "string") {
    try {
      const parsed: unknown = JSON.parse(msg.content);
      if (Array.isArray(parsed)) {
        return {
          ...msg,
          content: parsed as DiffChunk[],
        } as ChatMessages[number];
      }
    } catch {
      // ignore
    }
  }
  return msg;
};

function normalizeReviewReadiness(
  value: unknown,
  chatId: string,
  previous?: ReviewReadiness,
): ReviewReadiness | undefined {
  if (!value || typeof value !== "object") return undefined;
  const fields = value as Record<string, unknown>;
  if (typeof fields.turn_nonce !== "string" || !fields.turn_nonce)
    return previous;
  if (fields.status === "pending") {
    const receipt = parseToolJobReceipt(fields.receipt);
    return receipt?.chat_id === chatId &&
      receipt.tool_name === "review_readiness" &&
      receipt.turn_id === fields.turn_nonce
      ? { status: "pending", turn_nonce: fields.turn_nonce, receipt }
      : previous;
  }
  if (fields.status !== "ready" && fields.status !== "unavailable")
    return previous;
  // A completion for an older turn must not clear a newer preparation banner.
  if (previous && previous.turn_nonce !== fields.turn_nonce) return previous;
  return { status: fields.status, turn_nonce: fields.turn_nonce };
}

function matchesFreshRevision(expected: string, revision?: string) {
  return Boolean(
    revision && (expected === revision || revisionPrecedes(expected, revision)),
  );
}

function isAuthoritativeSettingsThread(
  value: unknown,
  chatId: string,
): value is import("../../../services/refact/chatSubscription").ThreadParams {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const thread = value as Record<string, unknown>;
  const optional = (key: string, check: (item: unknown) => boolean) =>
    thread[key] == null || check(thread[key]);
  const finite = (item: unknown) =>
    typeof item === "number" && Number.isFinite(item);
  const boolean = (item: unknown) => typeof item === "boolean";
  return (
    thread.id === chatId &&
    typeof thread.model === "string" &&
    typeof thread.mode === "string" &&
    typeof thread.tool_use === "string" &&
    isToolUse(thread.tool_use) &&
    (thread.boost_reasoning === undefined || boolean(thread.boost_reasoning)) &&
    boolean(thread.include_project_info) &&
    boolean(thread.auto_approve_editing_tools) &&
    boolean(thread.auto_approve_dangerous_commands) &&
    [
      "temperature",
      "frequency_penalty",
      "thinking_budget",
      "max_tokens",
      "context_tokens_cap",
      "auto_compression_cap",
    ].every((key) => optional(key, finite)) &&
    [
      "parallel_tool_calls",
      "auto_enrichment_enabled",
      "auto_compact_enabled",
    ].every((key) => optional(key, boolean)) &&
    optional("reasoning_effort", isReasoningEffort) &&
    optional("worktree", isWorktreeMeta) &&
    optional(
      "recovery_policy",
      (item) =>
        Boolean(item) && typeof item === "object" && !Array.isArray(item),
    )
  );
}

function authoritativeSnapshotSettings(
  params: import("../../../services/refact/chatSubscription").ThreadParams,
) {
  return {
    generation_baseline: params.generation_baseline,
    top_p: params.top_p,
    model: params.model.trim(),
    mode: normalizeLegacyMode(params.mode),
    tool_use: isToolUse(params.tool_use) ? params.tool_use : undefined,
    boost_reasoning: params.boost_reasoning,
    temperature:
      typeof params.temperature === "number" ? params.temperature : undefined,
    frequency_penalty:
      typeof params.frequency_penalty === "number"
        ? params.frequency_penalty
        : undefined,
    thinking_budget:
      typeof params.thinking_budget === "number"
        ? params.thinking_budget
        : undefined,
    max_tokens:
      typeof params.max_tokens === "number" ? params.max_tokens : undefined,
    reasoning_effort: isReasoningEffort(params.reasoning_effort)
      ? params.reasoning_effort
      : undefined,
    context_tokens_cap: params.context_tokens_cap ?? undefined,
    auto_compression_cap: params.auto_compression_cap ?? undefined,
    include_project_info: params.include_project_info,
    auto_approve_editing_tools: params.auto_approve_editing_tools ?? false,
    auto_approve_dangerous_commands:
      params.auto_approve_dangerous_commands ?? false,
    parallel_tool_calls: params.parallel_tool_calls ?? undefined,
    auto_enrichment_enabled: params.auto_enrichment_enabled ?? false,
    auto_compact_enabled: params.auto_compact_enabled ?? undefined,
    recovery_policy: params.recovery_policy ?? null,
    worktree: isWorktreeMeta(params.worktree) ? params.worktree : null,
  };
}

const createInitialState = (): Chat => {
  const persistedTabs = loadPersistedChatTabs();
  const threads: Chat["threads"] = {};

  for (const tab of persistedTabs.tabs) {
    threads[tab.id] = createPersistedThreadRuntime(tab, "agent");
  }

  const openThreadIds = persistedTabs.openThreadIds.filter(
    (id) => threads[id] !== undefined,
  );
  const currentThreadId = openThreadIds.includes(persistedTabs.currentThreadId)
    ? persistedTabs.currentThreadId
    : openThreadIds[openThreadIds.length - 1] ?? "";

  return {
    current_thread_id: currentThreadId,
    open_thread_ids: openThreadIds,
    threads,
    metadata: createThreadMetadata(threads),
    system_prompt: {},
    tool_use: "agent",
    follow_ups_enabled: undefined,
    sse_refresh_requested: null,
    stream_version: 0,
  };
};

const initialState = createInitialState();

const getRuntime = (
  state: Draft<Chat>,
  chatId: string,
): Draft<ChatThreadRuntime> | null => {
  return state.threads[chatId] ?? null;
};

const getCurrentRuntime = (
  state: Draft<Chat>,
): Draft<ChatThreadRuntime> | null => {
  return getRuntime(state, state.current_thread_id);
};

const payloadChatId = (payload: unknown): string | undefined => {
  if (payload && typeof payload === "object" && "chatId" in payload) {
    const chatId = (payload as { chatId?: unknown }).chatId;
    return typeof chatId === "string" ? chatId : undefined;
  }
  return undefined;
};

const payloadBooleanValue = (payload: boolean | { value: boolean }): boolean =>
  typeof payload === "boolean" ? payload : payload.value;

const getRuntimeForOptionalPayloadChat = (
  state: Draft<Chat>,
  payload: unknown,
): Draft<ChatThreadRuntime> | null => {
  return getRuntime(state, payloadChatId(payload) ?? state.current_thread_id);
};

function rebuildMessageIndexById(
  messages: ChatMessages,
): Record<string, number> {
  const index: Record<string, number> = Object.create(null) as Record<
    string,
    number
  >;
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if ("message_id" in msg && msg.message_id) {
      index[msg.message_id] = i;
    }
  }
  return index;
}

function findHistoryMutationIndex(
  rt: Draft<ChatThreadRuntime>,
  messageId: string,
  absoluteIndex?: number,
) {
  const index = findMessageIndexById(rt, messageId);
  if (index >= 0 || !rt.history || absoluteIndex === undefined) return index;
  const local = absoluteIndex - rt.history.start;
  return rt.thread.messages[local]?.deferred_history_row === true ? local : -1;
}

function setIndexedMessage(
  rt: Draft<ChatThreadRuntime>,
  index: number,
  message: ChatMessages[number],
) {
  rt.message_index_by_id ??= rebuildMessageIndexById(rt.thread.messages);
  const previous = rt.thread.messages[index];
  const previousId = "message_id" in previous ? previous.message_id : undefined;
  const nextId = "message_id" in message ? message.message_id : undefined;

  rt.thread.messages[index] = message;

  if (previousId && previousId !== nextId) {
    rt.message_index_by_id[previousId] = -1;
  }
  if (nextId) {
    rt.message_index_by_id[nextId] = index;
  }
}

function appendIndexedMessage(
  rt: Draft<ChatThreadRuntime>,
  message: ChatMessages[number],
) {
  rt.message_index_by_id ??= rebuildMessageIndexById(rt.thread.messages);
  const index = rt.thread.messages.length;
  rt.thread.messages.push(message);
  if ("message_id" in message && message.message_id) {
    rt.message_index_by_id[message.message_id] = index;
  }
}

function removeIndexedMessage(rt: Draft<ChatThreadRuntime>, index: number) {
  rt.message_index_by_id ??= rebuildMessageIndexById(rt.thread.messages);
  const existing = rt.thread.messages[index];
  if ("message_id" in existing && existing.message_id) {
    rt.message_index_by_id[existing.message_id] = -1;
  }

  if (index === rt.thread.messages.length - 1) {
    rt.thread.messages.pop();
    return;
  }

  rt.thread.messages.splice(index, 1);
  rt.message_index_by_id = rebuildMessageIndexById(rt.thread.messages);
}

function findMessageIndexById(
  rt: Draft<ChatThreadRuntime>,
  messageId: string,
): number {
  const indexed = rt.message_index_by_id?.[messageId];
  if (indexed != null) {
    const maybeMsg = rt.thread.messages[indexed];
    if ("message_id" in maybeMsg && maybeMsg.message_id === messageId) {
      return indexed;
    }
  }
  return rt.thread.messages.findIndex(
    (m) => "message_id" in m && m.message_id === messageId,
  );
}

function parseEventSeq(seq: string): bigint | null {
  if (!/^\d+$/.test(seq)) return null;
  try {
    return BigInt(seq);
  } catch {
    return null;
  }
}

function isWorktreeMeta(value: unknown): value is WorktreeMeta {
  if (typeof value !== "object" || value === null) return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.id === "string" &&
    typeof record.kind === "string" &&
    typeof record.root === "string" &&
    typeof record.source_workspace_root === "string" &&
    typeof record.repo_root === "string" &&
    typeof record.enforce === "boolean"
  );
}

function isBackgroundAgentTerminal(status: string): boolean {
  return (
    status === "completed" ||
    status === "failed" ||
    status === "cancelled" ||
    status === "interrupted"
  );
}

function normalizeCompressionPhase(
  value: unknown,
): CompressionPhase | undefined {
  if (
    value === "checking" ||
    value === "running" ||
    value === "applied" ||
    value === "skipped" ||
    value === "failed"
  ) {
    return value;
  }
  return undefined;
}

function normalizeCompressionReason(
  value: unknown,
): CompressionReason | undefined {
  if (
    value === "auto_compact_disabled" ||
    value === "session_compaction_disabled" ||
    value === "max_attempts_reached" ||
    value === "pending_tool_calls" ||
    value === "no_eligible_segment" ||
    value === "effective_context_unknown" ||
    value === "provider_length_stop" ||
    value === "context_length_stop" ||
    value === "pressure_low" ||
    value === "insufficient_savings" ||
    value === "no_summary_model" ||
    value === "input_too_large" ||
    value === "transient_failure" ||
    value === "source_changed" ||
    value === "pre_compact_denied"
  ) {
    return value;
  }
  return undefined;
}

function clearCompressionState(rt: Draft<ChatThreadRuntime>) {
  rt.is_compressing = false;
  rt.compression_phase = undefined;
  rt.compression_reason = undefined;
  rt.compression_pulse_seq = undefined;
}

function compressionPhaseIsActive(phase: CompressionPhase | undefined) {
  return phase === "checking" || phase === "running";
}

function applyGoalRuntimeMirror(
  rt: ChatThreadRuntime | Draft<ChatThreadRuntime>,
  runtime: Pick<
    RuntimeState,
    | "goal_active"
    | "goal_status"
    | "goal_turns_used"
    | "goal_tokens_used"
    | "goal_no_progress_turns"
  >,
) {
  const goal = rt.thread.goal;
  if (!goal) return;
  if (typeof runtime.goal_active === "boolean") {
    goal.active = runtime.goal_active;
  }
  if (runtime.goal_status !== undefined && runtime.goal_status !== null) {
    goal.status = runtime.goal_status;
  }
  if (typeof runtime.goal_turns_used === "number") {
    goal.progress.turns_used = runtime.goal_turns_used;
  }
  if (typeof runtime.goal_tokens_used === "number") {
    goal.progress.tokens_used = runtime.goal_tokens_used;
  }
  if (typeof runtime.goal_no_progress_turns === "number") {
    goal.progress.no_progress_turns = runtime.goal_no_progress_turns;
  }
}

function shouldReplaceBackgroundAgent(
  existing: { status: string; change_seq: number } | undefined,
  incoming: { status: string; change_seq: number },
): boolean {
  if (!existing) return true;
  if (incoming.change_seq > existing.change_seq) return true;
  if (incoming.change_seq < existing.change_seq) return false;
  return (
    isBackgroundAgentTerminal(incoming.status) &&
    !isBackgroundAgentTerminal(existing.status)
  );
}

function valueOrExisting<T>(value: T | undefined, existing: T): T {
  if (value === undefined) return existing;
  return value;
}

function isCodeModePreference(value: unknown): value is boolean | null {
  return value === null || typeof value === "boolean";
}

function applyRestoredThread(
  rt: Draft<ChatThreadRuntime>,
  payload: ReturnType<typeof restoreChat>["payload"],
  fallbackToolUse: ToolUse,
) {
  const restoredMessages = payload.messages.map(normalizeMessage);
  const existing = rt.thread;
  // History list entries are metadata-only stubs (messages: []). Restoring one
  // for a thread that already holds messages (e.g. populated by an SSE
  // snapshot on a live subscription) must not wipe the loaded history — the
  // subscription is deduped, so no new snapshot would ever refill it.
  const messages =
    restoredMessages.length === 0 && existing.messages.length > 0
      ? existing.messages
      : restoredMessages;
  const hasAuthoritativeSettings =
    rt.sse_status_authoritative === true || rt.settings_baseline !== undefined;
  rt.thread = {
    ...existing,
    id: payload.id,
    messages,
    model: valueOrExisting(payload.model, existing.model),
    title: valueOrExisting(payload.title, existing.title),
    tool_use: payload.tool_use ?? existing.tool_use ?? fallbackToolUse,
    mode: normalizeLegacyMode(payload.mode ?? existing.mode),
    buddy_meta: valueOrExisting(payload.buddy_meta, existing.buddy_meta),
    boost_reasoning:
      !hasAuthoritativeSettings && "boost_reasoning" in payload
        ? payload.boost_reasoning
        : existing.boost_reasoning,
    context_tokens_cap: valueOrExisting(
      payload.context_tokens_cap,
      existing.context_tokens_cap,
    ),
    include_project_info: valueOrExisting(
      payload.include_project_info,
      existing.include_project_info,
    ),
    increase_max_tokens: valueOrExisting(
      payload.increase_max_tokens,
      existing.increase_max_tokens,
    ),
    project_name: valueOrExisting(payload.project_name, existing.project_name),
    isTitleGenerated: valueOrExisting(
      payload.isTitleGenerated,
      existing.isTitleGenerated,
    ),
    new_chat_suggested: valueOrExisting(
      payload.new_chat_suggested,
      existing.new_chat_suggested,
    ),
    createdAt: valueOrExisting(payload.createdAt, existing.createdAt),
    updatedAt: valueOrExisting(payload.updatedAt, existing.updatedAt),
    last_user_message_id: valueOrExisting(
      payload.last_user_message_id,
      existing.last_user_message_id,
    ),
    parent_id: valueOrExisting(payload.parent_id, existing.parent_id),
    link_type: valueOrExisting(payload.link_type, existing.link_type),
    root_chat_id: valueOrExisting(payload.root_chat_id, existing.root_chat_id),
    worktree: valueOrExisting(payload.worktree, existing.worktree),
    task_meta: valueOrExisting(payload.task_meta, existing.task_meta),
    is_task_chat: valueOrExisting(payload.is_task_chat, existing.is_task_chat),
    auto_approve_editing_tools: valueOrExisting(
      payload.auto_approve_editing_tools,
      existing.auto_approve_editing_tools,
    ),
    auto_approve_dangerous_commands: valueOrExisting(
      payload.auto_approve_dangerous_commands,
      existing.auto_approve_dangerous_commands,
    ),
    reasoning_effort: valueOrExisting(
      payload.reasoning_effort,
      existing.reasoning_effort,
    ),
    thinking_budget: valueOrExisting(
      payload.thinking_budget,
      existing.thinking_budget,
    ),
    temperature: valueOrExisting(payload.temperature, existing.temperature),
    frequency_penalty: valueOrExisting(
      payload.frequency_penalty,
      existing.frequency_penalty,
    ),
    max_tokens: valueOrExisting(payload.max_tokens, existing.max_tokens),
    parallel_tool_calls: valueOrExisting(
      payload.parallel_tool_calls,
      existing.parallel_tool_calls,
    ),
    auto_enrichment_enabled: valueOrExisting(
      payload.auto_enrichment_enabled,
      existing.auto_enrichment_enabled,
    ),
    code_mode_enabled: valueOrExisting(
      payload.code_mode_enabled,
      existing.code_mode_enabled,
    ),
    auto_compact_enabled: valueOrExisting(
      payload.auto_compact_enabled,
      existing.auto_compact_enabled,
    ),
    goal: valueOrExisting(payload.goal, existing.goal),
  };
  rt.streaming = false;
  rt.reply_cut_off = undefined;
  rt.waiting_for_response = false;
  rt.prevent_send = false;
  rt.error = null;
  rt.session_state = payload.session_state ?? "idle";
  rt.review_readiness = undefined;
  rt.confirmation.pause = false;
  rt.confirmation.pause_reasons = [];
  rt.confirmation.status.wasInteracted = false;
  rt.confirmation.status.confirmationStatus = true;
  clearCompressionState(rt);
  rt.task_goal_expanded = rt.task_goal_expanded ?? false;
  rt.message_index_by_id = rebuildMessageIndexById(messages);
}

const metadataActions = new Set<string>([
  hydratePersistedChatTabs.type,
  setToolUse.type,
  setThreadMode.type,
  setThreadWorktree.type,
  setPreventSend.type,
  enableSend.type,
  setAreFollowUpsEnabled.type,
  clearChatError.type,
  setChatModel.type,
  setSystemPrompt.type,
  newChatAction.type,
  adoptFreshChat.type,
  createChatWithId.type,
  replaceDraftSettings.type,
  backUpMessages.type,
  setAutoApproveEditingTools.type,
  setAutoApproveDangerousCommands.type,
  setIsNewChatSuggested.type,
  setIsNewChatSuggestionRejected.type,
  setBoostReasoning.type,
  setReasoningEffort.type,
  setThinkingBudget.type,
  setTemperature.type,
  setFrequencyPenalty.type,
  setMaxTokens.type,
  setAutoCompressionCap.type,
  setContextTokensCap.type,
  setParallelToolCalls.type,
  setTaskWidgetExpanded.type,
  setTaskGoalExpanded.type,
  openBuddyChat.type,
  newBuddyChatAction.type,
  setAutoEnrichmentEnabled.type,
  setAutoCompactEnabled.type,
  markMemoryEnrichmentUserTouched.type,
  setManualPreviewItems.type,
  removeManualPreviewItem.type,
  clearManualPreviewItems.type,
  setLastUserMessageId.type,
  removeChatFromCache.type,
  closeThread.type,
  reorderOpenThreads.type,
  restoreChat.type,
  switchToThread.type,
  updateOpenThread.type,
  updateChatRuntimeFromSessionState.type,
  saveTitle.type,
  newIntegrationChat.type,
  setSendImmediately.type,
  setChatMode.type,
  setIntegrationData.type,
  setIsWaitingForResponse.type,
  markThreadSseError.type,
  setMaxNewTokens.type,
  fixBrokenToolMessages.type,
  upsertToolCall.type,
  setIncreaseMaxTokens.type,
  setIncludeProjectInfo.type,
  setThreadPauseReasons.type,
  clearThreadPauseReasons.type,
  setThreadConfirmationStatus.type,
  addThreadAttachment.type,
  removeThreadAttachments.type,
  addThreadImage.type,
  removeThreadImageByIndex.type,
  resetThreadImages.type,
  addThreadTextFile.type,
  removeThreadTextFileByIndex.type,
  resetThreadTextFiles.type,
  setSseStatus.type,
  removeSseConnection.type,
  clearAllSseConnections.type,
  applyChatEvent.type,
  observeChatSettingsHeader.type,
  beginChatSettingsStream.type,
  clearChatSettingsConnection.type,
  replaceChatSettingsIntent.type,
  requestSseRefresh.type,
  markQueuedCommandCancelled.type,
  clearSseRefreshRequest.type,
]);

/** Live displays kept per run, like the engine's cap on stored displays. */
const PYTHON_LIVE_DISPLAYS = 12;

function pythonStdoutTail(stdout: string): string {
  const bytes = new TextEncoder().encode(stdout);
  if (bytes.length <= 16384) return stdout;
  let start = bytes.length - 16384;
  while ((bytes[start] & 0xc0) === 0x80) start++;
  return new TextDecoder().decode(bytes.subarray(start));
}

/** Stored valid results replace transient state; truncation also drops orphaned finished runs. */
function prunePythonRuns(rt: Draft<ChatThreadRuntime>, removeOrphans = false) {
  for (const [toolCallId, run] of Object.entries(rt.pythonRuns ?? {})) {
    const stored = rt.thread.messages.some((message) => {
      if (!isToolMessage(message) || message.tool_call_id !== toolCallId)
        return false;
      const extra = message.extra?.python;
      return isPythonRunExtra(extra) && extra.run_id === run.run_id;
    });
    if (run.status === "finished" && (stored || removeOrphans))
      delete rt.pythonRuns?.[toolCallId];
  }
}

function applySubmissionReceipt(
  rt: Draft<ChatThreadRuntime>,
  receipt: import("./types").SubmissionReceipt,
) {
  const id = receipt.requestId;
  if (id === "__proto__") return;
  const receipts = (rt.submission_receipts ??= {});
  const previous = Object.prototype.hasOwnProperty.call(receipts, id)
    ? receipts[id]
    : undefined;
  if (
    previous &&
    (previous.state === "dispatched" ||
      previous.state === "rejected" ||
      previous.state === "cancelled" ||
      (previous.state === "saved" &&
        ["queued", "preparing"].includes(receipt.state)) ||
      (previous.state === "preparing" && receipt.state === "queued"))
  )
    return;
  receipts[id] = receipt;
  const ids = Object.keys(receipts);
  if (ids.length > 256 && ids[0]) Reflect.deleteProperty(receipts, ids[0]);
}

function clearPythonAuthority(rt: ChatThreadRuntime) {
  if (rt.pythonRuns && Object.keys(rt.pythonRuns).length) rt.pythonRuns = {};
  if (rt.pythonApprovals && Object.keys(rt.pythonApprovals).length)
    rt.pythonApprovals = {};
}

function clearApprovalAuthority(rt: ChatThreadRuntime) {
  clearPythonAuthority(rt);
  const confirmation = (rt as Partial<ChatThreadRuntime>).confirmation;
  if (!confirmation) return;
  confirmation.pause = false;
  if (confirmation.pause_reasons.length) confirmation.pause_reasons = [];
}

function queueSseRefresh(state: Chat, chatId: string) {
  const pending = state.sse_refresh_requested;
  if (!pending) state.sse_refresh_requested = chatId;
  else if (typeof pending === "string") {
    if (pending !== chatId) state.sse_refresh_requested = [pending, chatId];
  } else if (!pending.includes(chatId)) pending.push(chatId);
}

export const chatReducer = createReducer(initialState, (builder) => {
  builder.addCase(clearPythonLiveState, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (!rt) return;
    clearPythonAuthority(rt);
  });
  builder.addCase(removePythonApproval, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt?.pythonApprovals) {
      const { [action.payload.requestId]: _, ...pending } = rt.pythonApprovals;
      rt.pythonApprovals = pending;
    }
  });
  builder.addCase(sharedWorkspacesReceived, (state, { payload }) => {
    const removed = new Set(payload.removed);
    if (payload.clearRemovedChats)
      for (const id of removed) Reflect.deleteProperty(state.threads, id);
    const open = new Set(
      state.open_thread_ids.filter((id) => !removed.has(id)),
    );
    for (const tab of payload.chats) {
      if (!getRuntime(state, tab.id))
        state.threads[tab.id] = createPersistedThreadRuntime(
          tab,
          state.tool_use,
        );
      open.add(tab.id);
    }
    state.open_thread_ids = [...open];
    if (!open.has(state.current_thread_id))
      state.current_thread_id = state.open_thread_ids.at(-1) ?? "";
    refreshThreadMetadata(state);
  });
  builder.addCase(hydratePersistedChatTabs, (state) => {
    const persistedTabs = loadPersistedChatTabs();
    const threads: Chat["threads"] = {};

    for (const tab of persistedTabs.tabs) {
      threads[tab.id] =
        state.threads[tab.id] ?? createPersistedThreadRuntime(tab, "agent");
    }

    const openThreadIds = persistedTabs.openThreadIds.filter(
      (id) => threads[id] !== undefined,
    );
    const currentThreadId = openThreadIds.includes(
      persistedTabs.currentThreadId,
    )
      ? persistedTabs.currentThreadId
      : openThreadIds[openThreadIds.length - 1] ?? "";

    state.threads = threads;
    state.open_thread_ids = openThreadIds;
    state.current_thread_id = currentThreadId;
  });

  builder.addCase(setToolUse, (state, action) => {
    state.tool_use = action.payload;
  });

  builder.addCase(setThreadMode, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt && rt.thread.messages.length === 0) {
      rt.thread.mode = action.payload.mode;
      const defaults = action.payload.threadDefaults;
      if (defaults) {
        if (defaults.include_project_info !== undefined) {
          rt.thread.include_project_info = defaults.include_project_info;
        }
        if (defaults.auto_approve_editing_tools !== undefined) {
          rt.thread.auto_approve_editing_tools =
            defaults.auto_approve_editing_tools;
        }
        if (defaults.auto_approve_dangerous_commands !== undefined) {
          rt.thread.auto_approve_dangerous_commands =
            defaults.auto_approve_dangerous_commands;
        }
      }
    }
  });

  builder.addCase(setThreadWorktree, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      rt.thread.worktree = action.payload.worktree;
    }
  });

  builder.addCase(setPreventSend, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.prevent_send = true;
  });

  builder.addCase(enableSend, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.prevent_send = false;
  });

  builder.addCase(setAreFollowUpsEnabled, (state, action) => {
    state.follow_ups_enabled = action.payload;
  });

  builder.addCase(clearChatError, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.error = null;
  });

  builder.addCase(setChatModel, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (!rt || rt.draft_settings) return;
    Object.assign(rt.thread, chatModelPatch(rt.thread, action.payload.model));
    if (action.payload.modelMaxContextTokens !== undefined) {
      syncThreadContextLimitToModelMax(
        rt.thread,
        action.payload.modelMaxContextTokens,
      );
    }
  });

  builder.addCase(setSystemPrompt, (state, action) => {
    state.system_prompt = action.payload;
  });

  builder.addCase(newChatAction, (state, action) => {
    const mode = action.payload?.mode ?? getThreadMode({});
    if (action.payload?.ordinaryDraft) {
      const draft = createOrdinaryDraft(action.payload);
      const id = draft.thread.id;
      state.threads[id] = draft;
      state.open_thread_ids.push(id);
      state.current_thread_id = id;
      return;
    }
    const currentRt = getCurrentRuntime(state);
    const lastParams = getLastThreadParams(mode);
    const newRuntime = createThreadRuntime(state.tool_use, null, mode);
    newRuntime.locally_created = true;

    newRuntime.thread.model = lastParams.model ?? currentRt?.thread.model ?? "";
    newRuntime.thread.boost_reasoning =
      lastParams.boost_reasoning ?? currentRt?.thread.boost_reasoning ?? false;
    newRuntime.thread.reasoning_effort = lastParams.reasoning_effort;
    newRuntime.thread.thinking_budget = lastParams.thinking_budget;
    newRuntime.thread.max_tokens = lastParams.max_tokens;
    newRuntime.thread.increase_max_tokens =
      lastParams.increase_max_tokens ??
      currentRt?.thread.increase_max_tokens ??
      false;
    newRuntime.thread.include_project_info =
      lastParams.include_project_info ??
      currentRt?.thread.include_project_info ??
      true;

    if (action.payload?.title) {
      newRuntime.thread.title = action.payload.title;
    }

    const newId = newRuntime.thread.id;
    state.threads[newId] = newRuntime;
    state.open_thread_ids.push(newId);
    state.current_thread_id = newId;
  });

  builder.addCase(createChatWithId, (state, action) => {
    const {
      id,
      title,
      isTaskChat,
      openTab,
      locallyCreated,
      activate,
      mode,
      taskMeta,
      model,
      parentId,
      linkType,
      rootChatId,
      worktree,
    } = action.payload;
    const existingRt = state.threads[id];

    if (existingRt) {
      if (isTaskChat) {
        existingRt.thread.is_task_chat = true;
      }
      if (openTab !== false && !state.open_thread_ids.includes(id)) {
        state.open_thread_ids.push(id);
      }
      if (title && !existingRt.thread.title) {
        existingRt.thread.title = title;
      }
      if (mode) {
        existingRt.thread.mode = normalizeLegacyMode(mode);
      }
      if (taskMeta) {
        existingRt.thread.task_meta = taskMeta;
      }
      if (model && !existingRt.thread.model) {
        existingRt.thread.model = model;
      }
      if (worktree !== undefined) {
        existingRt.thread.worktree = worktree;
      }
      if (parentId !== undefined) {
        existingRt.thread.parent_id = parentId;
      }
      if (linkType !== undefined) {
        existingRt.thread.link_type = linkType;
      }
      if (rootChatId !== undefined) {
        existingRt.thread.root_chat_id = rootChatId;
      }
      if (activate !== false) {
        state.current_thread_id = id;
      }
      return;
    }

    const currentRt = getCurrentRuntime(state);
    const effectiveMode = normalizeLegacyMode(mode ?? getThreadMode({}));
    const lastParams = getLastThreadParams(effectiveMode);
    const newRuntime = createThreadRuntime(state.tool_use, null, effectiveMode);
    newRuntime.locally_created = locallyCreated;

    newRuntime.thread.id = id;
    newRuntime.thread.model =
      model ?? lastParams.model ?? currentRt?.thread.model ?? "";
    newRuntime.thread.boost_reasoning =
      lastParams.boost_reasoning ?? currentRt?.thread.boost_reasoning ?? false;
    newRuntime.thread.reasoning_effort = lastParams.reasoning_effort;
    newRuntime.thread.thinking_budget = lastParams.thinking_budget;
    newRuntime.thread.max_tokens = lastParams.max_tokens;
    newRuntime.thread.increase_max_tokens =
      lastParams.increase_max_tokens ??
      currentRt?.thread.increase_max_tokens ??
      false;
    newRuntime.thread.include_project_info =
      lastParams.include_project_info ??
      currentRt?.thread.include_project_info ??
      true;

    if (title) {
      newRuntime.thread.title = title;
    }
    if (isTaskChat) {
      newRuntime.thread.is_task_chat = true;
    }
    if (taskMeta) {
      newRuntime.thread.task_meta = taskMeta;
    }
    if (worktree !== undefined) {
      newRuntime.thread.worktree = worktree;
    }
    if (parentId !== undefined) {
      newRuntime.thread.parent_id = parentId;
    }
    if (linkType !== undefined) {
      newRuntime.thread.link_type = linkType;
    }
    if (rootChatId !== undefined) {
      newRuntime.thread.root_chat_id = rootChatId;
    }

    state.threads[id] = newRuntime;
    if (openTab !== false) {
      state.open_thread_ids.push(id);
    }
    if (activate !== false) {
      state.current_thread_id = id;
    }
  });

  builder.addCase(backUpMessages, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.error = null;
      rt.thread.messages = action.payload.messages;
    }
  });

  builder.addCase(setAutoApproveEditingTools, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.auto_approve_editing_tools = action.payload.value;
  });

  builder.addCase(setAutoApproveDangerousCommands, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.auto_approve_dangerous_commands = action.payload.value;
  });

  builder.addCase(setIsNewChatSuggested, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt)
      rt.thread.new_chat_suggested = { wasSuggested: action.payload.value };
  });

  builder.addCase(setIsNewChatSuggestionRejected, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      rt.prevent_send = false;
      rt.thread.new_chat_suggested = {
        ...rt.thread.new_chat_suggested,
        wasRejectedByUser: action.payload.value,
      };
    }
  });

  builder.addCase(setBoostReasoning, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) {
      rt.thread.boost_reasoning = action.payload.value;
      // Reasoning implies temperature must be unset (treated as "None").
      if (action.payload.value) {
        rt.thread.temperature = undefined;
      }
    }
  });

  builder.addCase(setReasoningEffort, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) {
      rt.thread.reasoning_effort = action.payload.value;
      if (action.payload.value != null) {
        rt.thread.temperature = null;
      }
    }
  });

  builder.addCase(setThinkingBudget, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) {
      rt.thread.thinking_budget = action.payload.value;
      if (action.payload.value != null) {
        rt.thread.temperature = null;
      }
    }
  });

  builder.addCase(setTemperature, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.temperature = action.payload.value;
  });

  builder.addCase(setFrequencyPenalty, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.frequency_penalty = action.payload.value;
  });

  builder.addCase(setMaxTokens, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.max_tokens = action.payload.value;
  });

  builder.addCase(setAutoCompressionCap, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.auto_compression_cap = action.payload.value;
  });

  builder.addCase(setContextTokensCap, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.context_tokens_cap = action.payload.value ?? undefined;
  });

  builder.addCase(setParallelToolCalls, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.parallel_tool_calls = action.payload.value;
  });

  builder.addCase(setTaskWidgetExpanded, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.task_widget_expanded = action.payload.expanded;
  });

  builder.addCase(setTaskGoalExpanded, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.task_goal_expanded = action.payload.expanded;
  });

  builder.addCase(openBuddyChat, (state, action) => {
    const { chat_id, title } = action.payload;
    const existingRt = getRuntime(state, chat_id);
    if (existingRt) {
      if (title && !existingRt.thread.title) {
        existingRt.thread.title = title;
      }
      if (!state.open_thread_ids.includes(chat_id)) {
        state.open_thread_ids.push(chat_id);
      }
      state.current_thread_id = chat_id;
      return;
    }
    const newRuntime = createThreadRuntime(state.tool_use, null, "buddy");
    newRuntime.thread.id = chat_id;
    newRuntime.thread.buddy_meta = {
      is_buddy_chat: true,
      buddy_chat_kind: "conversation",
      workflow_id: null,
    };
    if (title) newRuntime.thread.title = title;
    state.threads[chat_id] = newRuntime;
    state.open_thread_ids.push(chat_id);
    state.current_thread_id = chat_id;
  });

  builder.addCase(newBuddyChatAction, (state, action) => {
    const { chat_id } = action.payload;
    const existingRt = getRuntime(state, chat_id);
    if (existingRt) {
      if (!state.open_thread_ids.includes(chat_id)) {
        state.open_thread_ids.push(chat_id);
      }
      state.current_thread_id = chat_id;
      return;
    }
    const newRuntime = createThreadRuntime(state.tool_use, null, "buddy");
    newRuntime.thread.id = chat_id;
    newRuntime.thread.buddy_meta = {
      is_buddy_chat: true,
      buddy_chat_kind: "conversation",
      workflow_id: null,
    };
    state.threads[chat_id] = newRuntime;
    state.open_thread_ids.push(chat_id);
    state.current_thread_id = chat_id;
  });

  builder.addCase(setAutoEnrichmentEnabled, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.auto_enrichment_enabled = action.payload.value;
  });

  builder.addCase(setAutoCompactEnabled, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.auto_compact_enabled = action.payload.value;
  });

  builder.addCase(markMemoryEnrichmentUserTouched, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) rt.memory_enrichment_user_touched = true;
  });

  builder.addCase(setManualPreviewItems, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      rt.manual_preview_items = action.payload.items;
      rt.manual_preview_ran = true;
    }
  });

  builder.addCase(removeManualPreviewItem, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      rt.manual_preview_items = rt.manual_preview_items.filter(
        (_, i) => i !== action.payload.index,
      );
    }
  });

  builder.addCase(clearManualPreviewItems, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      rt.manual_preview_items = [];
      rt.manual_preview_ran = false;
    }
  });

  builder.addCase(setLastUserMessageId, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) rt.thread.last_user_message_id = action.payload.messageId;
  });

  builder.addCase(removeChatFromCache, (state, action) => {
    const id = action.payload.id;
    const rt = state.threads[id];
    if (rt && !rt.streaming && !rt.confirmation.pause) {
      const { [id]: _, ...rest } = state.threads;
      state.threads = rest;
      state.open_thread_ids = state.open_thread_ids.filter((tid) => tid !== id);
    }
  });

  builder.addCase(closeThread, (state, action) => {
    const id = action.payload.id;
    const force = action.payload.force ?? false;
    state.open_thread_ids = state.open_thread_ids.filter((tid) => tid !== id);
    const rt = state.threads[id];
    if (rt?.review_readiness !== undefined) rt.review_readiness = undefined;
    if (
      rt &&
      (force ||
        (!rt.streaming && !rt.waiting_for_response && !rt.confirmation.pause))
    ) {
      const { [id]: _, ...rest } = state.threads;
      state.threads = rest;
    }
    if (state.current_thread_id === id) {
      state.current_thread_id = state.open_thread_ids[0] ?? "";
    }
  });

  builder.addCase(reorderOpenThreads, (state, action) => {
    const { sourceId, targetId } = action.payload;
    if (sourceId === targetId) return;
    const sourceIndex = state.open_thread_ids.indexOf(sourceId);
    const targetIndex = state.open_thread_ids.indexOf(targetId);
    if (sourceIndex === -1 || targetIndex === -1) return;
    const [source] = state.open_thread_ids.splice(sourceIndex, 1);
    state.open_thread_ids.splice(targetIndex, 0, source);
  });

  builder.addCase(restoreChat, (state, action) => {
    const existingRt = getRuntime(state, action.payload.id);
    if (existingRt) {
      applyRestoredThread(existingRt, action.payload, state.tool_use);
      if (!state.open_thread_ids.includes(action.payload.id)) {
        state.open_thread_ids.push(action.payload.id);
      }
      state.current_thread_id = action.payload.id;
      return;
    }

    const newRuntime: ChatThreadRuntime = {
      thread: {
        id: action.payload.id,
        messages: [],
        model: "",
        title: "",
        tool_use: state.tool_use,
        mode: normalizeLegacyMode(action.payload.mode),
        new_chat_suggested: { wasSuggested: false },
      },
      streaming: false,
      waiting_for_response: false,
      prevent_send: false,
      error: null,
      queued_items: [],
      command_acks: {},
      send_immediately: false,
      attached_images: [],
      attached_text_files: [],
      background_agents: {},
      pythonRuns: {},
      pythonApprovals: {},
      confirmation: {
        pause: false,
        pause_reasons: [],
        status: {
          wasInteracted: false,
          confirmationStatus: true,
        },
      },
      snapshot_received: false,
      task_widget_expanded: false,
      task_goal_expanded: false,
      memory_enrichment_user_touched: false,
      manual_preview_items: [],
      manual_preview_ran: false,
    };
    applyRestoredThread(newRuntime, action.payload, state.tool_use);

    state.threads[action.payload.id] = newRuntime;
    if (!state.open_thread_ids.includes(action.payload.id)) {
      state.open_thread_ids.push(action.payload.id);
    }
    state.current_thread_id = action.payload.id;
  });

  builder.addCase(switchToThread, (state, action) => {
    const { id, openTab } = action.payload;
    const existingRt = getRuntime(state, id);

    if (!existingRt) {
      // eslint-disable-next-line no-console
      console.warn(`[switchToThread] No runtime for ${id}`);
    }

    if (existingRt) {
      if (openTab !== false && !state.open_thread_ids.includes(id)) {
        state.open_thread_ids.push(id);
      }
      state.current_thread_id = id;
    }
  });

  builder.addCase(updateOpenThread, (state, action) => {
    const existingRt = getRuntime(state, action.payload.id);
    if (!existingRt) return;

    const incomingTitle = action.payload.thread.title;
    const incomingGenerated = action.payload.thread.isTitleGenerated;

    if (incomingTitle) {
      if (incomingGenerated === true) {
        if (!existingRt.thread.isTitleGenerated) {
          existingRt.thread.title = incomingTitle;
          existingRt.thread.isTitleGenerated = true;
        }
      } else if (incomingGenerated === false) {
        existingRt.thread.title = incomingTitle;
        existingRt.thread.isTitleGenerated = false;
      }
    }

    const isCurrentThread = action.payload.id === state.current_thread_id;
    if (
      !existingRt.streaming &&
      !existingRt.waiting_for_response &&
      !existingRt.error &&
      !isCurrentThread
    ) {
      const {
        title: _title,
        isTitleGenerated: _isTitleGenerated,
        messages: _messages,
        ...otherFields
      } = action.payload.thread;
      existingRt.thread = {
        ...existingRt.thread,
        ...otherFields,
      };
    }
  });

  builder.addCase(updateChatRuntimeFromSessionState, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (!rt) return;

    const sessionState = action.payload.session_state;

    if (rt.sse_status_authoritative && action.payload.source === "sidebar") {
      return;
    }

    rt.session_state = sessionState;
    rt.streaming = sessionState === "generating";
    rt.waiting_for_response =
      sessionState === "generating" ||
      sessionState === "executing_tools" ||
      sessionState === "waiting_ide";
    rt.prevent_send = false;

    if (sessionState === "paused") {
      rt.confirmation.pause = true;
      if (rt.confirmation.pause_reasons.length === 0) {
        queueSseRefresh(state, action.payload.id);
      }
    } else if (
      sessionState === "idle" ||
      sessionState === "error" ||
      sessionState === "completed" ||
      sessionState === "waiting_user_input"
    ) {
      rt.confirmation.pause = false;
      rt.confirmation.pause_reasons = [];
    }

    if (sessionState === "error") {
      rt.error = action.payload.error ?? "An error occurred";
    } else if (
      sessionState === "idle" ||
      sessionState === "completed" ||
      sessionState === "waiting_user_input"
    ) {
      rt.error = null;
    }
  });

  builder.addCase(saveTitle, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.thread.title = action.payload.title;
      rt.thread.isTitleGenerated = action.payload.isTitleGenerated;
    }
  });

  builder.addCase(newIntegrationChat, (state, action) => {
    const currentRt = getCurrentRuntime(state);
    const newRuntime = createThreadRuntime(
      "agent",
      action.payload.integration,
      "configurator",
    );
    newRuntime.thread.last_user_message_id = action.payload.request_attempt_id;
    newRuntime.thread.messages = action.payload.messages;
    if (currentRt) {
      newRuntime.thread.model = currentRt.thread.model;
    }

    const newId = newRuntime.thread.id;
    state.threads[newId] = newRuntime;
    state.open_thread_ids.push(newId);
    state.current_thread_id = newId;
  });

  builder.addCase(setSendImmediately, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (rt) rt.send_immediately = payloadBooleanValue(action.payload);
  });

  builder.addCase(setChatMode, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (rt?.draft_settings) return;
    if (rt) {
      rt.thread.mode =
        typeof action.payload === "string"
          ? action.payload
          : action.payload.mode;
    }
  });

  builder.addCase(setIntegrationData, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (!rt) return;
    if (action.payload && "value" in action.payload) {
      rt.thread.integration = action.payload.value;
      return;
    }
    if (action.payload === null) {
      rt.thread.integration = null;
      return;
    }
    const { chatId: _chatId, ...integration } = action.payload;
    rt.thread.integration = integration;
  });

  builder.addCase(setIsWaitingForResponse, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) rt.waiting_for_response = action.payload.value;
  });

  builder.addCase(prependChatHistory, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (
      !rt?.history ||
      rt.history.start !== payload.before ||
      rt.history.revision !== payload.revision ||
      payload.start + payload.messages.length !== payload.before
    )
      return;
    rt.thread.messages = [
      ...payload.messages.map(normalizeMessage),
      ...rt.thread.messages,
    ];
    rt.history.start = payload.start;
    rt.history.usage_before = payload.usage_before;
    rt.message_index_by_id = rebuildMessageIndexById(rt.thread.messages);
  });

  builder.addCase(markThreadSseError, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (!rt) return;
    const { recoverable = false } = action.payload;
    rt.reply_cut_off = recoverable && (rt.streaming || rt.reply_cut_off);
    clearApprovalAuthority(rt);
    clearCompressionState(rt);
    const wasBusy =
      rt.streaming ||
      rt.waiting_for_response ||
      rt.session_state === "generating" ||
      rt.session_state === "executing_tools" ||
      rt.session_state === "waiting_ide";
    if (action.payload.final) {
      rt.subscription_failure = action.payload.error;
      // Once the chat itself is lost, only a snapshot brings it back.
      rt.subscription_recoverable =
        recoverable && rt.subscription_recoverable !== false;
    }
    if (!wasBusy) return;

    rt.streaming = false;
    rt.waiting_for_response = false;
    rt.prevent_send = false;
    rt.session_state = "error";
    rt.error = action.payload.error;
  });

  builder.addCase(setMaxNewTokens, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (rt) {
      syncThreadContextLimitToModelMax(
        rt.thread,
        typeof action.payload === "number"
          ? action.payload
          : action.payload.value,
      );
    }
  });

  builder.addCase(fixBrokenToolMessages, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (!rt || rt.thread.messages.length === 0) return;
    const lastMessage = rt.thread.messages[rt.thread.messages.length - 1];
    if (!isToolCallMessage(lastMessage)) return;
    if (lastMessage.tool_calls.every(validateToolCall)) return;
    const validToolCalls = lastMessage.tool_calls.filter(validateToolCall);
    const messages = rt.thread.messages.slice(0, -1);
    const newMessage = { ...lastMessage, tool_calls: validToolCalls };
    rt.thread.messages = [...messages, newMessage];
  });

  builder.addCase(upsertToolCall, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      maybeAppendToolCallResultFromIdeToMessages(
        rt.thread.messages,
        action.payload.toolCallId,
        action.payload.accepted,
        action.payload.replaceOnly,
      );
    }
  });

  builder.addCase(setIncreaseMaxTokens, (state, action) => {
    const rt = getRuntimeForOptionalPayloadChat(state, action.payload);
    if (rt) rt.thread.increase_max_tokens = payloadBooleanValue(action.payload);
  });

  builder.addCase(setIncludeProjectInfo, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.draft_settings) return;
    if (rt) rt.thread.include_project_info = action.payload.value;
  });

  builder.addCase(setThreadPauseReasons, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.confirmation.pause = true;
      rt.confirmation.pause_reasons = action.payload.pauseReasons;
      rt.confirmation.status.wasInteracted = false;
      rt.confirmation.status.confirmationStatus = false;
      rt.streaming = false;
      rt.waiting_for_response = false;
    }
  });

  builder.addCase(clearThreadPauseReasons, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.confirmation.pause = false;
      rt.confirmation.pause_reasons = [];
    }
  });

  builder.addCase(setThreadConfirmationStatus, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.confirmation.status.wasInteracted = action.payload.wasInteracted;
      rt.confirmation.status.confirmationStatus =
        action.payload.confirmationStatus;
    }
  });

  builder.addCase(addThreadAttachment, (state, { payload }) => {
    const rt = getRuntime(state, payload.id);
    if (!rt) return;
    if ((rt.attached_files?.length ?? 0) >= MAX_ATTACHED_IMAGES) {
      rt.error = `Attachment limit reached (${MAX_ATTACHED_IMAGES})`;
      return;
    }
    (rt.attached_files ??= []).push(payload.file);
  });
  builder.addCase(removeThreadAttachments, (state, { payload }) => {
    const rt = getRuntime(state, payload.id);
    if (rt?.attached_files)
      rt.attached_files = rt.attached_files.filter(
        (file) => !payload.fileIds.includes(file.id),
      );
  });
  builder.addCase(addThreadImage, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt && rt.attached_images.length < MAX_ATTACHED_IMAGES) {
      rt.attached_images.push(action.payload.image);
    } else if (rt) {
      rt.error = `Attachment limit reached (${MAX_ATTACHED_IMAGES})`;
    }
  });

  builder.addCase(removeThreadImageByIndex, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.attached_images = rt.attached_images.filter(
        (_, index) => index !== action.payload.index,
      );
    }
  });

  builder.addCase(resetThreadImages, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.attached_images = [];
    }
  });

  builder.addCase(addThreadTextFile, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.attached_text_files.push(action.payload.file);
    }
  });

  builder.addCase(removeThreadTextFileByIndex, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.attached_text_files = rt.attached_text_files.filter(
        (_, index) => index !== action.payload.index,
      );
    }
  });

  builder.addCase(resetThreadTextFiles, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt) {
      rt.attached_text_files = [];
    }
  });

  builder.addCase(setSseStatus, (state, action) => {
    if (action.payload.status === "connected") return;
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      clearApprovalAuthority(rt);
      rt.sse_status_authoritative = false;
      rt.settings_baseline = undefined;
      rt.settings_revision = undefined;
      rt.settings_stream_id = undefined;
    }
  });
  builder.addCase(removeSseConnection, (state, action) => {
    const rt = getRuntime(state, action.payload.chatId);
    if (rt) {
      if (rt.streaming) rt.reply_cut_off = true;
      clearApprovalAuthority(rt);
      rt.sse_status_authoritative = false;
      rt.settings_baseline = undefined;
      rt.settings_revision = undefined;
      rt.review_readiness = undefined;
    }
  });
  builder.addCase(clearAllSseConnections, (state) => {
    for (const rt of Object.values(state.threads)) {
      if (rt) {
        clearApprovalAuthority(rt);
        rt.sse_status_authoritative = false;
        rt.settings_baseline = undefined;
        rt.settings_revision = undefined;
        rt.review_readiness = undefined;
      }
    }
  });

  builder.addCase(accountChanged, (state) => {
    state.current_thread_id = "";
    state.open_thread_ids = [];
    state.threads = {};
    state.metadata = createThreadMetadata({});
    state.sse_refresh_requested = null;
  });
  builder.addCase(chatAccessDenied, (state, { payload: { id } }) => {
    if (!getRuntime(state, id)) return;
    const locked = createThreadRuntime(state.tool_use);
    locked.thread.id = id;
    locked.thread.title = "Private chat";
    state.threads[id] = locked;
    refreshThreadMetadata(state, id);
  });
  builder.addCase(taskAccessDenied, (state, { payload: { id } }) => {
    for (const runtime of Object.values(state.threads)) {
      if (runtime?.thread.task_meta?.task_id !== id) continue;
      const locked = createThreadRuntime(state.tool_use);
      locked.thread.id = runtime.thread.id;
      locked.thread.title = "Private chat";
      state.threads[runtime.thread.id] = locked;
    }
    refreshThreadMetadata(state);
  });
  builder.addCase(workerChatsInvalidated, (state, { payload }) => {
    for (const id of payload) {
      const rt = getRuntime(state, id);
      if (!rt) continue;
      clearApprovalAuthority(rt);
      rt.sse_status_authoritative = false;
      rt.settings_stream_id = undefined;
      rt.settings_baseline = undefined;
      rt.settings_revision = undefined;
      rt.settings_intent = undefined;
      rt.fresh_settings_revision = undefined;
      rt.fresh_send_unknown = undefined;
      rt.fresh_send_pending = undefined;
      rt.worker_resume_pending = true;
      rt.send_immediately = false;
      rt.submission_incarnation = undefined;
      rt.submission_sequence = undefined;
      rt.submission_receipts = undefined;
    }
  });
  builder.addCase(stopEventBus, (state) => {
    for (const rt of Object.values(state.threads))
      if (rt) clearApprovalAuthority(rt);
  });
  builder.addCase(eventBusSlice.actions.statusChanged, (state, { payload }) => {
    if (payload.status === "connected") return;
    for (const rt of Object.values(state.threads)) {
      if (!rt) continue;
      clearApprovalAuthority(rt);
      if (payload.requireFreshChat) rt.sse_status_authoritative = false;
    }
  });
  builder.addCase(requestBusTopicReset, (state, { payload }) => {
    if (payload.topic !== "chat.thread" || !payload.chat_id) return;
    const rt = getRuntime(state, payload.chat_id);
    if (rt) clearApprovalAuthority(rt);
  });
  builder.addCase(
    eventBusSlice.actions.projectionReceived,
    (state, { payload }) => {
      if (
        !payload.projection.refreshing ||
        !payload.id.startsWith('["chat.thread",')
      )
        return;
      const parts: unknown = JSON.parse(payload.id);
      if (!Array.isArray(parts) || typeof parts[2] !== "string") return;
      const rt = getRuntime(state, parts[2]);
      if (rt) clearApprovalAuthority(rt);
    },
  );

  builder.addCase(invalidateDraftCreation, (state) => {
    for (const rt of Object.values(state.threads)) {
      if (rt?.draft_settings?.creating) {
        rt.draft_settings = {
          seed: rt.draft_settings.seed,
          unknown: true,
          error: {
            detail:
              "The engine connection changed during chat creation. Your message was not sent. Copy your draft to a new chat to try again.",
          },
        };
      }
    }
  });

  builder.addCase(replaceDraftSettings, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt?.draft_settings) return;
    const previous = rt.draft_settings.seed;
    const seed = payload.draft.seed;
    rt.draft_settings = payload.draft;
    Object.assign(rt.thread, seed, {
      tool_use:
        seed.tool_use && isToolUse(seed.tool_use)
          ? seed.tool_use
          : rt.thread.tool_use,
      reasoning_effort: isReasoningEffort(seed.reasoning_effort)
        ? seed.reasoning_effort
        : undefined,
      context_tokens_cap: seed.context_tokens_cap ?? undefined,
      auto_compression_cap: seed.auto_compression_cap ?? undefined,
      parallel_tool_calls: seed.parallel_tool_calls ?? undefined,
      auto_enrichment_enabled: seed.auto_enrichment_enabled ?? undefined,
      auto_compact_enabled: seed.auto_compact_enabled ?? undefined,
    });
    if (previous.model !== seed.model && seed.max_tokens === undefined)
      rt.thread.max_tokens = undefined;
  });

  builder.addCase(adoptFreshChat, (state, { payload }) => {
    const { draftId, chatId, creationId, revision } = payload;
    const rt = getRuntime(state, draftId);
    if (rt?.draft_settings?.creating !== creationId || state.threads[chatId])
      return;
    rt.thread.id = chatId;
    rt.draft_settings = undefined;
    rt.client_draft_id = draftId;
    rt.fresh_settings_revision = revision;
    rt.fresh_send_pending = true;
    rt.locally_created = false;
    rt.settings_profile = "versioned";
    rt.submission_incarnation = revision.split(".")[0];
    state.threads[chatId] = rt;
    Reflect.deleteProperty(state.threads, draftId);
    state.open_thread_ids = state.open_thread_ids.map((id) =>
      id === draftId ? chatId : id,
    );
    if (state.current_thread_id === draftId) state.current_thread_id = chatId;
  });

  builder.addCase(setFreshSendUnknown, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt?.fresh_settings_revision) return;
    rt.fresh_send_unknown = payload.unknown;
    if (payload.retrying) rt.fresh_send_pending = true;
  });

  builder.addCase(finishFreshChatSend, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt) return;
    rt.fresh_send_pending = undefined;
    if (!rt.fresh_send_unknown && rt.settings_baseline === "complete")
      rt.fresh_settings_revision = undefined;
  });

  builder.addCase(beginChatSettingsStream, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt) return;
    if (rt.settings_stream_id && rt.settings_stream_id !== payload.streamId) {
      rt.settings_baseline = undefined;
      rt.settings_revision = undefined;
    }
    rt.settings_stream_id = payload.streamId;
  });

  builder.addCase(clearChatSettingsConnection, (state, { payload }) => {
    for (const rt of Object.values(state.threads)) {
      if (!rt) continue;
      rt.settings_stream_id = undefined;
      rt.settings_baseline = undefined;
      rt.settings_revision = undefined;
      if (!payload.keepProfile) {
        rt.engine_instance_id = undefined;
        rt.settings_profile = undefined;
        rt.settings_last_observed_revision = undefined;
        rt.settings_intent = undefined;
        rt.submission_receipts = undefined;
        rt.submission_sequence = undefined;
        rt.submission_incarnation = undefined;
      }
    }
  });

  builder.addCase(observeChatSettingsHeader, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (
      !rt ||
      (rt.fresh_settings_revision &&
        !matchesFreshRevision(rt.fresh_settings_revision, payload.revision))
    )
      return;
    rt.settings_revision = undefined;
    rt.settings_baseline = undefined;
    if (
      !isSettingsRevision(payload.revision) ||
      !isAuthoritativeSettingsThread(payload.thread, payload.chatId)
    )
      return;
    rt.draft_settings = undefined;
    rt.settings_profile = "versioned";
    rt.settings_baseline = "complete";
    rt.settings_revision = payload.revision;
    rt.settings_last_observed_revision = payload.revision;
    if (!rt.fresh_send_pending && !rt.fresh_send_unknown)
      rt.fresh_settings_revision = undefined;
    reconcileSettingsObservation(rt, true);
    Object.assign(rt.thread, authoritativeSnapshotSettings(payload.thread));
    preserveVisibleOrdinaryIntent(rt);
  });

  builder.addCase(bindSubmissionIncarnation, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt) return;
    if (
      rt.submission_incarnation &&
      rt.submission_incarnation !== payload.incarnation
    ) {
      rt.submission_receipts = undefined;
      rt.submission_sequence = undefined;
    }
    rt.submission_incarnation = payload.incarnation;
  });
  builder.addCase(observeSubmissionSnapshot, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (!rt) return;
    for (const receipt of payload.receipts) applySubmissionReceipt(rt, receipt);
  });
  builder.addCase(observeSubmissionReceipt, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    const incarnation =
      rt?.settings_last_observed_revision?.split(".")[0] ??
      rt?.submission_incarnation;
    if (
      !rt ||
      (incarnation !== undefined && incarnation !== payload.incarnation) ||
      payload.sequence <= (rt.submission_sequence ?? 0)
    )
      return;
    rt.submission_incarnation = payload.incarnation;
    rt.submission_sequence = payload.sequence;
    applySubmissionReceipt(rt, payload.receipt);
  });

  builder.addCase(replaceChatSettingsIntent, (state, { payload }) => {
    const rt = getRuntime(state, payload.chatId);
    if (rt) rt.settings_intent = payload.intent;
  });

  builder.addCase(applyChatEvent, (state, action) => {
    const { chat_id, ...event } = action.payload;

    const rt = getRuntime(state, chat_id);
    if (rt?.draft_settings) return;

    switch (event.type) {
      case "python_run_update": {
        if (!rt) break;
        const update = event.update;
        rt.pythonRuns ??= {};
        let run: Draft<import("./types").PythonRunState> | undefined =
          Object.prototype.hasOwnProperty.call(
            rt.pythonRuns,
            event.tool_call_id,
          )
            ? rt.pythonRuns[event.tool_call_id]
            : undefined;
        if (!run || run.run_id !== event.run_id) {
          run = {
            run_id: event.run_id,
            status: "running",
            background: false,
            started_at_ms: Date.now(),
            calls: [],
            stdout: "",
          };
          rt.pythonRuns[event.tool_call_id] = run;
        }
        switch (update.kind) {
          case "started":
            run.background = update.background;
            run.status = update.background ? "background" : "running";
            break;
          case "call_started":
          case "call_finished": {
            const index = run.calls.findIndex(
              (call) => call.call_id === update.record.call_id,
            );
            if (index < 0) run.calls.push(update.record);
            else if (
              update.kind === "call_finished" ||
              run.calls[index].status === "running"
            )
              run.calls[index] = update.record;
            run.calls = run.calls.slice(-200);
            break;
          }
          case "stdout":
            run.stdout = pythonStdoutTail(run.stdout + update.text);
            break;
          case "detached":
            run.status = "background";
            run.background = true;
            break;
          case "display": {
            const displays = run.displays ?? [];
            if (
              !displays.some(
                (display) => display.index === update.display.index,
              )
            ) {
              displays.push(update.display);
              displays.sort((a, b) => a.index - b.index);
              run.displays = displays.slice(0, PYTHON_LIVE_DISPLAYS);
            }
            break;
          }
          case "finished":
            run.status = "finished";
            run.finalStatus = update.status;
            prunePythonRuns(rt);
            break;
        }
        break;
      }
      case "python_approval_requested":
        if (rt) {
          rt.pythonApprovals ??= {};
          rt.pythonApprovals[event.request.request_id] = event.request;
        }
        break;
      case "python_approval_resolved":
        if (rt?.pythonApprovals) {
          const { [event.request_id]: _, ...pending } = rt.pythonApprovals;
          rt.pythonApprovals = pending;
        }
        break;
      case "snapshot": {
        const existingRuntime = rt;
        if (
          existingRuntime?.fresh_settings_revision &&
          !matchesFreshRevision(
            existingRuntime.fresh_settings_revision,
            event.settings_revision,
          )
        )
          return;
        const existing = existingRuntime?.thread;
        let snapshotMessages = event.messages.map(normalizeMessage);
        const priorHistory = existingRuntime?.history;
        let history = event.history;
        if (
          history &&
          !existingRuntime?.history_resync &&
          priorHistory?.revision === history.revision &&
          priorHistory.start < history.start &&
          existing
        ) {
          const prefixLength = history.start - priorHistory.start;
          if (prefixLength <= existing.messages.length) {
            snapshotMessages = [
              ...existing.messages.slice(0, prefixLength),
              ...snapshotMessages,
            ];
            history = {
              ...history,
              start: priorHistory.start,
              usage_before: priorHistory.usage_before,
            };
          }
        }
        const backgroundAgents = {
          ...(existingRuntime?.background_agents ?? {}),
        };
        for (const agent of event.background_agents) {
          if (
            shouldReplaceBackgroundAgent(
              backgroundAgents[agent.agent_id],
              agent,
            )
          ) {
            backgroundAgents[agent.agent_id] = agent;
          }
        }

        const trustedVersionedSettings = isAuthoritativeSettingsThread(
          event.thread,
          chat_id,
        );
        const revision =
          trustedVersionedSettings &&
          isSettingsRevision(event.settings_revision)
            ? event.settings_revision
            : undefined;
        const backendModel = event.thread.model.trim();
        const backendToolUse = event.thread.tool_use;
        const backendMode = event.thread.mode;
        const backendReasoning = event.thread.boost_reasoning;

        const snapshotTaskMeta = event.thread.task_meta ?? existing?.task_meta;
        const isTaskChat =
          Boolean(existing?.is_task_chat) || Boolean(snapshotTaskMeta?.task_id);
        const snapshotBuddyMeta =
          (event.thread as { buddy_meta?: ChatThread["buddy_meta"] })
            .buddy_meta ?? existing?.buddy_meta;
        const snapshotAppWorkspace =
          "app_workspace" in event.thread
            ? event.thread.app_workspace
            : event.app_workspace;

        const snapshotTitle = event.thread.title;
        const existingTitle = existingRuntime?.thread.title;
        const snapshotTitleGenerated = event.thread.is_title_generated;
        const existingTitleGenerated =
          existingRuntime?.thread.isTitleGenerated === true;
        const useSnapshotTitle =
          !existingTitle ||
          existingTitle === "New Chat" ||
          (snapshotTitleGenerated && !existingTitleGenerated);

        const thread: ChatThread = {
          recovery_policy: event.thread.recovery_policy ?? null,
          id: event.thread.id,
          messages: snapshotMessages,
          model: backendModel || (existing?.model ?? ""),
          generation_baseline: trustedVersionedSettings
            ? event.thread.generation_baseline
            : undefined,
          top_p: trustedVersionedSettings ? event.thread.top_p : undefined,
          title: useSnapshotTitle ? snapshotTitle : existingTitle,
          tool_use: isToolUse(backendToolUse)
            ? backendToolUse
            : existing?.tool_use && isToolUse(existing.tool_use)
              ? existing.tool_use
              : "agent",
          mode: normalizeLegacyMode(backendMode || existing?.mode),
          boost_reasoning:
            event.thread.id === chat_id &&
            trustedVersionedSettings &&
            (backendReasoning === undefined ||
              typeof backendReasoning === "boolean")
              ? backendReasoning
              : existing?.boost_reasoning,
          context_tokens_cap: event.thread.context_tokens_cap ?? undefined,
          include_project_info: event.thread.include_project_info,
          isTitleGenerated:
            existingRuntime?.thread.isTitleGenerated ??
            event.thread.is_title_generated,
          auto_approve_editing_tools:
            event.thread.auto_approve_editing_tools ??
            existing?.auto_approve_editing_tools ??
            false,
          auto_approve_dangerous_commands:
            event.thread.auto_approve_dangerous_commands ??
            existing?.auto_approve_dangerous_commands ??
            false,
          modelMaximumContextTokens: existing?.modelMaximumContextTokens,
          currentMaximumContextTokens: existing?.currentMaximumContextTokens,
          currentMessageContextTokens: existing?.currentMessageContextTokens,
          increase_max_tokens: existing?.increase_max_tokens ?? false,
          new_chat_suggested: { wasSuggested: false },
          is_task_chat: isTaskChat,
          task_meta: snapshotTaskMeta,
          reasoning_effort: isReasoningEffort(event.thread.reasoning_effort)
            ? event.thread.reasoning_effort
            : undefined,
          thinking_budget:
            typeof event.thread.thinking_budget === "number"
              ? event.thread.thinking_budget
              : undefined,
          temperature:
            typeof event.thread.temperature === "number"
              ? event.thread.temperature
              : undefined,
          frequency_penalty:
            typeof event.thread.frequency_penalty === "number"
              ? event.thread.frequency_penalty
              : undefined,
          max_tokens:
            typeof event.thread.max_tokens === "number"
              ? event.thread.max_tokens
              : undefined,
          auto_compression_cap:
            typeof event.thread.auto_compression_cap === "number"
              ? event.thread.auto_compression_cap
              : undefined,
          parallel_tool_calls:
            typeof event.thread.parallel_tool_calls === "boolean"
              ? event.thread.parallel_tool_calls
              : undefined,
          auto_enrichment_enabled:
            typeof event.thread.auto_enrichment_enabled === "boolean"
              ? (event.thread.auto_enrichment_enabled as boolean)
              : existing?.auto_enrichment_enabled ?? false,
          code_mode_enabled:
            event.thread.code_mode_enabled === undefined ||
            isCodeModePreference(event.thread.code_mode_enabled)
              ? event.thread.code_mode_enabled
              : existing?.code_mode_enabled,
          auto_compact_enabled:
            typeof event.thread.auto_compact_enabled === "boolean"
              ? event.thread.auto_compact_enabled
              : existing?.auto_compact_enabled,
          worktree:
            "worktree" in event.thread
              ? event.thread.worktree === null
                ? null
                : isWorktreeMeta(event.thread.worktree)
                  ? event.thread.worktree
                  : existing?.worktree
              : existing?.worktree,
          parent_id: event.thread.parent_id ?? existing?.parent_id,
          link_type: event.thread.link_type ?? existing?.link_type,
          root_chat_id: event.thread.root_chat_id ?? existing?.root_chat_id,
          buddy_meta: snapshotBuddyMeta,
          app_workspace_raw: snapshotAppWorkspace,
          app_workspace: isAppWorkspace(snapshotAppWorkspace)
            ? snapshotAppWorkspace
            : null,
          goal: event.goal ?? null,
          pending_questions: event.pending_questions,
          ...(trustedVersionedSettings
            ? authoritativeSnapshotSettings(event.thread)
            : {}),
        };

        const snapshotState = event.runtime.state as string;
        const snapshotStreaming = snapshotState === "generating";
        const snapshotWaiting =
          snapshotState === "generating" ||
          snapshotState === "executing_tools" ||
          snapshotState === "waiting_ide";
        const snapshotCompressionPhase = normalizeCompressionPhase(
          event.runtime.compression_phase,
        );
        const snapshotCompressionReason = normalizeCompressionReason(
          event.runtime.compression_reason,
        );
        const wasCompressionActive =
          existingRuntime?.is_compressing === true ||
          compressionPhaseIsActive(existingRuntime?.compression_phase);
        const existingCompressionPulseSeq =
          existingRuntime?.compression_pulse_seq;
        const snapshotCompressionPulseSeq =
          snapshotCompressionPhase === "applied" &&
          (wasCompressionActive || existingCompressionPulseSeq !== undefined)
            ? existingCompressionPulseSeq ?? event.seq
            : undefined;

        const newRt: ChatThreadRuntime = {
          thread,
          engine_instance_id:
            event.engine_instance_id ?? existingRuntime?.engine_instance_id,
          client_draft_id: existingRuntime?.client_draft_id,
          fresh_send_pending: existingRuntime?.fresh_send_pending,
          fresh_send_unknown: existingRuntime?.fresh_send_unknown,
          fresh_settings_revision:
            trustedVersionedSettings &&
            !existingRuntime?.fresh_send_pending &&
            !existingRuntime?.fresh_send_unknown
              ? undefined
              : existingRuntime?.fresh_settings_revision,
          settings_stream_id: existingRuntime?.settings_stream_id,
          settings_profile: revision ? "versioned" : undefined,
          settings_baseline:
            trustedVersionedSettings && revision ? "complete" : undefined,
          settings_revision: revision,
          settings_last_observed_revision:
            existingRuntime?.settings_last_observed_revision,
          settings_intent: existingRuntime?.settings_intent,
          submission_incarnation: revision?.split(".")[0],
          submission_receipts: undefined,
          submission_sequence: undefined,
          turn_progress: event.turn_progress,
          review_readiness: normalizeReviewReadiness(
            event.thread.review_readiness,
            chat_id,
            existingRuntime?.review_readiness,
          ),
          recovery: event.runtime.recovery ?? null,
          code_mode: event.runtime.code_mode,
          session_state: snapshotState,
          waiting_interruptible: event.runtime.waiting_interruptible === true,
          interruption: event.runtime.interruption ?? null,
          streaming: snapshotStreaming,
          waiting_for_response: snapshotWaiting,
          prevent_send: false,
          error: event.runtime.error ?? null,
          queued_items: Array.isArray(event.runtime.queued_items)
            ? event.runtime.queued_items
            : [],
          command_acks: existingRuntime?.command_acks ?? {},
          cancelled_command_ids: existingRuntime?.cancelled_command_ids,
          send_immediately: existingRuntime?.send_immediately ?? false,
          attached_files: existingRuntime?.attached_files,
          attached_images: existingRuntime?.attached_images ?? [],
          attached_text_files: existingRuntime?.attached_text_files ?? [],
          background_agents: backgroundAgents,
          pythonRuns: Object.fromEntries(
            (event.runtime.python_runs ?? []).map((run) => [
              run.tool_call_id,
              {
                run_id: run.run_id,
                status: run.status,
                background: run.status === "background",
                started_at_ms: run.started_at_ms,
                calls: run.calls.slice(-200),
                stdout: pythonStdoutTail(run.stdout_tail),
                ...(run.displays && run.displays.length > 0
                  ? { displays: run.displays.slice(0, PYTHON_LIVE_DISPLAYS) }
                  : {}),
              },
            ]),
          ),
          pythonApprovals: Object.fromEntries(
            (event.runtime.python_approvals ?? []).map((request) => [
              request.request_id,
              request,
            ]),
          ),
          confirmation: {
            pause: event.runtime.paused,
            pause_reasons: event.runtime
              .pause_reasons as ToolConfirmationPauseReason[],
            status: existingRuntime?.confirmation.status ?? {
              wasInteracted: false,
              confirmationStatus: true,
            },
          },
          snapshot_received: true,
          history,
          context_rebuild_reason: event.context_rebuild_reason,
          sse_status_authoritative: true,
          is_compressing:
            typeof event.runtime.is_compressing === "boolean"
              ? event.runtime.is_compressing
              : false,
          compression_phase: snapshotCompressionPhase,
          compression_reason: snapshotCompressionReason,
          compression_pulse_seq: snapshotCompressionPulseSeq,
          task_widget_expanded: existingRuntime?.task_widget_expanded ?? false,
          task_goal_expanded: existingRuntime?.task_goal_expanded ?? false,
          last_applied_seq: event.seq,
          message_index_by_id: rebuildMessageIndexById(snapshotMessages),
          memory_enrichment_user_touched:
            existingRuntime?.memory_enrichment_user_touched ?? false,
          manual_preview_items: existingRuntime?.manual_preview_items ?? [],
          manual_preview_ran: existingRuntime?.manual_preview_ran ?? false,
        };

        if (newRt.settings_revision)
          newRt.settings_last_observed_revision = newRt.settings_revision;
        const previousIncarnation =
          existingRuntime?.settings_last_observed_revision?.split(".")[0] ??
          existingRuntime?.submission_incarnation;
        if (previousIncarnation === revision?.split(".")[0]) {
          newRt.submission_receipts = existingRuntime?.submission_receipts;
          newRt.submission_sequence = existingRuntime?.submission_sequence;
        }
        if ("submissions" in event && Array.isArray(event.submissions)) {
          for (const item of event.submissions as unknown[]) {
            const receipt = decodeSubmissionReceipt(item);
            if (receipt) applySubmissionReceipt(newRt, receipt);
          }
        }
        reconcileSettingsObservation(newRt, true);
        preserveVisibleOrdinaryIntent(newRt);
        applyGoalRuntimeMirror(newRt, event.runtime);

        state.threads[chat_id] = newRt;

        const isBuddyChat = Boolean(snapshotBuddyMeta?.is_buddy_chat);
        if (
          !isTaskChat &&
          !isBuddyChat &&
          !state.open_thread_ids.includes(chat_id)
        ) {
          state.open_thread_ids.push(chat_id);
        }
        if (!state.current_thread_id) {
          state.current_thread_id = chat_id;
        }
        break;
      }

      case "turn_progress_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.turn_progress = event.turn_progress;
        rt.last_applied_seq = event.seq;
        break;
      }

      case "background_agent_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        if (
          shouldReplaceBackgroundAgent(
            rt.background_agents[event.agent.agent_id],
            event.agent,
          )
        ) {
          rt.background_agents[event.agent.agent_id] = event.agent;
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "thread_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        const { type: _, ...params } = event;
        const boostReasoning = params.boost_reasoning;
        const hasReasoningUpdate =
          boostReasoning === null || typeof boostReasoning === "boolean";
        if (boostReasoning !== undefined && !hasReasoningUpdate) {
          rt.settings_revision = undefined;
          if (rt.settings_baseline === "complete")
            rt.settings_baseline = "reasoning_unknown";
        } else if (
          isSettingsRevision(event.settings_revision) &&
          (rt.settings_baseline === "complete" ||
            (rt.settings_baseline === "reasoning_unknown" &&
              hasReasoningUpdate))
        ) {
          rt.settings_baseline = "complete";
          rt.settings_revision = event.settings_revision;
          rt.settings_last_observed_revision = event.settings_revision;
          reconcileSettingsObservation(rt, false);
        }
        if ("review_readiness" in params) {
          rt.review_readiness = normalizeReviewReadiness(
            params.review_readiness,
            chat_id,
            rt.review_readiness,
          );
        }
        if ("app_workspace" in params)
          rt.thread.app_workspace_raw = params.app_workspace;
        if (
          "app_workspace" in params &&
          (params.app_workspace === null ||
            isAppWorkspace(params.app_workspace))
        )
          rt.thread.app_workspace = params.app_workspace;
        if (
          "recovery_policy" in params &&
          (params.recovery_policy === null ||
            typeof params.recovery_policy === "object")
        ) {
          rt.thread.recovery_policy =
            params.recovery_policy as ChatThread["recovery_policy"];
        }
        if ("model" in params && typeof params.model === "string")
          Object.assign(rt.thread, chatModelPatch(rt.thread, params.model));
        if ("mode" in params && typeof params.mode === "string") {
          rt.thread.mode = normalizeLegacyMode(params.mode);
        }
        if (hasReasoningUpdate)
          rt.thread.boost_reasoning = boostReasoning ?? undefined;
        if ("generation_baseline" in params) {
          rt.thread.generation_baseline =
            params.generation_baseline as ChatThread["generation_baseline"];
        }
        if ("top_p" in params)
          rt.thread.top_p =
            typeof params.top_p === "number" ? params.top_p : undefined;
        if ("auto_compression_cap" in params)
          rt.thread.auto_compression_cap =
            typeof params.auto_compression_cap === "number"
              ? params.auto_compression_cap
              : undefined;
        if ("tool_use" in params && typeof params.tool_use === "string") {
          rt.thread.tool_use = isToolUse(params.tool_use)
            ? params.tool_use
            : rt.thread.tool_use;
        }
        if ("context_tokens_cap" in params) {
          rt.thread.context_tokens_cap =
            params.context_tokens_cap == null
              ? undefined
              : (params.context_tokens_cap as number);
        }
        if (
          "include_project_info" in params &&
          typeof params.include_project_info === "boolean"
        )
          rt.thread.include_project_info = params.include_project_info;
        if (
          "auto_approve_editing_tools" in params &&
          typeof params.auto_approve_editing_tools === "boolean"
        )
          rt.thread.auto_approve_editing_tools =
            params.auto_approve_editing_tools;
        if (
          "auto_approve_dangerous_commands" in params &&
          typeof params.auto_approve_dangerous_commands === "boolean"
        )
          rt.thread.auto_approve_dangerous_commands =
            params.auto_approve_dangerous_commands;
        if ("reasoning_effort" in params) {
          rt.thread.reasoning_effort =
            params.reasoning_effort == null
              ? undefined
              : (params.reasoning_effort as ChatThread["reasoning_effort"]);
        }
        if ("thinking_budget" in params) {
          rt.thread.thinking_budget =
            params.thinking_budget == null
              ? undefined
              : (params.thinking_budget as number);
        }
        if ("temperature" in params) {
          rt.thread.temperature =
            params.temperature == null
              ? undefined
              : (params.temperature as number);
        }
        if ("frequency_penalty" in params) {
          rt.thread.frequency_penalty =
            params.frequency_penalty == null
              ? undefined
              : (params.frequency_penalty as number);
        }
        if ("max_tokens" in params) {
          rt.thread.max_tokens =
            params.max_tokens == null
              ? undefined
              : (params.max_tokens as number);
        }
        if ("parallel_tool_calls" in params) {
          rt.thread.parallel_tool_calls =
            params.parallel_tool_calls == null
              ? undefined
              : (params.parallel_tool_calls as boolean);
        }
        if ("auto_enrichment_enabled" in params) {
          const rawAe = params.auto_enrichment_enabled;
          rt.thread.auto_enrichment_enabled =
            rawAe == null ? undefined : (rawAe as boolean);
        }
        if (isCodeModePreference(params.code_mode_enabled)) {
          rt.thread.code_mode_enabled = params.code_mode_enabled;
        }
        if ("auto_compact_enabled" in params) {
          const rawCompact = params.auto_compact_enabled;
          rt.thread.auto_compact_enabled =
            rawCompact == null ? undefined : (rawCompact as boolean);
        }
        if ("worktree" in params) {
          const rawWorktree = params.worktree;
          if (rawWorktree == null) {
            rt.thread.worktree = null;
          } else if (isWorktreeMeta(rawWorktree)) {
            rt.thread.worktree = rawWorktree;
          }
        }
        if ("task_meta" in params && params.task_meta != null) {
          rt.thread.task_meta = params.task_meta as ChatThread["task_meta"];
          rt.thread.is_task_chat = true;
          if (!state.open_thread_ids.includes(chat_id)) {
            state.open_thread_ids.push(chat_id);
          }
        }
        preserveVisibleOrdinaryIntent(rt);
        rt.last_applied_seq = event.seq;
        break;
      }

      case "message_added": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        if (rt.history && event.history_revision) {
          rt.history.revision = event.history_revision;
          rt.context_rebuild_reason = event.context_rebuild_reason;
        }
        const msg = normalizeMessage(event.message);
        const messageId = "message_id" in msg ? msg.message_id : null;
        if (messageId) {
          const existingIdx = findMessageIndexById(rt, messageId);
          if (existingIdx >= 0) {
            const existing = rt.thread.messages[existingIdx];
            if (isAssistantMessage(existing) && isAssistantMessage(msg)) {
              const merged: AssistantMessage = {
                ...msg,
                tool_calls: msg.tool_calls ?? existing.tool_calls,
                server_executed_tools:
                  msg.server_executed_tools ?? existing.server_executed_tools,
                server_content_blocks:
                  msg.server_content_blocks ?? existing.server_content_blocks,
                reasoning_content:
                  msg.reasoning_content ?? existing.reasoning_content,
                thinking_blocks:
                  msg.thinking_blocks ?? existing.thinking_blocks,
                citations: msg.citations ?? existing.citations,
                usage: msg.usage ?? existing.usage,
                extra: msg.extra ?? existing.extra,
                finish_reason: msg.finish_reason ?? existing.finish_reason,
              };
              setIndexedMessage(rt, existingIdx, merged);
            } else {
              setIndexedMessage(rt, existingIdx, msg);
            }
            rt.last_applied_seq = event.seq;
            break;
          }
        }
        const start = rt.history?.start ?? 0;
        if (rt.history && event.index < start) {
          rt.history.start++;
          rt.last_applied_seq = event.seq;
          break;
        }
        const clampedIndex = Math.max(
          0,
          Math.min(event.index - start, rt.thread.messages.length),
        );
        if (clampedIndex === rt.thread.messages.length) {
          appendIndexedMessage(rt, msg);
        } else {
          rt.thread.messages.splice(clampedIndex, 0, msg);
          rt.message_index_by_id = rebuildMessageIndexById(rt.thread.messages);
        }
        prunePythonRuns(rt);
        rt.last_applied_seq = event.seq;
        break;
      }

      case "process_completed": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "message_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        if (rt.history && event.history_revision) {
          rt.history.revision = event.history_revision;
          rt.context_rebuild_reason = event.context_rebuild_reason;
        }
        const idx = findHistoryMutationIndex(rt, event.message_id, event.index);
        const updated = normalizeMessage(event.message);
        if (idx >= 0) {
          setIndexedMessage(rt, idx, updated);
          prunePythonRuns(rt);
        } else if (
          rt.history?.usage_before &&
          event.index !== undefined &&
          event.index < rt.history.start &&
          isAssistantMessage(updated)
        ) {
          rt.history_resync = true;
          queueSseRefresh(state, chat_id);
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "message_removed": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        if (rt.history && event.history_revision) {
          rt.history.revision = event.history_revision;
          rt.context_rebuild_reason = event.context_rebuild_reason;
        }
        const idx = findHistoryMutationIndex(rt, event.message_id, event.index);
        if (idx >= 0) {
          removeIndexedMessage(rt, idx);
        } else if (
          rt.history &&
          event.index !== undefined &&
          event.index < rt.history.start
        ) {
          rt.history.start--;
          // The removed row is not loaded, so only a checkpoint can correct usage_before.
          if (rt.history.usage_before) {
            rt.history_resync = true;
            queueSseRefresh(state, chat_id);
          }
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "messages_truncated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        if (rt.history && event.history_revision) {
          rt.history.revision = event.history_revision;
          rt.context_rebuild_reason = event.context_rebuild_reason;
        }
        const start = rt.history?.start ?? 0;
        if (rt.history && event.from_index < start) {
          rt.history.start = Math.max(0, event.from_index);
          rt.history.usage_before = event.usage_before;
        }
        const clampedIndex = Math.max(
          0,
          Math.min(event.from_index - start, rt.thread.messages.length),
        );
        for (const message of rt.thread.messages.slice(clampedIndex)) {
          if (isToolCallMessage(message)) {
            for (const call of message.tool_calls) {
              if (call.id) delete rt.pythonRuns?.[call.id];
            }
          }
          if (isToolMessage(message))
            delete rt.pythonRuns?.[message.tool_call_id];
        }
        rt.thread.messages = rt.thread.messages.slice(0, clampedIndex);
        prunePythonRuns(rt, true);
        rt.message_index_by_id = rebuildMessageIndexById(rt.thread.messages);
        rt.last_applied_seq = event.seq;
        break;
      }

      case "stream_started": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        const existingIdx = findMessageIndexById(rt, event.message_id);
        rt.streaming = true;
        rt.waiting_for_response = true;
        rt.session_state = "generating";
        if (existingIdx < 0) {
          rt.thread.messages.push({
            role: "assistant",
            content: "",
            message_id: event.message_id,
          } as ChatMessages[number]);
          rt.message_index_by_id = rebuildMessageIndexById(rt.thread.messages);
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "stream_delta": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        const msgIdx = findMessageIndexById(rt, event.message_id);
        if (msgIdx >= 0) {
          const msg = rt.thread.messages[msgIdx];
          rt.thread.messages[msgIdx] = applyDeltaOps(
            msg as Parameters<typeof applyDeltaOps>[0],
            event.ops,
          );
          state.stream_version = (state.stream_version + 1) % 1_000_000;
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "stream_finished": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.streaming = false;
        if (
          event.finish_reason === "stop" ||
          event.finish_reason === "length" ||
          event.finish_reason === "abort" ||
          event.finish_reason === "error"
        ) {
          rt.waiting_for_response = false;
          rt.session_state = "idle";
        } else {
          // tool_calls or other finish reasons: tools about to execute
          rt.waiting_for_response = true;
          rt.session_state = "executing_tools";
        }
        const msgIdx = findMessageIndexById(rt, event.message_id);
        if (msgIdx >= 0 && isAssistantMessage(rt.thread.messages[msgIdx])) {
          const msg = rt.thread.messages[msgIdx] as AssistantMessage;
          if (event.finish_reason && !msg.finish_reason) {
            msg.finish_reason =
              event.finish_reason as AssistantMessage["finish_reason"];
          }
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "pause_required": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.streaming = false;
        rt.waiting_for_response = false;
        rt.session_state = "paused";
        rt.confirmation.pause = true;
        rt.confirmation.pause_reasons =
          event.reasons as ToolConfirmationPauseReason[];
        rt.confirmation.status.wasInteracted = false;
        rt.confirmation.status.confirmationStatus = false;
        rt.last_applied_seq = event.seq;
        break;
      }

      case "pause_cleared": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.confirmation.pause = false;
        rt.confirmation.pause_reasons = [];
        rt.confirmation.status.wasInteracted = false;
        rt.confirmation.status.confirmationStatus = true;
        rt.last_applied_seq = event.seq;
        break;
      }

      case "ide_tool_required": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "subchat_update": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        for (const msg of rt.thread.messages) {
          if (!isAssistantMessage(msg) || !msg.tool_calls) continue;
          const tc = msg.tool_calls.find((t) => t.id === event.tool_call_id);
          if (tc) {
            if (event.subchat_id === "") {
              tc.subchat = undefined;
              tc.subchat_log = [];
              tc.attached_files = [];
            } else {
              tc.subchat = event.subchat_id;
              const isToolNotification = event.subchat_id.includes("/tool:");
              if (!isToolNotification) {
                // Streaming progress: keep only the latest entry so UI doesn't
                // accumulate stale partial text.
                tc.subchat_log = [event.subchat_id];
              }
            }
            if (event.attached_files && event.attached_files.length > 0) {
              tc.attached_files = [
                ...(tc.attached_files ?? []),
                ...event.attached_files.filter(
                  (f) => !tc.attached_files?.includes(f),
                ),
              ];
            }
            break;
          }
        }
        rt.last_applied_seq = event.seq;
        break;
      }

      case "ack": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.command_acks ??= {};
        rt.command_acks[event.client_request_id] = {
          accepted: event.accepted,
          result: event.result,
        };
        rt.last_applied_seq = event.seq;
        break;
      }

      case "queue_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        rt.queued_items = event.queued_items;
        rt.last_applied_seq = event.seq;
        break;
      }

      case "recovery_updated": {
        if (!rt) break;
        const seq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (seq != null && lastSeq != null && seq <= lastSeq) break;
        rt.recovery = event.recovery;
        rt.last_applied_seq = event.seq;
        break;
      }

      case "runtime_updated": {
        if (!rt) break;
        const eventSeq = parseEventSeq(event.seq);
        const lastSeq =
          rt.last_applied_seq != null
            ? parseEventSeq(rt.last_applied_seq)
            : null;
        if (eventSeq != null && lastSeq != null && eventSeq <= lastSeq) {
          break;
        }
        const newState = event.state;
        rt.session_state = newState;
        rt.waiting_interruptible = event.waiting_interruptible === true;
        rt.interruption = event.interruption ?? null;
        if ("code_mode" in event) rt.code_mode = event.code_mode;

        // Update streaming/waiting flags based on state
        switch (newState) {
          case "idle":
          case "completed":
          case "waiting_user_input":
          case "interrupted":
          case "error":
            rt.streaming = false;
            rt.waiting_for_response = false;
            break;
          case "generating":
            rt.streaming = true;
            rt.waiting_for_response = true;
            break;
          case "executing_tools":
          case "waiting_ide":
            rt.streaming = false;
            rt.waiting_for_response = true;
            break;
          case "paused":
            rt.streaming = false;
            rt.waiting_for_response = false;
            // Note: pause_reasons are set via pause_required event
            break;
        }

        // Update error state
        if (
          event.error &&
          newState !== "generating" &&
          newState !== "executing_tools"
        ) {
          rt.error = event.error;
        } else if (newState !== "error") {
          rt.error = null;
        }
        const wasCompressionActive =
          rt.is_compressing === true ||
          compressionPhaseIsActive(rt.compression_phase);
        if (typeof event.is_compressing === "boolean") {
          rt.is_compressing = event.is_compressing;
        } else if (
          newState === "idle" ||
          newState === "completed" ||
          newState === "error" ||
          newState === "waiting_user_input" ||
          newState === "interrupted"
        ) {
          rt.is_compressing = false;
        }
        const nextCompressionPhase = normalizeCompressionPhase(
          event.compression_phase,
        );
        const nextCompressionReason = normalizeCompressionReason(
          event.compression_reason,
        );
        if (nextCompressionPhase) {
          rt.compression_phase = nextCompressionPhase;
          rt.compression_reason = nextCompressionReason;
          rt.compression_pulse_seq =
            nextCompressionPhase === "applied" && wasCompressionActive
              ? event.seq
              : undefined;
        } else if (
          newState === "idle" ||
          newState === "completed" ||
          newState === "error" ||
          newState === "waiting_user_input" ||
          newState === "interrupted"
        ) {
          rt.compression_phase = undefined;
          rt.compression_reason = undefined;
          rt.compression_pulse_seq = undefined;
        }
        if (event.goal_projection !== undefined) {
          rt.thread.goal = event.goal_projection.goal;
        }
        applyGoalRuntimeMirror(rt, event);
        rt.last_applied_seq = event.seq;
        break;
      }

      case "browser_context_oversize": {
        if (!rt) break;
        rt.streaming = false;
        rt.waiting_for_response = false;
        rt.last_applied_seq = event.seq;
        break;
      }
    }
  });

  builder.addCase(requestSseRefresh, (state, action) => {
    queueSseRefresh(state, action.payload.chatId);
    const rt = getRuntime(state, action.payload.chatId);
    if (rt?.subscription_failure) rt.subscription_failure = null;
  });

  builder.addCase(clearThreadSubscriptionFailure, (state, action) => {
    const rt = getRuntime(state, action.payload.id);
    if (rt?.subscription_failure) rt.subscription_failure = null;
  });

  builder.addCase(markQueuedCommandCancelled, (state, action) => {
    const rt = state.threads[action.payload.chatId];
    if (!rt) return;
    const ids = (rt.cancelled_command_ids ?? []).filter(
      (id) => id !== action.payload.clientRequestId,
    );
    ids.push(action.payload.clientRequestId);
    rt.cancelled_command_ids = ids.slice(-50);
  });

  builder.addCase(clearSseRefreshRequest, (state) => {
    state.sse_refresh_requested = null;
  });

  builder.addCase(capsModelSnapshotReceived, (state, action) => {
    const defaultModel = action.payload.chat_default_model;
    const rt = getCurrentRuntime(state);
    if (!rt) return;

    const model = rt.thread.model || defaultModel;
    if (!(model in action.payload.chat_models)) return;

    if (!rt.thread.model) {
      rt.thread.model = defaultModel;
    }

    const currentModelMaximumContextTokens =
      action.payload.chat_models[model].n_ctx;
    syncThreadContextLimitToModelMax(
      rt.thread,
      currentModelMaximumContextTokens,
    );
  });

  builder.addMatcher(
    commandsApi.endpoints.getCommandPreview.matchFulfilled,
    (state, action) => {
      const rt = getCurrentRuntime(state);
      if (rt) {
        rt.thread.currentMaximumContextTokens = action.payload.number_context;
        rt.thread.currentMessageContextTokens = action.payload.current_context;
      }
    },
  );
  builder.addMatcher(
    (action: UnknownAction) => metadataActions.has(action.type),
    (state, action) => {
      if (markQueuedCommandCancelled.match(action)) return;
      if (
        setToolUse.match(action) ||
        setAreFollowUpsEnabled.match(action) ||
        setSystemPrompt.match(action) ||
        setMaxNewTokens.match(action) ||
        setSseStatus.match(action) ||
        removeSseConnection.match(action) ||
        clearAllSseConnections.match(action) ||
        requestSseRefresh.match(action) ||
        clearSseRefreshRequest.match(action) ||
        reorderOpenThreads.match(action)
      )
        return;
      if (
        hydratePersistedChatTabs.match(action) ||
        adoptFreshChat.match(action)
      ) {
        refreshThreadMetadata(state);
        return;
      }
      const payload: unknown = "payload" in action ? action.payload : undefined;
      let targetId = state.current_thread_id;
      if (
        !newChatAction.match(action) &&
        !newIntegrationChat.match(action) &&
        payload &&
        typeof payload === "object"
      ) {
        for (const key of ["chat_id", "chatId", "id"] as const) {
          if (key in payload) {
            const value: unknown = Reflect.get(payload, key);
            if (typeof value === "string") {
              targetId = value;
              break;
            }
          }
        }
      }
      refreshThreadMetadata(state, targetId);
    },
  );
});

export function maybeAppendToolCallResultFromIdeToMessages(
  messages: Draft<ChatMessages>,
  toolCallId: string,
  accepted: boolean | "indeterminate",
  replaceOnly = false,
) {
  const hasDiff = messages.find(
    (d) => isDiffMessage(d) && d.tool_call_id === toolCallId,
  );
  if (hasDiff) return;

  const maybeToolResult = messages.find(
    (d) => isToolMessage(d) && d.tool_call_id === toolCallId,
  );

  const toolCalls = messages.reduce<ToolCall[]>((acc, message) => {
    if (!isAssistantMessage(message)) return acc;
    if (!message.tool_calls) return acc;
    return acc.concat(message.tool_calls);
  }, []);

  const maybeToolCall = toolCalls.find(
    (toolCall) => toolCall.id === toolCallId,
  );

  const message = messageForToolCall(accepted, maybeToolCall);

  if (replaceOnly && !maybeToolResult) return;

  if (
    maybeToolResult &&
    isToolMessage(maybeToolResult) &&
    typeof maybeToolResult.content === "string"
  ) {
    maybeToolResult.content = message;
    return;
  } else if (
    maybeToolResult &&
    isToolMessage(maybeToolResult) &&
    Array.isArray(maybeToolResult.content)
  ) {
    maybeToolResult.content.push({
      m_type: "text",
      m_content: message,
    });
    return;
  }

  const assistantMessageIndex = messages.findIndex((message) => {
    if (!isAssistantMessage(message)) return false;
    return message.tool_calls?.find((toolCall) => toolCall.id === toolCallId);
  });

  if (assistantMessageIndex === -1) return;
  const toolMessage: ToolMessage = {
    role: "tool",
    tool_call_id: toolCallId,
    content: message,
    tool_failed: false,
  };

  messages.splice(assistantMessageIndex + 1, 0, toolMessage);
}

function messageForToolCall(
  accepted: boolean | "indeterminate",
  toolCall?: ToolCall,
) {
  if (accepted === false && toolCall?.function.name) {
    return `Whoops the user didn't like the command ${toolCall.function.name}. Stop and ask for correction from the user.`;
  }
  if (accepted === false) return "The user rejected the changes.";
  if (accepted === true) return "The user accepted the changes.";
  return "The user may have made modifications to changes.";
}
