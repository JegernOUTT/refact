import { useEffect, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { useConfig } from "../../../hooks/useConfig";
import { hasUsableEngineEndpoint } from "../../../services/refact/apiUrl";
import { subscribeBrowserShellEvents } from "../../../services/refact/browserShellEvents";
import {
  applyShellEvents,
  selectShellGeneration,
  selectShellHealth,
  selectShellHealthSince,
  selectShellResume,
  selectShellResyncRequested,
  shellChannelClosed,
  shellChannelConnecting,
  shellChannelOpened,
  shellChannelStopped,
} from "./browserShellSlice";

export const BROWSER_SHELL_HEALTHY_AFTER_MS = 1000;
const useAppStore = useStore.withTypes<AppStore>();

function startShellEvents(
  store: AppStore,
  generation: number,
  onRefused: () => void,
): () => void {
  const { config } = store.getState();
  const current = () => selectShellGeneration(store.getState()) === generation;
  const stop = subscribeBrowserShellEvents(config, config.apiKey, {
    resume: () => (current() ? selectShellResume(store.getState()) : undefined),
    needsResync: () =>
      current() && selectShellResyncRequested(store.getState()),
    onConnecting: () => store.dispatch(shellChannelConnecting(generation)),
    onOpen: ({ snapshotRequired }) =>
      store.dispatch(shellChannelOpened({ snapshotRequired, generation })),
    onEvents: (events) => {
      if (!current()) return;
      store.dispatch(applyShellEvents(events, generation));
    },
    onClosed: (detail) => {
      store.dispatch(shellChannelClosed({ ...detail, generation }));
      if (detail.permanent) onRefused();
    },
  });
  return () => {
    stop();
    store.dispatch(shellChannelStopped(generation));
  };
}

type Retained = { holders: number; generation: number; stop: () => void };
const retained = new WeakMap<AppStore, Retained>();
const refused = new WeakMap<AppStore, number>();

export function retainBrowserShellEvents(
  store: AppStore,
  generation: number,
): () => void {
  let entry = retained.get(store);
  if (entry?.generation !== generation) {
    entry?.stop();
    entry = {
      holders: 0,
      generation,
      stop:
        refused.get(store) === generation
          ? () => undefined
          : startShellEvents(store, generation, () =>
              refused.set(store, generation),
            ),
    };
    retained.set(store, entry);
  }
  const held = entry;
  held.holders += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    held.holders -= 1;
    if (held.holders > 0 || retained.get(store) !== held) return;
    retained.delete(store);
    held.stop();
  };
}

/** Keeps the app-wide shell event subscription open while the caller is mounted. */
export function useBrowserShellEvents(): void {
  const store = useAppStore();
  const usable = hasUsableEngineEndpoint(useConfig());
  const generation = useAppSelector(selectShellGeneration);
  useEffect(
    () => (usable ? retainBrowserShellEvents(store, generation) : undefined),
    [store, usable, generation],
  );
}

export function useBrowserShellHealthy(): boolean {
  const health = useAppSelector(selectShellHealth);
  const since = useAppSelector(selectShellHealthSince);
  const [now, setNow] = useState(Date.now);
  const healthy =
    health === "live" && now - since >= BROWSER_SHELL_HEALTHY_AFTER_MS;
  useEffect(() => {
    if (health !== "live" || healthy) return;
    const timer = setTimeout(
      () => setNow(Date.now()),
      Math.max(0, since + BROWSER_SHELL_HEALTHY_AFTER_MS - Date.now()),
    );
    return () => clearTimeout(timer);
  }, [health, healthy, since, now]);
  return healthy;
}
