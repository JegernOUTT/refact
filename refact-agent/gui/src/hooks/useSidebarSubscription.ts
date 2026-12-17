import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useStore } from "react-redux";
import type { RootState } from "../app/store";
import { useAppDispatch } from "./useAppDispatch";
import { useAppSelector } from "./useAppSelector";
import { useConfig } from "./useConfig";
import { usePostMessage } from "./usePostMessage";
import {
  historyInterest,
  workspaceInterest,
  tasksInterest,
  notificationsInterest,
  parseHistoryList,
  parseWorkspaceRoots,
  parseTrajectoryEvent,
  parseTaskEvent,
  parseNotificationEvent,
  type NotificationEvent,
} from "../services/refact/sidebarSubscription";
import {
  useBusProjection,
  useBusTopic,
} from "../services/refact/eventBus/store";
import { getEventBusAccount } from "../services/refact/eventBus/account";
import { isRecord } from "../utils/isRecord";
import {
  type TrajectoryEvent,
  trajectoriesApi,
  chatThreadToTrajectoryData,
} from "../services/refact/trajectories";
import {
  hydrateHistoryFromMeta,
  replaceSnapshotHistory,
  chatRemovedRemotely,
  updateChatMetaById,
  setHistoryLoading,
  setHistoryLoadError,
  type ChatHistoryItem,
} from "../features/History/historySlice";
import {
  updateOpenThread,
  closeThread,
  updateChatRuntimeFromSessionState,
} from "../features/Chat/Thread";
import {
  resolveProjectRoot,
  setCurrentProjectInfo,
} from "../features/Chat/currentProject";
import {
  clearTaskList,
  taskSseEventReceived,
} from "../features/Tasks/tasksSlice";
import { resetBuddyForWorkspaceChange } from "../features/Buddy/buddySlice";
import { useBuddyStateBridge } from "../features/Buddy/bus/useBuddyStateBridge";
import { useHostDecisionResolution } from "../features/Buddy/bus/useHostDecisionResolution";
import { ideAskQuestions, ideTaskDone } from "./useEventBusForIDE";
import type { DecisionScope } from "../events/hostDecisions";
import {
  announceHostDecision,
  hostDecisionOutstanding,
  scopeHostDecisions,
  subscribeHostDecisions,
} from "../events/hostDecisionTracker";
import {
  resetSidebarState,
  sidebarSectionSnapshotReceived,
  sidebarTaskSnapshotAnchored,
  sidebarWorkspaceChanged,
} from "../features/Sidebar/sidebarSlice";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../services/refact/apiUrl";

const MIGRATION_KEY = "refact-trajectories-migrated";

function getWorkspaceDisplayName(root: string): string {
  const normalized = normalizeWorkspaceRoot(root);
  if (!normalized) return "";
  if (normalized === "/") return "/";
  if (/^[A-Za-z]:\/$/u.test(normalized)) return normalized.slice(0, 2);
  return normalized.split("/").pop() ?? normalized;
}

function normalizeWorkspaceRoot(root: string): string | null {
  const normalized = root.trim().replace(/\\/g, "/");
  if (!normalized) return null;
  if (/^\/+$/u.test(normalized)) return "/";
  if (/^[A-Za-z]:\/+$/u.test(normalized)) return `${normalized.slice(0, 2)}/`;
  return normalized.replace(/\/+$/u, "");
}

function canonicalWorkspaceRoots(roots: string[]): string[] {
  return Array.from(
    new Set(
      roots
        .map(normalizeWorkspaceRoot)
        .filter((root): root is string => root !== null),
    ),
  ).sort();
}

function workspaceRootsEqual(
  current: string[] | undefined,
  next: string[],
): boolean {
  if (!current) return false;
  const currentCanonical = canonicalWorkspaceRoots(current);
  const nextCanonical = canonicalWorkspaceRoots(next);
  if (currentCanonical.length !== nextCanonical.length) return false;

  return currentCanonical.every((root, index) => root === nextCanonical[index]);
}

