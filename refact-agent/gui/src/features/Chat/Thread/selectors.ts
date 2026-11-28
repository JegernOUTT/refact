import type { PythonApprovalRequest } from "../../../services/refact/types";
import { createThreadMetadata } from "./metadata";
import type { RootState } from "../../../app/store";
import { createSelector } from "@reduxjs/toolkit";
import { isToolName } from "../../../utils/toolNameAliases";
import {
  getCacheCreationTokens,
  getCacheReadTokens,
  mergeUsages,
} from "../../../utils/calculateUsageInputTokens";
import {
  isAssistantMessage,
  isDiffMessage,
  isToolMessage,
  isUserMessage,
  isEventMessage,
  isGoalMessage,
  isPlanMessage,
  ChatMessages,
  DiffMessage,
  EventMessage,
  GoalSnapshot,
  eventContentText,
  getEventMetadata,
  getGoalMetadata,
  getPlanMetadata,
  normalizeEventMessageMetadata,
  PlanMessage,
  ToolResult,
  ToolMessage,
} from "../../../services/refact/types";
import {
  isReasoningEffort,
  ChatThreadRuntime,
  QueuedItem,
  ThreadConfirmation,
  ImageFile,
  TodoItem,
  TodoStatus,
} from "./types";
import {
  getChatActivity,
  type ChatActivity,
} from "../../../utils/chatActivity";
import type { WorktreeMeta } from "../../../services/refact/worktrees";
import type {
  AgentQuestion,
  BackgroundAgentSummary,
  PendingQuestionSet,
} from "../../../services/refact/types";
import type {
  CompressionPhase,
  CompressionReason,
} from "../../../services/refact/chatSubscription";
import {
  extractPrivacyFiles,
  type PrivacyFileRecord,
} from "../../../services/refact/privacy";
import {
  computeActiveContext,
  describeActiveContextGate,
  type ActiveContext,
} from "../../../utils/activeContext";

const EMPTY_MESSAGES: ChatMessages = [];
const EMPTY_EVENT_MESSAGES: EventMessage[] = [];
const EMPTY_PLAN_MESSAGES: PlanMessage[] = [];
export type PlanHistoryItem = PlanMessage | EventMessage;

const EMPTY_PLAN_HISTORY: PlanHistoryItem[] = [];
export const PLAN_SYNTHESIS_SEPARATOR = "\n\n---\n\n## Plan updates\n\n";
const EMPTY_QUEUED: QueuedItem[] = [];
const EMPTY_PAUSE_REASONS: ThreadConfirmation["pause_reasons"] = [];
const EMPTY_IMAGES: ImageFile[] = [];
const EMPTY_TOOL_RESULTS: ToolResult[] = [];
const EMPTY_TOOL_RESULTS_BY_ID: ReadonlyMap<string, ToolResult> = new Map();
const EMPTY_DIFF_MESSAGES_BY_ID: ReadonlyMap<string, DiffMessage[]> = new Map();
const EMPTY_DIFF_MESSAGES: DiffMessage[] = [];
const EMPTY_MANUAL_PREVIEW_ITEMS: ChatThreadRuntime["manual_preview_items"] =
  [];
const EMPTY_BACKGROUND_AGENTS: Record<string, BackgroundAgentSummary> = {};
const EMPTY_TASKS: TodoItem[] = [];
const DEFAULT_NEW_CHAT_SUGGESTED = { wasSuggested: false } as const;
const DEFAULT_CONFIRMATION: ThreadConfirmation = {
  pause: false,
  pause_reasons: [],
  status: { wasInteracted: false, confirmationStatus: true },
};
const DEFAULT_CONFIRMATION_STATUS = {
  wasInteracted: false,
  confirmationStatus: true,
} as const;

function sameRefArray<T>(left: T[], right: T[]): boolean {
  if (left === right) return true;
  if (left.length !== right.length) return false;
  for (let i = 0; i < left.length; i++) {
    if (left[i] !== right[i]) return false;
  }
  return true;
}

function sameTodoItems(left: TodoItem[], right: TodoItem[]): boolean {
  if (left === right) return true;
  if (left.length !== right.length) return false;
  for (let i = 0; i < left.length; i++) {
    if (left[i] === right[i]) continue;
    if (
      left[i].id !== right[i].id ||
      left[i].content !== right[i].content ||
      left[i].status !== right[i].status
    ) {
      return false;
    }
  }
  return true;
}

type TaskProgress = { done: number; total: number; activeTitle?: string };

function sameTaskProgress(left: TaskProgress, right: TaskProgress): boolean {
  return (
    left.done === right.done &&
    left.total === right.total &&
    left.activeTitle === right.activeTitle
  );
}

export const selectCurrentThreadId = (state: RootState) =>
  state.chat.current_thread_id;
export const selectOpenThreadIds = (state: RootState) =>
  state.chat.open_thread_ids;
export const selectAllThreads = (
  state: RootState,
): Record<string, ChatThreadRuntime | undefined> => state.chat.threads;

const selectLegacyMetadata = createSelector(
  [selectAllThreads],
  createThreadMetadata,
);
const selectMetadata = (state: RootState) =>
  state.chat.metadata ?? selectLegacyMetadata(state);
export const selectThreadDisplayMetadata = (state: RootState) =>
  selectMetadata(state).display;
const selectAgentMaps = (state: RootState) => selectMetadata(state).agents;

export const selectThreadIds = createSelector(
  [(state: RootState) => selectMetadata(state).ids],
  (ids) => ids.slice(),
  { memoizeOptions: { resultEqualityCheck: sameRefArray } },
);

export type TabDisplayData = {
  id: string;
  title: string;
  session_state?: string;
  activity: ChatActivity;
  mode?: string;
  is_buddy_chat?: boolean;
  is_task_chat?: boolean;
  unreadNotificationCount: number;
};

export const selectTabsDisplayData = (() => {
  let previous: TabDisplayData[] = [];
  return createSelector(
    [
      selectOpenThreadIds,
      selectThreadDisplayMetadata,
      (state: RootState) => state.history.chats,
      (state: RootState) => state.notifications.pendingByThread,
      (state: RootState) => state.notifications.lastSeenByThread,
    ],
    (
      openIds,
      threads,
      historyChats,
      pendingByThread,
      lastSeenByThread,
    ): TabDisplayData[] => {
      const previousById = new Map(previous.map((tab) => [tab.id, tab]));
      const next = openIds.map((id) => {
        const runtime = threads[id];
        const historyItem = historyChats[id] as
          | (typeof historyChats)[string]
          | undefined;
        const liveSessionState = runtime?.session_state;
        const pendingNotifications = pendingByThread[id];
        const lastSeen = lastSeenByThread[id] ?? 0;
        const tab: TabDisplayData = {
          id,
          title: runtime?.title ?? historyItem?.title ?? "New Chat",
          session_state: liveSessionState ?? historyItem?.session_state,
          activity:
            runtime?.activity ??
            getChatActivity(undefined, historyItem?.session_state),
          mode: runtime?.mode ?? historyItem?.mode,
          is_buddy_chat: Boolean(runtime?.is_buddy_chat),
          is_task_chat: Boolean(runtime?.is_task_chat),
          unreadNotificationCount:
            pendingNotifications?.filter(
              (notification) => notification.receivedAt > lastSeen,
            ).length ?? 0,
        };
        const old = previousById.get(id);
        return old &&
          old.title === tab.title &&
          old.session_state === tab.session_state &&
          old.activity === tab.activity &&
          old.mode === tab.mode &&
          old.is_buddy_chat === tab.is_buddy_chat &&
          old.is_task_chat === tab.is_task_chat &&
          old.unreadNotificationCount === tab.unreadNotificationCount
          ? old
          : tab;
      });
      if (sameRefArray(previous, next)) return previous;
      previous = next;
      return next;
    },
  );
})();

