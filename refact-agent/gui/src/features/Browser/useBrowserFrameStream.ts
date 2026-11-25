import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore, RootState } from "../../app/store";
import { useAppSelector } from "../../hooks";
import {
  normalizeProjectBrowserFrame,
  type ProjectBrowserFrame,
} from "../../services/refact/browser";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import {
  useBusTopic,
  type ProjectionFrame,
} from "../../services/refact/eventBus/store";
import { selectBrowserViewOwners } from "../Workspace/workspaceSlice";
import { selectProjectTabInput } from "./browserSlice";
import {
  selectBrowserStatusFresh,
  selectProjectBrowserStatus,
} from "./browserViews";
import type { AppliedPane, ReconcileToolViewport } from "./useBrowserViewport";

type FrameMetadata = Omit<ProjectBrowserFrame, "data">;
export type DisplayedBrowserFrame = FrameMetadata & { image: HTMLImageElement };
const useAppStore = useStore.withTypes<AppStore>();

export function selectBrowserFrameRefreshing(state: RootState, tabId: string) {
  const projectId = state.eventBus.identity?.project_id;
  if (!projectId) return false;
  const id = topicKeyId({
    topic: "browser.frame",
    scope: { kind: "project", project_id: projectId, resource_id: tabId },
  });
  return state.eventBus.byKey[id]?.refreshing === true;
}