function getLegacyHistory(): ChatHistoryItem[] {
  try {
    const raw = localStorage.getItem("persist:root");
    if (!raw) return [];

    const parsed = JSON.parse(raw) as Record<string, string>;
    if (!parsed.history) return [];

    const historyData = JSON.parse(parsed.history) as unknown;
    if (typeof historyData !== "object" || historyData === null) return [];

    const historyObj = historyData as Record<string, unknown>;
    const chats =
      "chats" in historyObj && typeof historyObj.chats === "object"
        ? (historyObj.chats as Record<string, ChatHistoryItem>)
        : (historyObj as Record<string, ChatHistoryItem>);

    const values = Object.values(chats) as unknown[];
    return values.filter((item): item is ChatHistoryItem => {
      if (typeof item !== "object" || item === null) return false;
      const obj = item as Record<string, unknown>;
      return "id" in obj && "messages" in obj && Array.isArray(obj.messages);
    });
  } catch {
    return [];
  }
}

function clearLegacyHistory() {
  try {
    const raw = localStorage.getItem("persist:root");
    if (!raw) return;

    const parsed = JSON.parse(raw) as Record<string, string>;
    parsed.history = "{}";
    localStorage.setItem("persist:root", JSON.stringify(parsed));
  } catch {
    // Ignore localStorage errors
  }
}

function isMigrationDone(): boolean {
  try {
    return localStorage.getItem(MIGRATION_KEY) === "true";
  } catch {
    return false;
  }
}

function markMigrationDone() {
  try {
    localStorage.setItem(MIGRATION_KEY, "true");
  } catch {
    // Migration marker is best-effort only.
  }
}