export const selectRuntimeById = (
  state: RootState,
  chatId: string,
): ChatThreadRuntime | null => {
  return state.chat.threads[chatId] ?? null;
};

export const selectCurrentRuntime = (
  state: RootState,
): ChatThreadRuntime | null =>
  selectRuntimeById(state, state.chat.current_thread_id);

export const selectThreadById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread ?? null;

export const selectRecoveryById = (state: RootState, chatId: string) =>
  selectRuntimeById(state, chatId)?.recovery ?? null;

export const selectReviewReadinessById = (state: RootState, chatId: string) =>
  selectRuntimeById(state, chatId)?.review_readiness;

export const selectTurnProgressById = (state: RootState, chatId: string) =>
  selectRuntimeById(state, chatId)?.turn_progress;

const EMPTY_PENDING_QUESTION_SETS: PendingQuestionSet[] = [];

export const selectPendingQuestionSetsById = (
  state: RootState,
  chatId: string,
): PendingQuestionSet[] =>
  state.chat.threads[chatId]?.thread.pending_questions ??
  EMPTY_PENDING_QUESTION_SETS;

export const selectHasPendingQuestionsCapabilityById = (
  state: RootState,
  chatId: string,
): boolean =>
  state.chat.threads[chatId]?.thread.pending_questions !== undefined;

export const selectCommandAckByThreadAndId = (
  state: RootState,
  chatId: string,
  clientRequestId: string | null,
) =>
  clientRequestId
    ? state.chat.threads[chatId]?.command_acks?.[clientRequestId]
    : undefined;

export const selectCommandCancelledByThreadAndId = (
  state: RootState,
  chatId: string,
  clientRequestId: string | null,
): boolean =>
  clientRequestId
    ? state.chat.threads[chatId]?.cancelled_command_ids?.includes(
        clientRequestId,
      ) === true
    : false;

export const selectBackgroundAgentsByThread = (
  state: RootState,
  threadId: string,
): Record<string, BackgroundAgentSummary> =>
  state.chat.threads[threadId]?.background_agents ?? EMPTY_BACKGROUND_AGENTS;

export const selectBackgroundAgent = (
  state: RootState,
  threadId: string,
  agentId: string,
): BackgroundAgentSummary | undefined =>
  state.chat.threads[threadId]?.background_agents[agentId];

function isTerminalBackgroundAgent(agent: BackgroundAgentSummary): boolean {
  return (
    agent.status === "completed" ||
    agent.status === "failed" ||
    agent.status === "cancelled" ||
    agent.status === "interrupted"
  );
}

function compareBackgroundAgentActivity(
  left: BackgroundAgentSummary,
  right: BackgroundAgentSummary,
): number {
  const leftActivity = left.last_activity ?? "";
  const rightActivity = right.last_activity ?? "";
  const leftTimestamp = Date.parse(leftActivity);
  const rightTimestamp = Date.parse(rightActivity);
  const leftHasTimestamp = !Number.isNaN(leftTimestamp);
  const rightHasTimestamp = !Number.isNaN(rightTimestamp);
  if (leftHasTimestamp && rightHasTimestamp) {
    return rightTimestamp - leftTimestamp;
  }
  if (leftHasTimestamp) return -1;
  if (rightHasTimestamp) return 1;
  return left.agent_id.localeCompare(right.agent_id);
}

export type AgentTreeNode = {
  agent: BackgroundAgentSummary;
  children: AgentTreeNode[];
};

export function buildBackgroundAgentsTree(
  agents: Record<string, BackgroundAgentSummary>,
  threadId: string,
): AgentTreeNode[] {
  const allAgents = Object.values(agents);
  const roots = allAgents.filter((agent) => agent.parent_chat_id === threadId);
  const rootIds = new Set(roots.map((agent) => agent.agent_id));
  const usedAgentIds = new Set(rootIds);

  const buildNode = (
    agent: BackgroundAgentSummary,
    ancestorIds: ReadonlySet<string>,
  ): AgentTreeNode => {
    const nextAncestors = new Set(ancestorIds);
    nextAncestors.add(agent.agent_id);
    const children: AgentTreeNode[] = [];

    if (agent.child_chat_id) {
      for (const child of allAgents) {
        if (
          child.parent_chat_id !== agent.child_chat_id ||
          rootIds.has(child.agent_id) ||
          usedAgentIds.has(child.agent_id) ||
          nextAncestors.has(child.agent_id)
        ) {
          continue;
        }
        usedAgentIds.add(child.agent_id);
        children.push(buildNode(child, nextAncestors));
      }
    }

    return { agent, children };
  };

  return roots.map((root) => buildNode(root, new Set()));
}

function shouldKeepBackgroundAgent(
  existing: BackgroundAgentSummary | undefined,
  incoming: BackgroundAgentSummary,
): boolean {
  if (!existing || incoming.change_seq > existing.change_seq) return true;
  return (
    incoming.change_seq === existing.change_seq &&
    isTerminalBackgroundAgent(incoming) &&
    !isTerminalBackgroundAgent(existing)
  );
}

export function reconcileBackgroundAgents(
  liveAgents: Record<string, BackgroundAgentSummary>,
  fetchedAgents: BackgroundAgentSummary[] = [],
): Record<string, BackgroundAgentSummary> {
  const agents = { ...liveAgents };
  for (const agent of fetchedAgents) {
    if (shouldKeepBackgroundAgent(agents[agent.agent_id], agent)) {
      agents[agent.agent_id] = agent;
    }
  }
  return agents;
}

export const selectBackgroundAgentPool = createSelector(
  [selectAgentMaps, selectThreadIds],
  (threads, ids): Record<string, BackgroundAgentSummary> => {
    const agents: Record<string, BackgroundAgentSummary> = {};
    for (const id of ids) {
      const runtime = threads[id];
      if (!runtime) continue;
      for (const agent of Object.values(runtime)) {
        if (shouldKeepBackgroundAgent(agents[agent.agent_id], agent)) {
          agents[agent.agent_id] = agent;
        }
      }
    }
    return agents;
  },
);

export const selectBackgroundAgentsTree = createSelector(
  [
    selectBackgroundAgentPool,
    (_state: RootState, threadId: string) => threadId,
  ],
  buildBackgroundAgentsTree,
);

export function flattenBackgroundAgentTree(
  nodes: AgentTreeNode[],
): BackgroundAgentSummary[] {
  return nodes.flatMap((node) => [
    node.agent,
    ...flattenBackgroundAgentTree(node.children),
  ]);
}

export const selectActiveBackgroundAgents = createSelector(
  [selectBackgroundAgentsTree],
  (tree): BackgroundAgentSummary[] =>
    activeBackgroundAgents(flattenBackgroundAgentTree(tree)),
);

export function activeBackgroundAgents(
  agents: BackgroundAgentSummary[],
): BackgroundAgentSummary[] {
  return agents
    .filter((agent) => !isTerminalBackgroundAgent(agent))
    .sort(compareBackgroundAgentActivity);
}

export type AgentsAggregateUsage = {
  tokensTotal: number;
  costTotal: number | null;
  runningCount: number;
};

export function aggregateBackgroundAgentUsage(
  agents: BackgroundAgentSummary[],
): AgentsAggregateUsage {
  let tokensTotal = 0;
  let costTotal = 0;
  let hasCost = false;
  let runningCount = 0;

  for (const agent of agents) {
    tokensTotal += agent.tokens_used ?? 0;
    if (
      typeof agent.cost_usd === "number" &&
      Number.isFinite(agent.cost_usd) &&
      agent.cost_usd > 0
    ) {
      costTotal += agent.cost_usd;
      hasCost = true;
    }
    if (agent.status === "running") runningCount += 1;
  }

  return { tokensTotal, costTotal: hasCost ? costTotal : null, runningCount };
}

