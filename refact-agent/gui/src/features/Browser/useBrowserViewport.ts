import { useCallback, useLayoutEffect, useRef, useState } from "react";
import {
  browserApi,
  isProjectBrowserConflict,
  isProjectBrowserTabBusy,
  isProjectBrowserTabGone,
  projectBrowserErrorMessage,
  type ProjectBrowserStatus,
  type ProjectBrowserViewport,
} from "../../services/refact/browser";
import { clampPaneSize } from "./browserPane";
import type { PaneOwnership } from "./paneOwnership";
import { useViewportZoom } from "./shell/useBrowserZoom";
import {
  clampPaneZoom,
  DEFAULT_BROWSER_ZOOM,
  paneDeviceMetrics,
} from "./shell/zoomMath";

export type PaneSize = ProjectBrowserViewport & { device_scale_factor: number };
export type AppliedPane = PaneSize & {
  runtimeId: string;
  tabId: string;
  toolOverride?: boolean;
  zoom: number;
  rasterSide: number;
};
type ToolViewportResult =
  | { kind: "ack"; overridden: boolean }
  | { kind: "failed"; detail: string };
export type ReconcileToolViewport = (
  isCurrent: () => boolean,
  onResult: (result: ToolViewportResult) => void,
) => boolean;
export type PaneResize = {
  kind: "resize" | "reassert" | "claim";
  blocked?: "tab_busy" | "busy";
};

export const samePaneSize = (a: PaneSize, b: PaneSize) =>
  a.width === b.width &&
  a.height === b.height &&
  Math.fround(a.device_scale_factor) === Math.fround(b.device_scale_factor);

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

type ViewportControls = {
  reassert: () => boolean;
  claim: () => void;
  retry: () => void;
  refresh: (isCurrent: () => boolean) => void;
  reconcile: ReconcileToolViewport;
  acceptViewport: (viewport: PaneSize) => boolean;
  matchesDesired: (viewport: PaneSize) => boolean;
};

