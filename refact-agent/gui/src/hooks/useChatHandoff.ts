import { useCallback, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore, RootState } from "../app/store";
import {
  closeThread,
  createChatWithId,
  requestSseRefresh,
  type TaskMeta,
  updateChatRuntimeFromSessionState,
} from "../features/Chat/Thread/actions";
import {
  selectIsStreamingById,
  selectIsWaitingById,
  selectPendingQuestionSetsById,
  selectThreadById,
  selectThreadPauseById,
} from "../features/Chat/Thread/selectors";
import { selectApiKey, selectConfig } from "../features/Config/configSlice";
import { setInformation } from "../features/Errors/informationSlice";
import { push, selectCurrentPage } from "../features/Pages/pagesSlice";
import {
  addPlannerChat,
  setTaskActiveChat,
} from "../features/Tasks/tasksSlice";
import { regenerate } from "../services/refact/chatCommands";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";
import type { ModeTransitionApplyResponse } from "../services/refact/trajectory";
import { useAppSelector } from "./useAppSelector";

const useAppStore = useStore.withTypes<AppStore>();

function extractErrorMessage(err: unknown): string {
  if (err && typeof err === "object") {
    const obj = err as Record<string, unknown>;
    if (obj.data && typeof obj.data === "object") {
      const data = obj.data as Record<string, unknown>;
      if (typeof data.detail === "string") return data.detail;
    }
    if (typeof obj.data === "string") return obj.data;
    if (typeof obj.message === "string") return obj.message;
  }
  if (err instanceof Error) return err.message;
  return "Failed to prepare the new chat";
}

type TransitionPhase = "analyzing" | "opening" | "starting";

export const TRANSITION_PHASES: Record<TransitionPhase, { label: string }> = {
  analyzing: { label: "Analyzing conversation..." },
  opening: { label: "Opening new chat..." },
  starting: { label: "Starting assistant..." },
};

function waitForNextFrame(): Promise<void> {
  if (
    typeof window === "undefined" ||
    typeof window.requestAnimationFrame !== "function"
  ) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    window.requestAnimationFrame(() => resolve());
  });
}

function keepSourceOpen(state: RootState, chatId: string): boolean {
  return (
    selectIsStreamingById(state, chatId) ||
    selectIsWaitingById(state, chatId) ||
    selectThreadPauseById(state, chatId) ||
    selectPendingQuestionSetsById(state, chatId).some(
      (set) => set.status === "pending",
    )
  );
}

type Destination = ModeTransitionApplyResponse & {
  mode: string;
  keep_source_open?: boolean;
  task_meta?: TaskMeta;
};

/** Open and start the exact child already persisted by the engine. */
export function useChatHandoff(chatId: string, startError: string) {
  const store = useAppStore();
  const isStreaming = useAppSelector((state) =>
    selectIsStreamingById(state, chatId),
  );
  const [phase, setPhase] = useState<TransitionPhase | null>(null);
  const [error, setError] = useState<string | null>(null);
  const running = useRef(false);

  const run = useCallback(
    async (
      createDestination: () => Promise<Destination>,
      onSuccess: () => void,
    ) => {
      const state = store.getState();
      if (!chatId || running.current || selectIsStreamingById(state, chatId))
        return;
      const config = selectConfig(state);
      const engine = getEngineEndpointIdentity(config);
      const apiKey = selectApiKey(state);
      const keepAtStart = keepSourceOpen(state, chatId);
      const worktree = selectThreadById(state, chatId)?.worktree;
      running.current = true;
      setError(null);
      setPhase("analyzing");
      try {
        const result = await createDestination();
        const current = store.getState();
        if (getEngineEndpointIdentity(selectConfig(current)) !== engine) {
          throw new Error(
            "The engine connection changed. The new chat can be opened from the original engine's history.",
          );
        }
        setPhase("opening");
        if (
          !result.keep_source_open &&
          !keepAtStart &&
          !keepSourceOpen(current, chatId)
        ) {
          store.dispatch(closeThread({ id: chatId, force: true }));
        }
        const id = result.new_chat_id;
        store.dispatch(
          createChatWithId({
            id,
            mode: result.mode,
            parentId: chatId,
            linkType: "mode_transition",
            rootChatId: result.root_chat_id ?? undefined,
            worktree,
            taskMeta: result.task_meta,
            isTaskChat: Boolean(result.task_meta),
          }),
        );
        const task = result.task_meta;
        const page = selectCurrentPage(current);
        if (
          task?.role === "planner" &&
          page?.name === "task workspace" &&
          page.taskId === task.task_id
        ) {
          const now = new Date().toISOString();
          store.dispatch(requestSseRefresh({ chatId: id }));
          store.dispatch(
            addPlannerChat({
              taskId: task.task_id,
              planner: { id, title: "", createdAt: now, updatedAt: now },
            }),
          );
          store.dispatch(
            setTaskActiveChat({
              taskId: task.task_id,
              activeChat: { type: "planner", chatId: id },
            }),
          );
        } else {
          store.dispatch(push({ name: "chat" }));
        }
        await waitForNextFrame();
        setPhase("starting");
        try {
          await regenerate(id, config, apiKey ?? undefined);
        } catch (err) {
          store.dispatch(
            updateChatRuntimeFromSessionState({
              id,
              session_state: "error",
              error: `${startError}: ${extractErrorMessage(err)}`,
            }),
          );
        }
        await waitForNextFrame();
        onSuccess();
        if (result.python_workspace_warning) {
          store.dispatch(setInformation(result.python_workspace_warning));
        }
      } catch (err) {
        setError(extractErrorMessage(err));
      } finally {
        running.current = false;
        setPhase(null);
      }
    },
    [chatId, startError, store],
  );

  return { run, phase, isStreaming, error, setError };
}