export function useSidebarSubscription() {
  const dispatch = useAppDispatch();
  const store = useStore<RootState>();
  const config = useConfig();
  const endpointIdentity = getEngineEndpointIdentity(config);
  const hasEndpoint = hasUsableEngineEndpoint(config);
  const apiKey = config.apiKey;
  const postMessage = usePostMessage();
  const busIdentity = useAppSelector((state) => state.eventBus.identity);
  const busProjectId = busIdentity?.project_id;
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const [outstandingDecisions, setOutstandingDecisions] = useState(
    hostDecisionOutstanding,
  );
  useEffect(() => subscribeHostDecisions(setOutstandingDecisions), []);
  const projectScope = useRef<string | undefined>(undefined);
  const workspace = useRef<{ projectId: string; root: string } | undefined>(
    undefined,
  );
  const taskAnchor = useRef<{ id: string; projectId: string } | undefined>(
    undefined,
  );
  const [readyWorkspace, setReadyWorkspace] = useState<{
    projectId: string;
    root: string;
  }>();
  const seenCompletions = useRef(new Set<string>());
  const visibleProject = useRef<string | undefined>(undefined);
  const pendingNotifications = useRef<
    { projectId: string; event: NotificationEvent }[]
  >([]);

  const isCurrentEndpoint = useCallback(() => {
    const current = store.getState().config;
    return (
      getEngineEndpointIdentity(current) === endpointIdentity &&
      current.apiKey === apiKey
    );
  }, [store, endpointIdentity, apiKey]);

  const decisionScope = useCallback((): DecisionScope => {
    const current = store.getState().current_project;
    return {
      projectRoot:
        workspace.current?.root ??
        resolveProjectRoot(current.projectRoot, current.workspaceRoots),
      endpointIdentity,
    };
  }, [store, endpointIdentity]);

  const processTrajectoryEvent = useCallback(
    (event: TrajectoryEvent) => {
      if (event.type === "deleted") {
        dispatch(chatRemovedRemotely(event.id));
        dispatch(closeThread({ id: event.id, force: true }));
        return;
      }

      const existsInHistory = event.id in store.getState().history.chats;
      const hasMetaUpdate =
        event.authors !== undefined ||
        event.persistence_pending !== undefined ||
        event.title !== undefined ||
        event.updated_at !== undefined ||
        event.session_state !== undefined ||
        event.message_count !== undefined ||
        event.parent_id !== undefined ||
        event.link_type !== undefined ||
        event.root_chat_id !== undefined ||
        event.is_title_generated !== undefined ||
        event.error !== undefined ||
        event.model !== undefined ||
        event.mode !== undefined ||
        event.worktree !== undefined ||
        event.total_lines_added !== undefined ||
        event.total_lines_removed !== undefined ||
        event.tasks_total !== undefined ||
        event.tasks_done !== undefined ||
        event.tasks_failed !== undefined ||
        event.task_id !== undefined ||
        event.task_role !== undefined ||
        event.agent_id !== undefined ||
        event.card_id !== undefined ||
        event.total_prompt_tokens !== undefined ||
        event.total_completion_tokens !== undefined ||
        event.total_tokens !== undefined ||
        event.total_cache_read_tokens !== undefined ||
        event.total_cache_creation_tokens !== undefined ||
        event.total_cost_usd !== undefined;

      if (existsInHistory && hasMetaUpdate) {
        const metaPatch: Record<string, unknown> = { id: event.id };
        if (event.authors !== undefined) metaPatch.authors = event.authors;
        if (event.title !== undefined) metaPatch.title = event.title;
        if (event.persistence_pending !== undefined)
          metaPatch.persistence_pending = event.persistence_pending;
        if (event.is_title_generated !== undefined)
          metaPatch.isTitleGenerated = event.is_title_generated;
        if (event.updated_at !== undefined)
          metaPatch.updatedAt = event.updated_at;
        if (event.session_state !== undefined)
          metaPatch.session_state = event.session_state;
        if (event.message_count !== undefined)
          metaPatch.message_count = event.message_count;
        if (event.parent_id !== undefined)
          metaPatch.parent_id = event.parent_id;
        if (event.link_type !== undefined)
          metaPatch.link_type = event.link_type;
        if (event.root_chat_id !== undefined)
          metaPatch.root_chat_id = event.root_chat_id;
        if (event.worktree !== undefined) metaPatch.worktree = event.worktree;
        if (event.total_lines_added !== undefined)
          metaPatch.total_lines_added = event.total_lines_added;
        if (event.total_lines_removed !== undefined)
          metaPatch.total_lines_removed = event.total_lines_removed;
        if (event.model !== undefined) metaPatch.model = event.model;
        if (event.mode !== undefined) metaPatch.mode = event.mode;
        if (event.tasks_total !== undefined)
          metaPatch.tasks_total = event.tasks_total;
        if (event.tasks_done !== undefined)
          metaPatch.tasks_done = event.tasks_done;
        if (event.tasks_failed !== undefined)
          metaPatch.tasks_failed = event.tasks_failed;
        if (event.task_id !== undefined) metaPatch.task_id = event.task_id;
        if (event.task_role !== undefined)
          metaPatch.task_role = event.task_role;
        if (event.agent_id !== undefined) metaPatch.agent_id = event.agent_id;
        if (event.card_id !== undefined) metaPatch.card_id = event.card_id;
        if (event.total_prompt_tokens !== undefined)
          metaPatch.total_prompt_tokens = event.total_prompt_tokens;
        if (event.total_completion_tokens !== undefined)
          metaPatch.total_completion_tokens = event.total_completion_tokens;
        if (event.total_tokens !== undefined)
          metaPatch.total_tokens = event.total_tokens;
        if (event.total_cache_read_tokens !== undefined)
          metaPatch.total_cache_read_tokens = event.total_cache_read_tokens;
        if (event.total_cache_creation_tokens !== undefined)
          metaPatch.total_cache_creation_tokens =
            event.total_cache_creation_tokens;
        if (event.total_cost_usd !== undefined)
          metaPatch.total_cost_usd = event.total_cost_usd;
        dispatch(
          updateChatMetaById(
            metaPatch as Parameters<typeof updateChatMetaById>[0],
          ),
        );

        if (
          event.title !== undefined ||
          event.is_title_generated !== undefined
        ) {
          const threadPatch: Record<string, unknown> = {};
          if (event.title !== undefined) threadPatch.title = event.title;
          if (event.is_title_generated !== undefined)
            threadPatch.isTitleGenerated = event.is_title_generated;
          if (Object.keys(threadPatch).length > 0) {
            dispatch(
              updateOpenThread({
                id: event.id,
                thread: threadPatch as Parameters<
                  typeof updateOpenThread
                >[0]["thread"],
              }),
            );
          }
        }
        if (event.session_state !== undefined) {
          dispatch(
            updateChatRuntimeFromSessionState({
              id: event.id,
              session_state: event.session_state,
              error: event.error,
              source: "sidebar",
            }),
          );
        }
      } else if (
        !existsInHistory &&
        (event.title !== undefined || event.session_state !== undefined) &&
        event.updated_at
      ) {
        dispatch(
          hydrateHistoryFromMeta([
            {
              id: event.id,
              title: event.title ?? "New Chat",
              created_at: event.updated_at,
              authors: event.authors,
              updated_at: event.updated_at,
              model: event.model ?? "",
              mode: event.mode ?? "AGENT",
              message_count: event.message_count ?? 0,
              persistence_pending: event.persistence_pending,
              session_state: event.session_state,
              parent_id: event.parent_id,
              link_type: event.link_type,
              root_chat_id: event.root_chat_id,
              worktree: event.worktree,
              total_lines_added: event.total_lines_added ?? 0,
              total_lines_removed: event.total_lines_removed ?? 0,
              tasks_total: event.tasks_total ?? 0,
              tasks_done: event.tasks_done ?? 0,
              tasks_failed: event.tasks_failed ?? 0,
              task_id: event.task_id,
              task_role: event.task_role,
              agent_id: event.agent_id,
              card_id: event.card_id,
              total_prompt_tokens: event.total_prompt_tokens,
              total_completion_tokens: event.total_completion_tokens,
              total_tokens: event.total_tokens,
              total_cache_read_tokens: event.total_cache_read_tokens,
              total_cache_creation_tokens: event.total_cache_creation_tokens,
              total_cost_usd: event.total_cost_usd,
            },
          ]),
        );
        const threadPatch: Record<string, unknown> = {};
        if (event.title !== undefined) threadPatch.title = event.title;
        if (event.is_title_generated !== undefined)
          threadPatch.isTitleGenerated = event.is_title_generated;
        if (Object.keys(threadPatch).length > 0) {
          dispatch(
            updateOpenThread({
              id: event.id,
              thread: threadPatch as Parameters<
                typeof updateOpenThread
              >[0]["thread"],
            }),
          );
        }
        if (event.session_state !== undefined) {
          dispatch(
            updateChatRuntimeFromSessionState({
              id: event.id,
              session_state: event.session_state,
              error: event.error,
              source: "sidebar",
            }),
          );
        }
      }
    },
    [dispatch, store],
  );

  const processNotification = useCallback(
    (event: NotificationEvent) => {
      if (event.type === "task_done") {
        const key = JSON.stringify([event.chat_id, event.tool_call_id]);
        if (seenCompletions.current.has(key)) return;
        seenCompletions.current.add(key);
        if (seenCompletions.current.size > 512) {
          const oldest = seenCompletions.current.values().next().value;
          if (oldest !== undefined) seenCompletions.current.delete(oldest);
        }
        // task_done is a completion notice, never a decision: it must not
        // create, resolve or acknowledge a pending native question.
        postMessage(
          ideTaskDone({
            chatId: event.chat_id,
            toolCallId: event.tool_call_id,
            summary: event.summary,
            knowledgePath: event.knowledge_path,
          }),
        );
        return;
      }

      // The engine re-emits ask_questions on reconnect, and the chat-event
      // producer observes the same tool message, so the host would otherwise be
      // notified two or more times for one native decision.
      const scope = decisionScope();
      scopeHostDecisions(scope);
      const askedAtMs = event.asked_at_ms;
      const announce = announceHostDecision(
        {
          chatId: event.chat_id,
          toolCallId: event.tool_call_id,
          questions: event.questions,
          askedAtMs,
          scope,
          origin: "native_notification_stream" as const,
        },
        decisionScope(),
      );
      if (!announce) return;

      postMessage(
        ideAskQuestions({
          chatId: event.chat_id,
          toolCallId: event.tool_call_id,
          questions: event.questions,
          askedAtMs,
          scope,
          origin: "native_notification_stream",
        }),
      );
    },
    [postMessage, decisionScope],
  );

  useHostDecisionResolution({
    enabled: hasEndpoint && outstandingDecisions > 0,
    decisionScope,
    postMessage,
  });

  const migrateFromLocalStorage = useCallback(async () => {
    if (getEventBusAccount() !== null || isMigrationDone()) return;

    const legacyChats = getLegacyHistory();
    if (legacyChats.length === 0) {
      markMigrationDone();
      return;
    }

    let eligibleCount = 0;
    let successCount = 0;
    for (const chat of legacyChats) {
      if (chat.messages.length === 0) continue;
      eligibleCount++;

      try {
        const trajectoryData = chatThreadToTrajectoryData(
          {
            ...chat,
            new_chat_suggested: chat.new_chat_suggested ?? {
              wasSuggested: false,
            },
          },
          chat.createdAt,
        );
        trajectoryData.updated_at = chat.updatedAt;

        await dispatch(
          trajectoriesApi.endpoints.saveTrajectory.initiate(trajectoryData),
        ).unwrap();
        successCount++;
      } catch (error) {
        const message =
          error instanceof Error
            ? error.message
            : "Failed to migrate local history";
        throw new Error(message);
      }
    }

    if (eligibleCount === 0 || successCount === eligibleCount) {
      if (successCount > 0) {
        clearLegacyHistory();
      }
      markMigrationDone();
    }
  }, [dispatch]);

  useLayoutEffect(() => {
    projectScope.current = undefined;
    workspace.current = undefined;
    taskAnchor.current = undefined;
    pendingNotifications.current = [];
    seenCompletions.current.clear();
    setReadyWorkspace(undefined);
    dispatch(resetSidebarState({ lspPort: config.lspPort }));
    dispatch(replaceSnapshotHistory({ items: [] }));
    dispatch(setHistoryLoadError(null));
    dispatch(setHistoryLoading(true));
    scopeHostDecisions(decisionScope());
  }, [dispatch, endpointIdentity, apiKey, config.lspPort, decisionScope]);

  useEffect(() => {
    if (!hasEndpoint) return;
    let active = true;
    void migrateFromLocalStorage().catch((error: unknown) => {
      if (!active || !isCurrentEndpoint()) return;
      dispatch(
        setHistoryLoadError(
          error instanceof Error
            ? error.message
            : "Failed to migrate local history",
        ),
      );
    });
    return () => {
      active = false;
    };
  }, [dispatch, hasEndpoint, isCurrentEndpoint, migrateFromLocalStorage]);

  const rootsState = useBusProjection(
    hasEndpoint ? workspaceInterest : undefined,
  );
  const chatsState = useBusProjection(
    hasEndpoint ? historyInterest : undefined,
  );
  const tasksState = useBusProjection(hasEndpoint ? tasksInterest : undefined);

  const resetProjectProjection = useCallback(() => {
    dispatch(sidebarWorkspaceChanged({ subscriptionId: null }));
    dispatch(resetBuddyForWorkspaceChange());
    dispatch(replaceSnapshotHistory({ items: [] }));
    dispatch(setHistoryLoadError(null));
    dispatch(setHistoryLoading(true));
    taskAnchor.current = undefined;
    seenCompletions.current.clear();
  }, [dispatch]);

  useLayoutEffect(() => {
    const previous = visibleProject.current;
    visibleProject.current = busProjectId;
    if (previous === undefined || previous === busProjectId) return;
    if (projectScope.current === busProjectId && busProjectId !== undefined)
      return;
    resetProjectProjection();
    projectScope.current = undefined;
    workspace.current = undefined;
    setReadyWorkspace(undefined);
    pendingNotifications.current = [];
  }, [busProjectId, resetProjectProjection]);

  const enterProject = (projectId: string) => {
    if (projectScope.current === projectId) return;
    if (projectScope.current !== undefined) {
      resetProjectProjection();
      workspace.current = undefined;
      setReadyWorkspace(undefined);
      pendingNotifications.current = [];
    }
    projectScope.current = projectId;
  };

  useBusTopic(hasEndpoint ? workspaceInterest : undefined, (frame) => {
    if (!isCurrentEndpoint() || frame.scope.kind !== "project") return;
    const roots =
      frame.type === "unavailable"
        ? undefined
        : parseWorkspaceRoots(frame.payload);
    if (!roots) {
      dispatch(
        sidebarSectionSnapshotReceived({
          section: "workspace",
          status: "error",
          error: "Invalid workspace roots",
        }),
      );
      return;
    }
    const projectId = frame.scope.project_id;
    enterProject(projectId);
    const workspaceRoots = canonicalWorkspaceRoots(roots.workspace_roots);
    const projectRoot = roots.project_root
      ? normalizeWorkspaceRoot(roots.project_root)
      : null;
    const root = resolveProjectRoot(projectRoot, workspaceRoots);
    const previous = workspace.current;
    const changed = previous !== undefined && previous.root !== root;
    if (changed) {
      resetProjectProjection();
      chatsState.refetch();
      tasksState.refetch();
    }
    if (!previous || changed) {
      workspace.current = { root, projectId };
      setReadyWorkspace(workspace.current);
    }
    if (
      !previous ||
      changed ||
      !workspaceRootsEqual(
        store.getState().current_project.workspaceRoots,
        workspaceRoots,
      )
    ) {
      dispatch(
        setCurrentProjectInfo({
          name: getWorkspaceDisplayName(root),
          workspaceRoots,
          projectRoot,
        }),
      );
    }
    scopeHostDecisions(decisionScope());
    dispatch(
      sidebarSectionSnapshotReceived({ section: "workspace", status: "ready" }),
    );

    const queued = pendingNotifications.current;
    pendingNotifications.current = [];
    for (const item of queued)
      if (item.projectId === projectId) processNotification(item.event);
  });

  useBusTopic(hasEndpoint ? historyInterest : undefined, (frame) => {
    if (!isCurrentEndpoint() || frame.scope.kind !== "project") return;
    enterProject(frame.scope.project_id);
    if (frame.type === "delta") {
      const event = parseTrajectoryEvent(frame.payload);
      if (event) processTrajectoryEvent(event);
      return;
    }
    const snapshot =
      frame.type === "unavailable"
        ? undefined
        : parseHistoryList(frame.payload);
    if (snapshot) {
      dispatch(
        replaceSnapshotHistory({
          items: snapshot.trajectories,
          filtered: frame.scope.resource_id !== undefined,
          pagination: {
            cursor: snapshot.pagination.next_cursor,
            hasMore: snapshot.pagination.has_more,
            totalCount: snapshot.pagination.total_count,
          },
        }),
      );
    }
    const error = snapshot ? null : "Invalid history snapshot";
    dispatch(setHistoryLoadError(error));
    dispatch(setHistoryLoading(false));
    dispatch(
      sidebarSectionSnapshotReceived({
        section: "chats",
        status: error ? "error" : "ready",
        error,
      }),
    );
  });

  useBusTopic(hasEndpoint ? tasksInterest : undefined, (frame) => {
    if (!isCurrentEndpoint() || frame.scope.kind !== "project") return;
    enterProject(frame.scope.project_id);
    const event = parseTaskEvent(frame.payload);
    if (frame.type !== "delta" && event?.type !== "snapshot") {
      dispatch(
        sidebarSectionSnapshotReceived({
          section: "tasks",
          status: "error",
          error: "Invalid tasks snapshot",
        }),
      );
      return;
    }
    if (!event || (frame.type === "delta" && event.type === "snapshot")) return;
    dispatch(taskSseEventReceived(event));
    if (event.type === "snapshot") {
      const projectId = frame.scope.project_id;
      taskAnchor.current = {
        id: JSON.stringify([projectId, frame.epoch, frame.seq]),
        projectId,
      };
      dispatch(sidebarTaskSnapshotAnchored(taskAnchor.current.id));
      dispatch(
        sidebarSectionSnapshotReceived({ section: "tasks", status: "ready" }),
      );
    }
  });

  useBusTopic(hasEndpoint ? notificationsInterest : undefined, (frame) => {
    if (!isCurrentEndpoint() || frame.scope.kind !== "project") return;
    const projectId = frame.scope.project_id;
    enterProject(projectId);
    const messages =
      frame.type === "delta"
        ? [frame.payload]
        : isRecord(frame.payload) && Array.isArray(frame.payload.notifications)
          ? frame.payload.notifications
          : [];
    if (frame.type === "snapshot") {
      pendingNotifications.current = pendingNotifications.current.filter(
        (item) => item.projectId !== projectId,
      );
    }
    for (const message of messages) {
      const event = parseNotificationEvent(message);
      if (!event) continue;
      if (workspace.current?.projectId !== projectId) {
        pendingNotifications.current.push({ projectId, event });
        if (pendingNotifications.current.length > 512)
          pendingNotifications.current.shift();
      } else processNotification(event);
    }
  });

  const sections = useAppSelector((state) => state.sidebar.sections);
  const refetchRoots = rootsState.refetch;
  const refetchChats = chatsState.refetch;
  const refetchTasks = tasksState.refetch;
  const rootsCached = !rootsState.isFetching && !rootsState.isError;
  const chatsCached = !chatsState.isFetching && !chatsState.isError;
  const tasksCached = !tasksState.isFetching && !tasksState.isError;
  // A reset that keeps the same bus subscription receives no new frame by itself.
  useEffect(() => {
    if (!hasEndpoint) return;
    if (sections.workspace.status === "loading" && rootsCached) refetchRoots();
    if (sections.chats.status === "loading" && chatsCached) refetchChats();
    if (sections.tasks.status === "loading" && tasksCached) refetchTasks();
  }, [
    hasEndpoint,
    sections.workspace.status,
    sections.chats.status,
    sections.tasks.status,
    rootsCached,
    chatsCached,
    tasksCached,
    refetchRoots,
    refetchChats,
    refetchTasks,
  ]);

  useEffect(() => {
    if (!rootsState.isError || !hasEndpoint || busStatus === "reconnecting")
      return;
    dispatch(
      sidebarSectionSnapshotReceived({
        section: "workspace",
        status: "error",
        error: "Workspace unavailable",
      }),
    );
  }, [dispatch, hasEndpoint, rootsState.isError, busStatus]);
  useEffect(() => {
    if (!chatsState.isError || !hasEndpoint || busStatus === "reconnecting")
      return;
    if (
      chatsState.error?.code === "unauthorized" ||
      chatsState.error?.code === "revoked"
    )
      dispatch(replaceSnapshotHistory({ items: [], filtered: true }));
    dispatch(setHistoryLoadError("Chat history unavailable"));
    dispatch(setHistoryLoading(false));
    dispatch(
      sidebarSectionSnapshotReceived({
        section: "chats",
        status: "error",
        error: "Chat history unavailable",
      }),
    );
  }, [dispatch, hasEndpoint, chatsState.isError, chatsState.error, busStatus]);
  useEffect(() => {
    if (!tasksState.isError || !hasEndpoint || busStatus === "reconnecting")
      return;
    if (
      tasksState.error?.code === "unauthorized" ||
      tasksState.error?.code === "revoked"
    )
      dispatch(clearTaskList());

    dispatch(
      sidebarSectionSnapshotReceived({
        section: "tasks",
        status: "error",
        error: "Tasks unavailable",
      }),
    );
  }, [dispatch, hasEndpoint, tasksState.isError, tasksState.error, busStatus]);

  useBuddyStateBridge(
    Boolean(
      readyWorkspace && readyWorkspace === workspace.current && hasEndpoint,
    ),
  );
}