export function useBrowserFrameStream(
  runtimeId: string | null | undefined,
  tabId: string,
  pane: AppliedPane | undefined,
  onInvalidate: () => void,
  onGone: () => void,
  reconcileToolViewport: ReconcileToolViewport,
) {
  const store = useAppStore();
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const identity = useAppSelector((state) => state.eventBus.identity);
  const projectId = identity?.project_id;
  const owner = useAppSelector(
    (state) => selectBrowserViewOwners(state)[tabId] as string | undefined,
  );
  const refreshing = useAppSelector((state) =>
    selectBrowserFrameRefreshing(state, tabId),
  );
  const [painted, setPainted] = useState<{
    frame: DisplayedBrowserFrame;
    epoch: number;
  }>();
  const receiptEpoch = useRef(0);
  const rejectedEpoch = useRef<number>();
  const [spatialEpoch, setSpatialEpoch] = useState(0);
  const frame = painted?.frame;
  const paintedEpoch = painted?.epoch;
  const spatialInput = frame?.spatial_input;
  const readSpatialEpoch = useCallback(
    () =>
      spatialInput === true && paintedEpoch === receiptEpoch.current
        ? paintedEpoch
        : undefined,
    [paintedEpoch, spatialInput],
  );
  const readDisplayOnlyEpoch = useCallback(
    () =>
      (spatialInput === false && paintedEpoch === receiptEpoch.current) ||
      rejectedEpoch.current === receiptEpoch.current
        ? receiptEpoch.current
        : undefined,
    [paintedEpoch, spatialInput],
  );
  const [error, setError] = useState<string>();
  const [overrideFailure, setOverrideFailure] = useState<{
    message: string;
    expected: boolean;
    retry: () => void;
  }>();
  const [overrideRetrying, setOverrideRetrying] = useState(false);
  const retryOverride = useRef<() => boolean>();
  const retryToolViewport = useCallback(
    () => retryOverride.current?.() ?? false,
    [],
  );
  const published = useRef<string>();
  const receive = useRef<(wire: ProjectionFrame) => void>();
  const invalidateCurrent = useRef<() => void>();
  const rejectCurrent = useRef<() => void>();
  const rejectSpatialProof = useCallback(() => rejectCurrent.current?.(), []);
  const afterSpatialRevision = useRef<string>();
  const displayed = useRef<DisplayedBrowserFrame>();
  const [fresh, setFresh] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);

  const revokePublished = useCallback(() => {
    if (published.current) URL.revokeObjectURL(published.current);
    published.current = undefined;
  }, []);
  const invalidateFrame = useCallback((previous?: DisplayedBrowserFrame) => {
    if (previous?.spatial_input) {
      if (displayed.current?.spatial_revision !== previous.spatial_revision)
        return;
      afterSpatialRevision.current = previous.spatial_revision;
    } else if (previous && displayed.current !== previous) {
      return;
    }
    invalidateCurrent.current?.();
  }, []);

  useLayoutEffect(() => {
    afterSpatialRevision.current = undefined;
    displayed.current = undefined;
    setPainted(undefined);
    setError(undefined);
    return revokePublished;
  }, [owner, projectId, revokePublished, runtimeId, tabId]);

  useLayoutEffect(() => {
    setFresh(false);
    setReconnecting(false);
    setOverrideFailure(undefined);
    setOverrideRetrying(false);
    if (!pane || !runtimeId || !projectId) return;
    const lifetime = new AbortController();
    const stopped = () => lifetime.signal.aborted;
    let animation: number | undefined;
    let latest: { received: ProjectBrowserFrame; epoch: number } | undefined;
    const takeLatest = () => {
      const pending = latest;
      latest = undefined;
      return pending;
    };
    let decoding: string | undefined;
    let lastProof: string | undefined;
    let lastUrl: string | undefined;
    let gone = false;
    let toolOverride = pane.toolOverride;
    type OverrideTransition = { expected: boolean; attempt?: object };
    let pendingOverride: OverrideTransition | undefined;
    let heldFrame: ProjectBrowserFrame | undefined;
    let decodingFrame: ProjectBrowserFrame | undefined;
    let paintedSpatialRevision: string | undefined;
    let blockedRevision: string | undefined;
    const fitsPane = ({ viewport }: ProjectBrowserFrame) =>
      viewport.width === pane.width &&
      viewport.height === pane.height &&
      Math.fround(viewport.device_scale_factor) ===
        Math.fround(pane.device_scale_factor);
    const ownsStream = (state: RootState) =>
      state.eventBus.identity === identity &&
      (selectBrowserViewOwners(state)[tabId] as string | undefined) === owner &&
      !selectProjectTabInput(state, runtimeId, tabId)?.closed &&
      (selectProjectBrowserStatus(state)?.runtime_id ?? runtimeId) ===
        runtimeId;
    const advanceSpatialFence = () => {
      setSpatialEpoch(++receiptEpoch.current);
    };

    const invalidate = () => {
      advanceSpatialFence();
      latest = undefined;
      heldFrame = undefined;
      lastProof = undefined;
      lastUrl = undefined;
      onInvalidate();
      setFresh(false);
    };
    invalidateCurrent.current = invalidate;
    rejectCurrent.current = () => {
      blockedRevision = paintedSpatialRevision;
      latest = undefined;
      heldFrame = undefined;
      advanceSpatialFence();
      rejectedEpoch.current = receiptEpoch.current;
    };
    const disconnect = () => {
      invalidate();
      setError(undefined);
      setReconnecting(true);
    };
    const busInterrupted = (state: RootState) =>
      state.eventBus.status !== "connected" ||
      selectBrowserFrameRefreshing(state, tabId) ||
      !ownsStream(state);
    let interrupted = false;
    const scopedOverride = (state: RootState) => {
      if (!selectBrowserStatusFresh(state) || !ownsStream(state)) return;
      const status = selectProjectBrowserStatus(state);
      if (
        status?.runtime_id === runtimeId &&
        status.active_tab === tabId &&
        status.connected &&
        !status.busy
      )
        return status.tool_viewport_override;
    };
    const scheduleDecode = () => {
      if (animation === undefined && !decoding && latest && !stopped())
        animation = requestAnimationFrame(() => void decodeLatest());
    };
    const decodeLatest = async () => {
      animation = undefined;
      const next = takeLatest();
      if (!next || stopped()) return;
      const { received, epoch } = next;
      decodingFrame = received;
      const { data, ...metadata } = received;
      const image = new Image();
      const canPublish = () =>
        !stopped() && !gone && !interrupted && epoch === receiptEpoch.current;
      try {
        const bytes = Uint8Array.from(atob(data), (char) => char.charCodeAt(0));
        decoding = URL.createObjectURL(
          new Blob([bytes], { type: metadata.mime }),
        );
        image.src = decoding;
        await image.decode();
        if (!canPublish()) return;
        if (
          image.naturalWidth !== metadata.width ||
          image.naturalHeight !== metadata.height
        )
          throw new Error("Frame dimensions do not match the decoded image");
        revokePublished();
        published.current = decoding;
        decoding = undefined;
        displayed.current = { ...metadata, image };
        if (metadata.spatial_input)
          paintedSpatialRevision = metadata.spatial_revision;
        setPainted({ frame: displayed.current, epoch });
        afterSpatialRevision.current = undefined;
        setFresh(true);
        setError(undefined);
        setReconnecting(false);
      } catch {
        if (canPublish()) {
          const pending = takeLatest();
          invalidate();
          if (pending) latest = { ...pending, epoch: receiptEpoch.current };
          setError("Could not decode browser frame");
        }
      } finally {
        if (decoding) URL.revokeObjectURL(decoding);
        decoding = undefined;
        decodingFrame = undefined;
        scheduleDecode();
      }
    };
    const attemptOverride = (transition: OverrideTransition) => {
      if (
        transition.attempt !== undefined ||
        stopped() ||
        gone ||
        document.visibilityState === "hidden" ||
        pendingOverride !== transition ||
        scopedOverride(store.getState()) !== transition.expected
      )
        return;
      const { expected } = transition;
      const attempt = {};
      const isCurrent = () =>
        !stopped() &&
        !gone &&
        document.visibilityState !== "hidden" &&
        pendingOverride === transition &&
        transition.attempt === attempt &&
        scopedOverride(store.getState()) === expected;
      transition.attempt = attempt;
      setOverrideRetrying(true);
      if (
        !reconcileToolViewport(isCurrent, (result) => {
          if (!isCurrent()) return;
          transition.attempt = undefined;
          setOverrideRetrying(false);
          if (result.kind === "failed" || result.overridden !== expected) {
            const detail =
              result.kind === "failed"
                ? result.detail
                : "The resize response did not match the browser's viewport status.";
            setOverrideFailure({
              message: `Could not confirm browser viewport. ${detail}`,
              expected,
              retry: () => attemptOverride(transition),
            });
            return;
          }
          pendingOverride = undefined;
          setOverrideFailure(undefined);
          toolOverride = result.overridden;
          const held = heldFrame;
          heldFrame = undefined;
          if (
            held &&
            held.spatial_revision !== blockedRevision &&
            (toolOverride || fitsPane(held))
          ) {
            acceptFrame(held);
          }
        })
      ) {
        transition.attempt = undefined;
        setOverrideRetrying(false);
      }
    };
    retryOverride.current = () => {
      const transition = pendingOverride;
      if (!transition) return false;
      if (
        scopedOverride(store.getState()) === transition.expected &&
        !interrupted
      )
        attemptOverride(transition);
      return true;
    };
    const interruptOverride = () => {
      const transition = pendingOverride;
      if (!transition?.attempt) return;
      transition.attempt = undefined;
      setOverrideRetrying(false);
      setOverrideFailure(
        (failure) =>
          failure ?? {
            message: "Browser viewport confirmation was interrupted.",
            expected: transition.expected,
            retry: () => attemptOverride(transition),
          },
      );
    };
    const syncBus = () => {
      const state = store.getState();
      const next = busInterrupted(state);
      if (next && !interrupted) {
        disconnect();
        interruptOverride();
      }
      interrupted = next;
      const expected = scopedOverride(state);
      if (expected === undefined) {
        interruptOverride();
        if (pendingOverride) heldFrame = undefined;
        return;
      }
      if (next) return;
      if (
        pendingOverride
          ? pendingOverride.expected === expected
          : expected === toolOverride
      )
        return;
      const transition = { expected };
      const waiting = pendingOverride
        ? undefined
        : heldFrame ?? latest?.received ?? decodingFrame;
      pendingOverride = transition;
      setOverrideFailure(undefined);
      blockedRevision = paintedSpatialRevision;
      heldFrame =
        waiting?.spatial_input && waiting.spatial_revision !== blockedRevision
          ? waiting
          : undefined;
      if (latest?.received.spatial_input) latest = undefined;
      advanceSpatialFence();
      attemptOverride(transition);
    };
    const acceptFrame = (received: ProjectBrowserFrame) => {
      if (lastUrl !== undefined && lastUrl !== received.url) onInvalidate();
      lastUrl = received.url;
      latest = { received, epoch: receiptEpoch.current };
      scheduleDecode();
    };
    const unsubscribe = store.subscribe(syncBus);
    syncBus();
    receive.current = (wire) => {
      if (
        gone ||
        !ownsStream(store.getState()) ||
        wire.topic !== "browser.frame" ||
        wire.scope.kind !== "project" ||
        wire.scope.project_id !== projectId ||
        wire.scope.resource_id !== tabId
      )
        return;
      if (wire.type === "unavailable") {
        const payload = wire.payload;
        if (
          payload &&
          typeof payload === "object" &&
          "code" in payload &&
          payload.code === "not_found"
        ) {
          gone = true;
          invalidate();
          onGone();
        } else disconnect();
        return;
      }
      if (wire.type !== "snapshot") return;
      const received = normalizeProjectBrowserFrame(wire.payload);
      if (!received) {
        invalidate();
        setError("Could not decode browser frame");
        return;
      }
      if (received.runtime_id !== runtimeId || received.tab_id !== tabId) {
        invalidate();
        return;
      }
      if (
        received.spatial_input &&
        (received.spatial_revision === afterSpatialRevision.current ||
          received.spatial_revision === blockedRevision)
      )
        return;
      const viewport = received.viewport;
      if (
        received.spatial_input &&
        (pendingOverride !== undefined ||
          (!toolOverride && !fitsPane(received)))
      ) {
        if (
          !pendingOverride ||
          scopedOverride(store.getState()) === pendingOverride.expected
        )
          heldFrame = received;
        advanceSpatialFence();
        latest = undefined;
        lastProof = undefined;
        return;
      }
      heldFrame = undefined;
      const proof = JSON.stringify([
        wire.epoch,
        wire.subscription_revision,
        received.spatial_input,
        received.spatial_revision,
        received.url,
        received.width,
        received.height,
        viewport.width,
        viewport.height,
        Math.fround(viewport.device_scale_factor),
      ]);
      if (proof !== lastProof) {
        lastProof = proof;
        advanceSpatialFence();
      }
      acceptFrame(received);
    };
    return () => {
      lifetime.abort();
      unsubscribe();
      receiptEpoch.current += 1;
      receive.current = undefined;
      invalidateCurrent.current = undefined;
      rejectCurrent.current = undefined;
      retryOverride.current = undefined;
      onInvalidate();
      if (animation !== undefined) cancelAnimationFrame(animation);
      if (decoding) URL.revokeObjectURL(decoding);
      decoding = undefined;
    };
  }, [
    identity,
    owner,
    pane,
    projectId,
    revokePublished,
    runtimeId,
    store,
    tabId,
    onGone,
    onInvalidate,
    reconcileToolViewport,
  ]);

  useBusTopic(
    pane && runtimeId && projectId
      ? { topic: "browser.frame", resource_id: tabId, project_id: projectId }
      : undefined,
    (wire) => receive.current?.(wire),
  );

  return {
    frame,
    error: error ?? overrideFailure?.message,
    overrideFailure,
    overrideRetrying,
    retryToolViewport,
    fresh: fresh && busStatus === "connected" && !refreshing,
    reconnecting,
    invalidateFrame,
    spatialInputEnabled: spatialInput === true && paintedEpoch === spatialEpoch,
    readSpatialEpoch,
    readDisplayOnlyEpoch,
    rejectSpatialProof,
  };
}
