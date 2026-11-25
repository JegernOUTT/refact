import {
  addListener,
  createSelector,
  type ListenerEffectAPI,
} from "@reduxjs/toolkit";
import { useCallback, useEffect, useRef } from "react";
import { useStore } from "react-redux";
import type { AppDispatch, AppStore, RootState } from "../../../app/store";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import {
  insertBrowserTab,
  isBrowserViewHeldByVisibleChat,
  selectBrowserPlacementWindow,
  selectBrowserWindows,
  showBrowserTabForChat,
  type BrowserWindow,
} from "../../Workspace/workspaceSlice";
import { appliedShellEvents, openBrowserTabForChat } from "../browserViews";
import {
  applyShellEvents,
  followAgentCleared,
  followAgentPaused,
  followAgentSet,
  isCurrentShellBatch,
  selectFollowAgent,
  selectShellTab,
  type FollowAgentState,
  type ShellAgentActivity,
} from "./browserShellSlice";
import { useShellCommand, useShellSignal } from "./shellCommands";
import type { ShellTabProps } from "./types";

export const FOLLOW_PAUSE_MS = 5_000;
const PAUSE_REFRESH_MS = 1_000;

const useAppStore = useStore.withTypes<AppStore>();
const addTypedListener = addListener.withTypes<RootState, AppDispatch>();
type ListenerApi = ListenerEffectAPI<RootState, AppDispatch>;

export type AgentTarget = ShellAgentActivity & { tab_id: string };

const NO_TARGETS: AgentTarget[] = [];

const selectRuntimeActivity = (
  state: RootState,
  runtimeId: string | null | undefined,
) => (runtimeId ? state.browserShell.runtimes[runtimeId]?.activity : undefined);

/** Batches still working, each at the tab it acted on last, oldest move first. */
export const selectAgentTargets = createSelector(
  [selectRuntimeActivity],
  (activity): AgentTarget[] => {
    if (!activity) return NO_TARGETS;
    const latest = new Map<string, AgentTarget>();
    for (const [tab_id, entry] of Object.entries(activity)) {
      const known = entry ? latest.get(entry.batch_id) : undefined;
      if (entry && (!known || entry.seq > known.seq))
        latest.set(entry.batch_id, { ...entry, tab_id });
    }
    const working = [...latest.values()]
      .filter((target) => target.phase !== "end")
      .sort((a, b) => a.seq - b.seq);
    return working.length > 0 ? working : NO_TARGETS;
  },
);

const followsChat = (
  activity: Pick<AgentTarget, "chat_id" | "root_chat_id">,
  chatId: string,
) => activity.chat_id === chatId || activity.root_chat_id === chatId;

function windowTarget(
  targets: readonly AgentTarget[],
  chatId: string | undefined,
): AgentTarget | undefined {
  if (chatId === undefined) return undefined;
  return targets
    .filter((target) => followsChat(target, chatId))
    .reduce<AgentTarget | undefined>(
      (found, target) => (!found || target.seq > found.seq ? target : found),
      undefined,
    );
}

const isPaused = (follow: FollowAgentState | undefined, now: number) =>
  follow?.paused_until_ms !== undefined &&
  follow.paused_until_ms !== null &&
  now < follow.paused_until_ms;

const isFollowing = (follow: FollowAgentState | undefined, now: number) =>
  follow?.enabled === true && !isPaused(follow, now);

function showAgentTab(
  api: ListenerApi,
  chatId: string,
  tabId: string,
  leafId?: string,
): void {
  api.dispatch(
    openBrowserTabForChat({ chatId, tabId, automatic: true, leafId }),
  );
}

export type AgentMove = {
  chat_id: string;
  root_chat_id: string | null;
  tab_id: string;
};

function landingWindow(
  state: RootState,
  move: AgentMove,
): BrowserWindow | undefined {
  const holder = selectBrowserWindows(state).find(
    (candidate) =>
      followsChat(move, candidate.chatId) &&
      candidate.tabIds.includes(move.tab_id),
  );
  if (holder) return holder;
  for (const chatId of [move.chat_id, move.root_chat_id]) {
    const placement =
      chatId === null ? null : selectBrowserPlacementWindow(state, chatId);
    if (placement) return placement;
  }
  return undefined;
}

