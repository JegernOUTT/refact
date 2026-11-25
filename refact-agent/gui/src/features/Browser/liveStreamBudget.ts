import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useState,
  useSyncExternalStore,
} from "react";
import { useStore } from "react-redux";
import type { AppStore, RootState } from "../../app/store";
import { useAppSelector } from "../../hooks";
import { selectBrowserWindows } from "../Workspace/workspaceSlice";
import type { ShellCommandBus } from "./shell/shellCommands";

/** Live frame streams one GUI keeps open at once (S8, D11). */
export const LIVE_STREAM_LIMIT = 2;

export type LiveStreamState = "live" | "paused" | "out";

export type LiveStreamBudget = {
  /** A visible pane of window `key` wants a live stream; returns the release. */
  join: (key: string) => () => void;
  /** The user wants this window live: it takes the least recently used live slot. */
  resume: (key: string) => void;
  /** The user interacted with this window. */
  touch: (key: string) => void;
  state: (key: string) => LiveStreamState;
  subscribe: (listener: () => void) => () => void;
};

type Pane = { live: boolean; used: number; holders: number };

/**
 * Slots belong to windows, not to the surfaces showing them: a window keeps
 * its slot while one surface replaces another in the same commit (a tab
 * switch), because a release only takes effect after the commit's joins.
 */
export function createLiveStreamBudget(
  limit = LIVE_STREAM_LIMIT,
): LiveStreamBudget {
  const panes = new Map<string, Pane>();
  const listeners = new Set<() => void>();
  let clock = 0;
  const notify = () => {
    for (const listener of [...listeners]) listener();
  };
  const all = () => [...panes.values()];
  const liveCount = () => all().filter((pane) => pane.live).length;
  const fillFreeSlots = () => {
    const paused = all()
      .filter((pane) => !pane.live)
      .sort((a, b) => b.used - a.used);
    for (const pane of paused.slice(0, Math.max(0, limit - liveCount())))
      pane.live = true;
  };
  return {
    join: (key) => {
      let pane = panes.get(key);
      if (pane) {
        pane.holders += 1;
        pane.used = ++clock;
      } else {
        pane = { live: liveCount() < limit, used: ++clock, holders: 1 };
        panes.set(key, pane);
      }
      notify();
      const held = pane;
      let released = false;
      return () => {
        if (released) return;
        released = true;
        held.holders -= 1;
        if (held.holders > 0) return;
        queueMicrotask(() => {
          if (held.holders > 0 || panes.get(key) !== held) return;
          panes.delete(key);
          if (held.live) fillFreeSlots();
          notify();
        });
      };
    },
    resume: (key) => {
      const pane = panes.get(key);
      if (!pane) return;
      pane.used = ++clock;
      if (pane.live) return;
      if (liveCount() >= limit) {
        const [leastRecent] = all()
          .filter((other) => other.live)
          .sort((a, b) => a.used - b.used);
        leastRecent.live = false;
      }
      pane.live = true;
      notify();
    },
    touch: (key) => {
      const pane = panes.get(key);
      if (pane) pane.used = ++clock;
    },
    state: (key) => {
      const pane = panes.get(key);
      return pane ? (pane.live ? "live" : "paused") : "out";
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

const budgets = new WeakMap<AppStore, LiveStreamBudget>();

export function liveStreamBudgetFor(store: AppStore): LiveStreamBudget {
  let budget = budgets.get(store);
  if (!budget) {
    budget = createLiveStreamBudget();
    budgets.set(store, budget);
  }
  return budget;
}

/** The budget key of the browser window (leaf) that shows `tabId`. */
export const selectLiveStreamWindowKey = (
  state: RootState,
  tabId: string,
): string | undefined => {
  const browserWindow = selectBrowserWindows(state).find((candidate) =>
    candidate.tabIds.includes(tabId),
  );
  return browserWindow
    ? `${browserWindow.groupKey}\n${browserWindow.leafId}`
    : undefined;
};

const useAppStore = useStore.withTypes<AppStore>();

let surfaces = 0;

export type LiveStreamSlot = {
  live: boolean;
  paused: boolean;
  resume: () => void;
};

/**
 * Holds one of the GUI's live frame-stream slots for the window showing
 * `tabId` while `wanted` (a visible pane). A paused window keeps its last
 * frame; user activity on its shell resumes it, activity on a live window
 * marks it as recently used. Without a window the surface is its own key.
 */
export function useLiveStreamSlot(
  wanted: boolean,
  commands?: ShellCommandBus,
  tabId?: string,
): LiveStreamSlot {
  const budget = liveStreamBudgetFor(useAppStore());
  const [surface] = useState(() => `surface:${++surfaces}`);
  const windowKey = useAppSelector((state) =>
    tabId ? selectLiveStreamWindowKey(state, tabId) : undefined,
  );
  const key = windowKey ?? surface;
  useLayoutEffect(
    () => (wanted ? budget.join(key) : undefined),
    [budget, key, wanted],
  );
  useEffect(
    () =>
      commands?.onSignal("userActivity", () => {
        if (budget.state(key) === "paused") budget.resume(key);
        else budget.touch(key);
      }),
    [budget, commands, key],
  );
  const state = useSyncExternalStore(budget.subscribe, () => budget.state(key));
  const resume = useCallback(() => budget.resume(key), [budget, key]);
  return { live: state === "live", paused: state === "paused", resume };
}
