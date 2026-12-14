import {
  setContentTaskView,
  setContentCard,
} from "../features/Workspace/workspaceSlice";
import { useCallback, useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import { z } from "zod";
import { getEventBusAccount } from "../services/refact/eventBus/account";
import { subscribeToBus } from "../services/refact/eventBus/store";
import {
  ChatCommandHttpError,
  openChatSession,
} from "../services/refact/chatCommands";
import type { AppStore } from "../app/store";
import type { InternalLinkOrigin } from "../contexts/InternalLinkContext";
import { parseRefactLink } from "../contexts/internalLinkUtils";
import {
  selectAgentRoster,
  selectAgentRosterSource,
  selectDisclosedAgentPool,
} from "../features/AgentsPanel/agentsPanelSlice";
import {
  buildBackgroundAgentsTree,
  createChatWithId,
  flattenBackgroundAgentTree,
  reconcileBackgroundAgents,
  selectRuntimeById,
  selectThreadById,
  switchToThread,
} from "../features/Chat/Thread";
import { popBackTo, push } from "../features/Pages/pagesSlice";
import {
  openTask,
  selectTaskActiveChat,
  setTaskActiveChat,
} from "../features/Tasks/tasksSlice";
import { resolveChatLink } from "../features/Tasks/internalLinkResolver";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";
import {
  selectTaskDetail,
  selectTaskBoard,
  taskDetailInterest,
  taskBoardInterest,
  waitForTaskDetail,
  waitForTaskBoard,
  waitForTaskProjection,
  taskErrorMessage,
  type TaskMeta,
  type TaskBoard,
} from "../services/refact/tasks";
import {
  workspaceWorktreesInterest,
  type WorktreeListResponse,
  type WorktreeRecordView,
} from "../services/refact/worktrees";
import { trajectoriesApi } from "../services/refact/trajectories";
import {
  getProjectStorageNamespace,
  saveTaskWorkspaceTab,
} from "../utils/chatUiPersistence";

const memberSettings = z.object({
  type: z.literal("snapshot"),
  chat_id: z.string(),
  thread: z.object({
    id: z.string(),
    title: z.string(),
    model: z.string(),
    mode: z.string(),
    parent_id: z.string().nullish(),
    link_type: z.string().nullish(),
    root_chat_id: z.string().nullish(),
    task_meta: z
      .object({
        task_id: z.string(),
        role: z.string(),
        agent_id: z.string().optional(),
        card_id: z.string().optional(),
      })
      .nullish(),
  }),
});

async function memberChatMetadata(
  store: AppStore,
  id: string,
  signal: AbortSignal,
) {
  const { config } = store.getState();
  try {
    await openChatSession(
      id,
      config,
      config.apiKey ?? undefined,
      undefined,
      signal,
    );
  } catch (cause) {
    if (cause instanceof ChatCommandHttpError) {
      if (cause.status === 403)
        throw new Error(
          "This chat is not shared with you. Ask an admin to share it with your account.",
        );
      if (cause.status === 404) throw new Error("Chat is no longer available.");
      if (cause.status === 401) throw new Error("Sign in to open this chat.");
    }
    throw new Error("Could not reach this chat. Please try again.");
  }
  return waitForTaskProjection(
    store,
    { topic: "chat.settings", chat_id: id },
    (value) => {
      const result = memberSettings.safeParse(value);
      if (
        !result.success ||
        result.data.chat_id !== id ||
        result.data.thread.id !== id
      )
        return;
      const thread = result.data.thread;
      return {
        ...thread,
        parent_id: thread.parent_id ?? undefined,
        root_chat_id: thread.root_chat_id ?? undefined,
        link_type: thread.link_type ?? undefined,
        task_meta: thread.task_meta ?? undefined,
      };
    },
    { signal, refresh: true },
  );
}

const useAppStore = useStore.withTypes<AppStore>();
export const INTERNAL_NAVIGATION_TIMEOUT_MS = 15_000;
const LOCAL_PROGRESS_DELAY_MS = 350;
export type NavigationOutcome = "opened" | "failed" | "superseded" | "busy";
type LocalTaskChatContext = {
  task: TaskMeta;
  board: TaskBoard;
  plannerChats: { id: string }[];
  pendingPlannerIds?: ReadonlySet<string>;
  deletedPlannerIds?: ReadonlySet<string>;
};
type NavigationOptions = {
  scope?: string;
  localTaskChatContext?: LocalTaskChatContext;
  onChatOpened?: (chatId: string) => void;
  onCardOpened?: (taskId: string, cardId: string) => void;
  onWorktreeOpened?: (record: WorktreeRecordView) => void;
};

export function useInternalNavigation({
  scope = "",
  localTaskChatContext,
  onChatOpened,
  onCardOpened,
  onWorktreeOpened,
}: NavigationOptions = {}) {
  const store = useAppStore();
  const mounted = useRef(false);
  const currentScope = useRef(scope);
  currentScope.current = scope;
  const localContext = useRef(localTaskChatContext);
  localContext.current = localTaskChatContext;
  const inFlight = useRef(false);
  const cancellation = useRef<AbortController | null>(null);
  const [progress, setProgress] = useState<"quiet" | "visible" | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      cancellation.current?.abort();
    };
  }, []);
  useEffect(() => () => cancellation.current?.abort(), [scope]);

  const getLocalContext = useCallback(() => {
    const context = localContext.current;
    if (!context) return undefined;
    const state = store.getState();
    const detail = selectTaskDetail(state, context.task.id);
    const board = selectTaskBoard(state, context.task.id);
    if (!detail || !board) return undefined;
    const saved = detail.planner_trajectories;
    const plannerChats: LocalTaskChatContext["plannerChats"] = saved.filter(
      (planner) => !context.deletedPlannerIds?.has(planner.id),
    );
    for (const planner of context.plannerChats) {
      if (
        context.pendingPlannerIds?.has(planner.id) &&
        !context.deletedPlannerIds?.has(planner.id) &&
        !plannerChats.some((savedPlanner) => savedPlanner.id === planner.id)
      ) {
        plannerChats.push(planner);
      }
    }
    return {
      ...context,
      task: detail.meta,
      board,
      plannerChats,
    };
  }, [store]);

  const knownAgent = useCallback(
    (chatId: string, sourceId: string) => {
      const state = store.getState();
      const roster = selectAgentRoster(state, sourceId);
      if (roster === undefined) return;
      return flattenBackgroundAgentTree(
        buildBackgroundAgentsTree(
          reconcileBackgroundAgents(selectDisclosedAgentPool(state), roster),
          sourceId,
        ),
      ).find((agent) => agent.child_chat_id === chatId);
    },
    [store],
  );

  const runNavigation = useCallback(
    async (
      url: string,
      origin: InternalLinkOrigin = {},
      local?: { context: LocalTaskChatContext; owner: boolean },
      directAgent?: NonNullable<ReturnType<typeof knownAgent>>,
    ): Promise<NavigationOutcome> => {
      const target = parseRefactLink(url);
      if (!target) {
        setError("Unsupported or invalid internal link.");
        return "failed";
      }
      if (target.type === "worktree" && !onWorktreeOpened) {
        setError(
          "Worktree links cannot be opened here. Use the authorized worktree inspector on the task card or chat.",
        );
        return "failed";
      }
      if (inFlight.current) return "busy";
      inFlight.current = true;
      const delayProgress = Boolean(local ?? directAgent);
      setProgress(delayProgress ? "quiet" : "visible");
      setError(null);
      const initial = store.getState();
      const endpoint = getEngineEndpointIdentity(initial.config);
      const apiKey = initial.config.apiKey;
      const project = getProjectStorageNamespace();
      const projectInfo = JSON.stringify(initial.current_project);
      const sourcePage = initial.pages.at(-1);
      const sourceThreadId = initial.chat.current_thread_id;
      const sourceTab = initial.workspace.activeTabId;
      const sourceScope = currentScope.current;
      const sourceTaskChat = origin.taskId
        ? selectTaskActiveChat(initial, origin.taskId)?.chatId
        : undefined;
      let valid = true;
      const agentSource = selectAgentRosterSource(initial);
      const agentValidity = { current: true };
      const controller = new AbortController();
      cancellation.current = controller;
      const checkSource = () => {
        const state = store.getState();
        if (directAgent) {
          const latest = origin.chatId && knownAgent(target.id, origin.chatId);
          agentValidity.current =
            agentValidity.current &&
            agentSource === selectAgentRosterSource(state) &&
            Boolean(
              latest &&
                latest.agent_id === directAgent.agent_id &&
                latest.parent_chat_id === directAgent.parent_chat_id &&
                latest.child_chat_id === directAgent.child_chat_id &&
                latest.kind === directAgent.kind,
            );
        }
        valid =
          valid &&
          mounted.current &&
          currentScope.current === sourceScope &&
          getEngineEndpointIdentity(state.config) === endpoint &&
          state.config.apiKey === apiKey &&
          getProjectStorageNamespace() === project &&
          JSON.stringify(state.current_project) === projectInfo &&
          state.pages.at(-1) === sourcePage &&
          state.chat.current_thread_id === sourceThreadId &&
          state.workspace.activeTabId === sourceTab &&
          (!origin.taskId ||
            selectTaskActiveChat(state, origin.taskId)?.chatId ===
              sourceTaskChat);
        if (!valid) controller.abort();
        return valid;
      };
      const unsubscribe = store.subscribe(checkSource);
      const deadline = { timedOut: false };
      let rejectCancellation: (reason: Error) => void = () => undefined;
      const cancelled = new Promise<never>((_resolve, reject) => {
        rejectCancellation = reject;
      });
      void cancelled.catch(() => undefined);
      const onAbort = () =>
        rejectCancellation(new Error("Navigation cancelled."));
      controller.signal.addEventListener("abort", onAbort, { once: true });
      const timer = setTimeout(() => {
        deadline.timedOut = true;
        controller.abort();
      }, INTERNAL_NAVIGATION_TIMEOUT_MS);
      const progressTimer = delayProgress
        ? setTimeout(() => {
            if (!controller.signal.aborted) setProgress("visible");
          }, LOCAL_PROGRESS_DELAY_MS)
        : undefined;
      const read = async <T>(request: {
        abort: () => void;
        unwrap: () => Promise<T>;
      }): Promise<T> => {
        try {
          return await Promise.race([request.unwrap(), cancelled]);
        } finally {
          if (controller.signal.aborted) request.abort();
        }
      };
      const queryOptions = { forceRefetch: true, subscribe: false };
      const member = getEventBusAccount()?.role === "user";
      const release: (() => void)[] = [];
      try {
        if (target.type === "worktree") {
          const inventory = await waitForTaskProjection(
            store,
            workspaceWorktreesInterest,
            (value) => {
              if (
                typeof value !== "object" ||
                value === null ||
                !("list" in value)
              )
                return undefined;
              const list = value.list;
              if (
                typeof list !== "object" ||
                list === null ||
                !("worktrees" in list) ||
                !Array.isArray(list.worktrees)
              )
                return undefined;
              return list as WorktreeListResponse;
            },
            { signal: controller.signal },
          );
          if (!checkSource()) return "superseded";
          const record = inventory.worktrees.find(
            (candidate) => candidate.meta.id === target.id,
          );
          if (
            !record ||
            (target.chatId &&
              !(record.referencing_chat_ids ?? []).includes(target.chatId))
          )
            throw new Error(
              "Worktree is not visible in this project for the linked chat.",
            );
          unsubscribe();
          onWorktreeOpened?.(record);
          return "opened";
        }
        if (target.type === "task") {
          const { meta: task } = await waitForTaskDetail(store, target.id, {
            signal: controller.signal,
          });
          if (!checkSource()) return "superseded";
          if (target.cardId) {
            const board = await waitForTaskBoard(store, target.id, {
              signal: controller.signal,
            });
            if (!checkSource()) return "superseded";
            if (!board.cards.some((card) => card.id === target.cardId))
              throw new Error(`Card not found on this task: ${target.cardId}`);
          }
          unsubscribe();
          store.dispatch(openTask({ id: task.id, name: task.name }));
          store.dispatch(
            setContentTaskView({ taskId: task.id, view: "board" }),
          );
          store.dispatch(
            setContentCard({ taskId: task.id, cardId: target.cardId ?? null }),
          );
          if (target.cardId && onCardOpened && origin.taskId === task.id) {
            onCardOpened(task.id, target.cardId);
          } else {
            store.dispatch(popBackTo({ name: "history" }));
            store.dispatch(
              push({
                name: "task workspace",
                taskId: task.id,
                cardId: target.cardId,
              }),
            );
          }
          return "opened";
        }

        const data = member
          ? await memberChatMetadata(store, target.id, controller.signal)
          : await read(
              store.dispatch(
                trajectoriesApi.endpoints.getTrajectoryMetadata.initiate(
                  target.id,
                  queryOptions,
                ),
              ),
            );
        if (!checkSource()) return "superseded";
        if (data.id !== target.id)
          throw new Error("Chat response did not match the requested target.");
        if (
          directAgent &&
          data.parent_id &&
          data.parent_id !== directAgent.parent_chat_id
        )
          throw new Error(
            "This agent is no longer a current child of this chat.",
          );
        const source = origin.chatId
          ? selectThreadById(initial, origin.chatId)
          : undefined;
        const agent =
          origin.chatId &&
          agentSource === selectAgentRosterSource(store.getState())
            ? knownAgent(target.id, origin.chatId)
            : undefined;
        let taskMeta = data.task_meta;
        let activeChat:
          | { type: "planner"; chatId: string }
          | { type: "agent"; chatId: string; cardId: string }
          | undefined;
        let validatedTask: TaskMeta | undefined;
        const taskId = taskMeta?.task_id ?? origin.taskId;
        if (local) {
          const latest = getLocalContext();
          const original = resolveChatLink(
            target.id,
            local.context.plannerChats,
            local.context.board,
          );
          const resolved =
            latest &&
            resolveChatLink(target.id, latest.plannerChats, latest.board);
          if (
            !latest ||
            latest.task.id !== local.context.task.id ||
            !resolved ||
            resolved.kind === "unknown" ||
            resolved.kind !== original.kind ||
            (resolved.kind === "agent" &&
              original.kind === "agent" &&
              resolved.cardId !== original.cardId) ||
            (local.owner && latest.board.owner_chat_id !== target.id) ||
            (taskMeta &&
              (taskMeta.task_id !== latest.task.id ||
                (resolved.kind === "planner"
                  ? taskMeta.role !== "planner" && taskMeta.role !== "linked"
                  : taskMeta.role !== "agents") ||
                (resolved.kind === "agent" &&
                  taskMeta.card_id !== resolved.cardId)))
          )
            throw new Error(
              "This chat is not a current planner or agent for the referenced task card.",
            );
          validatedTask = latest.task;
          activeChat =
            resolved.kind === "planner"
              ? { type: "planner", chatId: target.id }
              : { type: "agent", chatId: target.id, cardId: resolved.cardId };
          taskMeta = {
            ...taskMeta,
            task_id: latest.task.id,
            role:
              resolved.kind === "planner"
                ? taskMeta?.role ?? "planner"
                : "agents",
            ...(resolved.kind === "agent" ? { card_id: resolved.cardId } : {}),
          };
        } else if (taskId) {
          if (!parseRefactLink(`refact://task/${taskId}`))
            throw new Error("Invalid task reference in chat response.");
          if (member) {
            for (const interest of [
              taskDetailInterest(taskId),
              taskBoardInterest(taskId),
            ])
              release.push(
                store.dispatch(subscribeToBus(interest, () => undefined)),
              );
          }
          await waitForTaskDetail(store, taskId, { signal: controller.signal });
          if (!checkSource()) return "superseded";
          await waitForTaskBoard(store, taskId, { signal: controller.signal });
          if (!checkSource()) return "superseded";
          const current = store.getState();
          const detail = selectTaskDetail(current, taskId);
          const board = selectTaskBoard(current, taskId);
          if (!detail || !board)
            throw new Error("Task is no longer available.");
          validatedTask = detail.meta;
          const planners = detail.planner_trajectories;
          const resolved = resolveChatLink(target.id, planners, board);
          if (
            resolved.kind === "agent" &&
            (!taskMeta ||
              (taskMeta.role === "agents" &&
                taskMeta.card_id === resolved.cardId))
          ) {
            activeChat = {
              type: "agent",
              chatId: target.id,
              cardId: resolved.cardId,
            };
            taskMeta = {
              ...taskMeta,
              task_id: taskId,
              role: "agents",
              card_id: resolved.cardId,
            };
          } else if (
            resolved.kind === "planner" &&
            (!taskMeta ||
              taskMeta.role === "planner" ||
              taskMeta.role === "linked")
          ) {
            activeChat = { type: "planner", chatId: target.id };
            taskMeta = {
              ...taskMeta,
              task_id: taskId,
              role: taskMeta?.role ?? "planner",
            };
          } else if (taskMeta)
            throw new Error(
              "This chat is not a current planner or agent for the referenced task card.",
            );
        }
        if (!agentValidity.current)
          throw new Error(
            "This agent is no longer a current child of this chat.",
          );
        unsubscribe();
        if (!selectRuntimeById(store.getState(), target.id)) {
          store.dispatch(
            createChatWithId({
              id: data.id,
              title: data.title,
              model: data.model,
              mode: data.mode,
              parentId: data.parent_id ?? agent?.parent_chat_id,
              linkType: data.link_type ?? agent?.kind,
              rootChatId:
                data.root_chat_id ??
                (source && agent?.parent_chat_id === source.id
                  ? source.root_chat_id ?? source.id
                  : undefined),
              isTaskChat: Boolean(taskMeta),
              taskMeta,
              openTab: false,
              activate: false,
            }),
          );
        }
        if (validatedTask && activeChat) {
          store.dispatch(
            setContentTaskView({ taskId: validatedTask.id, view: "chat" }),
          );
          store.dispatch(
            setContentCard({ taskId: validatedTask.id, cardId: null }),
          );
          store.dispatch(
            openTask({ id: validatedTask.id, name: validatedTask.name }),
          );
          store.dispatch(
            setTaskActiveChat({ taskId: validatedTask.id, activeChat }),
          );
          if (origin.taskId === validatedTask.id && onChatOpened)
            onChatOpened(target.id);
          else {
            saveTaskWorkspaceTab(validatedTask.id, "chat");
            store.dispatch(popBackTo({ name: "history" }));
            store.dispatch(
              push({ name: "task workspace", taskId: validatedTask.id }),
            );
          }
          store.dispatch(switchToThread({ id: target.id, openTab: false }));
        } else {
          store.dispatch(switchToThread({ id: target.id }));
          store.dispatch(popBackTo({ name: "history" }));
          store.dispatch(push({ name: "chat" }));
        }
        return "opened";
      } catch (cause) {
        if (!checkSource()) return "superseded";
        setError(
          deadline.timedOut
            ? "Could not open link: Navigation timed out. Please try again."
            : `Could not open link: ${taskErrorMessage(cause)}`,
        );
        return "failed";
      } finally {
        unsubscribe();
        for (const stop of release) stop();
        clearTimeout(timer);
        clearTimeout(progressTimer);
        controller.signal.removeEventListener("abort", onAbort);
        if (cancellation.current === controller) cancellation.current = null;
        inFlight.current = false;
        if (mounted.current) setProgress(null);
      }
    },
    [
      getLocalContext,
      knownAgent,
      onCardOpened,
      onChatOpened,
      onWorktreeOpened,
      store,
    ],
  );

  const navigateWithOutcome = useCallback(
    (url: string, origin: InternalLinkOrigin = {}) =>
      runNavigation(url, origin),
    [runNavigation],
  );
  const navigate = useCallback(
    async (url: string, origin: InternalLinkOrigin = {}) =>
      (await runNavigation(url, origin)) === "opened",
    [runNavigation],
  );
  const navigateLocalTaskChat = useCallback(
    (chatId: string, taskId: string, cardId?: string, owner = false) => {
      const context = getLocalContext();
      const resolved =
        context && resolveChatLink(chatId, context.plannerChats, context.board);
      const trusted =
        context &&
        context.task.id === taskId &&
        resolved &&
        resolved.kind !== "unknown" &&
        (!cardId ||
          (resolved.kind === "agent" && resolved.cardId === cardId)) &&
        (!owner || context.board.owner_chat_id === chatId);
      return runNavigation(
        `refact://chat/${chatId}`,
        { taskId, cardId },
        trusted ? { context, owner } : undefined,
      ).then((outcome) => outcome === "opened");
    },
    [getLocalContext, runNavigation],
  );
  const navigateKnownAgent = useCallback(
    (chatId: string, sourceId: string) =>
      runNavigation(
        `refact://chat/${chatId}`,
        { chatId: sourceId },
        undefined,
        knownAgent(chatId, sourceId),
      ).then((outcome) => outcome === "opened"),
    [knownAgent, runNavigation],
  );
  return {
    navigate,
    navigateWithOutcome,
    navigateKnownAgent,
    navigateLocalTaskChat,
    pending: progress !== null,
    showProgress: progress === "visible",
    error,
  };
}
