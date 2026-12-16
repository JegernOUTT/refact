import {
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
  type MutableRefObject,
} from "react";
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
import type { PaneOwnership } from "./paneOwnership";
import { frameGeometry } from "./projectBrowserFrame";
import {
  samePaneSize,
  type AppliedPane,
  type PaneSize,
  type ReconcileToolViewport,
} from "./useBrowserViewport";

export type FrameDisplay = "other_view" | "claiming" | "foreign";

type FrameMarks = { display?: FrameDisplay; promote?: number };
type MarkedFrame = ProjectBrowserFrame & FrameMarks;
type FrameMetadata = Omit<MarkedFrame, "data">;
export type DisplayedBrowserFrame = FrameMetadata & { image: HTMLImageElement };

export type FrameGeometry = {
  ownership: PaneOwnership;
  acceptViewport: (viewport: PaneSize) => boolean;
  matchesDesired: (viewport: PaneSize) => boolean;
  reassert: () => boolean;
  toolOverride: () => boolean;
};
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

export function useBrowserFrameStream({
  runtimeId,
  tabId,
  viewerId,
  pane,
  refresh,
  geometry,
  onInvalidate,
  onGone,
  reconcileToolViewport,
}: {
  runtimeId: string | null | undefined;
  tabId: string;
  viewerId: string;
  pane: AppliedPane | undefined;
  refresh: number;
  geometry: MutableRefObject<FrameGeometry>;
  onInvalidate: () => void;
  onGone: () => void;
  reconcileToolViewport: ReconcileToolViewport;
}) {
  const store = useAppStore();
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const identity = useAppSelector((state) => state.eventBus.identity);
  const projectId = identity?.project_id;
  const owner = useAppSelector(
    (state) => selectBrowserViewOwners(state)[tabId] as string | undefined,
  );
  const [painted, setPainted] = useState<{
    frame: DisplayedBrowserFrame;
    epoch: number;
  }>();
  const receiptEpoch = useRef(0);
  const rejectedEpoch = useRef<number>();
  // A frame gap invalidates the revision, not the last known coordinate mapping.
  const mappingEpoch = useRef<number>();
  const [spatialInputEnabled, setSpatialInputEnabled] = useState(false);
  const readMappingEpoch = useCallback(() => mappingEpoch.current, []);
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
  const [ready, setReady] = useState(false);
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
    mappingEpoch.current = undefined;
  }, [identity, owner, refresh, runtimeId, tabId]);

  useLayoutEffect(() => {
    setReady(false);
    setReconnecting(false);
    setSpatialInputEnabled(false);
    setOverrideFailure(undefined);
    setOverrideRetrying(false);
    if (!pane || !runtimeId || !projectId) return;
    const lifetime = new AbortController();
    const stopped = () => lifetime.signal.aborted;
    let animation: number | undefined;
    let latest: { received: MarkedFrame; epoch: number } | undefined;
    const takeLatest = () => {
      const pending = latest;
      latest = undefined;
      return pending;
    };
    let decoding: string | undefined;
    let lastProof: string | undefined;
    let gone = false;
    let toolOverride = pane.toolOverride === true;
    const connection = geometry.current.ownership.connectionStarted();
    type OverrideTransition = { expected: boolean; attempt?: object };
    let pendingOverride: OverrideTransition | undefined;
    let heldFrame: MarkedFrame | undefined;
    let decodingFrame: MarkedFrame | undefined;
    let paintedSpatialRevision: string | undefined;
    let blockedRevision: string | undefined;
    const fitsPane = ({ viewport }: FrameMetadata) =>
      samePaneSize(viewport, pane);
    const ownsStream = (state: RootState) =>
      state.eventBus.identity === identity &&
      (selectBrowserViewOwners(state)[tabId] as string | undefined) === owner &&
      !selectProjectTabInput(state, runtimeId, tabId)?.closed &&
      (selectProjectBrowserStatus(state)?.runtime_id ?? runtimeId) ===
        runtimeId;
    const tabUrl = (state: RootState) =>
      selectProjectBrowserStatus(state)?.tabs.find(
        (tab) => tab.tab_id === tabId,
      )?.url;
    let statusUrl = tabUrl(store.getState());
    const clearMapping = () => {
      mappingEpoch.current = undefined;
      setSpatialInputEnabled(false);
    };
    if (
      mappingEpoch.current !== undefined &&
      displayed.current &&
      geometry.current.ownership.role() === "owner" &&
      !toolOverride &&
      fitsPane(displayed.current) &&
      statusUrl === displayed.current.url
    ) {
      setReady(true);
      setSpatialInputEnabled(true);
    } else clearMapping();
    const advanceSpatialFence = (keepMapping = false) => {
      receiptEpoch.current += 1;
      if (!keepMapping) clearMapping();
    };
    const invalidatePixels = (frameOnly = false) => {
      advanceSpatialFence(frameOnly);
      latest = undefined;
      heldFrame = undefined;
      lastProof = undefined;
      if (!frameOnly) setReady(false);
    };
    const invalidate = () => {
      invalidatePixels();
      setReconnecting(false);
      onInvalidate();
    };
    invalidateCurrent.current = invalidate;
    rejectCurrent.current = () => {
      blockedRevision = paintedSpatialRevision;
      latest = undefined;
      heldFrame = undefined;
      advanceSpatialFence();
      rejectedEpoch.current = receiptEpoch.current;
    };
    const interrupt = (kind: "frame" | "connection") => {
      invalidatePixels(kind === "frame");
      if (kind === "connection") {
        onInvalidate();
        setReconnecting(true);
      }
      setError(undefined);
    };
    const streamLost = (state: RootState) =>
      state.eventBus.status !== "connected" || !ownsStream(state);
    const busInterrupted = (state: RootState) =>
      streamLost(state) || selectBrowserFrameRefreshing(state, tabId);
    let interrupted = false;
    let lost = false;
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
        if (metadata.spatial_input) {
          paintedSpatialRevision = metadata.spatial_revision;
          mappingEpoch.current ??= epoch;
          setSpatialInputEnabled(true);
        }
        setPainted({ frame: displayed.current, epoch });
        afterSpatialRevision.current = undefined;
        setReady(true);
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
      const nowLost = streamLost(state);
      if ((next && !interrupted) || (nowLost && !lost)) {
        interrupt(nowLost ? "connection" : "frame");
        interruptOverride();
      }
      lost = nowLost;
      interrupted = next;
      if (!nowLost && selectBrowserStatusFresh(state)) {
        const url = tabUrl(state);
        if (url !== undefined && url !== statusUrl) {
          // The frame stream can already be ahead of an intermediate redirect.
          const previous = statusUrl;
          statusUrl = url;
          const incoming = latest?.received ?? heldFrame ?? decodingFrame;
          if (incoming && incoming.url === previous) invalidate();
          else if (displayed.current && displayed.current.url === previous) {
            clearMapping();
            setReady(false);
            onInvalidate();
          }
        }
      }
      const expected = scopedOverride(state);
      if (expected === undefined) {
        interruptOverride();
        if (pendingOverride) heldFrame = undefined;
        return;
      }
      if (next) {
        if (expected !== toolOverride) clearMapping();
        return;
      }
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
    const acceptFrame = (received: MarkedFrame) => {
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
        const code =
          payload && typeof payload === "object" && "code" in payload
            ? payload.code
            : undefined;
        if (code === "not_found") {
          gone = true;
          invalidate();
          onGone();
        } else interrupt(code === "unavailable" ? "frame" : "connection");
        return;
      }
      if (wire.type !== "snapshot") return;
      const parsed = normalizeProjectBrowserFrame(wire.payload);
      if (!parsed) {
        invalidate();
        setError("Could not decode browser frame");
        return;
      }
      if (parsed.runtime_id !== runtimeId || parsed.tab_id !== tabId) {
        invalidate();
        return;
      }
      const view = geometry.current;
      const overridden = () => toolOverride || view.toolOverride();
      const promote = view.ownership.header(
        {
          pane_owner:
            parsed.owner_viewer_id === undefined ||
            parsed.owner_viewer_id === viewerId,
          owner_epoch: parsed.owner_epoch,
          spatial_input: parsed.spatial_input,
          viewport: parsed.viewport,
          spatial_revision: parsed.spatial_revision,
          url: parsed.url,
        },
        connection,
        (viewport) => view.toolOverride() || view.matchesDesired(viewport),
      );
      let received: MarkedFrame =
        promote === undefined ? parsed : { ...parsed, promote };
      const owner = view.ownership.role() === "owner";
      if (
        received.spatial_input &&
        (received.spatial_revision === afterSpatialRevision.current ||
          received.spatial_revision === blockedRevision)
      )
        return;
      const viewport = received.viewport;
      const holdFrame = () => {
        if (
          !pendingOverride ||
          scopedOverride(store.getState()) === pendingOverride.expected
        )
          heldFrame = received;
        advanceSpatialFence();
        latest = undefined;
        lastProof = undefined;
      };
      if (received.spatial_input && pendingOverride !== undefined) {
        holdFrame();
        return;
      }
      if (
        owner &&
        received.spatial_input &&
        !overridden() &&
        !fitsPane(received) &&
        !view.acceptViewport(viewport)
      ) {
        if (view.reassert()) {
          holdFrame();
          onInvalidate();
          setReady(false);
          return;
        }
        received = { ...received, spatial_input: false, display: "foreign" };
      }
      heldFrame = undefined;
      const proof = JSON.stringify([
        received.spatial_input,
        received.spatial_revision,
        received.mapping_id,
        received.url,
        received.width,
        received.height,
        viewport.width,
        viewport.height,
        Math.fround(viewport.device_scale_factor),
      ]);
      if (proof !== lastProof) {
        lastProof = proof;
        advanceSpatialFence(
          owner &&
            received.spatial_input &&
            displayed.current !== undefined &&
            received.mapping_id === displayed.current.mapping_id &&
            received.url === displayed.current.url &&
            frameGeometry(received) === frameGeometry(displayed.current),
        );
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
    refresh,
    revokePublished,
    runtimeId,
    store,
    tabId,
    viewerId,
    geometry,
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
    ready: ready && busStatus === "connected",
    reconnecting,
    invalidateFrame,
    spatialInputEnabled,
    readSpatialEpoch,
    readMappingEpoch,
    readDisplayOnlyEpoch,
    rejectSpatialProof,
  };
}
