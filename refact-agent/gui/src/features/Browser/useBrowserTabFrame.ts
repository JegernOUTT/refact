import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useIsDocumentVisible } from "../../hooks/useIsDocumentVisible";
import {
  browserApi,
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
import { selectProjectBrowserStatus } from "./browserViews";
import { useBrowserFrameStream } from "./useBrowserFrameStream";
import { useBrowserViewport } from "./useBrowserViewport";

const MAX_PENDING_INPUTS = 32;
const useAppStore = useStore.withTypes<AppStore>();

export function useBrowserTabFrame(
  tabId: string,
  status: ProjectBrowserStatus | undefined,
  active = true,
  awaitingStatus = false,
  navigating = false,
) {
  const visible = useIsDocumentVisible();
  const store = useAppStore();
  const [revision, refreshStream] = useState(0);
  const [input] = browserApi.useProjectBrowserInputMutation();
  const [inputError, setInputError] = useState<string>();
  const generation = useRef(0);
  const lifetime = useRef(0);
  const inputQueue = useRef(Promise.resolve());
  const pendingInputs = useRef(0);
  const runtimeId = status?.runtime_id;
  const listedTab = status?.tabs.find((tab) => tab.tab_id === tabId);
  const inStatus = listedTab !== undefined;
  const current = useAppSelector((state) =>
    selectProjectTabInput(state, runtimeId, tabId),
  );
  const tabListed = awaitingStatus
    ? undefined
    : status && !status.running
      ? false
      : status?.connected && !status.busy
        ? inStatus
        : undefined;
  const closed = tabListed === false || current?.closed === true;
  const streamEnabled =
    active &&
    visible &&
    !closed &&
    !awaitingStatus &&
    status?.connected === true &&
    Boolean(runtimeId) &&
    inStatus;
  const cancelInput = useCallback(() => {
    generation.current += 1;
  }, []);
  const markClosed = useCallback(() => {
    generation.current += 1;
    if (runtimeId)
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
  } = useBrowserViewport(
    streamEnabled,
    runtimeId,
    tabId,
    markClosed,
    cancelInput,
  );
  const {
    frame,
    error: streamError,
    fresh,
    reconnecting,
    spatialInputEnabled,
    readSpatialEpoch,
  } = useBrowserFrameStream(
    status?.connected && !closed ? runtimeId : undefined,
    tabId,
    streamEnabled ? pane : undefined,
    revision,
    cancelInput,
    markClosed,
  );
  const unavailable = current?.health?.state === "unavailable";
  const stalled = current?.health?.state === "stalled";
  const frameInputEnabled =
    streamEnabled &&
    !status.busy &&
    !navigating &&
    Boolean(pane) &&
    fresh &&
    !unavailable;
  useLayoutEffect(
    () => cancelInput,
    [cancelInput, streamEnabled, status?.busy, frame?.url],
  );
  const refreshStatus = useCallback(() => {
    void store.dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined, {
        forceRefetch: true,
        subscribe: false,
      }),
    );
  }, [store]);
  const refreshStatusAndStream = useCallback(() => {
    refreshStream((n) => n + 1);
    refreshStatus();
  }, [refreshStatus]);

  const stallReason = current?.stallReason;
  const unavailableEpoch = unavailable
    ? current.health?.connection_epoch
    : undefined;
  useLayoutEffect(() => {
    if (stallReason && !closed) {
      setInputError(undefined);
      refreshStatus();
    }
  }, [closed, runtimeId, tabId, stallReason, refreshStatus]);
  useLayoutEffect(() => {
    if (unavailableEpoch !== undefined && !closed) {
      cancelInput();
      refreshStatusAndStream();
    }
  }, [
    closed,
    runtimeId,
    tabId,
    unavailableEpoch,
    cancelInput,
    refreshStatusAndStream,
  ]);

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
          const snapshot = selectProjectBrowserStatus(store.getState());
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
          // A navigation paint can invalidate queued input before the triggering click responds.
          if (
            owner === lifetime.current &&
            document.visibilityState !== "hidden"
          ) {
            generation.current += 1;
            if (isProjectBrowserTabGone(error)) markClosed();
            else {
              setInputError(projectBrowserErrorMessage(error));
              if (!isProjectBrowserInputShutdown(error))
                refreshStatusAndStream();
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
      refreshStatusAndStream,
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

  return {
    content,
    frame:
      status?.connected &&
      !closed &&
      frame?.runtime_id === runtimeId &&
      frame?.tab_id === tabId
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
    markClosed,
    frameInputEnabled,
    spatialInputEnabled,
    readSpatialEpoch,
    inputStallReason: stalled ? stallReason : undefined,
    inputNotices: current,
    runtimeId,
    reconnecting,
    refreshStatusAndStream,
  };
}