export const selectAgentsAggregateUsage = createSelector(
  [selectBackgroundAgentsTree],
  (tree): AgentsAggregateUsage =>
    aggregateBackgroundAgentUsage(flattenBackgroundAgentTree(tree)),
);

export const selectPendingAgentQuestions = createSelector(
  [selectBackgroundAgentsTree],
  (tree): AgentQuestion[] =>
    flattenBackgroundAgentTree(tree).flatMap(
      (agent) =>
        agent.questions?.filter((question) => question.answer == null) ?? [],
    ),
);

export const selectThread = (state: RootState) =>
  selectThreadById(state, state.chat.current_thread_id);

export const selectThreadTitleById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.title;

export const selectThreadTitle = (state: RootState) =>
  selectThreadTitleById(state, state.chat.current_thread_id);

export function selectChatId(state: RootState) {
  return state.chat.current_thread_id;
}

export const selectModelById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.model ?? "";

export const selectMessagesById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.messages ?? EMPTY_MESSAGES;

export const selectChatHistoryById = (state: RootState, chatId: string) =>
  selectRuntimeById(state, chatId)?.history;

export const selectMessages = (state: RootState) =>
  selectMessagesById(state, state.chat.current_thread_id);

export const selectSkillsStatusRevisionById = createSelector(
  [
    selectMessagesById,
    (state: RootState, chatId: string) =>
      state.chat.threads[chatId]?.thread.mode,
  ],
  (messages, mode) => {
    let skillEvents = 0;
    for (const message of messages) {
      if (message.role === "cd_instruction") skillEvents++;
      if (
        isAssistantMessage(message) &&
        message.tool_calls?.some((call) =>
          isToolName(call.function.name, "activate_skill"),
        )
      ) {
        skillEvents++;
      }
    }
    return `${mode ?? ""}:${skillEvents}`;
  },
);

/**
 * Unified context rebuild selectors.
 *
 * `selectMessagesById` stays the full stored transcript — the archive and every
 * browsing surface keep rendering all of it. These selectors expose the derived
 * "active context" (what the model sees) so plan/context consumers stop
 * guessing. Memoized per thread so the derived array identity is stable and
 * does not thrash downstream reselect inputs.
 */
const activeContextSelectors = new Map<
  string,
  ReturnType<typeof createSelector<[typeof selectMessagesById], ActiveContext>>
>();

function getActiveContextSelector(threadId: string) {
  let selector = activeContextSelectors.get(threadId);
  if (!selector) {
    selector = createSelector([selectMessagesById], computeActiveContext);
    activeContextSelectors.set(threadId, selector);
  }
  return selector;
}

export const selectActiveContextById = (
  state: RootState,
  chatId: string,
): ActiveContext => getActiveContextSelector(chatId)(state, chatId);

export const selectActiveContext = (state: RootState): ActiveContext =>
  selectActiveContextById(state, state.chat.current_thread_id);

/** Messages the model actually sees; empty when the context needs a rebuild. */
export const selectActiveContextMessagesById = (
  state: RootState,
  chatId: string,
): ChatMessages => selectActiveContextById(state, chatId).active;

export const selectActiveContextStatusById = (
  state: RootState,
  chatId: string,
) => selectActiveContextById(state, chatId).status;

/**
 * True when the server-side gate says this chat cannot generate until the user
 * rebuilds. The transcript stays fully visible; only sending is disabled.
 */
export const selectContextRebuildRequiredById = (
  state: RootState,
  chatId: string,
): boolean => selectContextRebuildMessageById(state, chatId) !== null;

export const selectContextRebuildRequired = (state: RootState): boolean =>
  selectContextRebuildRequiredById(state, state.chat.current_thread_id);

export const selectContextRebuildMessageById = (
  state: RootState,
  chatId: string,
): string | null => {
  const reason = selectRuntimeById(state, chatId)?.context_rebuild_reason;
  if (reason === undefined)
    return describeActiveContextGate(selectActiveContextById(state, chatId));
  return describeActiveContextGate(
    reason === "legacy_rebuild_required"
      ? { status: "legacy_rebuild_required", reason: null }
      : { status: reason ? "blocked" : "none", reason },
  );
};

export const selectContextRebuildMessage = (state: RootState): string | null =>
  selectContextRebuildMessageById(state, state.chat.current_thread_id);

export const selectPrivacyFilesById = createSelector(
  [selectMessagesById],
  (messages): PrivacyFileRecord[] => {
    const files: PrivacyFileRecord[] = [];
    const seen = new Set<string>();
    for (const message of messages) {
      for (const file of extractPrivacyFiles(message.extra)) {
        const key = JSON.stringify([file.path, file.zone, file.attribution]);
        if (!seen.has(key)) {
          seen.add(key);
          files.push(file);
        }
      }
    }
    return files;
  },
  {
    memoizeOptions: {
      resultEqualityCheck: (
        left: PrivacyFileRecord[],
        right: PrivacyFileRecord[],
      ) =>
        left.length === right.length &&
        left.every((file, index) => {
          const other = right[index];
          return (
            file.path === other.path &&
            file.zone === other.zone &&
            file.attribution === other.attribution
          );
        }),
    },
  },
);

export type PrivacyStepContext = {
  step: number;
  branchMessageId: string | null;
};

export const selectPrivacyStepContextById = createSelector(
  [
    selectMessagesById,
    (_state: RootState, _chatId: string, toolCallId: string) => toolCallId,
  ],
  (messages, toolCallId): PrivacyStepContext => {
    const resultIndex = messages.findIndex(
      (message) =>
        isToolMessage(message) && message.tool_call_id === toolCallId,
    );
    const callIndex = messages.findIndex(
      (message) =>
        isAssistantMessage(message) &&
        message.tool_calls?.some((toolCall) => toolCall.id === toolCallId),
    );
    const stepIndex = callIndex === -1 ? resultIndex : callIndex;
    const branchMessage = messages
      .slice(0, Math.max(stepIndex, 0))
      .reverse()
      .find((message) => typeof message.message_id === "string");
    return {
      step: stepIndex === -1 ? messages.length : stepIndex + 1,
      branchMessageId: branchMessage?.message_id ?? null,
    };
  },
);

export const selectModel = (state: RootState) =>
  selectModelById(state, state.chat.current_thread_id);

const visibleMessagesSelectors = new Map<
  string,
  ReturnType<typeof createSelector<[typeof selectMessagesById], ChatMessages>>
>();

function getVisibleMessagesSelector(threadId: string) {
  let selector = visibleMessagesSelectors.get(threadId);
  if (!selector) {
    selector = createSelector(
      [selectMessagesById],
      (messages): ChatMessages => {
        const visible = messages.filter(
          (message) =>
            message.role !== "event" &&
            message.role !== "plan" &&
            !isGoalMessage(message),
        );
        return visible.length > 0 ? visible : EMPTY_MESSAGES;
      },
    );
    visibleMessagesSelectors.set(threadId, selector);
  }
  return selector;
}

export const selectVisibleMessages = (
  state: RootState,
  threadId: string,
): ChatMessages => getVisibleMessagesSelector(threadId)(state, threadId);

export const selectMessagesCountById = createSelector(
  [selectMessagesById],
  (messages) => messages.length,
);

export const selectHasMessagesById = createSelector(
  [selectMessagesById],
  (messages) => messages.length > 0,
);

export const selectUserMessageCountById = createSelector(
  [selectMessagesById],
  (messages) =>
    messages.reduce(
      (count, message) => count + (isUserMessage(message) ? 1 : 0),
      0,
    ),
);

