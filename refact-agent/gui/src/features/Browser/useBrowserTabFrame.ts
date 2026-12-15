import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useIsDocumentVisible } from "../../hooks/useIsDocumentVisible";
import { buildApiUrlFromState } from "../../services/refact/apiUrl";
import {
  BROWSER_PROJECT_INPUT,
  BROWSER_PROJECT_VIEWER_RELEASE,
  browserApi,
  isProjectBrowserCapturePending,
  isProjectBrowserConflict,
  isProjectBrowserInputRefused,
  isProjectBrowserInputShutdown,
  isProjectBrowserStaleFrame,
  isProjectBrowserTabBusy,
  isProjectBrowserTabGone,
  isProjectBrowserInputNewer,
  PROJECT_BROWSER_POINTER_EVENTS_MAX,
  projectBrowserErrorMessage,
  projectBrowserInputStall,
  releaseProjectBrowserViewer,
  type ProjectBrowserInputFence,
  type ProjectBrowserInputHealth,
  type ProjectBrowserInputRequest,
  type ProjectBrowserStatus,
} from "../../services/refact/browser";
import { newBrowserViewerId } from "./browserPane";
import {
  frameGeometry,
  ledgerWireEvent,
  mergePointerSamples,
  PointerPressLedger,
  SPATIAL_HOLD_MS,
  type BrowserInput,
  type BrowserInputOutcome,
  type BrowserPointerInput,
  type LedgerEvent,
} from "./projectBrowserFrame";
import { browserKeyPlatform } from "./shell/keyRouting";
import {
  useClipboardBridge,
  useEditableActions,
  type BrowserInputScope,
  type BrowserInputScopes,
} from "./shell/useClipboardBridge";
import {
  projectBrowserInputTargetClosed,
  selectProjectTabInput,
  selectProjectTabToolViewport,
} from "./browserSlice";
import {
  selectBrowserStatusFresh,
  selectProjectBrowserStatus,
  selectStableBrowserStatus,
} from "./browserViews";
import {
  selectBrowserFrameRefreshing,
  useBrowserFrameStream,
  type DisplayedBrowserFrame,
  type FrameGeometry,
} from "./useBrowserFrameStream";
import { createPaneOwnership, type PaneRole } from "./paneOwnership";
import { useBrowserViewport, type PaneResize } from "./useBrowserViewport";

const MAX_PENDING_INPUTS = 32;
const WHEEL_BUCKET_PX = 16;
const MAX_WHEEL_DELTA = 10_000;
const INPUT_HINT_MS = 2500;
const FRAME_WAIT_NOTICE_MS = 350;
const STALE_SPATIAL_INPUT = "stale browser frame; the input was not sent";
const useAppStore = useStore.withTypes<AppStore>();

const NOTICES = {
  background: "The live view is paused while this pane is in the background.",
  hidden: "The live view is paused while this window is hidden.",
  checking: "Checking project browser…",
  connecting: "Connecting to browser…",
  noRoom: "The browser view has no room to show the page.",
  firstFrame: "Waiting for a browser frame…",
  reconnecting: "Reconnecting to browser…",
  navigating: "Loading the page…",
  tabBusy: "This tab is busy; the pane size will update when it is free",
  busy: "The browser is busy; the pane size will update when it is free",
  claiming: "Taking control of this tab here…",
  resizing: "Resizing the browser pane…",
  restoring: "Restoring this view's pane size…",
  waiting: "Waiting for a fresh browser frame…",
  otherView: "Shown in another view - click to control it here",
  foreign:
    "This tab was resized elsewhere. Clicking and scrolling are paused until it matches this view.",
  unverified:
    "Browser geometry is not yet verified. Clicking and scrolling are unavailable for this frame.",
  toolViewport:
    "The agent set this tab's viewport; the pane follows it until the agent resets it",
  toolViewportUnverified:
    "The agent set this tab's viewport; clicks are mapped to it once this frame is verified.",
  staleFrame: "The page changed; click again",
  capturePending: "The page is being captured; try again",
  inputBusy: "This tab is busy; the input was not sent",
} as const;

