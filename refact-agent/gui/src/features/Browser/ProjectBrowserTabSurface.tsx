import { Globe } from "lucide-react";
import { useId, useLayoutEffect, useState } from "react";
import { Button, Icon } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  isProjectBrowserTabGone,
  type ProjectBrowserInputHealth,
} from "../../services/refact/browser";
import { browserShellErrorMessage } from "../../services/refact/browserShellApi";
import { usePaneSurfaceActive } from "../Workspace/PaneHeaderContext";
import { makeBrowserTabSurfaceKey } from "../Workspace/surfaceKey";
import { closeTab, selectBrowserViewOwners } from "../Workspace/workspaceSlice";
import { BrowserTabFrame } from "./BrowserTabFrame";
import { projectBrowserInputNoticesAnnounced } from "./browserSlice";
import {
  selectBrowserShowInProgress,
  selectBrowserTabAwaitingStatus,
} from "./browserViews";
import { BrowserShell } from "./shell/BrowserShell";
import { useShellCommandBus } from "./shell/shellCommands";
import type { ShellNavigationRunner } from "./shell/types";
import { selectShellPending } from "./shell/browserShellSlice";
import { useBrowserShellEvents } from "./shell/useBrowserShellEvents";
import { useLiveStreamSlot } from "./liveStreamBudget";
import { useBrowserTabFrame } from "./useBrowserTabFrame";
import { useProjectBrowserProjection } from "./useProjectBrowserStatus";
import { useProjectBrowserTabActions } from "./useProjectBrowserTabActions";
import styles from "./ProjectBrowserTabSurface.module.css";