export const selectLastMessageById = createSelector(
  [selectMessagesById],
  (messages) => messages.at(-1),
);

export const selectLastAssistantMessageById = createSelector(
  [selectMessagesById],
  (messages) => {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
      const message = messages[index];
      if (isAssistantMessage(message)) return message;
    }
    return undefined;
  },
);

export const selectLastAssistantUsageById = createSelector(
  [selectLastAssistantMessageById],
  (message) => message?.usage,
);

// The newest assistant message carries no usage until its stream ends, so reading only that one
// makes the context size drop to zero between turns. Fall back to the last message that reported
// input tokens.
export const selectLastAssistantMessageWithTokensById = createSelector(
  [selectMessagesById],
  (messages) => {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
      const message = messages[index];
      if (!isAssistantMessage(message)) continue;
      const usage = message.usage;
      if (!usage) continue;
      const total =
        usage.prompt_tokens +
        getCacheCreationTokens(usage) +
        getCacheReadTokens(usage);
      if (total > 0) return message;
    }
    return undefined;
  },
);

// Cumulative usage billed across the whole thread. Every assistant turn resends
// the context, so summing per-turn usage is what "total tokens" means — reading
// only the newest turn reports one request instead of the session.
export const selectThreadTotalUsageById = createSelector(
  [selectMessagesById],
  (messages) =>
    mergeUsages(
      messages.filter(isAssistantMessage).map((message) => message.usage),
    ),
);

const SERVER_EXECUTED_TOOL_NAMES = new Set([
  "web",
  "web_search",
  "chrome",
  "mcp_fetch_fetch",
  "mcp_playwright_browser_click",
  "mcp_playwright_browser_navigate",
  "mcp_playwright_browser_snapshot",
]);

export const selectHasServerExecutedToolsInLastAssistantById = createSelector(
  [selectLastAssistantMessageById],
  (message) => {
    if ((message?.server_executed_tools?.length ?? 0) > 0) return true;
    return Boolean(
      message?.tool_calls?.some((toolCall) => {
        if (toolCall.id?.startsWith("srvtoolu_")) return true;
        return SERVER_EXECUTED_TOOL_NAMES.has(toolCall.function.name ?? "");
      }),
    );
  },
);

/**
 * Memoized on the messages array reference: both plan selectors below are
 * used as createSelector INPUTS, and an input that allocates a fresh array
 * per call defeats memoization and fires reselect's "input selector
 * returned a different result" warning on every render (audit N-37/L-20).
 */
const selectBasePlanMessages = createSelector(
  [selectActiveContextMessagesById],
  (messages): PlanMessage[] => {
    const planMessages = messages
      .map((message, index) => ({ message, index }))
      .filter((entry): entry is { message: PlanMessage; index: number } =>
        isPlanMessage(entry.message),
      );
    if (planMessages.length === 0) return EMPTY_PLAN_MESSAGES;
    return [...planMessages]
      .sort((a, b) => {
        const leftVersion = getPlanMetadata(a.message).version;
        const rightVersion = getPlanMetadata(b.message).version;
        if (leftVersion !== undefined && rightVersion !== undefined) {
          return rightVersion - leftVersion || b.index - a.index;
        }
        if (leftVersion !== undefined) return -1;
        if (rightVersion !== undefined) return 1;
        return b.index - a.index;
      })
      .map((entry) => entry.message);
  },
);

function collectPlanDeltaEvents(messages: ChatMessages): EventMessage[] {
  let deltas: EventMessage[] | null = null;
  for (const message of messages) {
    if (!isEventMessage(message)) continue;
    const metadata = getEventMetadata(message);
    if (!metadata || metadata.subkind !== "plan_delta") continue;
    if (!deltas) deltas = [];
    deltas.push(message);
  }
  return deltas ?? EMPTY_EVENT_MESSAGES;
}

function synthesizePlanText(
  base: PlanMessage | undefined,
  deltas: EventMessage[],
): string | undefined {
  if (!base) return undefined;
  if (deltas.length === 0) return base.content;

  const notes = deltas.map((delta) => delta.content).join("\n\n");
  return `${base.content}${PLAN_SYNTHESIS_SEPARATOR}${notes}`;
}

function combinePlanHistory(
  base: PlanMessage | undefined,
  deltas: EventMessage[],
): PlanHistoryItem[] {
  if (!base) return EMPTY_PLAN_HISTORY;
  return deltas.length > 0 ? [base, ...deltas] : [base];
}

export const selectCurrentPlan = (
  state: RootState,
  threadId: string,
): PlanMessage | undefined => selectBasePlanMessages(state, threadId)[0];

const selectRawPlanDeltaEvents = createSelector(
  [selectActiveContextMessagesById],
  collectPlanDeltaEvents,
  { memoizeOptions: { resultEqualityCheck: sameRefArray } },
);

export const selectPlanDeltaEvents = createSelector(
  [selectRawPlanDeltaEvents],
  (deltas) =>
    deltas.length === 0
      ? EMPTY_EVENT_MESSAGES
      : deltas.map(normalizeEventMessageMetadata),
);

export const selectSynthesizedPlanText = (
  state: RootState,
  threadId: string,
): string | undefined =>
  synthesizePlanText(
    selectCurrentPlan(state, threadId),
    selectPlanDeltaEvents(state, threadId),
  );

export const selectPlanHistory = (
  state: RootState,
  threadId: string,
): PlanHistoryItem[] =>
  combinePlanHistory(
    selectCurrentPlan(state, threadId),
    selectPlanDeltaEvents(state, threadId),
  );

export const selectPlanBannerState = createSelector(
  [
    (state: RootState, threadId: string) => selectCurrentPlan(state, threadId),
    (state: RootState, threadId: string) =>
      selectPlanDeltaEvents(state, threadId),
  ],
  (base, deltas) => ({
    base,
    synthesizedText: synthesizePlanText(base, deltas),
    history: combinePlanHistory(base, deltas),
  }),
);

export const selectToolUse = (state: RootState) => state.chat.tool_use;

export const selectThreadToolUseById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.tool_use;

export const selectThreadToolUse = (state: RootState) =>
  selectThreadToolUseById(state, state.chat.current_thread_id);

export const selectAutoApproveEditingToolsById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.auto_approve_editing_tools ?? false;

export const selectAutoApproveEditingTools = (state: RootState) =>
  selectAutoApproveEditingToolsById(state, state.chat.current_thread_id);

export const selectAutoApproveDangerousCommandsById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.thread.auto_approve_dangerous_commands ?? false;

export const selectAutoApproveDangerousCommands = (state: RootState) =>
  selectAutoApproveDangerousCommandsById(state, state.chat.current_thread_id);

export const selectGenerationBaselineById = (
  state: RootState,
  chatId: string,
) => {
  const thread = state.chat.threads[chatId]?.thread;
  const baseline = thread?.generation_baseline;
  return baseline?.model === thread?.model ? baseline : undefined;
};

export const selectThreadBoostReasoningById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.thread.boost_reasoning ??
  selectGenerationBaselineById(state, chatId)?.boost_reasoning;

export const selectThreadBoostReasoning = (state: RootState) =>
  selectThreadBoostReasoningById(state, state.chat.current_thread_id);

export const selectIncludeProjectInfoById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.include_project_info;

export const selectIncludeProjectInfo = (state: RootState) =>
  selectIncludeProjectInfoById(state, state.chat.current_thread_id);

export const selectContextTokensCapById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.context_tokens_cap;

export const selectContextTokensCap = (state: RootState) =>
  selectContextTokensCapById(state, state.chat.current_thread_id);