/**
 * The one policy for a tab the agent works on, shared by the event channel and
 * the tool-hint fallback: a window that follows (and is not paused) shows the
 * tab, any other window only gets it as an inactive tab, and a chat without a
 * window gets one. Repeating it for a tab already in place does nothing.
 */
export function placeAgentTab(api: ListenerApi, move: AgentMove): void {
  const state = api.getState();
  const target = landingWindow(state, move);
  if (!target) {
    const chatId = [move.chat_id, move.root_chat_id].find(
      (id): id is string =>
        id !== null && state.chat.open_thread_ids.includes(id),
    );
    if (chatId) showAgentTab(api, chatId, move.tab_id);
    return;
  }
  const shown = target.tabIds.includes(move.tab_id);
  if (isFollowing(selectFollowAgent(state, target.leafId), Date.now())) {
    if (!shown || target.activeTabId !== move.tab_id)
      showAgentTab(api, target.chatId, move.tab_id, target.leafId);
    return;
  }
  if (!shown)
    api.dispatch(
      insertBrowserTab({
        chatId: target.chatId,
        tabId: move.tab_id,
        leafId: target.leafId,
        activate: false,
        automatic: true,
      }),
    );
  return undefined;
}

function createAgentFollower() {
  let history: { runtimeId: string; epoch: number } | null = null;
  const waiting = new Map<string, AgentMove>();
  return (action: ReturnType<typeof applyShellEvents>, api: ListenerApi) => {
    if (!isCurrentShellBatch(api.getState(), action)) return;
    const before = api.getOriginalState().browserShell.position;
    const { position, resync, runtimes } = api.getState().browserShell;
    const runtimeId = position?.runtime_id;
    if (!position || !runtimeId) {
      history = null;
      waiting.clear();
      return;
    }
    if (history?.runtimeId !== runtimeId || history.epoch !== position.epoch) {
      history = { runtimeId, epoch: position.epoch };
      waiting.clear();
    }
    const { events } = action.payload;
    if (events.some((event) => event.type === "snapshot")) waiting.clear();
    if (resync) return;
    const tabs = runtimes[runtimeId]?.tabs ?? {};
    const place = (move: AgentMove) => placeAgentTab(api, move);
    for (const event of appliedShellEvents(before, position, events)) {
      if (event.type === "agent_activity") {
        if (event.phase === "end") {
          waiting.delete(event.batch_id);
        } else if (event.phase === "start" || event.phase === "tab") {
          const move = {
            chat_id: event.chat_id,
            root_chat_id: event.root_chat_id,
            tab_id: event.tab_id,
          };
          if (tabs[event.tab_id]) {
            waiting.delete(event.batch_id);
            place(move);
          } else {
            waiting.set(event.batch_id, move);
          }
        }
      } else if (event.type === "tab_created") {
        for (const [batchId, move] of waiting)
          if (move.tab_id === event.tab.tab_id && tabs[move.tab_id]) {
            waiting.delete(batchId);
            place(move);
          }
      } else if (event.type === "tab_closed") {
        for (const [batchId, move] of waiting)
          if (move.tab_id === event.tab_id) waiting.delete(batchId);
      }
    }
  };
}

function syncWindowDefaults(action: unknown, api: ListenerApi) {
  const state = api.getState();
  const windows = selectBrowserWindows(state);
  const before = new Set(
    selectBrowserWindows(api.getOriginalState()).map(({ leafId }) => leafId),
  );
  const automatic =
    (showBrowserTabForChat.match(action) || insertBrowserTab.match(action)) &&
    action.payload.automatic === true;
  for (const { leafId } of windows) {
    if (before.has(leafId)) continue;
    if (automatic) api.dispatch(followAgentSet({ leafId, enabled: true }));
    else if (selectFollowAgent(state, leafId))
      api.dispatch(followAgentCleared(leafId));
  }
  const live = new Set(windows.map(({ leafId }) => leafId));
  for (const leafId of Object.keys(state.browserShell.followByLeaf))
    if (!live.has(leafId)) api.dispatch(followAgentCleared(leafId));
}