type QueuedInput = {
  fence: ProjectBrowserInputFence;
  request?: ProjectBrowserInputRequest;
  pointer?: BrowserPointerInput;
  /** Releases what the page holds for this view; it still runs while the window is hidden. */
  release?: boolean;
  task?: () => Promise<unknown>;
  epoch: number;
  owner: number;
  spatialEpoch: number | undefined;
  /** Spatial input: the frame geometry it was mapped against and how long it may wait for a current token. */
  geometry?: string;
  holdUntil?: number;
  enqueued: ProjectBrowserInputHealth | undefined;
  done?: Promise<BrowserInputOutcome>;
};

const DROPPED: BrowserInputOutcome = { status: "dropped" };
const REFUSED: BrowserInputOutcome = { status: "refused" };
const FAILED: BrowserInputOutcome = { status: "failed" };

const documentKey = (frame: DisplayedBrowserFrame | undefined) =>
  frame
    ? JSON.stringify([
        frame.runtime_id,
        frame.tab_id,
        frame.url,
        frame.spatial_revision,
      ])
    : "";

const wheelBucket = (value: number) => Math.floor(value / WHEEL_BUCKET_PX);
const wheelModifiers = (request: ProjectBrowserInputRequest) =>
  request.kind === "wheel" ? (request.modifiers ?? []).join("+") : "";

function sameQueueFence(a: QueuedInput, b: QueuedInput) {
  return (
    a.epoch === b.epoch &&
    a.owner === b.owner &&
    a.spatialEpoch === b.spatialEpoch &&
    a.geometry === b.geometry
  );
}

function coalescePointer(
  queued: QueuedInput,
  next: QueuedInput,
  full: boolean,
) {
  const a = queued.pointer;
  const b = next.pointer;
  if (
    !a ||
    !b ||
    !sameQueueFence(queued, next) ||
    a.runtime_id !== b.runtime_id ||
    a.tab_id !== b.tab_id ||
    a.spatial_revision !== b.spatial_revision ||
    a.modifiers.join("+") !== b.modifiers.join("+")
  )
    return false;
  const samples = mergePointerSamples(a.samples, b.samples, full);
  if (!samples) return false;
  queued.pointer = { ...a, samples };
  return true;
}

function coalesceWheel(queued: QueuedInput, next: QueuedInput) {
  const a = queued.request;
  const b = next.request;
  if (
    a?.kind !== "wheel" ||
    b?.kind !== "wheel" ||
    queued.epoch !== next.epoch ||
    queued.owner !== next.owner ||
    queued.spatialEpoch !== next.spatialEpoch ||
    a.runtime_id !== b.runtime_id ||
    a.tab_id !== b.tab_id ||
    a.spatial_revision !== b.spatial_revision ||
    wheelModifiers(a) !== wheelModifiers(b) ||
    wheelBucket(a.x) !== wheelBucket(b.x) ||
    wheelBucket(a.y) !== wheelBucket(b.y)
  )
    return false;
  const dx = a.dx + b.dx;
  const dy = a.dy + b.dy;
  if (Math.abs(dx) > MAX_WHEEL_DELTA || Math.abs(dy) > MAX_WHEEL_DELTA)
    return false;
  queued.request = { ...a, dx, dy };
  return true;
}

function useToolViewportOverride(
  store: AppStore,
  runtimeId: string | null | undefined,
  tabId: string,
) {
  const active = useAppSelector((state) =>
    selectProjectTabToolViewport(state, runtimeId, tabId),
  );
  const read = useCallback(
    () => selectProjectTabToolViewport(store.getState(), runtimeId, tabId),
    [store, runtimeId, tabId],
  );
  return { active, read };
}

