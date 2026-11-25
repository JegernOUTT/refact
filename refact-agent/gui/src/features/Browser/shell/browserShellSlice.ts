import {
  createSelector,
  createSlice,
  isAnyOf,
  type PayloadAction,
} from "@reduxjs/toolkit";
import type {
  BrowserShellResume,
  ShellAgentPhase,
  ShellAgentStep,
  ShellAuthChallenge,
  ShellChannelClosed,
  ShellChooser,
  ShellDialog,
  ShellDownload,
  ShellEnvelope,
  ShellTabState,
} from "../../../services/refact/browserShellEvents";

export type ShellHealth = "connecting" | "live" | "resyncing" | "down";

export type ShellChannel = "stopped" | "connecting" | "open" | "failed";

export type ShellAgentActivity = {
  chat_id: string;
  root_chat_id: string | null;
  batch_id: string;
  phase: ShellAgentPhase;
  step: ShellAgentStep | null;
  ok: boolean | null;
  seq: number;
};

export type ShellFindState = {
  find_seq: number;
  matches: number;
  active: number;
  capped: boolean;
};

export type ShellPending = {
  dialog: ShellDialog | null;
  chooser: ShellChooser | null;
  auth: ShellAuthChallenge | null;
};

export type ShellRuntimeState = {
  runtime_id: string;
  tabs: Partial<Record<string, ShellTabState>>;
  tab_ids: string[];
  downloads: Partial<Record<string, ShellDownload>>;
  activity: Partial<Record<string, ShellAgentActivity>>;
  find: Partial<Record<string, ShellFindState>>;
};

export type ShellPosition = {
  runtime_id: string | null;
  epoch: number;
  seq: number;
};

export type FollowAgentState = {
  enabled: boolean;
  paused_until_ms: number | null;
};

export type BrowserShellState = {
  generation: number;
  runtimes: Partial<Record<string, ShellRuntimeState>>;
  position: ShellPosition | null;
  resync: boolean;
  awaiting_snapshot: boolean;
  channel: ShellChannel;
  health: ShellHealth;
  health_since_ms: number;
  error: string | null;
  followByLeaf: Partial<Record<string, FollowAgentState>>;
};

export type ShellFindResult = ShellFindState & {
  runtime_id: string;
  tab_id: string;
};

const initialState: BrowserShellState = {
  generation: 1,
  runtimes: {},
  position: null,
  resync: false,
  awaiting_snapshot: false,
  channel: "stopped",
  health: "down",
  health_since_ms: 0,
  error: null,
  followByLeaf: {},
};

const EMPTY_TABS: ShellTabState[] = [];
const EMPTY_DOWNLOADS: ShellDownload[] = [];
const NO_PENDING: ShellPending = { dialog: null, chooser: null, auth: null };

const stamped = <T>(payload: T) => ({
  payload: { ...payload, at_ms: Date.now() },
});

type Stamped = { generation?: number };

const stamp = (generation: number | undefined): Stamped =>
  generation === undefined ? {} : { generation };

const isStale = (state: BrowserShellState, { generation }: Stamped) =>
  generation !== undefined && generation !== state.generation;

function refreshHealth(state: BrowserShellState, atMs: number) {
  const health: ShellHealth =
    state.channel === "stopped" || state.channel === "failed"
      ? "down"
      : state.resync
        ? "resyncing"
        : state.channel === "open" && state.position && !state.awaiting_snapshot
          ? "live"
          : "connecting";
  if (health === state.health) return;
  state.health = health;
  state.health_since_ms = atMs;
}

function activityFromTab(tab: ShellTabState, seq: number) {
  if (!tab.agent) return undefined;
  const { chat_id, root_chat_id, batch_id, step } = tab.agent;
  return {
    chat_id,
    root_chat_id,
    batch_id,
    phase: step ? "step" : "start",
    step,
    ok: null,
    seq,
  } satisfies ShellAgentActivity;
}

