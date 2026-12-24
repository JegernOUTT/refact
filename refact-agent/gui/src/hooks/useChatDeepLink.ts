import { useCallback, useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";

import type { AppStore } from "../app/store";
import {
  closeThread,
  createChatWithId,
  openChatForSubscription,
  restoreChat,
  switchToThread,
} from "../features/Chat/Thread";
import { chatRemovedRemotely } from "../features/History/historySlice";
import { popBackTo, push } from "../features/Pages/pagesSlice";
import { selectWorkspaceSection } from "../features/Sidebar/sidebarSlice";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";
import { getEventBusAccount } from "../services/refact/eventBus/account";
import { selectBusAccessDenied } from "../services/refact/eventBus/store";
import { trajectoriesApi } from "../services/refact/trajectories";
import { isHostMessage } from "../utils/isHostMessage";
import { useAppSelector } from "./useAppSelector";
import { useConfig } from "./useConfig";
import { ideSwitchToThread } from "./useEventBusForIDE";

const useAppStore = useStore.withTypes<AppStore>();

const WORKSPACE_WAIT_MS = 8_000;
const OPEN_SETTLE_MS = 20_000;

type Phase = "waiting" | "opened" | "done" | "failed";
type Existence = "unknown" | "checking" | "exists" | "missing";
type Snapshot = "none" | "empty" | "messages";
type Request = { chatId: string; source: "url" | "host" };
type Attempt = {
  request: Request | null;
  phase: Phase;
  existence: Existence;
  /** The chat was not loaded before this request, so its id is unverified. */
  unverified: boolean;
  listed: boolean;
  /** Whether the chat exists only because this page asked for it. */
  stray: Promise<boolean> | null;
  error: string | null;
};

function startAttempt(request: Request | null, unverified = false): Attempt {
  return {
    request,
    phase: "waiting",
    existence: "unknown",
    unverified,
    listed: false,
    stray: null,
    error: null,
  };
}

function startFromUrl(): Attempt {
  const chatId = readChatDeepLinkChatId();
  return startAttempt(chatId ? { chatId, source: "url" } : null);
}

function startFromHost(previous: Attempt, chatId: string): Attempt {
  const repeated =
    previous.phase === "opened" && previous.request?.chatId === chatId;
  return startAttempt(
    { chatId, source: "host" },
    repeated && previous.unverified,
  );
}

export function readChatDeepLinkChatId(): string | null {
  const trimmed = new URLSearchParams(window.location.search)
    .get("chat")
    ?.trim();
  return trimmed ? trimmed : null;
}

export function clearChatDeepLinkParam(): void {
  const params = new URLSearchParams(window.location.search);
  if (!params.has("chat")) return;
  params.delete("chat");
  const query = params.toString();
  const nextUrl = `${window.location.pathname}${query ? `?${query}` : ""}${
    window.location.hash
  }`;
  window.history.replaceState(window.history.state, "", nextUrl);
}

function isNotFound(cause: unknown): boolean {
  return (
    typeof cause === "object" &&
    cause !== null &&
    "status" in cause &&
    cause.status === 404
  );
}

/** Opens the chat named by `?chat=` or by the host's `ide/switchToThread`. */
export function useChatDeepLink(ready: boolean, active = true) {
  const store = useAppStore();
  const config = useConfig();
  const urlEnabled =
    active && config.host === "web" && config.engineServed === true;
  const [attempt, setAttempt] = useState(startFromUrl);
  const { phase, existence, listed, stray, error } = attempt;
  const request =
    attempt.request?.source === "host" || urlEnabled ? attempt.request : null;
  const targetId = request?.chatId ?? null;
  const [workspaceWaitExpired, setWorkspaceWaitExpired] = useState(false);
  const strays = useRef(new Set<string>());

  const isStray = useCallback(
    async (chatId: string) => {
      const { status } = await openChatForSubscription(store, chatId);
      if (status === "created") strays.current.add(chatId);
      return strays.current.has(chatId);
    },
    [store],
  );

  const update = useCallback(
    (owner: Request, patch: Partial<Attempt>) =>
      setAttempt((current) =>
        current.request === owner ? { ...current, ...patch } : current,
      ),
    [],
  );

  const workspaceLoaded =
    useAppSelector(selectWorkspaceSection).status !== "loading";
  const denied = useAppSelector(
    (state) =>
      targetId !== null &&
      selectBusAccessDenied(state, { topic: "chat.thread", chat_id: targetId }),
  );
  const snapshot = useAppSelector((state): Snapshot => {
    const runtime = targetId ? state.chat.threads[targetId] : undefined;
    if (!runtime?.snapshot_received) return "none";
    return runtime.thread.messages.length > 0 ? "messages" : "empty";
  });

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      if (!isHostMessage(event) || !ideSwitchToThread.match(event.data)) return;
      const { chatId } = event.data.payload;
      setAttempt((previous) => startFromHost(previous, chatId));
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, []);

  useEffect(() => {
    if (!targetId || !ready || workspaceLoaded || workspaceWaitExpired) return;
    const timeoutId = setTimeout(
      () => setWorkspaceWaitExpired(true),
      WORKSPACE_WAIT_MS,
    );
    return () => clearTimeout(timeoutId);
  }, [ready, targetId, workspaceLoaded, workspaceWaitExpired]);

  const canOpen = ready && (workspaceLoaded || workspaceWaitExpired);

  useEffect(() => {
    if (!request || phase !== "waiting" || !canOpen) return;
    const { chatId, source } = request;
    const state = store.getState();
    const runtime = state.chat.threads[chatId];
    const historyItem = state.history.chats[chatId] as
      | (typeof state.history.chats)[string]
      | undefined;
    const alreadyLoaded =
      source === "host" && Boolean(runtime) && !attempt.unverified;
    if (!runtime && historyItem) {
      store.dispatch(restoreChat(historyItem));
    } else {
      if (!runtime) {
        store.dispatch(
          createChatWithId({ id: chatId, openTab: false, activate: false }),
        );
      }
      store.dispatch(switchToThread({ id: chatId }));
    }
    store.dispatch(popBackTo({ name: "history" }));
    store.dispatch(push({ name: "chat" }));
    // Opening an unknown chat already added a local history row for it.
    const isListed = !attempt.unverified && Boolean(historyItem);
    update(request, {
      phase: alreadyLoaded ? "done" : "opened",
      unverified: !alreadyLoaded,
      listed: isListed,
      // Without an answer the saved chats decide.
      stray:
        alreadyLoaded || isListed ? null : isStray(chatId).catch(() => true),
    });
  }, [attempt.unverified, canOpen, isStray, phase, request, store, update]);

  useEffect(() => {
    if (!request || phase !== "opened" || listed) return;
    if (snapshot !== "empty" || existence !== "unknown") return;
    if (getEventBusAccount()?.role === "user") {
      update(request, { existence: "exists" });
      return;
    }
    update(request, { existence: "checking" });
    const endpoint = getEngineEndpointIdentity(store.getState().config);
    void store
      .dispatch(
        trajectoriesApi.endpoints.getTrajectoryPath.initiate(request.chatId, {
          forceRefetch: true,
          subscribe: false,
        }),
      )
      .unwrap()
      .then(
        (): Existence => "exists",
        async (cause: unknown): Promise<Existence> =>
          isNotFound(cause) && (await stray) !== false ? "missing" : "exists",
      )
      .then((result) => {
        const sameEndpoint =
          getEngineEndpointIdentity(store.getState().config) === endpoint;
        update(request, { existence: sameEndpoint ? result : "exists" });
      });
  }, [existence, listed, phase, request, snapshot, store, stray, update]);

  useEffect(() => {
    if (!request || phase !== "opened") return;
    const timeoutId = setTimeout(() => {
      if (request.source === "url") clearChatDeepLinkParam();
      update(request, { phase: "done" });
    }, OPEN_SETTLE_MS);
    return () => clearTimeout(timeoutId);
  }, [phase, request, update]);

  useEffect(() => {
    if (!request || phase !== "opened") return;
    const { chatId, source } = request;
    if (denied || listed || snapshot === "messages" || existence === "exists") {
      if (source === "url") clearChatDeepLinkParam();
      update(request, { phase: "done" });
      return;
    }
    if (existence !== "missing") return;
    store.dispatch(closeThread({ id: chatId, force: true }));
    store.dispatch(chatRemovedRemotely(chatId));
    store.dispatch(popBackTo({ name: "history" }));
    if (source === "url") clearChatDeepLinkParam();
    update(request, { phase: "failed", error: `Chat not found: ${chatId}` });
  }, [denied, existence, listed, phase, request, snapshot, store, update]);

  return {
    targetId,
    resolving: request?.source === "url" && ready && phase === "waiting",
    pending: targetId !== null && (phase === "waiting" || phase === "opened"),
    error,
    dismissError: () => setAttempt((current) => ({ ...current, error: null })),
  };
}
