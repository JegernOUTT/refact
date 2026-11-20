import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useAppDispatch } from "../../hooks";
import { useIsDocumentVisible } from "../../hooks/useIsDocumentVisible";
import {
  browserApi,
  isProjectBrowserTabGone,
  projectBrowserErrorMessage,
  type ProjectBrowserInputFence,
  type ProjectBrowserInputRequest,
  type ProjectBrowserStatus,
} from "../../services/refact/browser";
import { useBrowserFrameStream } from "./useBrowserFrameStream";
import { useBrowserViewport } from "./useBrowserViewport";

const MAX_PENDING_INPUTS = 32;

const hasTab = (status: ProjectBrowserStatus | undefined, tabId: string) =>
  Boolean(status?.tabs.some((tab) => tab.tab_id === tabId));

export function useBrowserTabFrame(
  tabId: string,
  status: ProjectBrowserStatus | undefined,
  active = true,
  awaitingStatus = false,
  navigating = false,
) {
  const visible = useIsDocumentVisible();
  const dispatch = useAppDispatch();
  const [revision, refreshStream] = useState(0);
  const [input] = browserApi.useProjectBrowserInputMutation();
  const [closedTarget, setClosedTarget] = useState<ProjectBrowserInputFence>();
  const [inputError, setInputError] = useState<string>();
  const statusRef = useRef(status);
  statusRef.current = status;
  const generation = useRef(0);
  const lifetime = useRef(0);
  const inputQueue = useRef(Promise.resolve());
  const pendingInputs = useRef(0);
  const runtimeId = status?.runtime_id;
  const inStatus = hasTab(status, tabId);
  const tabListed = awaitingStatus
    ? undefined
    : status && !status.running
      ? false
      : status?.connected && !status.busy
        ? inStatus
        : undefined;
  const closed =
    tabListed === false ||
    (closedTarget?.tab_id === tabId && closedTarget.runtime_id === runtimeId);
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
    if (runtimeId) setClosedTarget({ runtime_id: runtimeId, tab_id: tabId });
  }, [runtimeId, tabId]);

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
  } = useBrowserFrameStream(
    status?.connected && !closed ? runtimeId : undefined,
    tabId,
    streamEnabled ? pane : undefined,
    revision,
    cancelInput,
    markClosed,
  );
  const inputEnabled =
    streamEnabled && !status.busy && !navigating && Boolean(pane) && fresh;
  useLayoutEffect(
    () => cancelInput,
    [
      cancelInput,
      streamEnabled,
      status?.busy,
      frame?.url,
      frame?.spatial_revision,
    ],
  );
  const refresh = useCallback(() => {
    refreshStream((n) => n + 1);
    void dispatch(
      browserApi.endpoints.projectBrowserStatus.initiate(undefined, {
        forceRefetch: true,
        subscribe: false,
      }),
    );
  }, [dispatch]);

  useLayoutEffect(
    () => () => {
      lifetime.current += 1;
    },
    [runtimeId, tabId, streamEnabled, navigating],
  );
  useLayoutEffect(() => {
    setInputError(undefined);
  }, [runtimeId, tabId]);

  const sendInput = useCallback(
    (request: ProjectBrowserInputRequest) => {
      if (!inputEnabled) return;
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
          const snapshot = statusRef.current;
          if (
            epoch !== generation.current ||
            document.visibilityState === "hidden" ||
            !snapshot?.connected ||
            snapshot.busy ||
            snapshot.runtime_id !== request.runtime_id ||
            request.tab_id !== tabId ||
            !hasTab(snapshot, tabId)
          )
            return;
          await input(request).unwrap();
          if (epoch === generation.current) setInputError(undefined);
        } catch (error) {
          // A navigation paint can invalidate queued input before the triggering click responds.
          if (
            owner === lifetime.current &&
            document.visibilityState !== "hidden"
          ) {
            generation.current += 1;
            if (isProjectBrowserTabGone(error)) markClosed();
            else {
              setInputError(projectBrowserErrorMessage(error));
              refresh();
            }
          }
        } finally {
          pendingInputs.current -= 1;
        }
      });
    },
    [inputEnabled, input, tabId, markClosed, refresh],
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
    error: inputError ?? streamError ?? resizeError,
    sendInput,
    invalidate,
    markClosed,
    inputEnabled,
    reconnecting,
    refresh,
  };
}