export const selectReasoningEffortById = (state: RootState, chatId: string) => {
  const thread = state.chat.threads[chatId]?.thread;
  const baseline =
    thread?.boost_reasoning === false
      ? undefined
      : selectGenerationBaselineById(state, chatId)?.reasoning_effort;
  return (
    thread?.reasoning_effort ??
    (isReasoningEffort(baseline) ? baseline : undefined)
  );
};

export const selectReasoningEffort = (state: RootState) =>
  selectReasoningEffortById(state, state.chat.current_thread_id);

export const selectThinkingBudgetById = (state: RootState, chatId: string) => {
  const raw = state.chat.threads[chatId]?.thread.thinking_budget;
  const baseline = selectGenerationBaselineById(state, chatId);
  return baseline &&
    state.chat.threads[chatId]?.thread.boost_reasoning !== false
    ? raw ?? baseline.thinking_budget
    : raw;
};

export const selectThinkingBudget = (state: RootState) =>
  selectThinkingBudgetById(state, state.chat.current_thread_id);

export const selectTemperatureById = (state: RootState, chatId: string) => {
  const raw = state.chat.threads[chatId]?.thread.temperature;
  const baseline = selectGenerationBaselineById(state, chatId);
  return baseline ? raw ?? baseline.temperature : raw;
};

export const selectTemperature = (state: RootState) =>
  selectTemperatureById(state, state.chat.current_thread_id);

export const selectFrequencyPenaltyById = (
  state: RootState,
  chatId: string,
) => {
  const raw = state.chat.threads[chatId]?.thread.frequency_penalty;
  const baseline = selectGenerationBaselineById(state, chatId);
  return baseline ? raw ?? baseline.frequency_penalty : raw;
};

export const selectFrequencyPenalty = (state: RootState) =>
  selectFrequencyPenaltyById(state, state.chat.current_thread_id);

export const selectMaxTokensById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.max_tokens;

export const selectMaxTokens = (state: RootState) =>
  selectMaxTokensById(state, state.chat.current_thread_id);

export const selectAutoCompressionCapById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.auto_compression_cap;

export const selectAutoCompressionCap = (state: RootState) =>
  selectAutoCompressionCapById(state, state.chat.current_thread_id);

export const selectParallelToolCallsById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.parallel_tool_calls;

export const selectParallelToolCalls = (state: RootState) =>
  selectParallelToolCallsById(state, state.chat.current_thread_id);

export const selectThreadNewChatSuggestedById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.thread.new_chat_suggested ??
  DEFAULT_NEW_CHAT_SUGGESTED;

export const selectThreadNewChatSuggested = (state: RootState) =>
  selectThreadNewChatSuggestedById(state, state.chat.current_thread_id);

export const selectThreadMaximumTokensById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.currentMaximumContextTokens;

export const selectThreadMaximumTokens = (state: RootState) =>
  selectThreadMaximumTokensById(state, state.chat.current_thread_id);

export const selectEffectiveMaxContextTokensById = (
  state: RootState,
  chatId: string,
) => {
  const thread = state.chat.threads[chatId]?.thread;
  if (!thread) return undefined;
  const modelMax = thread.currentMaximumContextTokens;
  const cap = thread.context_tokens_cap;
  if (cap && cap > 0) {
    return modelMax && modelMax > 0 ? Math.min(cap, modelMax) : cap;
  }
  return modelMax;
};

export const selectEffectiveMaxContextTokens = (state: RootState) =>
  selectEffectiveMaxContextTokensById(state, state.chat.current_thread_id);

export const selectThreadCurrentMessageTokensById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.currentMessageContextTokens;

export const selectThreadCurrentMessageTokens = (state: RootState) =>
  selectThreadCurrentMessageTokensById(state, state.chat.current_thread_id);

export const selectIsWaiting = (state: RootState) =>
  selectIsWaitingById(state, state.chat.current_thread_id);

export const selectIsWaitingById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.waiting_for_response ?? false;

export const selectAreFollowUpsEnabled = (state: RootState) =>
  state.chat.follow_ups_enabled;

export function selectIsStreaming(state: RootState) {
  return selectIsStreamingById(state, state.chat.current_thread_id);
}

export const selectIsStreamingById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.streaming ?? false;

export function selectIsCompressingById(state: RootState, id: string): boolean {
  return state.chat.threads[id]?.is_compressing ?? false;
}

export function selectCompressionPhaseById(
  state: RootState,
  id: string,
): CompressionPhase | undefined {
  return state.chat.threads[id]?.compression_phase;
}

export function selectCompressionReasonById(
  state: RootState,
  id: string,
): CompressionReason | undefined {
  return state.chat.threads[id]?.compression_reason;
}
export function selectCompressionPulseSeqById(
  state: RootState,
  id: string,
): string | undefined {
  return state.chat.threads[id]?.compression_pulse_seq;
}

export const selectSnapshotReceived = (state: RootState) =>
  selectSnapshotReceivedById(state, state.chat.current_thread_id);

export const selectSnapshotReceivedById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.snapshot_received ?? false;

export const selectSubscriptionFailureById = (
  state: RootState,
  chatId: string,
): string | null => state.chat.threads[chatId]?.subscription_failure ?? null;

export const selectPreventSend = (state: RootState) =>
  selectPreventSendById(state, state.chat.current_thread_id);

export const selectPreventSendById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.prevent_send ?? false;

export const selectChatError = (state: RootState) =>
  selectChatErrorById(state, state.chat.current_thread_id);

export const selectChatErrorById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.error ?? null;

export const selectSendImmediatelyById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.send_immediately ?? false;

export const selectSendImmediately = (state: RootState) =>
  selectSendImmediatelyById(state, state.chat.current_thread_id);

export const getSelectedSystemPrompt = (state: RootState) =>
  state.chat.system_prompt;

export const selectAnyThreadStreaming = createSelector(
  [selectAllThreads],
  (threads) => Object.values(threads).some((rt) => rt?.streaming),
);

export const selectStreamingThreadIds = createSelector(
  [selectAllThreads],
  (threads) =>
    Object.entries(threads)
      .filter(([, rt]) => rt?.streaming)
      .map(([id]) => id),
);

export const toolMessagesSelector = createSelector(selectMessages, (messages) =>
  messages.filter(isToolMessage),
);

export const selectToolMessagesByThreadId = createSelector(
  [selectMessagesById],
  (messages) => messages.filter(isToolMessage),
);

export const toolResultsByIdSelector = (() => {
  let prevMessages: ToolMessage[] = [];
  let prevMap: ReadonlyMap<string, ToolResult> = EMPTY_TOOL_RESULTS_BY_ID;

  return createSelector(toolMessagesSelector, (messages) => {
    if (messages.length === 0) {
      prevMessages = [];
      prevMap = EMPTY_TOOL_RESULTS_BY_ID;
      return prevMap;
    }

    if (sameRefArray(prevMessages, messages)) {
      return prevMap;
    }

    const nextMap = new Map<string, ToolResult>();
    for (const msg of messages) {
      nextMap.set(msg.tool_call_id, msg as unknown as ToolResult);
    }

    prevMessages = messages;
    prevMap = nextMap;
    return nextMap;
  });
})();

export const toolResultsByIdByThreadSelector = (() => {
  const cacheByThread = new Map<
    string,
    { messages: ToolMessage[]; map: ReadonlyMap<string, ToolResult> }
  >();

  return createSelector(
    [
      selectToolMessagesByThreadId,
      (_state: RootState, chatId: string) => chatId,
    ],
    (messages, chatId) => {
      if (messages.length === 0) {
        cacheByThread.set(chatId, {
          messages: [],
          map: EMPTY_TOOL_RESULTS_BY_ID,
        });
        return EMPTY_TOOL_RESULTS_BY_ID;
      }

      const cached = cacheByThread.get(chatId);
      if (cached && sameRefArray(cached.messages, messages)) {
        return cached.map;
      }

      const nextMap = new Map<string, ToolResult>();
      for (const msg of messages) {
        nextMap.set(msg.tool_call_id, msg as unknown as ToolResult);
      }

      cacheByThread.set(chatId, { messages, map: nextMap });
      return nextMap;
    },
  );
})();