export function useBrowserViewport({
  enabled,
  runtimeId,
  tabId,
  viewerId,
  ownership,
  onGone,
  onInvalidate,
  status,
}: {
  enabled: boolean;
  runtimeId: string | null | undefined;
  tabId: string;
  viewerId: string;
  ownership: PaneOwnership;
  onGone: () => void;
  onInvalidate: () => void;
  status: ProjectBrowserStatus | undefined;
}) {
  const zoom = useViewportZoom(runtimeId, tabId);
  const slot = useRef<HTMLDivElement>(null);
  const measureZoom = useRef<(zoom: number) => void>();
  const zoomIntent = useRef(zoom);
  zoomIntent.current = zoom;
  const [resize] = browserApi.useProjectBrowserResizeMutation();
  const [error, setError] = useState<string>();
  const [pane, setPane] = useState<AppliedPane>();
  const [pending, setPending] = useState<PaneResize>();
  const [sized, setSized] = useState<boolean>();
  const controls = useRef<ViewportControls>();
  useLayoutEffect(() => {
    const element = slot.current;
    setError(undefined);
    setPane(undefined);
    setPending(undefined);
    setSized(undefined);
    if (!element || !enabled || !runtimeId) return;
    const lifetime = new AbortController();
    const key = JSON.stringify([runtimeId, tabId]);
    const stopped = () => lifetime.signal.aborted;
    let timer: number | undefined;
    let desired: { pane: PaneSize; zoom: number } | undefined;
    let appliedZoom: number | undefined;
    let requestedZoom = zoomIntent.current;
    let measuredSize: { width: number; height: number } | undefined;
    let applied: PaneSize | undefined;
    let previous: PaneSize | undefined;
    let reasserted: typeof desired;
    let claiming: number | undefined;
    let queued = false;
    let retryMs = 500;
    let failed = false;
    let appliedFor: typeof desired;
    let refreshing = false;
    let lastRefreshAt = -Infinity;
    const flush = () => {
      if (queued || stopped()) return;
      queued = true;
      serializeResize(key, async () => {
        queued = false;
        const size = desired;
        if (!size || stopped()) return;
        const claim = claiming;
        const request = ownership.resizeSent();
        failed = false;
        try {
          const ack = await resize({
            ...size.pane,
            ...(size.zoom !== DEFAULT_BROWSER_ZOOM ? { zoom: size.zoom } : {}),
            tab_id: tabId,
            runtime_id: runtimeId,
            viewer_id: viewerId,
            ...(claim !== undefined ? { claim: true } : {}),
          }).unwrap();
          if (stopped()) return;
          if (ack.paneOwnedElsewhere) {
            if (claim === undefined)
              ownership.resizeAnswered(true, request, ack.ownerEpoch);
            else {
              claiming = undefined;
              ownership.claimAnswered(claim, true, ack.ownerEpoch);
            }
          } else if (claim === undefined)
            ownership.resizeAnswered(false, request, ack.ownerEpoch);
          if (desired !== size) return;
          if (!ack.applied && !ack.toolOverride && !ack.paneOwnedElsewhere)
            throw new Error("The browser could not apply the pane size");
          if (claim !== undefined) claiming = undefined;
          const nextZoom = ack.zoom ?? DEFAULT_BROWSER_ZOOM;
          const metrics = paneDeviceMetrics(size.pane, nextZoom);
          const rasterSide =
            Math.max(size.pane.width, size.pane.height) *
            size.pane.device_scale_factor;
          if (ack.paneOwnedElsewhere) {
            applied = undefined;
            appliedFor = undefined;
            previous = undefined;
            appliedZoom = undefined;
          } else {
            if (applied && !samePaneSize(applied, metrics)) previous = applied;
            applied = metrics;
            appliedFor = size;
            appliedZoom = ack.toolOverride ? undefined : nextZoom;
          }
          retryMs = 500;
          setPane((current) =>
            current?.runtimeId === runtimeId &&
            current.tabId === tabId &&
            (ack.paneOwnedElsewhere ||
              ownership.role() !== "owner" ||
              (current.toolOverride === ack.toolOverride &&
                current.zoom === nextZoom &&
                current.rasterSide === rasterSide &&
                samePaneSize(current, metrics)))
              ? current
              : {
                  ...metrics,
                  zoom: nextZoom,
                  rasterSide,
                  runtimeId,
                  tabId,
                  toolOverride: ack.toolOverride,
                },
          );
          setPending(undefined);
          setError(undefined);
          if (claim !== undefined && !ack.paneOwnedElsewhere)
            ownership.claimAnswered(claim, false, ack.ownerEpoch);
        } catch (cause) {
          if (stopped()) return;
          if (isProjectBrowserTabGone(cause)) {
            onGone();
            return;
          }
          if (desired !== size) return;
          if (isProjectBrowserConflict(cause)) {
            setPending((current) => ({
              kind: current?.kind ?? (claim !== undefined ? "claim" : "resize"),
              blocked: isProjectBrowserTabBusy(cause) ? "tab_busy" : "busy",
            }));
            timer = window.setTimeout(flush, retryMs);
            retryMs = Math.min(8000, retryMs * 2);
          } else {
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
    const resend = (size: NonNullable<typeof desired>) =>
      resize({
        ...size.pane,
        ...(size.zoom !== DEFAULT_BROWSER_ZOOM ? { zoom: size.zoom } : {}),
        tab_id: tabId,
        runtime_id: runtimeId,
        viewer_id: viewerId,
      }).unwrap();
    const retry = () => {
      if (failed) flush();
    };
    const reconcile: ReconcileToolViewport = (isCurrent, onResult) => {
      const size = appliedFor;
      if (!size || desired !== size || stopped()) return false;
      const stillApplies = () => !stopped() && desired === size && isCurrent();
      serializeResize(key, async () => {
        try {
          if (!stillApplies()) return;
          const request = ownership.resizeSent();
          const ack = await resend(size);
          ownership.resizeAnswered(
            ack.paneOwnedElsewhere,
            request,
            ack.ownerEpoch,
          );
          if (stillApplies())
            onResult(
              !ack.paneOwnedElsewhere && (ack.applied || ack.toolOverride)
                ? { kind: "ack", overridden: ack.toolOverride === true }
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
    const refresh = (isCurrent: () => boolean) => {
      const size = appliedFor;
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
          const request = ownership.resizeSent();
          const ack = await resend(size);
          ownership.resizeAnswered(
            ack.paneOwnedElsewhere,
            request,
            ack.ownerEpoch,
          );
        } catch (cause) {
          if (stillApplies() && isProjectBrowserTabGone(cause)) onGone();
        } finally {
          refreshing = false;
        }
      });
    };
    const measure = (w: number, h: number) => {
      measuredSize = { width: w, height: h };
      const paneSize =
        w > 0 && h > 0
          ? {
              ...clampPaneSize(w, h, {
                width: window.innerWidth,
                height: window.innerHeight,
              }),
              device_scale_factor: Math.min(
                2,
                Math.max(1, window.devicePixelRatio || 1),
              ),
            }
          : undefined;
      setSized(paneSize !== undefined);
      const nextZoom = paneSize
        ? clampPaneZoom(paneSize, requestedZoom)
        : DEFAULT_BROWSER_ZOOM;
      if (
        paneSize &&
        desired?.zoom === nextZoom &&
        samePaneSize(paneSize, desired.pane)
      )
        return;
      if (!paneSize && !desired) return;
      desired = paneSize ? { pane: paneSize, zoom: nextZoom } : undefined;
      appliedZoom = undefined;
      window.clearTimeout(timer);
      onInvalidate();
      if (!desired) {
        applied = undefined;
        appliedFor = undefined;
        previous = undefined;
        claiming = undefined;
        ownership.abandonClaim();
        setPane(undefined);
        setPending(undefined);
        return;
      }
      setPending((current) => ({
        kind: claiming !== undefined ? "claim" : "resize",
        blocked: current?.blocked,
      }));
      flush();
    };
    const remeasure = () => measure(element.clientWidth, element.clientHeight);
    const matchesDesired = (viewport: PaneSize) =>
      desired !== undefined &&
      samePaneSize(
        paneDeviceMetrics(desired.pane, appliedZoom ?? desired.zoom),
        viewport,
      );
    measureZoom.current = (nextZoom) => {
      requestedZoom = nextZoom;
      if (measuredSize) measure(measuredSize.width, measuredSize.height);
      else remeasure();
    };
    controls.current = {
      retry,
      refresh,
      reconcile,
      reassert: () => {
        if (!desired || reasserted === desired || stopped()) return false;
        reasserted = desired;
        window.clearTimeout(timer);
        setPending((current) => ({
          kind: current?.kind ?? "reassert",
          blocked: current?.blocked,
        }));
        flush();
        return true;
      },
      claim: () => {
        if (!desired || stopped()) return;
        const id = ownership.startClaim();
        if (id === undefined) return;
        applied = undefined;
        appliedFor = undefined;
        previous = undefined;
        reasserted = undefined;
        appliedZoom = undefined;
        claiming = id;
        window.clearTimeout(timer);
        flush();
      },
      acceptViewport: (viewport) => {
        if (applied && samePaneSize(applied, viewport)) {
          previous = undefined;
          return true;
        }
        return (
          matchesDesired(viewport) ||
          (previous !== undefined && samePaneSize(previous, viewport))
        );
      },
      matchesDesired,
    };
    let density: MediaQueryList | undefined;
    const densityChanged = () => {
      watchDensity();
      remeasure();
    };
    const watchDensity = () => {
      density?.removeEventListener("change", densityChanged);
      density = window.matchMedia(
        `(resolution: ${window.devicePixelRatio}dppx)`,
      );
      density.addEventListener("change", densityChanged);
    };
    watchDensity();
    remeasure();
    const observer = new ResizeObserver((entries) => {
      for (const { contentRect } of entries)
        measure(contentRect.width, contentRect.height);
    });
    observer.observe(element);
    window.addEventListener("resize", remeasure);
    const owned = controls.current;
    return () => {
      lifetime.abort();
      if (controls.current === owned) {
        controls.current = undefined;
        measureZoom.current = undefined;
      }
      ownership.abandonClaim();
      onInvalidate();
      observer.disconnect();
      window.removeEventListener("resize", remeasure);
      density?.removeEventListener("change", densityChanged);
      window.clearTimeout(timer);
    };
  }, [
    enabled,
    runtimeId,
    resize,
    tabId,
    viewerId,
    ownership,
    onGone,
    onInvalidate,
  ]);
  useLayoutEffect(() => {
    measureZoom.current?.(zoom);
  }, [zoom]);
  useLayoutEffect(() => {
    if (status?.connected && !status.busy) controls.current?.retry();
  }, [status]);
  const refreshSpatialMapping = useCallback(
    (isCurrent: () => boolean) => controls.current?.refresh(isCurrent),
    [],
  );
  const reconcileToolViewport = useCallback<ReconcileToolViewport>(
    (isCurrent, onResult) =>
      controls.current?.reconcile(isCurrent, onResult) ?? false,
    [],
  );
  const reassert = useCallback(() => controls.current?.reassert() ?? false, []);
  const claim = useCallback(() => controls.current?.claim(), []);
  const acceptViewport = useCallback(
    (viewport: PaneSize) => controls.current?.acceptViewport(viewport) ?? false,
    [],
  );
  const matchesDesired = useCallback(
    (viewport: PaneSize) => controls.current?.matchesDesired(viewport) ?? false,
    [],
  );
  const current =
    pane?.runtimeId === runtimeId && pane?.tabId === tabId ? pane : undefined;
  return {
    slot,
    error,
    pane: current,
    pending: enabled ? pending : undefined,
    sized: enabled ? sized : undefined,
    reassert,
    claim,
    acceptViewport,
    matchesDesired,
    refreshSpatialMapping,
    reconcileToolViewport,
  };
}