function applySnapshot(
  state: BrowserShellState,
  event: Extract<ShellEnvelope, { type: "snapshot" }>,
) {
  const previous =
    event.runtime_id === null ? undefined : state.runtimes[event.runtime_id];
  const sameHistory =
    state.position?.runtime_id === event.runtime_id &&
    state.position.epoch === event.epoch;
  state.position = {
    runtime_id: event.runtime_id,
    epoch: event.epoch,
    seq: event.seq,
  };
  state.resync = false;
  state.awaiting_snapshot = false;
  if (event.runtime_id === null) {
    state.runtimes = {};
    return;
  }
  const tabs: Partial<Record<string, ShellTabState>> = {};
  const activity: Partial<Record<string, ShellAgentActivity>> = {};
  for (const tab of event.tabs) {
    tabs[tab.tab_id] = tab;
    const current = activityFromTab(tab, event.seq);
    if (current) activity[tab.tab_id] = current;
  }
  const kept = (previous?.tab_ids ?? []).filter((tabId) => tabId in tabs);
  const added = event.tabs
    .map((tab) => tab.tab_id)
    .filter((tabId, index, ids) => ids.indexOf(tabId) === index)
    .filter((tabId) => !kept.includes(tabId));
  state.runtimes = {
    [event.runtime_id]: {
      runtime_id: event.runtime_id,
      tabs,
      tab_ids: [...kept, ...added],
      downloads: Object.fromEntries(
        event.downloads.map((download) => [download.download_id, download]),
      ),
      activity,
      find:
        sameHistory && previous
          ? Object.fromEntries(
              Object.entries(previous.find).filter(([tabId]) => tabId in tabs),
            )
          : {},
    },
  };
}

function reconcileActivity(
  runtime: ShellRuntimeState,
  tab: ShellTabState,
  seq: number,
) {
  const current = runtime.activity[tab.tab_id];
  if (!tab.agent) {
    if (current && current.phase !== "end")
      Reflect.deleteProperty(runtime.activity, tab.tab_id);
    return;
  }
  if (
    !current ||
    current.phase === "end" ||
    current.batch_id !== tab.agent.batch_id
  )
    runtime.activity[tab.tab_id] = activityFromTab(tab, seq);
}

function forgetTab(runtime: ShellRuntimeState, tabId: string) {
  Reflect.deleteProperty(runtime.tabs, tabId);
  Reflect.deleteProperty(runtime.activity, tabId);
  Reflect.deleteProperty(runtime.find, tabId);
  runtime.tab_ids = runtime.tab_ids.filter((id) => id !== tabId);
}

function mergeFind(
  runtime: ShellRuntimeState,
  tabId: string,
  next: ShellFindState,
) {
  const current = runtime.find[tabId];
  if (current && next.find_seq < current.find_seq) return;
  runtime.find[tabId] = {
    find_seq: next.find_seq,
    matches: next.matches,
    active: next.active,
    capped: next.capped,
  };
}

function applyEvent(state: BrowserShellState, event: ShellEnvelope) {
  if (event.type === "snapshot") {
    applySnapshot(state, event);
    return;
  }
  if (event.type === "runtime_changed" || event.type === "resync") {
    state.resync = true;
    return;
  }
  const position = state.position;
  if (state.resync || !position) return;
  if (
    event.runtime_id !== position.runtime_id ||
    event.epoch !== position.epoch
  ) {
    state.resync = true;
    return;
  }
  if (event.seq <= position.seq) return;
  if (event.seq !== position.seq + 1) {
    state.resync = true;
    return;
  }
  position.seq = event.seq;
  const runtime =
    event.runtime_id === null ? undefined : state.runtimes[event.runtime_id];
  if (!runtime) return;
  switch (event.type) {
    case "tab_created": {
      runtime.tabs[event.tab.tab_id] = event.tab;
      if (!runtime.tab_ids.includes(event.tab.tab_id))
        runtime.tab_ids.push(event.tab.tab_id);
      const current = activityFromTab(event.tab, event.seq);
      if (current) runtime.activity[event.tab.tab_id] = current;
      return;
    }
    case "tab_updated": {
      const tab = runtime.tabs[event.tab_id];
      if (!tab) return;
      Object.assign(tab, event.patch);
      if ("agent" in event.patch) reconcileActivity(runtime, tab, event.seq);
      return;
    }
    case "tab_closed":
      forgetTab(runtime, event.tab_id);
      return;
    case "agent_activity": {
      const holder = runtime.tabs[event.tab_id]?.agent;
      if (
        event.phase === "end" &&
        holder &&
        holder.batch_id !== event.batch_id
      ) {
        const tab = runtime.tabs[event.tab_id];
        if (tab) reconcileActivity(runtime, tab, event.seq);
        return;
      }
      runtime.activity[event.tab_id] = {
        chat_id: event.chat_id,
        root_chat_id: event.root_chat_id,
        batch_id: event.batch_id,
        phase: event.phase,
        step: event.step ?? null,
        ok: event.ok ?? null,
        seq: event.seq,
      };
      return;
    }
    case "dialog_opened": {
      const tab = runtime.tabs[event.tab_id];
      if (tab) tab.dialog = event.dialog;
      return;
    }
    case "dialog_closed": {
      const tab = runtime.tabs[event.tab_id];
      if (tab?.dialog?.dialog_id === event.dialog_id) tab.dialog = null;
      return;
    }
    case "file_chooser_opened": {
      const tab = runtime.tabs[event.tab_id];
      if (tab) tab.chooser = event.chooser;
      return;
    }
    case "file_chooser_closed": {
      const tab = runtime.tabs[event.tab_id];
      if (tab?.chooser?.chooser_id === event.chooser_id) tab.chooser = null;
      return;
    }
    case "auth_required": {
      const tab = runtime.tabs[event.tab_id];
      if (tab) tab.auth = event.auth;
      return;
    }
    case "auth_resolved": {
      const tab = runtime.tabs[event.tab_id];
      if (tab?.auth?.auth_id === event.auth_id) tab.auth = null;
      return;
    }
    case "download_updated":
      runtime.downloads[event.download.download_id] = event.download;
      return;
    case "download_removed":
      Reflect.deleteProperty(runtime.downloads, event.download_id);
      return;
    case "find_updated":
      mergeFind(runtime, event.tab_id, event);
      return;
    case "unknown":
      return;
  }
}

