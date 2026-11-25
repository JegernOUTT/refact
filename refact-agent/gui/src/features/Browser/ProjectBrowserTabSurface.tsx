import { ArrowLeft, ArrowRight, Globe, RotateCw } from "lucide-react";
import { useId, useLayoutEffect, useState } from "react";
import { Button, FieldText, Icon, IconButton } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  browserApi,
  isProjectBrowserTabGone,
  projectBrowserErrorMessage,
  type ProjectBrowserInputHealth,
  type ProjectBrowserNavigateRequest,
} from "../../services/refact/browser";
import { usePaneSurfaceActive } from "../Workspace/PaneHeaderContext";
import { makeBrowserTabSurfaceKey } from "../Workspace/surfaceKey";
import { closeTab, selectBrowserViewOwners } from "../Workspace/workspaceSlice";
import { browserAddress } from "./browserAddress";
import { BrowserTabFrame } from "./BrowserTabFrame";
import { projectBrowserInputNoticesAnnounced } from "./browserSlice";
import {
  selectBrowserShowInProgress,
  selectBrowserTabAwaitingStatus,
} from "./browserViews";
import { useBrowserTabFrame } from "./useBrowserTabFrame";
import { useProjectBrowserProjection } from "./useProjectBrowserStatus";
import { useProjectBrowserTabActions } from "./useProjectBrowserTabActions";
import styles from "./ProjectBrowserTabSurface.module.css";

const NAVIGATION_OPS = [
  ["back", "Back", ArrowLeft],
  ["forward", "Forward", ArrowRight],
  ["reload", "Reload", RotateCw],
] as const;

export function ProjectBrowserTabSurface({ tabId }: { tabId: string }) {
  const dispatch = useAppDispatch();
  const active = usePaneSurfaceActive();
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
  const [navigate] = browserApi.useProjectBrowserNavigateMutation();
  const [address, setAddress] = useState<string>();
  const [busy, setBusy] = useState(false);
  const view = useBrowserTabFrame(tabId, status, active, awaitingStatus, busy);
  const inputStatusId = useId();
  const spatialNoticeId = useId();
  const { inputNotices, runtimeId } = view;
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

  const run = async (request: ProjectBrowserNavigateRequest) => {
    if (disabled || !live) return;
    setBusy(true);
    setCommandError(undefined);
    try {
      if (!(await view.invalidate())) return;
      await navigate(request).unwrap();
      view.navigationSucceeded();
      setAddress(undefined);
    } catch (cause) {
      if (isProjectBrowserTabGone(cause)) view.markClosed();
      else setCommandError(projectBrowserErrorMessage(cause));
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

  return (
    <section
      className={styles.surface}
      aria-label="Browser tab"
      data-browser-tab-id={tabId}
      data-spatial-input={view.frameInputEnabled && view.spatialInputEnabled}
    >
      {live && (
        <form
          className={styles.navigation}
          aria-label="Browser navigation"
          onSubmit={(event) => {
            event.preventDefault();
            const url = browserAddress(address ?? currentUrl);
            if (url) void run({ url, tab_id: tabId });
            else
              setCommandError(
                "Enter a web address such as example.com or http://localhost:8000, without credentials.",
              );
          }}
        >
          {NAVIGATION_OPS.map(([op, label, Icon]) => (
            <IconButton
              key={op}
              type="button"
              size="sm"
              variant="ghost"
              aria-label={label}
              title={label}
              icon={Icon}
              disabled={disabled}
              onClick={() => void run({ op, tab_id: tabId })}
            />
          ))}
          <FieldText
            className={styles.address}
            aria-label="Address"
            placeholder="Enter a URL"
            value={address ?? currentUrl}
            disabled={disabled}
            onChange={(value) => {
              setAddress(value);
              setCommandError(undefined);
            }}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                setAddress(undefined);
                setCommandError(undefined);
              }
            }}
          />
          <Button type="submit" size="sm" variant="soft" disabled={disabled}>
            Go
          </Button>
        </form>
      )}
      <div className={styles.content} ref={view.content}>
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
          {view.frame &&
            !view.closed &&
            !shownError &&
            !view.frameInputEnabled &&
            active && (
              <div role="status" className={styles.notice}>
                {view.reconnecting
                  ? "Reconnecting to browser…"
                  : "Waiting for a fresh browser frame…"}
              </div>
            )}
          {showSpatialNotice && (
            <div id={spatialNoticeId} className={styles.spatialNotice}>
              Browser geometry is not yet verified. Clicking and scrolling are
              unavailable for this frame.
            </div>
          )}
          <div id={inputStatusId} role="status" aria-live="polite">
            {!view.closed &&
              active &&
              (view.inputStallReason ? (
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
            inputPaused={Boolean(view.inputStallReason)}
            inputStatusId={inputDescription || undefined}
            readSpatialEpoch={view.readSpatialEpoch}
            onRecoverSpatialInput={view.recoverSpatialInput}
            onInput={view.sendInput}
          />
        ) : (
          <div className={styles.message}>
            <Icon icon={Globe} size="lg" tone="muted" />
            {!status ? (
              <p role="status">Checking project browser…</p>
            ) : (
              <p role="status">
                {busy || !status.connected
                  ? "Connecting to browser…"
                  : "Waiting for a browser frame…"}
              </p>
            )}
          </div>
        )}
      </div>
    </section>
  );
}
