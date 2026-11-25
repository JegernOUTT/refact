import { useCallback, useLayoutEffect, useRef, useState } from "react";
import {
  browserApi,
  isProjectBrowserConflict,
  isProjectBrowserTabGone,
  projectBrowserErrorMessage,
  type ProjectBrowserViewport,
  type ProjectBrowserStatus,
} from "../../services/refact/browser";

type PaneSize = ProjectBrowserViewport & { device_scale_factor: number };
export type AppliedPane = PaneSize & {
  runtimeId: string;
  tabId: string;
  toolOverride: boolean;
};
type ToolViewportResult =
  | { kind: "ack"; overridden: boolean }
  | { kind: "failed"; detail: string };
export type ReconcileToolViewport = (
  isCurrent: () => boolean,
  onResult: (result: ToolViewportResult) => void,
) => boolean;

// A remounted view must not race a resize already sent by its predecessor.
const resizeTails = new Map<string, Promise<void>>();
const SPATIAL_REFRESH_INTERVAL_MS = 1000;
function serializeResize(key: string, run: () => Promise<void>) {
  const tail = (resizeTails.get(key) ?? Promise.resolve()).then(run);
  resizeTails.set(key, tail);
  void tail.finally(() => {
    if (resizeTails.get(key) === tail) resizeTails.delete(key);
  });
}

export function useBrowserViewport(
  enabled: boolean,
  runtimeId: string | null | undefined,
  tabId: string,
  onGone: () => void,
  onInvalidate: () => void,
  status: ProjectBrowserStatus | undefined,
) {
  const content = useRef<HTMLDivElement>(null);
  const [resize] = browserApi.useProjectBrowserResizeMutation();
  const [error, setError] = useState<string>();
  const [pane, setPane] = useState<AppliedPane>();
  const retry = useRef<() => void>();
  const refresh = useRef<(isCurrent: () => boolean) => void>();
  const reconcile = useRef<ReconcileToolViewport>();
  const refreshSpatialMapping = useCallback((isCurrent: () => boolean) => {
    refresh.current?.(isCurrent);
  }, []);
  const reconcileToolViewport = useCallback<ReconcileToolViewport>(
    (isCurrent, onResult) => reconcile.current?.(isCurrent, onResult) ?? false,
    [],
  );
  useLayoutEffect(() => {
    const element = content.current;
    setError(undefined);
    setPane(undefined);
    if (!element || !enabled || !runtimeId) return;
    const lifetime = new AbortController();
    const key = JSON.stringify([runtimeId, tabId]);
    const stopped = () => lifetime.signal.aborted;
    let desired: PaneSize | undefined;
    let applied: PaneSize | undefined;
    let queued = false;
    let failed = false;
    let refreshing = false;
    let lastRefreshAt = -Infinity;
    const flush = () => {
      if (queued || lifetime.signal.aborted) return;
      queued = true;
      serializeResize(key, async () => {
        queued = false;
        const size = desired;
        if (!size || lifetime.signal.aborted) return;
        failed = false;
        try {
          const ack = await resize({
            ...size,
            tab_id: tabId,
            runtime_id: runtimeId,
          }).unwrap();
          if (stopped() || desired !== size) return;
          if (!ack.applied && !ack.toolOverride)
            throw new Error("The browser could not apply the pane size");
          applied = size;
          setPane({
            ...size,
            runtimeId,
            tabId,
            toolOverride: ack.toolOverride,
          });
          setError(undefined);
        } catch (cause) {
          if (stopped() || desired !== size) return;
          if (isProjectBrowserTabGone(cause)) onGone();
          else {
            if (!isProjectBrowserConflict(cause))
              setError(
                cause instanceof Error
                  ? cause.message
                  : projectBrowserErrorMessage(cause),
              );
            failed = true;
          }
        }
      });
    };
    retry.current = () => {
      if (failed) flush();
    };
    reconcile.current = (isCurrent, onResult) => {
      const size = applied;
      if (!size || desired !== size || stopped()) return false;
      const stillApplies = () => !stopped() && desired === size && isCurrent();
      serializeResize(key, async () => {
        try {
          if (!stillApplies()) return;
          const ack = await resize({
            ...size,
            tab_id: tabId,
            runtime_id: runtimeId,
          }).unwrap();
          if (stillApplies())
            onResult(
              ack.applied || ack.toolOverride
                ? { kind: "ack", overridden: ack.toolOverride }
                : { kind: "failed", detail: "The pane size was not applied." },
            );
        } catch (cause) {
          if (!stillApplies()) return;
          if (isProjectBrowserTabGone(cause)) onGone();
          else
            onResult({
              kind: "failed",
              detail: projectBrowserErrorMessage(cause),
            });
        }
      });
      return true;
    };
    refresh.current = (isCurrent) => {
      const size = applied;
      if (
        !size ||
        desired !== size ||
        refreshing ||
        performance.now() - lastRefreshAt < SPATIAL_REFRESH_INTERVAL_MS
      )
        return;
      const stillApplies = () => !stopped() && desired === size && isCurrent();
      if (!stillApplies()) return;
      refreshing = true;
      serializeResize(key, async () => {
        try {
          if (!stillApplies()) return;
          lastRefreshAt = performance.now();
          await resize({
            ...size,
            tab_id: tabId,
            runtime_id: runtimeId,
          }).unwrap();
        } catch (cause) {
          if (stillApplies() && isProjectBrowserTabGone(cause)) onGone();
        } finally {
          refreshing = false;
        }
      });
    };
    const measure = (w: number, h: number) => {
      const width = Math.min(4096, Math.max(120, Math.round(w)));
      const height = Math.min(4096, Math.max(120, Math.round(h)));
      const density = Math.min(2, Math.max(1, window.devicePixelRatio || 1));
      if (
        w > 0 &&
        h > 0 &&
        desired?.width === width &&
        desired.height === height &&
        desired.device_scale_factor === density
      )
        return;
      desired =
        w > 0 && h > 0
          ? { width, height, device_scale_factor: density }
          : undefined;
      onInvalidate();
      setPane(undefined);
      if (desired) flush();
    };
    const remeasure = () => measure(element.clientWidth, element.clientHeight);
    remeasure();
    const observer = new ResizeObserver((entries) => {
      for (const { contentRect } of entries)
        measure(contentRect.width, contentRect.height);
    });
    observer.observe(element);
    window.addEventListener("resize", remeasure);
    return () => {
      retry.current = undefined;
      refresh.current = undefined;
      reconcile.current = undefined;
      lifetime.abort();
      onInvalidate();
      observer.disconnect();
      window.removeEventListener("resize", remeasure);
    };
  }, [enabled, runtimeId, resize, tabId, onGone, onInvalidate]);
  useLayoutEffect(() => {
    if (status?.connected && !status.busy) retry.current?.();
  }, [status]);
  return {
    content,
    error,
    refreshSpatialMapping,
    reconcileToolViewport,
    pane:
      pane?.runtimeId === runtimeId && pane?.tabId === tabId ? pane : undefined,
  };
}