const runtimeFor = (
  state: BrowserShellState,
  runtimeId: string | null | undefined,
) => (runtimeId ? state.runtimes[runtimeId] : undefined);

const selectTabIn = (
  state: BrowserShellState,
  runtimeId: string | null | undefined,
  tabId: string,
) => runtimeFor(state, runtimeId)?.tabs[tabId];

export const browserShellSlice = createSlice({
  name: "browserShell",
  initialState,
  reducers: {
    applyShellEvents: {
      reducer: (
        state,
        action: PayloadAction<
          { events: ShellEnvelope[]; at_ms: number } & Stamped
        >,
      ) => {
        if (isStale(state, action.payload)) return;
        for (const event of action.payload.events) applyEvent(state, event);
        refreshHealth(state, action.payload.at_ms);
      },
      prepare: (events: ShellEnvelope[], generation?: number) =>
        stamped({ events, ...stamp(generation) }),
    },
    shellChannelConnecting: {
      reducer: (state, action: PayloadAction<{ at_ms: number } & Stamped>) => {
        if (isStale(state, action.payload)) return;
        state.channel = "connecting";
        refreshHealth(state, action.payload.at_ms);
      },
      prepare: (generation?: number) => stamped(stamp(generation)),
    },
    shellChannelOpened: {
      reducer: (
        state,
        action: PayloadAction<
          { at_ms: number; snapshot_required: boolean } & Stamped
        >,
      ) => {
        if (isStale(state, action.payload)) return;
        state.channel = "open";
        state.error = null;
        state.awaiting_snapshot = action.payload.snapshot_required;
        refreshHealth(state, action.payload.at_ms);
      },
      prepare: ({
        snapshotRequired = false,
        generation,
      }: { snapshotRequired?: boolean } & Stamped = {}) =>
        stamped({ snapshot_required: snapshotRequired, ...stamp(generation) }),
    },
    shellChannelClosed: {
      reducer: (
        state,
        action: PayloadAction<ShellChannelClosed & Stamped & { at_ms: number }>,
      ) => {
        if (isStale(state, action.payload)) return;
        const { error, resync, at_ms } = action.payload;
        state.channel = error === undefined ? "connecting" : "failed";
        state.error = error ?? null;
        if (resync) state.resync = true;
        refreshHealth(state, at_ms);
      },
      prepare: (detail: ShellChannelClosed & Stamped = {}) => stamped(detail),
    },
    shellChannelStopped: {
      reducer: (state, action: PayloadAction<{ at_ms: number } & Stamped>) => {
        if (isStale(state, action.payload)) return;
        state.channel = "stopped";
        state.error = null;
        refreshHealth(state, action.payload.at_ms);
      },
      prepare: (generation?: number) => stamped(stamp(generation)),
    },
    browserShellScopeChanged: {
      reducer: (state, action: PayloadAction<{ at_ms: number }>) => {
        state.generation += 1;
        state.runtimes = {};
        state.position = null;
        state.resync = false;
        state.awaiting_snapshot = false;
        state.channel = "stopped";
        state.error = null;
        refreshHealth(state, action.payload.at_ms);
      },
      prepare: () => stamped({}),
    },
    findResultReceived: (state, action: PayloadAction<ShellFindResult>) => {
      const runtime = state.runtimes[action.payload.runtime_id];
      if (runtime?.tabs[action.payload.tab_id])
        mergeFind(runtime, action.payload.tab_id, action.payload);
    },
    followAgentSet: (
      state,
      action: PayloadAction<{ leafId: string; enabled: boolean }>,
    ) => {
      state.followByLeaf[action.payload.leafId] = {
        enabled: action.payload.enabled,
        paused_until_ms: null,
      };
    },
    followAgentPaused: (
      state,
      action: PayloadAction<{ leafId: string; until_ms: number | null }>,
    ) => {
      const follow = state.followByLeaf[action.payload.leafId];
      if (follow) follow.paused_until_ms = action.payload.until_ms;
    },
    followAgentCleared: (state, action: PayloadAction<string>) => {
      Reflect.deleteProperty(state.followByLeaf, action.payload);
    },
  },
  selectors: {
    selectShellGeneration: (state) => state.generation,
    selectShellHealth: (state) => state.health,
    selectShellHealthSince: (state) => state.health_since_ms,
    selectShellError: (state) => state.error,
    selectShellResyncRequested: (state) => state.resync,
    selectShellRuntimeId: (state) => state.position?.runtime_id,
    selectShellResume: createSelector(
      [
        (state: BrowserShellState) => state.position,
        (state: BrowserShellState) => state.resync,
      ],
      (position, resync): BrowserShellResume | undefined =>
        position?.runtime_id && !resync
          ? {
              runtime_id: position.runtime_id,
              epoch: position.epoch,
              seq: position.seq,
            }
          : undefined,
    ),
    selectShellTab: selectTabIn,
    selectShellTabs: createSelector(
      [
        (state: BrowserShellState, runtimeId: string | null | undefined) =>
          runtimeFor(state, runtimeId)?.tabs,
        (state: BrowserShellState, runtimeId: string | null | undefined) =>
          runtimeFor(state, runtimeId)?.tab_ids,
      ],
      (tabs, tabIds) =>
        tabs && tabIds
          ? tabIds.flatMap((tabId) => {
              const tab = tabs[tabId];
              return tab ? [tab] : [];
            })
          : EMPTY_TABS,
    ),
    selectShellPending: createSelector(
      [
        (
          state: BrowserShellState,
          runtimeId: string | null | undefined,
          tabId: string,
        ) => selectTabIn(state, runtimeId, tabId)?.dialog ?? null,
        (
          state: BrowserShellState,
          runtimeId: string | null | undefined,
          tabId: string,
        ) => selectTabIn(state, runtimeId, tabId)?.chooser ?? null,
        (
          state: BrowserShellState,
          runtimeId: string | null | undefined,
          tabId: string,
        ) => selectTabIn(state, runtimeId, tabId)?.auth ?? null,
      ],
      (dialog, chooser, auth): ShellPending =>
        dialog ?? chooser ?? auth ? { dialog, chooser, auth } : NO_PENDING,
    ),
    selectAgentActivity: (
      state,
      runtimeId: string | null | undefined,
      tabId: string,
    ) => runtimeFor(state, runtimeId)?.activity[tabId],
    selectShellDownloads: createSelector(
      [
        (state: BrowserShellState, runtimeId: string | null | undefined) =>
          runtimeFor(state, runtimeId)?.downloads,
      ],
      (downloads) => {
        if (!downloads) return EMPTY_DOWNLOADS;
        const items = Object.values(downloads).flatMap((download) =>
          download ? [download] : [],
        );
        return items.sort(
          (a, b) =>
            b.started_ms - a.started_ms ||
            a.download_id.localeCompare(b.download_id),
        );
      },
    ),
    selectShellFind: (
      state,
      runtimeId: string | null | undefined,
      tabId: string,
    ) => runtimeFor(state, runtimeId)?.find[tabId],
    selectFollowAgent: (state, leafId: string) => state.followByLeaf[leafId],
  },
});

