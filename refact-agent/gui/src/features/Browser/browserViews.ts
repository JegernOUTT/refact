import {
  createAction,
  createSelector,
  createSlice,
  type Middleware,
  type PayloadAction,
} from "@reduxjs/toolkit";
import type { AppDispatch, RootState } from "../../app/store";
import {
  normalizeProjectBrowserStatus,
  type ProjectBrowserStatus,
} from "../../services/refact/browser";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import {
  busBindingReset,
  busProjectionReceived,
} from "../../services/refact/eventBus/store";
import type { ShellEnvelope } from "../../services/refact/browserShellEvents";
import { setInformation } from "../Errors/informationSlice";
import {
  isValidBrowserTabId,
  makeBrowserTabSurfaceKey,
} from "../Workspace/surfaceKey";
import {
  selectActiveWorkspaceId,
  workspaceHasSurface,
} from "../Workspace/namedWorkspaces";
import {
  canInsertBrowserTab,
  canShowBrowserTabForChat,
  insertBrowserTab,
  isBrowserViewHeldByVisibleChat,
  pruneBrowserTabSurfaces,
  selectBrowserViewOwners,
  selectFocusedWorkspaceChatId,
  setActiveTab,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import {
  applyShellEvents,
  browserShellScopeChanged,
  isCurrentShellBatch,
  selectShellTab,
  type ShellPosition,
} from "./shell/browserShellSlice";

export const openBrowserTabForChat = createAction<{
  chatId?: string;
  tabId: string;
  automatic?: boolean;
  awaitStatus?: boolean;
  /** The browser window to show it in (see selectBrowserPlacementWindow). */
  leafId?: string;
}>("browserViews/openBrowserTabForChat");

/** Agent activity, closes and snapshots the shell slice accepted in one batch. */
export const browserAgentActivityApplied = createAction<{
  acted: string[];
  closed: string[];
  open: string[] | null;
  at_ms: number;
}>("browserViews/agentActivityApplied");

const MAX_HANDLED_HINTS = 256;
const MAX_HINT_CHATS = 64;
const STALE_STATUS_MISSES = 2;
const AWAITING_TAB_TIMEOUT_MS = 10_000;
export const browserStatusInterest = { topic: "browser.status" } as const;
export const AGENT_RECENT_ACTIVITY_MS = 10_000;

export const BROWSER_VIEW_CAP_NOTICE =
  "The browser tab could not be shown next to this chat because the workspace has too many panes or tabs. Close some and try again.";
export const BROWSER_VIEW_INVALID_TAB_NOTICE =
  "The browser reported a tab that cannot be shown in the workspace.";
export const BROWSER_VIEW_NO_CHAT_NOTICE =
  "Open a chat to show browser tabs next to it.";

export type BrowserViewsState = {
  names: Record<string, string>;
  handledHints: Partial<Record<string, string[]>>;
  stableStatus?: { key: string; status: ProjectBrowserStatus };
  awaitingTabs: Partial<Record<string, true>>;
  showingChats: string[];
  agentActedAt: Partial<Record<string, number>>;
  closingTabs: Partial<Record<string, number>>;
};

const initialState: BrowserViewsState = {
  names: {},
  handledHints: {},
  awaitingTabs: {},
  showingChats: [],
  agentActedAt: {},
  closingTabs: {},
};

export const selectBrowserStatusKey = (state: RootState) => {
  const projectId = state.eventBus.identity?.project_id;
  return projectId
    ? topicKeyId({
        ...browserStatusInterest,
        scope: { kind: "project", project_id: projectId },
      })
    : undefined;
};

export const selectBrowserStatusProjection = (state: RootState) => {
  const key = selectBrowserStatusKey(state);
  return key ? state.eventBus.byKey[key] : undefined;
};

export const selectBrowserStatusFresh = (state: RootState): boolean => {
  const projection = selectBrowserStatusProjection(state);
  return (
    state.eventBus.status === "connected" &&
    projection?.ready === true &&
    !projection.refreshing
  );
};

const selectStatusData = createSelector(
  [
    (state: RootState) => selectBrowserStatusProjection(state)?.frame,
    (state: RootState) => state.eventBus.identity?.project_id,
  ],
  (frame, projectId) => {
    if (frame?.type !== "snapshot") return;
    const status = normalizeProjectBrowserStatus(frame.payload);
    if (
      status &&
      (status.project_id === null || status.project_id === projectId)
    )
      return status;
  },
);

export const selectStableBrowserStatus = (state: RootState) => {
  const stable = state.browserViews.stableStatus;
  return stable && stable.key === selectBrowserStatusKey(state)
    ? stable.status
    : null;
};

export const browserViewsSlice = createSlice({
  name: "browserViews",
  initialState,
  reducers: {
    statusObserved: (
      state,
      { payload }: PayloadAction<{ key: string; status: ProjectBrowserStatus }>,
    ) => {
      if (payload.status.busy) return;
      state.stableStatus = payload;
      for (const { tab_id } of payload.status.tabs) {
        Reflect.deleteProperty(state.awaitingTabs, tab_id);
      }
    },
    awaitingTabStarted: (state, { payload }: PayloadAction<string>) => {
      state.awaitingTabs[payload] = true;
    },
    awaitingTabFinished: (state, { payload }: PayloadAction<string>) => {
      Reflect.deleteProperty(state.awaitingTabs, payload);
    },
    browserShowStarted: (state, action: PayloadAction<string>) => {
      state.showingChats.push(action.payload);
    },
    browserShowFinished: (state, action: PayloadAction<string>) => {
      const index = state.showingChats.indexOf(action.payload);
      if (index >= 0) state.showingChats.splice(index, 1);
    },
    browserTabCloseStarted: {
      reducer: (
        state,
        action: PayloadAction<{ tabId: string; at_ms: number }>,
      ) => {
        state.closingTabs[action.payload.tabId] = action.payload.at_ms;
      },
      prepare: (tabId: string) => ({ payload: { tabId, at_ms: Date.now() } }),
    },
    browserTabCloseFinished: (state, action: PayloadAction<string>) => {
      Reflect.deleteProperty(state.closingTabs, action.payload);
    },
    browserHintsHandled: (
      state,
      action: PayloadAction<{
        chatId: string;
        toolCallIds: string[];
        names?: Record<string, string>;
      }>,
    ) => {
      const { chatId, toolCallIds, names } = action.payload;
      if (names) Object.assign(state.names, names);
      if (toolCallIds.length === 0) return;
      const handled = state.handledHints[chatId] ?? [];
      const known = new Set(handled);
      const next = [
        ...handled,
        ...toolCallIds.filter((id) => {
          if (known.has(id)) return false;
          known.add(id);
          return true;
        }),
      ];
      state.handledHints = Object.fromEntries(
        [
          ...Object.entries(state.handledHints).filter(
            ([chat]) => chat !== chatId,
          ),
          [chatId, next.slice(-MAX_HANDLED_HINTS)] as const,
        ].slice(-MAX_HINT_CHATS),
      );
    },
  },
  extraReducers: (builder) => {
    builder
      .addCase(browserShellScopeChanged, (state) => {
        state.agentActedAt = {};
        state.stableStatus = undefined;
      })
      .addCase(busBindingReset, (state) => {
        state.stableStatus = undefined;
      })
      .addCase(browserAgentActivityApplied, (state, action) => {
        const { acted, closed, open, at_ms } = action.payload;
        if (open) {
          const kept = new Set(open);
          for (const tabId of Object.keys(state.agentActedAt))
            if (!kept.has(tabId))
              Reflect.deleteProperty(state.agentActedAt, tabId);
        }
        for (const tabId of acted) state.agentActedAt[tabId] = at_ms;
        for (const tabId of closed)
          Reflect.deleteProperty(state.agentActedAt, tabId);
      });
  },
  selectors: {
    selectBrowserTabHintNames: (state) => state.names,
    selectBrowserHintHandled: (state, chatId: string, toolCallId: string) =>
      state.handledHints[chatId]?.includes(toolCallId) ?? false,
    selectBrowserTabAwaitingStatus: (state, tabId: string) =>
      tabId in state.awaitingTabs,
    selectBrowserShowInProgress: (state, chatId: string) =>
      state.showingChats.includes(chatId),
    selectBrowserAgentActedAt: (state, tabId: string) =>
      state.agentActedAt[tabId],
    selectBrowserTabClosing: (state, tabId: string) =>
      tabId in state.closingTabs,
  },
});

export const {
  browserHintsHandled,
  browserShowStarted,
  browserShowFinished,
  browserTabCloseStarted,
  browserTabCloseFinished,
} = browserViewsSlice.actions;
export const projectBrowserStatusObserved =
  browserViewsSlice.actions.statusObserved;
export const {
  selectBrowserTabHintNames,
  selectBrowserHintHandled,
  selectBrowserTabAwaitingStatus,
  selectBrowserShowInProgress,
  selectBrowserAgentActedAt,
  selectBrowserTabClosing,
} = browserViewsSlice.selectors;

/** True while the tab's current state says the agent holds it, and for AGENT_RECENT_ACTIVITY_MS after its last accepted activity. */
export function selectBrowserAgentRecentlyActive(
  state: RootState,
  runtimeId: string | null | undefined,
  tabId: string,
  nowMs: number,
): boolean {
  const acting = Boolean(selectShellTab(state, runtimeId, tabId)?.agent);
  const actedAt = selectBrowserAgentActedAt(state, tabId);
  return (
    acting ||
    (actedAt !== undefined && nowMs - actedAt < AGENT_RECENT_ACTIVITY_MS)
  );
}

/** The envelopes of `events` (snapshots included) that the shell slice applied, given its position before and after. */
export function appliedShellEvents(
  before: ShellPosition | null,
  after: ShellPosition | null,
  events: readonly ShellEnvelope[],
): ShellEnvelope[] {
  if (!after?.runtime_id) return [];
  let floor =
    before?.runtime_id === after.runtime_id && before.epoch === after.epoch
      ? before.seq
      : undefined;
  const applied: ShellEnvelope[] = [];
  for (const event of events) {
    if (event.runtime_id !== after.runtime_id || event.epoch !== after.epoch)
      continue;
    if (event.type === "snapshot") {
      floor = event.seq;
      applied.push(event);
      continue;
    }
    if (floor === undefined || event.seq <= floor || event.seq > after.seq)
      continue;
    floor = event.seq;
    applied.push(event);
  }
  return applied;
}

export function withStableBrowserTabs(
  status: ProjectBrowserStatus | undefined,
  stable: ProjectBrowserStatus | null,
): ProjectBrowserStatus | undefined {
  if (!status?.busy || !stable) return status;
  if (status.runtime_id && stable.runtime_id !== status.runtime_id)
    return status;
  return {
    ...status,
    runtime_id: status.runtime_id ?? stable.runtime_id,
    active_tab: status.active_tab ?? stable.active_tab,
    tabs: stable.tabs,
  };
}

export const selectProjectBrowserStatus = createSelector(
  [selectStatusData, selectStableBrowserStatus],
  withStableBrowserTabs,
);

export const selectUsableBrowserTabIds = createSelector(
  [selectProjectBrowserStatus, selectStableBrowserStatus],
  (status, stable): ReadonlySet<string> | null => {
    if (
      !status ||
      (status.busy && (!stable || status.runtime_id !== stable.runtime_id))
    )
      return null;
    return new Set(status.running ? status.tabs.map((tab) => tab.tab_id) : []);
  },
);

export const selectChatBrowserViewTabIds = createSelector(
  [selectBrowserViewOwners, (_state: RootState, chatId: string) => chatId],
  (owners, chatId) =>
    Object.entries(owners)
      .filter(([, owner]) => owner === chatId)
      .map(([tabId]) => tabId),
);

export const isBrowserViewUsable = (
  state: RootState,
  usable: ReadonlySet<string> | null,
  tabId: string,
): boolean =>
  !usable || usable.has(tabId) || selectBrowserTabAwaitingStatus(state, tabId);

export const selectChatHasUsableBrowserView = (
  state: RootState,
  chatId: string,
): boolean => {
  const usable = selectUsableBrowserTabIds(state);
  return selectChatBrowserViewTabIds(state, chatId).some((tabId) =>
    isBrowserViewUsable(state, usable, tabId),
  );
};

const selectAllBrowserViewOwners = createSelector(
  [
    selectBrowserViewOwners,
    (state: RootState) => state.workspace.catalog?.inactive,
  ],
  (active, inactive): Record<string, string> => {
    if (!inactive?.length) return active;
    const owners: Record<string, string> = {};
    for (const { layout } of inactive)
      Object.assign(owners, selectBrowserViewOwners({ workspace: layout }));
    return Object.assign(owners, active);
  },
);

export const browserWorkspaceMiddleware: Middleware = (api) => {
  const dispatch = api.dispatch as AppDispatch;
  const getState = () => api.getState() as RootState;
  const pending = new Map<
    string,
    {
      workspaceId: string;
      chatId: string;
      tabId: string;
      automatic: boolean;
      awaitStatus: boolean;
      leafId?: string;
    }
  >();
  const misses = new Map<string, number>();
  const waits = new Map<string, number>();
  const { awaitingTabStarted, awaitingTabFinished } = browserViewsSlice.actions;

  const show = (
    chatId: string,
    tabId: string,
    automatic: boolean,
    awaitStatus: boolean,
    leafId?: string,
  ) => {
    if (!isValidBrowserTabId(tabId)) {
      dispatch(setInformation(BROWSER_VIEW_INVALID_TAB_NOTICE));
      return;
    }
    const state = getState();
    if (
      !state.chat.open_thread_ids.includes(chatId) ||
      ((automatic || state.workspace.catalog !== undefined) &&
        !workspaceHasSurface(state.workspace, `chat:${chatId}`)) ||
      (automatic &&
        isBrowserViewHeldByVisibleChat(state.workspace, chatId, tabId))
    )
      return;
    if (!state.chat.threads[chatId]?.snapshot_received) {
      pending.set(`${chatId}\n${tabId}`, {
        workspaceId: selectActiveWorkspaceId(state),
        chatId,
        tabId,
        automatic,
        awaitStatus,
        leafId,
      });
      return;
    }
    if (
      !canShowBrowserTabForChat(
        state.workspace,
        chatId,
        tabId,
        automatic,
        leafId,
      )
    ) {
      dispatch(setInformation(BROWSER_VIEW_CAP_NOTICE));
      return;
    }
    if (
      (automatic || awaitStatus) &&
      !waits.has(tabId) &&
      !selectProjectBrowserStatus(state)?.tabs.some(
        (tab) => tab.tab_id === tabId,
      )
    ) {
      waits.set(
        tabId,
        window.setTimeout(() => {
          waits.delete(tabId);
          dispatch(awaitingTabFinished(tabId));
        }, AWAITING_TAB_TIMEOUT_MS),
      );
      dispatch(awaitingTabStarted(tabId));
    }
    dispatch(showBrowserTabForChat({ chatId, tabId, automatic, leafId }));
  };

  const placeCreatedTab = (
    event: Extract<ShellEnvelope, { type: "tab_created" }>,
  ) => {
    const tabId = event.tab.tab_id;
    const opener = event.opener_tab_id ?? event.tab.opener_tab_id;
    const state = getState();
    const owners = selectBrowserViewOwners(state);
    const chatId = opener ? owners[opener] : undefined;
    if (!opener || !chatId || owners[tabId]) return;
    if (!isValidBrowserTabId(tabId)) {
      dispatch(setInformation(BROWSER_VIEW_INVALID_TAB_NOTICE));
      return;
    }
    const byAgent = event.initiator === "agent";
    if (
      byAgent &&
      isBrowserViewHeldByVisibleChat(state.workspace, chatId, tabId)
    )
      return;
    const placement = {
      chatId,
      tabId,
      afterTabId: opener,
      activate: event.disposition === "foreground" && !byAgent,
      automatic: byAgent,
    };
    if (!canInsertBrowserTab(state.workspace, placement)) {
      dispatch(setInformation(BROWSER_VIEW_CAP_NOTICE));
      return;
    }
    dispatch(insertBrowserTab(placement));
  };

  const showLeavePrompt = (
    event: Extract<ShellEnvelope, { type: "dialog_opened" }>,
  ) => {
    const tabId = event.tab_id;
    if (
      event.dialog.kind !== "beforeunload" ||
      event.dialog.during_agent ||
      !isValidBrowserTabId(tabId)
    )
      return;
    const state = getState();
    const closing = selectBrowserTabClosing(state, tabId);
    const chatId = selectBrowserViewOwners(state)[tabId] as string | undefined;
    if (chatId && closing)
      dispatch(setActiveTab(makeBrowserTabSurfaceKey(tabId)));
    else if (chatId)
      dispatch(insertBrowserTab({ chatId, tabId, activate: true }));
    else if (closing && !selectAllBrowserViewOwners(state)[tabId])
      dispatch(openBrowserTabForChat({ tabId }));
  };

  const recordAgentActivity = (
    events: readonly ShellEnvelope[],
    atMs: number,
  ) => {
    const acted: string[] = [];
    const closed: string[] = [];
    let open: string[] | null = null;
    for (const event of events) {
      if (event.type === "snapshot") {
        open = event.tabs.map((tab) => tab.tab_id);
        acted.length = 0;
        closed.length = 0;
      } else if (event.type === "agent_activity") acted.push(event.tab_id);
      else if (event.type === "tab_closed") closed.push(event.tab_id);
    }
    if (open !== null || acted.length > 0 || closed.length > 0)
      dispatch(
        browserAgentActivityApplied({ acted, closed, open, at_ms: atMs }),
      );
  };

  const dropClosedTab = (tabId: string) => {
    misses.delete(tabId);
    const owners = selectAllBrowserViewOwners(getState());
    if (isValidBrowserTabId(tabId) && owners[tabId])
      dispatch(
        pruneBrowserTabSurfaces({
          liveTabIds: Object.keys(owners).filter((id) => id !== tabId),
        }),
      );
  };

  const pruneStale = (
    status: ProjectBrowserStatus,
    lastLive: ProjectBrowserStatus | null,
  ) => {
    if (!status.running || !status.connected || status.busy) return;
    const live = new Set(status.tabs.map((tab) => tab.tab_id));
    const state = getState();
    const owners = selectAllBrowserViewOwners(state);
    const showing = new Set(state.browserViews.showingChats);
    const keep: string[] = [];
    let stale = false;
    for (const [tabId, owner] of Object.entries(owners)) {
      if (live.has(tabId)) {
        misses.delete(tabId);
        keep.push(tabId);
        continue;
      }
      if (showing.has(owner) || selectBrowserTabAwaitingStatus(state, tabId)) {
        keep.push(tabId);
        continue;
      }
      const count = (misses.get(tabId) ?? 0) + 1;
      misses.set(tabId, count);
      if (
        count >= STALE_STATUS_MISSES ||
        lastLive?.tabs.some((tab) => tab.tab_id === tabId)
      ) {
        misses.delete(tabId);
        stale = true;
      } else {
        keep.push(tabId);
      }
    }
    if (stale) dispatch(pruneBrowserTabSurfaces({ liveTabIds: keep }));
  };

  return (next) => (action) => {
    const before = getState();
    const result = next(action);
    if (
      applyShellEvents.match(action) &&
      isCurrentShellBatch(getState(), action)
    ) {
      const applied = appliedShellEvents(
        before.browserShell.position,
        getState().browserShell.position,
        action.payload.events,
      );
      recordAgentActivity(applied, action.payload.at_ms);
      for (const event of applied) {
        if (event.type === "tab_created") placeCreatedTab(event);
        else if (event.type === "tab_closed") dropClosedTab(event.tab_id);
        else if (event.type === "dialog_opened") showLeavePrompt(event);
      }
    } else if (openBrowserTabForChat.match(action)) {
      const state = getState();
      const chatId =
        action.payload.chatId ??
        selectFocusedWorkspaceChatId(state) ??
        (state.chat.open_thread_ids.includes(state.chat.current_thread_id)
          ? state.chat.current_thread_id
          : null);
      if (chatId)
        show(
          chatId,
          action.payload.tabId,
          action.payload.automatic === true,
          action.payload.awaitStatus === true,
          action.payload.leafId,
        );
      else dispatch(setInformation(BROWSER_VIEW_NO_CHAT_NOTICE));
    } else if (
      busProjectionReceived.match(action) &&
      action.payload.id === selectBrowserStatusKey(getState()) &&
      action.payload.projection.frame?.type === "snapshot" &&
      action.payload.projection.frame !==
        selectBrowserStatusProjection(before)?.frame
    ) {
      const status = selectStatusData(getState());
      if (status) {
        dispatch(
          projectBrowserStatusObserved({ key: action.payload.id, status }),
        );
        pruneStale(status, selectStableBrowserStatus(before));
      }
    } else if (browserShowFinished.match(action)) {
      for (const [tabId, owner] of Object.entries(
        selectAllBrowserViewOwners(getState()),
      ))
        if (owner === action.payload) misses.delete(tabId);
    }
    for (const [key, intent] of pending) {
      const state = getState();
      if (
        intent.workspaceId !== selectActiveWorkspaceId(state) ||
        !state.chat.open_thread_ids.includes(intent.chatId)
      ) {
        pending.delete(key);
      } else if (state.chat.threads[intent.chatId]?.snapshot_received) {
        pending.delete(key);
        show(
          intent.chatId,
          intent.tabId,
          intent.automatic,
          intent.awaitStatus,
          intent.leafId,
        );
      }
    }
    const state = getState();
    const owners = selectAllBrowserViewOwners(state);
    for (const [tabId, timer] of waits) {
      if (
        selectBrowserTabAwaitingStatus(state, tabId) &&
        (owners[tabId] || !selectAllBrowserViewOwners(before)[tabId])
      )
        continue;
      window.clearTimeout(timer);
      waits.delete(tabId);
      if (selectBrowserTabAwaitingStatus(state, tabId))
        dispatch(awaitingTabFinished(tabId));
    }
    for (const tabId of misses.keys()) {
      if (!owners[tabId]) misses.delete(tabId);
    }
    return result;
  };
};
