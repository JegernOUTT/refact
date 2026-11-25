import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useIsDocumentVisible } from "../../hooks/useIsDocumentVisible";
import {
  browserApi,
  isProjectBrowserConflict,
  isProjectBrowserInputShutdown,
  isProjectBrowserTabGone,
  isProjectBrowserInputNewer,
  projectBrowserErrorMessage,
  projectBrowserInputStall,
  type ProjectBrowserInputRequest,
  type ProjectBrowserStatus,
} from "../../services/refact/browser";
import {
  projectBrowserInputTargetClosed,
  selectProjectTabInput,
} from "./browserSlice";
import {
  selectBrowserStatusFresh,
  selectProjectBrowserStatus,
  selectStableBrowserStatus,
} from "./browserViews";
import {
  selectBrowserFrameRefreshing,
  useBrowserFrameStream,
} from "./useBrowserFrameStream";
import { useBrowserViewport } from "./useBrowserViewport";

const MAX_PENDING_INPUTS = 32;
const useAppStore = useStore.withTypes<AppStore>();
const STALE_SPATIAL_INPUT = "stale browser frame; the input was not sent";

export function useBrowserTabFrame(
  tabId: string,
  status: ProjectBrowserStatus | undefined,
  active = true,
  awaitingStatus = false,
  navigating = false,
) {
  const visible = useIsDocumentVisible();
  const store = useAppStore();
  const statusFresh = useAppSelector(selectBrowserStatusFresh);
  const stableStatus = useAppSelector(selectStableBrowserStatus);
  const [input] = browserApi.useProjectBrowserInputMutation();
  const [inputError, setInputError] = useState<string>();
  const generation = useRef(0);
  const lifetime = useRef(0);
  const inputQueue = useRef(Promise.resolve());
  const pendingInputs = useRef(0);
  const observed = status ?? stableStatus;
  const runtimeId = observed?.runtime_id;
  const listedTab = observed?.tabs.find((tab) => tab.tab_id === tabId);
  const inStatus = listedTab !== undefined;
  const current = useAppSelector((state) =>
    selectProjectTabInput(state, runtimeId, tabId),
  );
  const tabListed =
    awaitingStatus || !statusFresh || status?.busy
      ? undefined
      : status && !status.running
        ? false
        : status?.connected
          ? inStatus
          : undefined;
  const closed = tabListed === false || current?.closed === true;
  const streamEnabled =
    active &&
    visible &&
    !closed &&
    !awaitingStatus &&
    observed?.connected === true &&
    Boolean(runtimeId) &&
    inStatus;
  const cancelInput = useCallback(() => {
    generation.current += 1;
  }, []);
  const markClosed = useCallback(() => {
    generation.current += 1;
    const state = store.getState();
    const observed =
      selectProjectBrowserStatus(state) ?? selectStableBrowserStatus(state);
    if (runtimeId && observed?.runtime_id === runtimeId)
      store.dispatch(
        projectBrowserInputTargetClosed({
          runtime_id: runtimeId,
          tab_id: tabId,
        }),
      );
  }, [runtimeId, store, tabId]);

  const {
    content,
    error: resizeError,
    pane,
    refreshSpatialMapping,
    reconcileToolViewport,
  } = useBrowserViewport(
    streamEnabled,
    runtimeId,
    tabId,
    markClosed,
    cancelInput,
    statusFresh ? status : undefined,
  );
  const {
    frame,
    error: streamError,
    fresh,
    reconnecting,
    invalidateFrame,
    spatialInputEnabled,
    readSpatialEpoch,
    readDisplayOnlyEpoch,
    rejectSpatialProof,
    retryToolViewport,
    overrideFailure,
    overrideRetrying,
  } = useBrowserFrameStream(
    !closed ? runtimeId : undefined,
    tabId,
    streamEnabled ? pane : undefined,
    cancelInput,
    markClosed,
    reconcileToolViewport,
  );
  const unavailable = current?.health?.state === "unavailable";
  const stalled = current?.health?.state === "stalled";
  const frameInputEnabled =
    streamEnabled &&
    statusFresh &&
    !status?.busy &&
    !navigating &&
    Boolean(pane) &&
    fresh &&
    !unavailable;
  useLayoutEffect(
    () => cancelInput,
    [cancelInput, streamEnabled, statusFresh, status?.busy],
  );
  const stallReason = current?.stallReason;
  const unavailableEpoch = unavailable
    ? current.health?.connection_epoch
    : undefined;
  useLayoutEffect(() => {
    if (stallReason && !closed) {
      setInputError(undefined);
    }
  }, [closed, runtimeId, tabId, stallReason]);
  useLayoutEffect(() => {
    if (unavailableEpoch !== undefined && !closed) {
      invalidateFrame();
    }
  }, [closed, runtimeId, tabId, unavailableEpoch, invalidateFrame]);

  useLayoutEffect(
    () => () => {
      lifetime.current += 1;
    },
    [runtimeId, tabId, streamEnabled, navigating],
  );
  useLayoutEffect(() => {
    setInputError(undefined);
  }, [runtimeId, tabId, closed]);

  const sendInput = useCallback(
    (request: ProjectBrowserInputRequest) => {
      const readTarget = () =>
        selectProjectTabInput(
          store.getState(),
          request.runtime_id,
          request.tab_id,
        );
      const enqueued = readTarget()?.health;
      const spatial = request.kind === "click" || request.kind === "wheel";
      const spatialEpoch = spatial ? readSpatialEpoch() : undefined;
      if (
        !frameInputEnabled ||
        (spatial && spatialEpoch === undefined) ||
        stalled ||
        (enqueued && enqueued.state !== "ready")
      )
        return;
      if (pendingInputs.current >= MAX_PENDING_INPUTS) {
        setInputError(
          "Browser input queue is full. Wait for the page to catch up.",
        );
        return;
      }
      const epoch = generation.current;
      const owner = lifetime.current;
      pendingInputs.current += 1;
      inputQueue.current = inputQueue.current.then(async () => {
        try {
          const state = store.getState();
          const snapshot = selectProjectBrowserStatus(state);
          const target = readTarget();
          const health = target?.health;
          const lastBlocked = target?.lastBlocked;
          if (
            owner !== lifetime.current ||
            epoch !== generation.current ||
            (spatial && spatialEpoch !== readSpatialEpoch()) ||
            target?.closed === true ||
            (health !== undefined && health.state !== "ready") ||
            (lastBlocked !== undefined &&
              isProjectBrowserInputNewer(lastBlocked, enqueued)) ||
            document.visibilityState === "hidden" ||
            !selectBrowserStatusFresh(state) ||
            selectBrowserFrameRefreshing(state, tabId) ||
            !snapshot?.connected ||
            snapshot.busy ||
            snapshot.runtime_id !== request.runtime_id ||
            request.tab_id !== tabId ||
            !snapshot.tabs.some((item) => item.tab_id === request.tab_id)
          )
            return;
          await input(request).unwrap();
          const latest = readTarget()?.health;
          if (
            epoch === generation.current &&
            (!latest || latest.state === "ready")
          )
            setInputError(undefined);
        } catch (error) {
          if (projectBrowserInputStall(error, request)) return;
          const message = projectBrowserErrorMessage(error);
          if (
            spatial &&
            isProjectBrowserConflict(error) &&
            message === STALE_SPATIAL_INPUT
          ) {
            if (
              owner === lifetime.current &&
              spatialEpoch === readSpatialEpoch() &&
              document.visibilityState !== "hidden"
            ) {
              setInputError(message);
              rejectSpatialProof();
            }
            return;
          }
          // A navigation paint can invalidate queued input before the triggering click responds.
          if (
            owner === lifetime.current &&
            document.visibilityState !== "hidden"
          ) {
            generation.current += 1;
            if (isProjectBrowserTabGone(error)) markClosed();
            else {
              setInputError(message);
              if (!isProjectBrowserInputShutdown(error)) invalidateFrame();
            }
          }
        } finally {
          pendingInputs.current -= 1;
        }
      });
    },
    [
      frameInputEnabled,
      readSpatialEpoch,
      stalled,
      input,
      tabId,
      markClosed,
      invalidateFrame,
      rejectSpatialProof,
      store,
    ],
  );

  const invalidate = useCallback(async () => {
    const epoch = ++generation.current;
    setInputError(undefined);
    await inputQueue.current;
    return (
      epoch === generation.current && document.visibilityState !== "hidden"
    );
  }, []);

  const navigationSucceeded = () => invalidateFrame(frame);
  const viewportRetry = overrideFailure && {
    disabled:
      !streamEnabled ||
      !statusFresh ||
      navigating ||
      status?.connected !== true ||
      status.busy ||
      status.runtime_id !== runtimeId ||
      status.active_tab !== tabId ||
      status.tool_viewport_override !== overrideFailure.expected ||
      overrideRetrying,
    retry: overrideFailure.retry,
  };
  const recoverSpatialInput = () => {
    if (!frameInputEnabled || !runtimeId) return;
    if (retryToolViewport()) return;
    const receipt = readDisplayOnlyEpoch();
    if (receipt === undefined) return;
    const owner = lifetime.current;
    refreshSpatialMapping(() => {
      const state = store.getState();
      const snapshot = selectProjectBrowserStatus(state);
      return (
        lifetime.current === owner &&
        readDisplayOnlyEpoch() === receipt &&
        document.visibilityState !== "hidden" &&
        selectBrowserStatusFresh(state) &&
        snapshot?.connected === true &&
        !snapshot.busy &&
        snapshot.runtime_id === runtimeId &&
        snapshot.tabs.some((item) => item.tab_id === tabId)
      );
    });
  };

  return {
    content,
    frame:
      !closed && frame?.runtime_id === runtimeId && frame?.tab_id === tabId
        ? frame
        : undefined,
    closed,
    error:
      inputError ??
      streamError ??
      resizeError ??
      (unavailable ? "Browser input connection was lost" : undefined),
    sendInput,
    invalidate,
    navigationSucceeded,
    markClosed,
    frameInputEnabled,
    spatialInputEnabled,
    readSpatialEpoch,
    recoverSpatialInput,
    viewportRetry,
    inputStallReason: stalled ? stallReason : undefined,
    inputNotices: current,
    runtimeId,
    statusFresh,
    reconnecting: reconnecting || !statusFresh || observed?.connected === false,
  };
}