export const selectToolResultById = createSelector(
  [toolResultsByIdSelector, (_, id?: string) => id],
  (messagesById, id) => (id ? messagesById.get(id) : undefined),
);

export const selectToolResultByThreadAndId = createSelector(
  [toolResultsByIdByThreadSelector, (_, _threadId: string, id?: string) => id],
  (messagesById, id) => (id ? messagesById.get(id) : undefined),
);
export const selectManyToolResultsByThreadAndIds = (
  threadId: string,
  ids: string[],
) => {
  let prev = EMPTY_TOOL_RESULTS;

  return createSelector(
    (state: RootState) => toolResultsByIdByThreadSelector(state, threadId),
    (messagesById) => {
      if (ids.length === 0 || messagesById.size === 0) {
        prev = EMPTY_TOOL_RESULTS;
        return prev;
      }

      const next: ToolResult[] = [];
      for (const id of ids) {
        const msg = messagesById.get(id);
        if (msg) next.push(msg);
      }

      if (sameRefArray(prev, next)) {
        return prev;
      }

      prev = next;
      return next;
    },
  );
};
export const selectManyToolResultsByIds = (ids: string[]) => {
  let prev = EMPTY_TOOL_RESULTS;

  return createSelector(toolResultsByIdSelector, (messagesById) => {
    if (ids.length === 0 || messagesById.size === 0) {
      prev = EMPTY_TOOL_RESULTS;
      return prev;
    }

    const next: ToolResult[] = [];
    for (const id of ids) {
      const msg = messagesById.get(id);
      if (msg) next.push(msg);
    }

    if (sameRefArray(prev, next)) {
      return prev;
    }

    prev = next;
    return next;
  });
};

const selectDiffMessages = createSelector(selectMessages, (messages) =>
  messages.filter(isDiffMessage),
);

const selectDiffMessagesByThreadId = createSelector(
  [selectMessagesById],
  (messages) => messages.filter(isDiffMessage),
);

export const diffMessagesByIdSelector = (() => {
  let prevDiffs: DiffMessage[] = [];
  let prevMap: ReadonlyMap<string, DiffMessage[]> = EMPTY_DIFF_MESSAGES_BY_ID;

  return createSelector(selectDiffMessages, (diffs) => {
    if (diffs.length === 0) {
      prevDiffs = [];
      prevMap = EMPTY_DIFF_MESSAGES_BY_ID;
      return prevMap;
    }

    if (sameRefArray(prevDiffs, diffs)) {
      return prevMap;
    }

    const nextMap = new Map<string, DiffMessage[]>();
    for (const diff of diffs) {
      const existing = nextMap.get(diff.tool_call_id);
      if (existing) {
        existing.push(diff);
      } else {
        nextMap.set(diff.tool_call_id, [diff]);
      }
    }

    prevDiffs = diffs;
    prevMap = nextMap;
    return nextMap;
  });
})();

export const diffMessagesByIdByThreadSelector = (() => {
  const cacheByThread = new Map<
    string,
    { diffs: DiffMessage[]; map: ReadonlyMap<string, DiffMessage[]> }
  >();

  return createSelector(
    [
      selectDiffMessagesByThreadId,
      (_state: RootState, chatId: string) => chatId,
    ],
    (diffs, chatId) => {
      if (diffs.length === 0) {
        cacheByThread.set(chatId, {
          diffs: [],
          map: EMPTY_DIFF_MESSAGES_BY_ID,
        });
        return EMPTY_DIFF_MESSAGES_BY_ID;
      }

      const cached = cacheByThread.get(chatId);
      if (cached && sameRefArray(cached.diffs, diffs)) {
        return cached.map;
      }

      const nextMap = new Map<string, DiffMessage[]>();
      for (const diff of diffs) {
        const existing = nextMap.get(diff.tool_call_id);
        if (existing) {
          existing.push(diff);
        } else {
          nextMap.set(diff.tool_call_id, [diff]);
        }
      }

      cacheByThread.set(chatId, { diffs, map: nextMap });
      return nextMap;
    },
  );
})();

export const selectDiffMessageById = createSelector(
  [diffMessagesByIdSelector, (_, id?: string) => id],
  (messagesById, id) => {
    if (!id) return undefined;
    const messages = messagesById.get(id);
    return messages ? messages[messages.length - 1] : undefined;
  },
);
export const selectDiffMessageByThreadAndId = createSelector(
  [diffMessagesByIdByThreadSelector, (_, _threadId: string, id?: string) => id],
  (messagesById, id) => {
    if (!id) return undefined;
    const messages = messagesById.get(id);
    return messages ? messages[messages.length - 1] : undefined;
  },
);
export const selectManyDiffMessageByThreadAndIds = (
  threadId: string,
  ids: string[],
) => {
  let prev = EMPTY_DIFF_MESSAGES;

  return createSelector(
    (state: RootState) => diffMessagesByIdByThreadSelector(state, threadId),
    (diffsById) => {
      if (ids.length === 0 || diffsById.size === 0) {
        prev = EMPTY_DIFF_MESSAGES;
        return prev;
      }

      const next: DiffMessage[] = [];
      for (const id of ids) {
        const messages = diffsById.get(id);
        if (messages) next.push(...messages);
      }

      if (sameRefArray(prev, next)) {
        return prev;
      }

      prev = next;
      return next;
    },
  );
};
export const selectManyDiffMessageByIds = (ids: string[]) => {
  let prev = EMPTY_DIFF_MESSAGES;

  return createSelector(diffMessagesByIdSelector, (diffsById) => {
    if (ids.length === 0 || diffsById.size === 0) {
      prev = EMPTY_DIFF_MESSAGES;
      return prev;
    }

    const next: DiffMessage[] = [];
    for (const id of ids) {
      const messages = diffsById.get(id);
      if (messages) next.push(...messages);
    }

    if (sameRefArray(prev, next)) {
      return prev;
    }

    prev = next;
    return next;
  });
};

export const getSelectedToolUse = (state: RootState) =>
  selectThreadToolUseById(state, state.chat.current_thread_id);

export const selectIntegrationById = (state: RootState, chatId: string) =>
  selectThreadById(state, chatId)?.integration;

export const selectIntegration = (state: RootState) =>
  selectIntegrationById(state, state.chat.current_thread_id);

export const selectThreadModeById = (state: RootState, chatId: string) =>
  selectThreadById(state, chatId)?.mode;

export const selectThreadMode = (state: RootState) =>
  selectThreadModeById(state, state.chat.current_thread_id);

export const selectQueuedItems = (state: RootState) =>
  selectQueuedItemsById(state, state.chat.current_thread_id);

export const selectQueuedItemsById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.queued_items ?? EMPTY_QUEUED;

export const selectQueuedItemsCount = createSelector(
  selectQueuedItems,
  (queued) => queued.length,
);

export const selectHasQueuedItems = createSelector(
  selectQueuedItems,
  (queued) => queued.length > 0,
);

const uncalledToolsCache = new WeakMap<ChatMessages, boolean>();