function statusNotice(
  visible: boolean,
  reconnecting: boolean,
  navigating: boolean,
  sized: boolean | undefined,
  resize: PaneResize | undefined,
  fresh: boolean,
  role: PaneRole,
  quietFrameWait: boolean,
) {
  if (!visible) return NOTICES.hidden;
  if (reconnecting) return NOTICES.reconnecting;
  if (navigating) return NOTICES.navigating;
  if (sized === false) return NOTICES.noRoom;
  if (resize?.blocked === "tab_busy") return NOTICES.tabBusy;
  if (resize?.blocked === "busy") return NOTICES.busy;
  if (resize?.kind === "resize") return NOTICES.resizing;
  if (!fresh) {
    if (role === "claiming") return NOTICES.claiming;
    if (resize?.kind === "reassert") return NOTICES.restoring;
    if (!quietFrameWait) return NOTICES.waiting;
  }
  return undefined;
}

function emptyNotice({
  active,
  visible,
  status,
  navigating,
  streamEnabled,
  sized,
  resize,
  reconnecting,
}: {
  active: boolean;
  visible: boolean;
  status: ProjectBrowserStatus | undefined;
  navigating: boolean;
  streamEnabled: boolean;
  sized: boolean | undefined;
  resize: PaneResize | undefined;
  reconnecting: boolean;
}) {
  if (!active) return NOTICES.background;
  if (!visible) return NOTICES.hidden;
  if (!status) return NOTICES.checking;
  if (navigating || !status.connected) return NOTICES.connecting;
  if (!streamEnabled) return NOTICES.firstFrame;
  if (sized === false) return NOTICES.noRoom;
  if (resize?.blocked === "tab_busy") return NOTICES.tabBusy;
  if (resize?.blocked === "busy") return NOTICES.busy;
  if (resize) return NOTICES.resizing;
  if (reconnecting) return NOTICES.reconnecting;
  return NOTICES.firstFrame;
}

