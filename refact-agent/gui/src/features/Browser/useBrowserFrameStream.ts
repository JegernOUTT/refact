import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useAppSelector } from "../../hooks";
import { buildApiUrlFromState } from "../../services/refact/apiUrl";
import {
  BROWSER_PROJECT_FRAMES_SUBSCRIBE,
  isProjectBrowserConflict,
  isProjectBrowserTabGone,
} from "../../services/refact/browser";
import {
  subscribeProjectBrowserFrames,
  type BrowserFrameHeader,
  type ReceivedBrowserFrame,
} from "../../services/refact/projectBrowserStream";

import type { AppliedPane } from "./useBrowserViewport";

export type DisplayedBrowserFrame = BrowserFrameHeader & {
  image: HTMLImageElement;
};

function sameSpatialFence(a: BrowserFrameHeader, b: BrowserFrameHeader) {
  return (
    a.spatial_revision === b.spatial_revision &&
    (a.spatial_input !== false) === (b.spatial_input !== false) &&
    a.url === b.url &&
    a.viewport.width === b.viewport.width &&
    a.viewport.height === b.viewport.height &&
    a.viewport.device_scale_factor === b.viewport.device_scale_factor
  );
}

export function useBrowserFrameStream(
  runtimeId: string | null | undefined,
  tabId: string,
  pane: AppliedPane | undefined,
  refresh: number,
  onInvalidate: () => void,
  onGone: () => void,
) {
  const url = useAppSelector((state) =>
    buildApiUrlFromState(state, BROWSER_PROJECT_FRAMES_SUBSCRIBE),
  );
  const apiKey = useAppSelector((state) => state.config.apiKey);
  const [painted, setPainted] = useState<{
    frame: DisplayedBrowserFrame;
    epoch: number;
  }>();
  const receiptEpoch = useRef(0);
  const [spatialEpoch, setSpatialEpoch] = useState(0);
  const frame = painted?.frame;
  const paintedEpoch = painted?.epoch;
  const readSpatialEpoch = useCallback(
    () =>
      frame?.spatial_input !== false && paintedEpoch === receiptEpoch.current
        ? paintedEpoch
        : undefined,
    [frame?.spatial_input, paintedEpoch],
  );
  const [error, setError] = useState<string>();
  const published = useRef<string>();
  const [fresh, setFresh] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);

  const clear = useCallback(() => {
    if (published.current) URL.revokeObjectURL(published.current);
    published.current = undefined;
    setPainted(undefined);
  }, []);

  useLayoutEffect(() => {
    clear();
    setError(undefined);
    return () => {
      if (published.current) URL.revokeObjectURL(published.current);
      published.current = undefined;
    };
  }, [clear, url, apiKey, runtimeId, tabId]);

  useLayoutEffect(() => {
    setFresh(false);
    setReconnecting(false);
    if (!pane || !runtimeId) return;
    const lifetime = new AbortController();
    const stopped = () => lifetime.signal.aborted;
    let timer: number | undefined;
    let animation: number | undefined;
    let latest: { received: ReceivedBrowserFrame; epoch: number } | undefined;
    let decoding: string | undefined;
    let retryMs = 500;
    let connected = false;
    let attempt = 0;
    let lastHeader: BrowserFrameHeader | undefined;
    const advanceSpatialFence = () => {
      setSpatialEpoch(++receiptEpoch.current);
    };

    const scheduleDecode = () => {
      if (
        animation === undefined &&
        !decoding &&
        latest &&
        !lifetime.signal.aborted
      ) {
        animation = requestAnimationFrame(() => void decodeLatest());
      }
    };
    const decodeLatest = async () => {
      animation = undefined;
      if (!latest || lifetime.signal.aborted) return;
      const { received, epoch } = latest;
      latest = undefined;
      const { bytes, ...metadata } = received;
      const image = new Image();
      const sourceAttempt = attempt;
      try {
        decoding = URL.createObjectURL(
          new Blob([bytes], { type: metadata.mime }),
        );
        image.src = decoding;
        await image.decode();
        if (stopped() || sourceAttempt !== attempt) return;
        if (
          image.naturalWidth !== metadata.width ||
          image.naturalHeight !== metadata.height
        )
          throw new Error("Frame dimensions do not match the decoded image");
        const previous = published.current;
        published.current = decoding;
        setPainted({ frame: { ...metadata, image }, epoch });
        setFresh(connected);
        if (connected) {
          setError(undefined);
          setReconnecting(false);
        }
        decoding = undefined;
        if (previous) URL.revokeObjectURL(previous);
      } catch {
        if (!stopped() && sourceAttempt === attempt) {
          setError("Could not decode browser frame");
          onInvalidate();
          setFresh(false);
        }
      } finally {
        if (decoding) URL.revokeObjectURL(decoding);
        decoding = undefined;
        scheduleDecode();
      }
    };
    const connect = async () => {
      attempt += 1;
      latest = undefined;
      let headerEpoch: number | undefined;
      try {
        await subscribeProjectBrowserFrames(
          url,
          apiKey,
          { runtime_id: runtimeId, tab_id: tabId },
          lifetime.signal,
          (received) => {
            if (headerEpoch === undefined) return;
            connected = true;
            latest = { received, epoch: headerEpoch };
            retryMs = 500;
            scheduleDecode();
          },
          {
            maxSide: Math.min(
              2560,
              Math.ceil(
                Math.max(pane.width, pane.height) * pane.device_scale_factor,
              ),
            ),
            onHeader: (header) => {
              const viewport = header.viewport;
              if (
                header.spatial_input !== false &&
                !pane.toolOverride &&
                (viewport.width !== pane.width ||
                  viewport.height !== pane.height ||
                  Math.fround(viewport.device_scale_factor) !==
                    Math.fround(pane.device_scale_factor))
              ) {
                headerEpoch = undefined;
                lastHeader = undefined;
                advanceSpatialFence();
                attempt += 1;
                latest = undefined;
                onInvalidate();
                setFresh(false);
                return;
              }
              if (!lastHeader || !sameSpatialFence(lastHeader, header)) {
                lastHeader = header;
                advanceSpatialFence();
              }
              headerEpoch = receiptEpoch.current;
            },
          },
        );
      } catch (cause) {
        if (stopped()) return;
        connected = false;
        lastHeader = undefined;
        advanceSpatialFence();
        onInvalidate();
        setFresh(false);
        setReconnecting(true);
        if (isProjectBrowserTabGone(cause)) {
          onGone();
          return;
        }
        setError(
          isProjectBrowserConflict(cause)
            ? undefined
            : cause instanceof Error
              ? cause.message
              : "Browser frame stream failed",
        );
        timer = window.setTimeout(() => void connect(), retryMs);
        retryMs = Math.min(8000, retryMs * 2);
      }
    };
    void connect();
    return () => {
      lifetime.abort();
      receiptEpoch.current += 1;
      onInvalidate();
      window.clearTimeout(timer);
      if (animation !== undefined) cancelAnimationFrame(animation);
      if (decoding) URL.revokeObjectURL(decoding);
      decoding = undefined;
      latest = undefined;
    };
  }, [pane, refresh, url, apiKey, runtimeId, tabId, onGone, onInvalidate]);

  return {
    frame,
    error,
    fresh,
    reconnecting,
    spatialInputEnabled:
      frame !== undefined &&
      frame.spatial_input !== false &&
      paintedEpoch === spatialEpoch,
    readSpatialEpoch,
  };
}
