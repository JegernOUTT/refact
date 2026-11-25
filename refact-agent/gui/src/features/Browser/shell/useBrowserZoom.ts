import { useCallback, useEffect, useSyncExternalStore } from "react";
import { useAppSelector } from "../../../hooks";
import { selectProjectBrowserStatus } from "../browserViews";
import { selectShellTab } from "./browserShellSlice";
import { useShellCommand } from "./shellCommands";
import {
  BROWSER_ZOOM_STEPS,
  DEFAULT_BROWSER_ZOOM,
  stepBrowserZoom,
  type BrowserZoomAction,
} from "./zoomMath";

const STORAGE_KEY = "refact.project-browser.zoom.v1";
const MAX_PREFERENCES = 128;
const MAX_KEY_LENGTH = 8192;
const listeners = new Set<() => void>();
const transient = new Map<string, number>();
let fallback: string | null = null;
let raw: string | null | undefined;
let remembered = new Map<string, number>();

function preferences() {
  let current = fallback;
  try {
    if (fallback === null) current = window.localStorage.getItem(STORAGE_KEY);
  } catch {
    // Unavailable storage must not prevent zoom in this session.
  }
  if (current === raw) return remembered;
  raw = current;
  remembered = new Map();
  if (current === null) return remembered;
  try {
    const entries: unknown = JSON.parse(current);
    if (!Array.isArray(entries)) return remembered;
    for (const entry of entries.slice(-MAX_PREFERENCES) as unknown[]) {
      if (!Array.isArray(entry)) continue;
      const [key, zoom] = entry as unknown[];
      if (typeof key !== "string" || key.length > MAX_KEY_LENGTH) continue;
      const step = BROWSER_ZOOM_STEPS.find((value) => zoom === value);
      if (step !== undefined && step !== DEFAULT_BROWSER_ZOOM)
        remembered.set(key, step);
    }
  } catch {
    // An invalid preference file starts with no remembered zooms.
  }
  return remembered;
}

function putZoom(map: Map<string, number>, key: string, zoom: number) {
  map.delete(key);
  if (zoom !== DEFAULT_BROWSER_ZOOM) map.set(key, zoom);
  if (map.size > MAX_PREFERENCES) {
    const oldest = map.keys().next().value;
    if (oldest !== undefined) map.delete(oldest);
  }
}

function persist(map: Map<string, number>) {
  raw = JSON.stringify([...map]);
  try {
    window.localStorage.setItem(STORAGE_KEY, raw);
    fallback = null;
  } catch {
    fallback = raw;
  }
}

function subscribe(notify: () => void) {
  listeners.add(notify);
  const onStorage = (event: StorageEvent) => {
    if (event.key === STORAGE_KEY || event.key === null) notify();
  };
  window.addEventListener("storage", onStorage);
  return () => {
    listeners.delete(notify);
    window.removeEventListener("storage", onStorage);
  };
}

function originZoomKey(projectId: string | null | undefined, url: string) {
  if (!projectId) return undefined;
  try {
    const { origin, protocol } = new URL(url);
    if (protocol !== "http:" && protocol !== "https:") return undefined;
    const key = JSON.stringify([projectId, origin]);
    return key.length <= MAX_KEY_LENGTH ? key : undefined;
  } catch {
    return undefined;
  }
}

export function useBrowserZoomTarget(
  runtimeId: string | null | undefined,
  tabId: string,
) {
  const shellTab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  const status = useAppSelector(selectProjectBrowserStatus);
  const current =
    runtimeId && status?.runtime_id === runtimeId ? status : undefined;
  const statusTab = current?.tabs.find((tab) => tab.tab_id === tabId);
  return {
    projectId: current?.project_id,
    url: shellTab?.url ?? statusTab?.url ?? "",
    scope: runtimeId
      ? JSON.stringify([current?.project_id, runtimeId, tabId])
      : undefined,
    reportedZoom: shellTab?.zoom ?? statusTab?.zoom,
    statusOverride: statusTab?.tool_viewport_override === true,
  };
}

function useZoomSnapshot(
  projectId: string | null | undefined,
  url: string,
  scope?: string,
) {
  const key = originZoomKey(projectId, url);
  const getSnapshot = useCallback(
    () =>
      (key
        ? preferences().get(key)
        : scope
          ? transient.get(scope)
          : undefined) ?? DEFAULT_BROWSER_ZOOM,
    [key, scope],
  );
  const zoom = useSyncExternalStore(
    subscribe,
    getSnapshot,
    () => DEFAULT_BROWSER_ZOOM,
  );
  return { key, zoom, getSnapshot };
}

export function useViewportZoom(
  runtimeId: string | null | undefined,
  tabId: string,
) {
  const { projectId, url, scope } = useBrowserZoomTarget(runtimeId, tabId);
  return useZoomSnapshot(projectId, url, scope).zoom;
}

export function useBrowserZoomPreference(
  projectId: string | null | undefined,
  url: string,
  disabled: boolean,
  scope?: string,
) {
  const { key, zoom, getSnapshot } = useZoomSnapshot(projectId, url, scope);
  const enabled = (key ?? scope) !== undefined && !disabled;
  useEffect(() => {
    if (!key) return;
    const map = preferences();
    const value = map.get(key);
    if (value !== undefined) {
      putZoom(map, key, value);
      persist(map);
    }
  }, [key]);
  const change = (action: BrowserZoomAction) => {
    if (!enabled) return false;
    const before = getSnapshot();
    const next = stepBrowserZoom(before, action);
    if (next === before) return true;
    if (key) {
      const map = preferences();
      putZoom(map, key, next);
      persist(map);
    } else if (scope) {
      putZoom(transient, scope, next);
    }
    for (const notify of listeners) notify();
    return true;
  };
  useShellCommand("zoomIn", () => change("in"), enabled);
  useShellCommand("zoomOut", () => change("out"), enabled);
  useShellCommand("zoomReset", () => change("reset"), enabled);
  return zoom;
}