/**
 * Follows the agent for every browser window of the workspace: shows the tab
 * a batch moves to in the windows that follow it and keeps each window's
 * follow switch in step with how the window came to be. Mounted once per app.
 */
export function useFollowAgentDriver(): void {
  const dispatch = useAppDispatch();
  useEffect(() => {
    const follow = createAgentFollower();
    const stopFollowing = dispatch(
      addTypedListener({
        actionCreator: applyShellEvents,
        effect: (action, api) => follow(action, api),
      }),
    );
    const stopDefaults = dispatch(
      addTypedListener({
        predicate: (_action, current, previous) =>
          current.workspace.groups !== previous.workspace.groups,
        effect: (action, api) => syncWindowDefaults(action, api),
      }),
    );
    return () => {
      stopFollowing({ cancelActive: true });
      stopDefaults({ cancelActive: true });
    };
  }, [dispatch]);
}

export type FollowWindow = {
  browserWindow: BrowserWindow | undefined;
  enabled: boolean;
  jumpTarget: AgentTarget | undefined;
  setEnabled: (enabled: boolean) => void;
  jump: () => void;
};

/** Follow state of the window that shows `tabId`, and what the agent is doing in it. */
export function useFollowWindow({
  runtimeId,
  tabId,
}: ShellTabProps): FollowWindow {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const browserWindow = useAppSelector((state) =>
    selectBrowserWindows(state).find((candidate) =>
      candidate.tabIds.includes(tabId),
    ),
  );
  const leafId = browserWindow?.leafId;
  const chatId = browserWindow?.chatId;
  const enabled = useAppSelector(
    (state) =>
      leafId !== undefined &&
      selectFollowAgent(state, leafId)?.enabled === true,
  );
  const target = useAppSelector((state) =>
    windowTarget(selectAgentTargets(state, runtimeId), chatId),
  );
  const reachable = useAppSelector(
    (state) =>
      target !== undefined &&
      chatId !== undefined &&
      selectShellTab(state, runtimeId, target.tab_id) !== undefined &&
      !isBrowserViewHeldByVisibleChat(state.workspace, chatId, target.tab_id),
  );
  const jumpTarget =
    enabled && reachable && target?.tab_id !== browserWindow?.activeTabId
      ? target
      : undefined;

  const setEnabled = useCallback(
    (next: boolean) => {
      if (leafId === undefined || chatId === undefined) return;
      dispatch(followAgentSet({ leafId, enabled: next }));
      if (!next) return;
      const state = store.getState();
      const current = windowTarget(
        selectAgentTargets(state, runtimeId),
        chatId,
      );
      const active = selectBrowserWindows(state).find(
        (candidate) => candidate.leafId === leafId,
      )?.activeTabId;
      if (current && current.tab_id !== active)
        dispatch(
          openBrowserTabForChat({
            chatId,
            tabId: current.tab_id,
            automatic: true,
          }),
        );
    },
    [chatId, dispatch, leafId, runtimeId, store],
  );

  const jump = useCallback(() => {
    if (leafId === undefined || chatId === undefined || !jumpTarget) return;
    dispatch(followAgentSet({ leafId, enabled: true }));
    dispatch(openBrowserTabForChat({ chatId, tabId: jumpTarget.tab_id }));
  }, [chatId, dispatch, jumpTarget, leafId]);

  return { browserWindow, enabled, jumpTarget, setEnabled, jump };
}

/** `useFollowWindow` plus the surface wiring: the toggleFollow command and the pause on user input. */
export function useFollowAgent(props: ShellTabProps): FollowWindow {
  const dispatch = useAppDispatch();
  const follow = useFollowWindow(props);
  const { browserWindow, enabled, setEnabled } = follow;
  const lastPause = useRef(0);
  useShellCommand(
    "toggleFollow",
    () => setEnabled(!enabled),
    browserWindow !== undefined,
  );
  useShellSignal("userActivity", () => {
    const now = Date.now();
    if (
      !browserWindow ||
      !enabled ||
      now - lastPause.current < PAUSE_REFRESH_MS
    )
      return;
    lastPause.current = now;
    dispatch(
      followAgentPaused({
        leafId: browserWindow.leafId,
        until_ms: now + FOLLOW_PAUSE_MS,
      }),
    );
  });
  return follow;
}