export const {
  applyShellEvents,
  shellChannelConnecting,
  shellChannelOpened,
  shellChannelClosed,
  shellChannelStopped,
  browserShellScopeChanged,
  findResultReceived,
  followAgentSet,
  followAgentPaused,
  followAgentCleared,
} = browserShellSlice.actions;

export const {
  selectShellGeneration,
  selectShellHealth,
  selectShellHealthSince,
  selectShellError,
  selectShellResyncRequested,
  selectShellRuntimeId,
  selectShellResume,
  selectShellTab,
  selectShellTabs,
  selectShellPending,
  selectAgentActivity,
  selectShellDownloads,
  selectShellFind,
  selectFollowAgent,
} = browserShellSlice.selectors;

type ShellGenerationState = { browserShell: BrowserShellState };

const isStampedShellAction = isAnyOf(
  applyShellEvents,
  shellChannelConnecting,
  shellChannelOpened,
  shellChannelClosed,
  shellChannelStopped,
);

export function isStaleShellAction(
  state: ShellGenerationState,
  action: unknown,
): boolean {
  return (
    isStampedShellAction(action) && isStale(state.browserShell, action.payload)
  );
}

export const isCurrentShellBatch = (
  state: ShellGenerationState,
  action: ReturnType<typeof applyShellEvents>,
): boolean => !isStale(state.browserShell, action.payload);