function hasUncalledToolsInMessages(messages: ChatMessages): boolean {
  const cached = uncalledToolsCache.get(messages);
  if (cached !== undefined) return cached;

  let start = messages.length - 1;
  while (start >= 0 && !isUserMessage(messages[start])) start--;
  if (start < 0) {
    uncalledToolsCache.set(messages, false);
    return false;
  }

  const calls = new Set<string>();
  const results = new Set<string>();
  for (let i = start + 1; i < messages.length; i++) {
    const message = messages[i];
    if (isAssistantMessage(message)) {
      for (const call of message.tool_calls ?? []) {
        if (call.id !== undefined && !call.id.startsWith("srvtoolu_")) {
          calls.add(call.id);
        }
      }
    }
    if ("tool_call_id" in message && typeof message.tool_call_id === "string") {
      results.add(message.tool_call_id);
    }
  }
  const pending = Array.from(calls).some((id) => !results.has(id));
  uncalledToolsCache.set(messages, pending);
  return pending;
}

export const selectHasUncalledToolsById = (
  state: RootState,
  chatId: string,
): boolean => hasUncalledToolsInMessages(selectMessagesById(state, chatId));

export const selectHasUncalledTools = (state: RootState): boolean =>
  hasUncalledToolsInMessages(selectMessages(state));

export const selectThreadConfirmation = (state: RootState) =>
  selectThreadConfirmationById(state, state.chat.current_thread_id);

export const selectThreadConfirmationById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.confirmation ?? DEFAULT_CONFIRMATION;

export const selectThreadPauseReasonsById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.confirmation.pause_reasons ?? EMPTY_PAUSE_REASONS;

export const selectThreadPauseReasons = (state: RootState) =>
  selectThreadPauseReasonsById(state, state.chat.current_thread_id);

export const selectThreadPause = (state: RootState) =>
  selectThreadPauseById(state, state.chat.current_thread_id);

export const selectThreadPauseById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.confirmation.pause ?? false;

export const selectThreadConfirmationStatusById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.confirmation.status ??
  DEFAULT_CONFIRMATION_STATUS;

export const selectThreadConfirmationStatus = (state: RootState) =>
  selectThreadConfirmationStatusById(state, state.chat.current_thread_id);

export const selectThreadImages = (state: RootState) =>
  selectThreadImagesById(state, state.chat.current_thread_id);

export const selectThreadImagesById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.attached_images ?? EMPTY_IMAGES;

const EMPTY_TEXT_FILES: import("./types").TextFile[] = [];

export const selectThreadTextFiles = (state: RootState) =>
  selectThreadTextFilesById(state, state.chat.current_thread_id);

export const selectThreadTextFilesById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.attached_text_files ?? EMPTY_TEXT_FILES;

export const selectSseRefreshRequested = (state: RootState) =>
  state.chat.sse_refresh_requested;

export const selectStreamVersion = (state: RootState): number =>
  state.chat.stream_version;

// Task Progress Widget selectors

export const selectTaskWidgetExpanded = (state: RootState) =>
  selectTaskWidgetExpandedById(state, state.chat.current_thread_id);

export const selectTaskWidgetExpandedById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.task_widget_expanded ?? false;

export const selectTaskGoalExpanded = (state: RootState) =>
  selectTaskGoalExpandedById(state, state.chat.current_thread_id);

export const selectTaskGoalExpandedById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.task_goal_expanded ?? false;

export const selectGoalById = (
  state: RootState,
  chatId: string,
): GoalSnapshot | null => state.chat.threads[chatId]?.thread.goal ?? null;

export const selectGoalWithPlanHistoryById = createSelector(
  [selectGoalById, selectActiveContextMessagesById],
  (goal, messages): GoalSnapshot | null => {
    if (!goal?.plan || goal.plan.history?.length) return goal;
    const bases = messages.filter(isGoalMessage);
    const base = bases.reduce<(typeof bases)[number] | undefined>(
      (latest, message) =>
        !latest ||
        (getGoalMetadata(message).version ?? 0) >=
          (getGoalMetadata(latest).version ?? 0)
          ? message
          : latest,
      undefined,
    );
    if (!base) return goal;
    const history: { seq: number; content: string }[] = [];
    for (const message of messages) {
      if (!isEventMessage(message)) continue;
      const metadata = getEventMetadata(message);
      const payload = metadata?.payload;
      if (!payload || typeof payload !== "object") continue;
      const fields = payload as Record<string, unknown>;
      if (
        metadata.subkind !== "goal_delta" ||
        fields.target !== "plan" ||
        fields.plan
      )
        continue;
      if (
        typeof fields.goal_id === "string" &&
        fields.goal_id !== base.message_id
      )
        continue;
      history.push({
        seq: typeof fields.seq === "number" ? fields.seq : history.length + 1,
        content: eventContentText(message.content),
      });
    }
    return history.length ? { ...goal, plan: { ...goal.plan, history } } : goal;
  },
);

export const selectGoal = (state: RootState): GoalSnapshot | null =>
  selectGoalById(state, state.chat.current_thread_id);

export const selectGoalStatusById = (state: RootState, chatId: string) =>
  selectGoalById(state, chatId)?.status;

export const selectGoalActiveById = (state: RootState, chatId: string) =>
  selectGoalById(state, chatId)?.active ?? false;

export const selectGoalContentById = (state: RootState, chatId: string) =>
  selectGoalById(state, chatId)?.content ?? "";

export const selectGoalAttemptsById = (state: RootState, chatId: string) =>
  selectGoalById(state, chatId)?.attempts ?? [];

export const selectGoalEventsById = (state: RootState, chatId: string) =>
  selectGoalById(state, chatId)?.events ?? [];

function normalizeTaskStatus(status: unknown): TodoStatus | null {
  if (typeof status !== "string") return null;
  switch (status.toLowerCase()) {
    case "pending":
      return "pending";
    case "in_progress":
    case "in-progress":
    case "inprogress":
      return "in_progress";
    case "completed":
    case "done":
    case "complete":
      return "completed";
    case "failed":
    case "error":
      return "failed";
    default:
      return null;
  }
}

function sanitizeText(text: string, maxLen: number): string {
  return (
    text
      // eslint-disable-next-line no-control-regex
      .replace(/[\x00-\x1F\x7F]/g, "")
      .trim()
      .slice(0, maxLen)
  );
}

function parseTasksFromArgs(argsStr: string): TodoItem[] | null {
  try {
    const args = JSON.parse(argsStr) as unknown;
    if (!args || typeof args !== "object") return null;
    const tasksArray = (args as Record<string, unknown>).tasks;
    if (!Array.isArray(tasksArray)) return null;

    if (tasksArray.length === 0) return EMPTY_TASKS;

    const result: TodoItem[] = [];
    const seenIds = new Set<string>();

    for (const item of tasksArray) {
      if (!item || typeof item !== "object") continue;
      const t = item as Record<string, unknown>;

      const rawId =
        typeof t.id === "string"
          ? t.id
          : typeof t.id === "number"
            ? String(t.id)
            : null;
      if (!rawId) continue;

      const id = sanitizeText(rawId, 50);
      if (!id || seenIds.has(id)) continue;
      seenIds.add(id);

      const rawContent = typeof t.content === "string" ? t.content : null;
      if (!rawContent) continue;

      const content = sanitizeText(rawContent, 500);
      if (!content) continue;

      const status = normalizeTaskStatus(t.status);
      if (!status) continue;

      result.push({ id, content, status });
    }
    return result.length > 0 ? result : null;
  } catch {
    return null;
  }
}

export function deriveTasksFromMessages(
  messages: ChatMessages,
  toolMessages: ToolMessage[],
): TodoItem[] {
  const successfulToolIds = new Set(
    toolMessages.filter((m) => !m.tool_failed).map((m) => m.tool_call_id),
  );

  for (let i = messages.length - 1; i >= 0; i--) {
    const msg = messages[i];
    if (!isAssistantMessage(msg) || !msg.tool_calls) continue;

    for (let j = msg.tool_calls.length - 1; j >= 0; j--) {
      const tc = msg.tool_calls[j];
      if (!isToolName(tc.function.name, "tasks_set") || !tc.id) continue;
      if (!successfulToolIds.has(tc.id)) continue;

      const parsed = parseTasksFromArgs(tc.function.arguments);
      if (parsed !== null) return parsed;
    }
  }

  return EMPTY_TASKS;
}