function displayNotice(
  frame: DisplayedBrowserFrame | undefined,
  toolViewport: boolean,
) {
  if (frame?.display === "other_view") return NOTICES.otherView;
  if (frame?.display === "claiming") return NOTICES.claiming;
  if (frame?.display === "foreign") return NOTICES.foreign;
  return toolViewport ? NOTICES.toolViewportUnverified : NOTICES.unverified;
}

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
  const [viewerId] = useState(newBrowserViewerId);
  const [revision, refreshStream] = useState(0);
  const [input] = browserApi.useProjectBrowserInputMutation();
  const [inputError, setInputError] = useState<string>();
  const [inputHint, setInputHint] = useState<string>();
  const hintTimer = useRef<number>();
  const generation = useRef(0);
  const lifetime = useRef(0);
  const scopeAbort = useRef(new AbortController());
  const [ledger] = useState(() => new PointerPressLedger());
  const inputQueue = useRef(Promise.resolve());
  const waitingInputs = useRef<QueuedInput[]>([]);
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
  const abortScopes = useCallback(() => {
    scopeAbort.current.abort();
    scopeAbort.current = new AbortController();
  }, []);
  const cancelInput = useCallback(() => {
    generation.current += 1;
    abortScopes();
  }, [abortScopes]);
  const markClosed = useCallback(() => {
    cancelInput();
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
  }, [cancelInput, runtimeId, store, tabId]);

  const [role, setRole] = useState<PaneRole>("owner");
  const [ownership] = useState(() =>
    createPaneOwnership(
      (next) => {
        setRole(next);
        if (next !== "owner") cancelInput();
      },
      () => refreshStream((n) => n + 1),
    ),
  );
  useLayoutEffect(() => ownership.reset(), [ownership, runtimeId, tabId]);

  const toolViewport = useToolViewportOverride(store, runtimeId, tabId);
  const {
    slot,
    error: resizeError,
    pane,
    pending: resize,
    sized,
    reassert,
    claim: claimPane,
    acceptViewport,
    matchesDesired,
    refreshSpatialMapping,
    reconcileToolViewport,
  } = useBrowserViewport({
    enabled: streamEnabled,
    runtimeId,
    tabId,
    viewerId,
    ownership,
    onGone: markClosed,
    onInvalidate: cancelInput,
    status: statusFresh ? status : undefined,
  });
  const geometry = useRef<FrameGeometry>({
    ownership,
    acceptViewport,
    matchesDesired,
    reassert,
    toolOverride: toolViewport.read,
  });
  useLayoutEffect(() => {
    geometry.current = {
      ownership,
      acceptViewport,
      matchesDesired,
      reassert,
      toolOverride: toolViewport.read,
    };
  });
  const {
    frame,
    error: streamError,
    fresh,
    frameInterrupted,
    reconnecting,
    invalidateFrame,
    spatialInputEnabled,
    readSpatialEpoch,
    readSpatialHoldable,
    readDisplayOnlyEpoch,
    rejectSpatialProof,
    retryToolViewport,
    overrideFailure,
    overrideRetrying,
  } = useBrowserFrameStream({
    runtimeId: !closed ? runtimeId : undefined,
    tabId,
    viewerId,
    pane: streamEnabled ? pane : undefined,
    refresh: revision,
    geometry,
    onInvalidate: cancelInput,
    onGone: markClosed,
    reconcileToolViewport,
  });
  const unavailable = current?.health?.state === "unavailable";
  const stalled = current?.health?.state === "stalled";
  const frameTargetReady =
    streamEnabled &&
    statusFresh &&
    !navigating &&
    Boolean(pane) &&
    !unavailable &&
    resize?.kind !== "resize";
  const frameInputHoldable = frameTargetReady && frame?.spatial_input === true;
  const frameInputEnabled = frameTargetReady && fresh;
  const keepInputFocus =
    frameTargetReady && role === "owner" && frameInterrupted;
  const [showFrameWait, setShowFrameWait] = useState(false);
  useLayoutEffect(() => {
    setShowFrameWait(false);
    if (!frameInterrupted) return;
    const timer = window.setTimeout(
      () => setShowFrameWait(true),
      FRAME_WAIT_NOTICE_MS,
    );
    return () => window.clearTimeout(timer);
  }, [frameInterrupted]);
  const spatialFrame = useRef({ readSpatialEpoch, frame });
  spatialFrame.current = { readSpatialEpoch, frame };
  useLayoutEffect(
    () => cancelInput,
    [cancelInput, streamEnabled, statusFresh, frame?.url],
  );
  const showInputHint = useCallback((hint: string) => {
    window.clearTimeout(hintTimer.current);
    setInputHint(hint);
    hintTimer.current = window.setTimeout(
      () => setInputHint(undefined),
      INPUT_HINT_MS,
    );
  }, []);
  useLayoutEffect(() => () => window.clearTimeout(hintTimer.current), []);

  const stallReason = current?.stallReason;
  const unavailableEpoch = unavailable
    ? current.health?.connection_epoch
    : undefined;
  useLayoutEffect(() => {
    if (stallReason && !closed) setInputError(undefined);
  }, [closed, runtimeId, tabId, stallReason]);
  useLayoutEffect(() => {
    if (unavailableEpoch !== undefined && !closed) invalidateFrame();
  }, [closed, runtimeId, tabId, unavailableEpoch, invalidateFrame]);

  useLayoutEffect(
    () => () => {
      lifetime.current += 1;
      abortScopes();
    },
    [runtimeId, tabId, streamEnabled, navigating, abortScopes],
  );
  useLayoutEffect(() => () => ledger.clear(), [ledger, runtimeId, tabId]);
  useLayoutEffect(() => {
    setInputError(undefined);
    setInputHint(undefined);
  }, [runtimeId, tabId, closed]);

  const enqueue = useCallback(
    (item: {
      fence: ProjectBrowserInputFence;
      request?: ProjectBrowserInputRequest;
      pointer?: BrowserPointerInput;
      release?: boolean;
      task?: () => Promise<unknown>;
      scope?: BrowserInputScope;
    }): Promise<BrowserInputOutcome> => {
      const { fence, request, pointer, release = false, scope } = item;
      const readTarget = () =>
        selectProjectTabInput(store.getState(), fence.runtime_id, fence.tab_id);
      const enqueued = readTarget()?.health;
      const spatial =
        pointer !== undefined ||
        request?.kind === "click" ||
        request?.kind === "wheel" ||
        request?.kind === "pointer";
      const spatialEpoch = spatial ? readSpatialEpoch() : undefined;
      const holdable = spatial && !release && !item.task && frameInputHoldable;
      const unsent = () => {
        if (pointer) ledger.unsent(pointer.samples);
        if (release) ledger.releaseAll();
        return Promise.resolve(DROPPED);
      };
      if (
        ownership.role() !== "owner" ||
        (!release &&
          ((!frameInputEnabled && !holdable) ||
            (spatial && spatialEpoch === undefined && !holdable) ||
            stalled ||
            (enqueued && enqueued.state !== "ready")))
      )
        return unsent();
      const mapped = spatialFrame.current.frame;
      const queuedItem: QueuedInput = {
        fence,
        request,
        pointer,
        release,
        task: item.task,
        epoch: scope?.epoch ?? generation.current,
        owner: scope?.owner ?? lifetime.current,
        spatialEpoch,
        ...(holdable && mapped
          ? {
              geometry: frameGeometry(mapped),
              holdUntil: performance.now() + SPATIAL_HOLD_MS,
            }
          : {}),
        enqueued,
      };
      const full = pendingInputs.current >= MAX_PENDING_INPUTS;
      const tail = waitingInputs.current[waitingInputs.current.length - 1] as
        | QueuedInput
        | undefined;
      if (
        tail?.done &&
        (coalesceWheel(tail, queuedItem) ||
          coalescePointer(tail, queuedItem, full))
      )
        return tail.done;
      if (full && !release) {
        setInputError(
          "Browser input queue is full. Wait for the page to catch up.",
        );
        return unsent();
      }
      pendingInputs.current += 1;
      const send = async (
        posted: ProjectBrowserInputRequest,
      ): Promise<BrowserInputOutcome> => {
        const receipt = await input({
          ...posted,
          viewer_id: viewerId,
        }).unwrap();
        return receipt.kind === "sent" &&
          receipt.default_prevented !== undefined
          ? { status: "sent", defaultPrevented: receipt.default_prevented }
          : { status: "sent" };
      };
      const spatialToken = (stale?: string) =>
        new Promise<{ epoch: number; revision: string } | undefined>(
          (resolve) => {
            const check = () => {
              const { readSpatialEpoch: read, frame: shown } =
                spatialFrame.current;
              const current = read();
              if (
                current !== undefined &&
                shown &&
                shown.spatial_revision !== stale &&
                !selectBrowserFrameRefreshing(store.getState(), tabId)
              ) {
                resolve(
                  frameGeometry(shown) === queuedItem.geometry
                    ? { epoch: current, revision: shown.spatial_revision }
                    : undefined,
                );
                return;
              }
              if (
                performance.now() >= (queuedItem.holdUntil ?? 0) ||
                queuedItem.epoch !== generation.current ||
                queuedItem.owner !== lifetime.current ||
                document.visibilityState === "hidden"
              ) {
                resolve(undefined);
                return;
              }
              window.setTimeout(check, 16);
            };
            check();
          },
        );
      const deliver = async (): Promise<BrowserInputOutcome> => {
        const waiting = waitingInputs.current.indexOf(queuedItem);
        if (waiting >= 0) waitingInputs.current.splice(waiting, 1);
        if (release) ledger.releaseAll();
        const { epoch, owner } = queuedItem;
        const queued = queuedItem.request;
        const samples = queuedItem.pointer;
        let events: LedgerEvent[] = [];
        let sentEvents = 0;
        let held: { epoch: number; revision: string } | undefined;
        try {
          if (queuedItem.geometry !== undefined) {
            held = await spatialToken();
            if (!held) {
              if (samples) ledger.unsent(samples.samples);
              if (
                !samples ||
                samples.samples.some((sample) => sample.phase === "down")
              )
                showInputHint(NOTICES.staleFrame);
              return DROPPED;
            }
          }
          const resend = async <T>(attempt: () => Promise<T>): Promise<T> => {
            for (;;) {
              try {
                return await attempt();
              } catch (error) {
                if (!held || !isProjectBrowserStaleFrame(error)) throw error;
                const next = await spatialToken(held.revision);
                if (!next) throw error;
                held = next;
              }
            }
          };
          const state = store.getState();
          const snapshot = selectProjectBrowserStatus(state);
          const target = readTarget();
          const health = target?.health;
          const lastBlocked = target?.lastBlocked;
          const targetGone =
            target?.closed === true ||
            !selectBrowserStatusFresh(state) ||
            selectBrowserFrameRefreshing(state, tabId) ||
            !snapshot?.connected ||
            snapshot.runtime_id !== fence.runtime_id ||
            fence.tab_id !== tabId ||
            !snapshot.tabs.some((entry) => entry.tab_id === fence.tab_id);
          if (
            ownership.role() !== "owner" ||
            targetGone ||
            (!release &&
              (owner !== lifetime.current ||
                epoch !== generation.current ||
                (spatial &&
                  (held ? held.epoch : spatialEpoch) !==
                    spatialFrame.current.readSpatialEpoch()) ||
                (health !== undefined && health.state !== "ready") ||
                (lastBlocked !== undefined &&
                  isProjectBrowserInputNewer(
                    lastBlocked,
                    queuedItem.enqueued,
                  )) ||
                document.visibilityState === "hidden"))
          ) {
            if (samples) ledger.unsent(samples.samples);
            return DROPPED;
          }
          let outcome: BrowserInputOutcome = { status: "sent" };
          if (queuedItem.task) await queuedItem.task();
          else if (samples !== undefined || release) {
            events = ledger.reconcile(
              samples?.samples ?? [],
              Math.round(performance.now()),
            );
            if (events.length === 0) return DROPPED;
            for (
              ;
              sentEvents < events.length;
              sentEvents += PROJECT_BROWSER_POINTER_EVENTS_MAX
            ) {
              const chunk = events.slice(
                sentEvents,
                sentEvents + PROJECT_BROWSER_POINTER_EVENTS_MAX,
              );
              await resend(() => {
                const revision = held?.revision ?? samples?.spatial_revision;
                return send({
                  ...fence,
                  kind: "pointer",
                  ...(!release && revision
                    ? { spatial_revision: revision }
                    : {}),
                  modifiers: samples?.modifiers ?? [],
                  events: chunk.map(ledgerWireEvent),
                });
              });
              ledger.settle(chunk, "sent");
            }
          } else if (queued)
            outcome = await resend(() =>
              send(
                held && (queued.kind === "click" || queued.kind === "wheel")
                  ? { ...queued, spatial_revision: held.revision }
                  : queued,
              ),
            );
          const latest = readTarget()?.health;
          if (
            epoch === generation.current &&
            (!latest || latest.state === "ready")
          )
            setInputError(undefined);
          return outcome;
        } catch (error) {
          const refused = isProjectBrowserInputRefused(error);
          const outcome = refused ? REFUSED : FAILED;
          if (events.length > 0) {
            const failed = events.slice(
              sentEvents,
              sentEvents + PROJECT_BROWSER_POINTER_EVENTS_MAX,
            );
            ledger.settle(failed, refused ? "refused" : "failed");
            ledger.settle(
              events.slice(sentEvents + PROJECT_BROWSER_POINTER_EVENTS_MAX),
              "refused",
            );
          }
          if (release) {
            if (isProjectBrowserTabGone(error)) markClosed();
            return outcome;
          }
          if (projectBrowserInputStall(error, fence)) return outcome;
          // A navigation paint can invalidate queued input before the triggering click responds.
          if (
            owner !== lifetime.current ||
            document.visibilityState === "hidden"
          )
            return outcome;
          if (
            spatial &&
            isProjectBrowserConflict(error) &&
            !isProjectBrowserStaleFrame(error) &&
            projectBrowserErrorMessage(error) === STALE_SPATIAL_INPUT
          ) {
            if (spatialEpoch === readSpatialEpoch()) {
              setInputError(STALE_SPATIAL_INPUT);
              rejectSpatialProof();
            }
            return outcome;
          }
          const refusal = isProjectBrowserStaleFrame(error)
            ? NOTICES.staleFrame
            : isProjectBrowserCapturePending(error)
              ? NOTICES.capturePending
              : undefined;
          const hoverOnly =
            events.length > 0 &&
            events.every((event) => event.phase === "move");
          if (
            hoverOnly &&
            (refusal !== undefined || isProjectBrowserTabBusy(error))
          )
            return outcome;
          if (refusal) {
            showInputHint(refusal);
            return outcome;
          }
          cancelInput();
          if (isProjectBrowserTabGone(error)) markClosed();
          else if (isProjectBrowserTabBusy(error))
            showInputHint(NOTICES.inputBusy);
          else {
            setInputError(projectBrowserErrorMessage(error));
            if (!isProjectBrowserInputShutdown(error)) invalidateFrame();
          }
          return outcome;
        } finally {
          pendingInputs.current -= 1;
        }
      };
      const done = inputQueue.current.then(deliver);
      queuedItem.done = done;
      waitingInputs.current.push(queuedItem);
      inputQueue.current = done.then(
        () => undefined,
        () => undefined,
      );
      return done;
    },
    [
      frameInputEnabled,
      frameInputHoldable,
      readSpatialEpoch,
      stalled,
      input,
      tabId,
      viewerId,
      markClosed,
      cancelInput,
      ownership,
      ledger,
      invalidateFrame,
      rejectSpatialProof,
      showInputHint,
      store,
    ],
  );

  const sendInput = useCallback(
    (request: BrowserInput) => {
      const fence = { runtime_id: request.runtime_id, tab_id: request.tab_id };
      if (request.kind === "pointer_samples")
        return enqueue({ fence, pointer: request });
      if (request.kind === "pointer_release")
        return enqueue({ fence, release: true });
      return enqueue({ fence, request });
    },
    [enqueue],
  );

  const latestFrame = useRef<DisplayedBrowserFrame>();
  const latestRuntime = useRef(runtimeId);
  latestRuntime.current = runtimeId;
  const endpointKey = useCallback(() => {
    const state = store.getState();
    return JSON.stringify([
      buildApiUrlFromState(state, BROWSER_PROJECT_INPUT),
      state.config.apiKey ?? null,
    ]);
  }, [store]);
  const scopes = useMemo<BrowserInputScopes>(
    () => ({
      capture: () => {
        const frame = latestFrame.current;
        const runtime = latestRuntime.current;
        if (!runtime || !frame || ownership.role() !== "owner") return;
        return {
          fence: { runtime_id: runtime, tab_id: tabId },
          epoch: generation.current,
          owner: lifetime.current,
          endpoint: endpointKey(),
          document: documentKey(frame),
          spatialRevision: frame.spatial_revision,
          signal: scopeAbort.current.signal,
        };
      },
      current: (scope) =>
        !scope.signal.aborted &&
        scope.epoch === generation.current &&
        scope.owner === lifetime.current &&
        scope.fence.runtime_id === latestRuntime.current &&
        scope.fence.tab_id === tabId &&
        scope.endpoint === endpointKey() &&
        scope.document === documentKey(latestFrame.current) &&
        document.visibilityState !== "hidden",
      schedule: <T>(scope: BrowserInputScope, task: () => Promise<T>) => {
        let result: T | undefined;
        return enqueue({
          fence: scope.fence,
          scope,
          task: async () => {
            result = await task();
          },
        }).then((outcome) => (outcome.status === "sent" ? result : undefined));
      },
    }),
    [enqueue, endpointKey, ownership, tabId],
  );
  const platform = useMemo(() => browserKeyPlatform(), []);
  const inputFence = useMemo(
    () => (runtimeId ? { runtime_id: runtimeId, tab_id: tabId } : undefined),
    [runtimeId, tabId],
  );
  const clipboard = useClipboardBridge({
    scopes,
    platform,
    onError: showInputHint,
  });
  const editableActions = useEditableActions({
    fence: inputFence,
    clipboard,
    platform,
    sendInput,
  });

  const invalidate = useCallback(async () => {
    cancelInput();
    const epoch = generation.current;
    setInputError(undefined);
    await inputQueue.current;
    return (
      epoch === generation.current && document.visibilityState !== "hidden"
    );
  }, [cancelInput]);

  useEffect(() => {
    if (!streamEnabled || !runtimeId) return;
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      const state = store.getState();
      releaseProjectBrowserViewer(
        buildApiUrlFromState(state, BROWSER_PROJECT_VIEWER_RELEASE),
        state.config.apiKey,
        { runtime_id: runtimeId, tab_id: tabId, viewer_id: viewerId },
      );
    };
    window.addEventListener("pagehide", release);
    return () => {
      window.removeEventListener("pagehide", release);
      release();
    };
  }, [streamEnabled, runtimeId, store, tabId, viewerId]);

  const listedFrame =
    !closed && frame?.runtime_id === runtimeId && frame?.tab_id === tabId
      ? frame
      : undefined;
  useLayoutEffect(() => {
    if (listedFrame?.promote !== undefined)
      ownership.presented(listedFrame.promote, listedFrame.owner_epoch);
  }, [listedFrame, ownership]);
  const shownFrame = useMemo(() => {
    if (!listedFrame) return undefined;
    const display =
      role === "other"
        ? "other_view"
        : role === "claiming"
          ? "claiming"
          : listedFrame.display;
    return display === listedFrame.display
      ? listedFrame
      : { ...listedFrame, display, spatial_input: false };
  }, [listedFrame, role]);
  latestFrame.current = shownFrame;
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
    if (!frameInputEnabled || !runtimeId || ownership.role() !== "owner")
      return;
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
  const streamReconnecting =
    reconnecting || !statusFresh || observed?.connected === false;
  useLayoutEffect(() => {
    if (!frameInputEnabled || !shownFrame || !ledger.owed) return;
    void sendInput({
      runtime_id: shownFrame.runtime_id,
      tab_id: shownFrame.tab_id,
      kind: "pointer_samples",
      ...(shownFrame.spatial_revision
        ? { spatial_revision: shownFrame.spatial_revision }
        : {}),
      modifiers: [],
      samples: [],
    });
  }, [frameInputEnabled, readSpatialEpoch, shownFrame, ledger, sendInput]);
  return {
    slot,
    frame: shownFrame,
    closed,
    error:
      inputError ??
      streamError ??
      resizeError ??
      (unavailable ? "Browser input connection was lost" : undefined),
    notice: statusNotice(
      visible,
      streamReconnecting,
      navigating,
      sized,
      resize,
      fresh,
      role,
      frameInterrupted && !showFrameWait,
    ),
    emptyNotice: emptyNotice({
      active,
      visible,
      status,
      navigating,
      streamEnabled,
      sized,
      resize,
      reconnecting: streamReconnecting,
    }),
    displayNotice: displayNotice(shownFrame, toolViewport.active),
    toolViewportNotice:
      toolViewport.active && !closed ? NOTICES.toolViewport : undefined,
    inputHint,
    sendInput,
    claimPane,
    invalidate,
    navigationSucceeded,
    markClosed,
    frameInputEnabled,
    keepInputFocus,
    frameInputHoldable,
    spatialInputEnabled:
      spatialInputEnabled && shownFrame?.spatial_input !== false,
    readSpatialEpoch,
    readSpatialHoldable,
    recoverSpatialInput,
    viewportRetry,
    inputStallReason: stalled ? stallReason : undefined,
    inputNotices: current,
    runtimeId,
    viewerId,
    clipboard,
    editableActions,
    statusFresh,
    reconnecting: streamReconnecting,
  };
}
