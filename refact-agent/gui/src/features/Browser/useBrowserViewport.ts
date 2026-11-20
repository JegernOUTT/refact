import { useLayoutEffect, useRef, useState } from "react";
import {
  browserApi,
  isProjectBrowserConflict,
  isProjectBrowserTabGone,
  projectBrowserErrorMessage,
  type ProjectBrowserViewport,
} from "../../services/refact/browser";

type PaneSize = ProjectBrowserViewport & { device_scale_factor: number };
export type AppliedPane = PaneSize & {
  runtimeId: string;
  tabId: string;
  toolOverride: boolean;
};

// A remounted view must not race a resize already sent by its predecessor.
const resizeTails = new Map<string, Promise<void>>();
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
) {
  const content = useRef<HTMLDivElement>(null);
  const [resize] = browserApi.useProjectBrowserResizeMutation();
  const [error, setError] = useState<string>();
  const [pane, setPane] = useState<AppliedPane>();
  useLayoutEffect(() => {
    const element = content.current;
    setError(undefined);
    setPane(undefined);
    if (!element || !enabled || !runtimeId) return;
    const lifetime = new AbortController();
    const key = JSON.stringify([runtimeId, tabId]);
    const stopped = () => lifetime.signal.aborted;
    let timer: number | undefined;
    let desired: PaneSize | undefined;
    let queued = false;
    let retryMs = 500;
    const flush = () => {
      if (queued || lifetime.signal.aborted) return;
      queued = true;
      serializeResize(key, async () => {
        queued = false;
        const size = desired;
        if (!size || lifetime.signal.aborted) return;
        try {
          const ack = await resize({
            ...size,
            tab_id: tabId,
            runtime_id: runtimeId,
          }).unwrap();
          if (stopped() || desired !== size) return;
          if (!ack.applied && !ack.toolOverride)
            throw new Error("The browser could not apply the pane size");
          setPane({
            ...size,
            runtimeId,
            tabId,
            toolOverride: ack.toolOverride,
          });
          setError(undefined);
          retryMs = 500;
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
            timer = window.setTimeout(flush, retryMs);
            retryMs = Math.min(8000, retryMs * 2);
          }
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
      window.clearTimeout(timer);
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
      lifetime.abort();
      onInvalidate();
      observer.disconnect();
      window.removeEventListener("resize", remeasure);
      window.clearTimeout(timer);
    };
  }, [enabled, runtimeId, resize, tabId, onGone, onInvalidate]);
  return {
    content,
    error,
    pane:
      pane?.runtimeId === runtimeId && pane?.tabId === tabId ? pane : undefined,
  };
}