export const selectCurrentTasks = (() => {
  let prev = EMPTY_TASKS;

  return createSelector(
    [selectGoal, selectMessages, toolMessagesSelector],
    (goal, messages, toolMessages): TodoItem[] => {
      const next =
        goal?.tasks ?? deriveTasksFromMessages(messages, toolMessages);
      if (sameTodoItems(prev, next)) {
        return prev;
      }

      prev = next;
      return next;
    },
  );
})();

export const selectCurrentTasksById = createSelector(
  [selectGoalById, selectMessagesById],
  (goal, messages) =>
    goal?.tasks ??
    deriveTasksFromMessages(messages, messages.filter(isToolMessage)),
);

export const selectHasTasks = createSelector(
  [selectCurrentTasks],
  (tasks) => tasks.length > 0,
);

export const selectHasTasksById = (state: RootState, chatId: string) =>
  selectCurrentTasksById(state, chatId).length > 0;

function tasksEverUsedInMessages(
  messages: ChatMessages,
  toolMessages: ToolMessage[],
): boolean {
  const successfulToolIds = new Set(
    toolMessages.filter((m) => !m.tool_failed).map((m) => m.tool_call_id),
  );

  for (const msg of messages) {
    if (!isAssistantMessage(msg) || !msg.tool_calls) continue;
    for (const tc of msg.tool_calls) {
      if (
        isToolName(tc.function.name, "tasks_set") &&
        tc.id &&
        successfulToolIds.has(tc.id)
      ) {
        return true;
      }
    }
  }
  return false;
}

export const selectTasksEverUsed = createSelector(
  [selectGoal, selectMessages, toolMessagesSelector],
  (goal, messages, toolMessages) =>
    goal?.tasks !== undefined ||
    tasksEverUsedInMessages(messages, toolMessages),
);

export const selectTasksEverUsedById = (state: RootState, chatId: string) => {
  const messages = selectMessagesById(state, chatId);
  return (
    selectGoalById(state, chatId)?.tasks !== undefined ||
    tasksEverUsedInMessages(messages, messages.filter(isToolMessage))
  );
};

function deriveTaskProgress(tasks: TodoItem[]): TaskProgress {
  const done = tasks.filter((t) => t.status === "completed").length;
  const active = tasks.find((t) => t.status === "in_progress");
  return {
    done,
    total: tasks.length,
    activeTitle: active?.content,
  };
}

export const selectTaskProgress = (() => {
  let prev: TaskProgress = { done: 0, total: 0, activeTitle: undefined };

  return createSelector([selectCurrentTasks], (tasks): TaskProgress => {
    const next = deriveTaskProgress(tasks);

    if (sameTaskProgress(prev, next)) {
      return prev;
    }

    prev = next;
    return next;
  });
})();

export const selectTaskProgressById = createSelector(
  [selectCurrentTasksById],
  deriveTaskProgress,
);

export type TaskProgressInfo = {
  done: number;
  total: number;
  failed: number;
};

/**
 * Compute task progress from messages array.
 * Useful for history items that have messages but aren't in Redux state.
 */
export function getTaskProgressFromMessages(
  messages: ChatMessages,
): TaskProgressInfo | null {
  const toolMessages = messages.filter(isToolMessage);
  const tasks = deriveTasksFromMessages(messages, toolMessages);

  if (tasks.length === 0) return null;

  return {
    done: tasks.filter((t) => t.status === "completed").length,
    total: tasks.length,
    failed: tasks.filter((t) => t.status === "failed").length,
  };
}

export const selectAutoEnrichmentEnabled = (state: RootState) =>
  selectAutoEnrichmentEnabledById(state, state.chat.current_thread_id);

export const selectAutoEnrichmentEnabledById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.auto_enrichment_enabled ?? false;

export const selectCodeModeEnabledById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.code_mode_enabled ?? false;

export const selectCodeModeStatusById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.code_mode;

export const selectAutoCompactEnabled = (state: RootState) =>
  selectAutoCompactEnabledById(state, state.chat.current_thread_id);

export const selectAutoCompactEnabledById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.thread.auto_compact_enabled ?? true;

export const selectMemoryEnrichmentUserTouchedById = (
  state: RootState,
  chatId: string,
) => state.chat.threads[chatId]?.memory_enrichment_user_touched ?? false;

export const selectMemoryEnrichmentUserTouched = (state: RootState) =>
  selectMemoryEnrichmentUserTouchedById(state, state.chat.current_thread_id);

export const selectManualPreviewItems = (state: RootState) =>
  selectManualPreviewItemsById(state, state.chat.current_thread_id);

export const selectManualPreviewItemsById = (
  state: RootState,
  chatId: string,
) =>
  state.chat.threads[chatId]?.manual_preview_items ??
  EMPTY_MANUAL_PREVIEW_ITEMS;

export const selectManualPreviewRanById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.manual_preview_ran ?? false;

export const selectManualPreviewRan = (state: RootState) =>
  selectManualPreviewRanById(state, state.chat.current_thread_id);

export const selectThreadWorktree = (state: RootState): WorktreeMeta | null =>
  selectThreadWorktreeById(state, state.chat.current_thread_id);

export const selectThreadWorktreeById = (
  state: RootState,
  chatId: string,
): WorktreeMeta | null => state.chat.threads[chatId]?.thread.worktree ?? null;

export const selectIsBuddyChat = (state: RootState, chatId: string): boolean =>
  !!state.chat.threads[chatId]?.thread.buddy_meta?.is_buddy_chat;

export const selectIsCompanionChat = (
  state: RootState,
  chatId: string,
): boolean =>
  state.chat.threads[chatId]?.thread.buddy_meta?.buddy_chat_kind ===
  "companion";

export const selectWaitingInterruptibleById = (
  state: RootState,
  chatId: string,
): boolean => state.chat.threads[chatId]?.waiting_interruptible ?? false;

export const selectInterruptionById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.interruption ?? null;

export const selectIsInterruptedById = (
  state: RootState,
  chatId: string,
): boolean => {
  const rt = state.chat.threads[chatId];
  return rt?.session_state === "interrupted" || Boolean(rt?.interruption);
};

export const selectSessionStateById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.session_state ?? null;

export const selectTaskMetaById = (state: RootState, chatId: string) =>
  state.chat.threads[chatId]?.thread.task_meta ?? null;

export const selectChatActivityById = (
  state: RootState,
  chatId: string,
): ChatActivity =>
  getChatActivity(
    state.chat.threads[chatId],
    (
      state.history.chats[chatId] as
        | (typeof state.history.chats)[string]
        | undefined
    )?.session_state,
  );

export const selectAppWorkspaceById = (state: RootState, chatId: string) =>
  selectAllThreads(state)[chatId]?.thread.app_workspace ?? null;

export const selectPythonRun = (
  state: RootState,
  chatId: string,
  toolCallId: string,
) => state.chat.threads[chatId]?.pythonRuns?.[toolCallId];

const EMPTY_PYTHON_APPROVALS: Record<string, PythonApprovalRequest> = {};
export const selectPythonApprovals = createSelector(
  [
    (state: RootState, chatId: string) =>
      state.chat.threads[chatId]?.pythonApprovals ?? EMPTY_PYTHON_APPROVALS,
  ],
  (approvals): PythonApprovalRequest[] =>
    Object.values(approvals).sort((a, b) => a.created_at_ms - b.created_at_ms),
);