export function ProjectBrowserTabSurface({ tabId }: { tabId: string }) {
  const dispatch = useAppDispatch();
  const active = usePaneSurfaceActive();
  useBrowserShellEvents();
  const { status, error } = useProjectBrowserProjection();
  const awaitingStatus = useAppSelector((state) =>
    selectBrowserTabAwaitingStatus(state, tabId),
  );
  const ownerChatId = useAppSelector(
    (state) => selectBrowserViewOwners(state)[tabId] as string | undefined,
  );
  const showing = useAppSelector((state) =>
    ownerChatId ? selectBrowserShowInProgress(state, ownerChatId) : false,
  );
  const actions = useProjectBrowserTabActions();
  const commands = useShellCommandBus();
  const [busy, setBusy] = useState(false);
  const stream = useLiveStreamSlot(active, commands, tabId);
  const view = useBrowserTabFrame(
    tabId,
    status,
    active && stream.live,
    awaitingStatus,
    busy,
  );
  const inputStatusId = useId();
  const spatialNoticeId = useId();
  const { inputNotices, runtimeId } = view;
  const dialogPending = useAppSelector(
    (state) => selectShellPending(state, runtimeId, tabId).dialog !== null,
  );
  const { recovery, recoveryAnnounced, warningEpisode, warningAnnounced } =
    inputNotices ?? {};
  const warning = warningEpisode?.last_error?.detail;
  const announceInput = active && !view.closed && Boolean(runtimeId);
  const [liveRecovery, setLiveRecovery] = useState<ProjectBrowserInputHealth>();
  const [liveWarning, setLiveWarning] = useState<ProjectBrowserInputHealth>();
  useLayoutEffect(() => {
    if (!announceInput || !runtimeId) {
      setLiveRecovery(undefined);
      setLiveWarning(undefined);
      return;
    }
    const newRecovery = recoveryAnnounced ? undefined : recovery;
    const newWarning = warningAnnounced ? undefined : warningEpisode;
    if (!newRecovery && !newWarning) return;
    if (newRecovery) setLiveRecovery(newRecovery);
    if (newWarning) setLiveWarning(newWarning);
    dispatch(
      projectBrowserInputNoticesAnnounced({
        runtime_id: runtimeId,
        tab_id: tabId,
        recovery: newRecovery,
        warning: newWarning,
      }),
    );
  }, [
    announceInput,
    dispatch,
    recovery,
    recoveryAnnounced,
    runtimeId,
    tabId,
    warningAnnounced,
    warningEpisode,
  ]);
  const warningIsLive =
    warningEpisode !== undefined && liveWarning === warningEpisode;
  const showRecovery = recovery !== undefined && liveRecovery === recovery;
  const [commandError, setCommandError] = useState<string>();
  const tab = status?.tabs.find((item) => item.tab_id === tabId);
  const live = status?.connected === true && Boolean(tab) && !view.closed;
  const disabled = busy || status?.busy === true || !view.statusFresh;
  const currentUrl = view.frame?.url ?? tab?.url ?? "";

  const run: ShellNavigationRunner = async (perform) => {
    if (disabled || !live) return false;
    setBusy(true);
    setCommandError(undefined);
    try {
      if (!(await view.invalidate())) return false;
      await perform();
      view.navigationSucceeded();
      commands.signal("navigated");
      return true;
    } catch (cause) {
      if (isProjectBrowserTabGone(cause)) view.markClosed();
      else setCommandError(browserShellErrorMessage(cause));
      return false;
    } finally {
      setBusy(false);
    }
  };

  const shownError = commandError ?? view.error ?? error;
  const showSpatialNotice =
    active && view.frame && view.frameInputEnabled && !view.spatialInputEnabled;
  const inputDescription = [
    view.inputStallReason ? inputStatusId : undefined,
    showSpatialNotice ? spatialNoticeId : undefined,
  ]
    .filter(Boolean)
    .join(" ");

  const feedback = (
    <div className={styles.feedback}>
      {shownError && !view.closed && (
        <div className={styles.error} role="alert">
          {shownError}
          {active && view.viewportRetry && (
            <div>
              <Button
                type="button"
                size="sm"
                variant="soft"
                disabled={view.viewportRetry.disabled}
                onClick={view.viewportRetry.retry}
              >
                Retry browser viewport
              </Button>
            </div>
          )}
        </div>
      )}
      {stream.paused && !view.closed && (
        <Button
          variant="soft"
          size="sm"
          className={styles.resume}
          onClick={stream.resume}
        >
          Paused - click to resume
        </Button>
      )}
      {view.frame &&
        !view.closed &&
        !shownError &&
        active &&
        !stream.paused &&
        !dialogPending &&
        view.notice && (
          <div role="status" className={styles.notice}>
            {view.notice}
          </div>
        )}
      {showSpatialNotice && (
        <div id={spatialNoticeId} className={styles.spatialNotice}>
          {view.displayNotice}
        </div>
      )}
      {active && view.toolViewportNotice && (
        <div role="status" className={styles.viewportNotice}>
          {view.toolViewportNotice}
        </div>
      )}
      {active && view.inputHint && !view.closed && (
        <div role="status" className={styles.notice}>
          {view.inputHint}
        </div>
      )}
      <div id={inputStatusId} role="status" aria-live="polite">
        {!view.closed &&
          active &&
          (view.inputStallReason && !dialogPending ? (
            <div className={styles.inputNotice}>
              <strong>
                {view.inputStallReason === "backlog"
                  ? "Waiting for the page to catch up"
                  : "Page not responding to input"}
              </strong>
              <div>
                New input is paused. Earlier input may still take effect.
              </div>
            </div>
          ) : showRecovery ? (
            <span className={styles.srOnly}>Page input resumed.</span>
          ) : null)}
      </div>
      <div role="status" aria-live="polite">
        {announceInput && warningIsLive && warning && (
          <div
            className={styles.inputNotice}
            key={warningEpisode.connection_epoch}
          >
            {warning}
          </div>
        )}
      </div>
      {announceInput && !warningIsLive && warning && (
        <div className={styles.inputNotice}>{warning}</div>
      )}
    </div>
  );

  return (
    <section
      className={styles.surface}
      aria-label="Browser tab"
      data-browser-tab-id={tabId}
      data-spatial-input={view.frameInputEnabled && view.spatialInputEnabled}
    >
      <BrowserShell
        tabId={tabId}
        runtimeId={runtimeId ?? null}
        url={currentUrl}
        live={live}
        disabled={disabled}
        run={run}
        onError={setCommandError}
        commands={commands}
        notices={feedback}
        toolViewportOverride={Boolean(view.toolViewportNotice)}
        editableActions={view.editableActions}
      >
        <div className={styles.content}>
          <div className={styles.paneSlot} ref={view.slot} aria-hidden="true" />
          {view.closed ? (
            <div className={styles.message}>
              <Icon icon={Globe} size="lg" tone="muted" />
              <h2>This browser tab is closed</h2>
              <p className={styles.muted}>
                Reopen a browser tab from the Browser rail.
              </p>
              {actions.error && <p role="alert">{actions.error}</p>}
              <div className={styles.actions}>
                {ownerChatId && (
                  <Button
                    variant="primary"
                    loading={actions.pending}
                    disabled={actions.pending || showing}
                    onClick={() => void actions.showBrowserForChat(ownerChatId)}
                  >
                    Open browser for this chat
                  </Button>
                )}
                <Button
                  variant="soft"
                  onClick={() =>
                    dispatch(closeTab(makeBrowserTabSurfaceKey(tabId)))
                  }
                >
                  Close view
                </Button>
              </div>
            </div>
          ) : view.frame ? (
            <BrowserTabFrame
              frame={view.frame}
              disabled={!view.frameInputEnabled}
              keepInputFocus={view.keepInputFocus}
              holdable={view.frameInputHoldable}
              readSpatialHoldable={view.readSpatialHoldable}
              inputPaused={Boolean(view.inputStallReason)}
              inputStatusId={inputDescription || undefined}
              readSpatialEpoch={view.readSpatialEpoch}
              onRecoverSpatialInput={view.recoverSpatialInput}
              onInput={view.sendInput}
              onClaim={view.claimPane}
              onContextMenu={(request) =>
                commands.dispatch("contextMenu", {
                  ...request,
                  viewer_id: view.viewerId,
                })
              }
              clipboard={view.clipboard}
            />
          ) : (
            <div className={styles.message}>
              <Icon icon={Globe} size="lg" tone="muted" />
              <p role="status">{view.emptyNotice}</p>
            </div>
          )}
        </div>
      </BrowserShell>
    </section>
  );
}
