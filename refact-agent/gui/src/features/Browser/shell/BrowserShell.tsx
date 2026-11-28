import classNames from "classnames";
import type { ReactNode } from "react";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { AddressBar } from "./AddressBar";
import { AuthPrompt } from "./AuthPrompt";
import { BrowserMenu } from "./BrowserMenu";
import { selectShellPending } from "./browserShellSlice";
import { ContextMenu } from "./ContextMenu";
import type { EditableActions } from "./contextMenuItems";
import { DownloadsButton } from "./DownloadsButton";
import { FindBar } from "./FindBar";
import { FollowAgentToggle } from "./FollowAgentToggle";
import { LoadingBar } from "./LoadingBar";
import { NavControls } from "./NavControls";
import { NewTabButton } from "./NewTabButton";
import { PageDialogs } from "./PageDialogs";
import { SecurityIndicator } from "./SecurityIndicator";
import { ShellCommandsContext, type ShellCommandBus } from "./shellCommands";
import { ShellInfoBars } from "./ShellInfoBars";
import { TabModal } from "./TabModal";
import type { ShellNavigationRunner } from "./types";
import { showBrowserTabInNewWindow } from "./useBrowserTabCommands";
import { useShellShortcuts } from "./useShellShortcuts";
import { ZoomControl } from "./ZoomControl";
import styles from "./BrowserShell.module.css";

export type BrowserShellProps = {
  tabId: string;
  runtimeId: string | null;
  url: string;
  live: boolean;
  disabled: boolean;
  run: ShellNavigationRunner;
  onError: (message: string | undefined) => void;
  commands: ShellCommandBus;
  notices?: ReactNode;
  toolViewportOverride?: boolean;
  editableActions?: EditableActions;
  children: ReactNode;
};

export function BrowserShell({
  tabId,
  runtimeId,
  url,
  live,
  disabled,
  run,
  onError,
  commands,
  notices,
  toolViewportOverride = false,
  editableActions,
  children,
}: BrowserShellProps) {
  const dispatch = useAppDispatch();
  const pending = useAppSelector((state) =>
    selectShellPending(state, runtimeId, tabId),
  );
  const tab = { runtimeId, tabId };
  const modal =
    runtimeId && pending.dialog ? (
      <PageDialogs
        runtimeId={runtimeId}
        tabId={tabId}
        dialog={pending.dialog}
      />
    ) : runtimeId && pending.auth ? (
      <AuthPrompt runtimeId={runtimeId} tabId={tabId} auth={pending.auth} />
    ) : null;
  const userActivity = () => commands.signal("userActivity");
  const onShortcutKeyDown = useShellShortcuts(commands);

  return (
    <ShellCommandsContext.Provider value={commands}>
      <div
        className={styles.shell}
        data-browser-shell=""
        onPointerDownCapture={userActivity}
        onKeyDownCapture={userActivity}
        onWheelCapture={userActivity}
        onKeyDown={onShortcutKeyDown}
      >
        {live && (
          <div className={styles.toolbarFrame}>
            <div
              className={styles.toolbar}
              role="toolbar"
              aria-label="Browser toolbar"
            >
              <div className={styles.nav}>
                <NavControls {...tab} disabled={disabled} run={run} />
              </div>
              <div className={styles.address}>
                <AddressBar
                  {...tab}
                  url={url}
                  disabled={disabled}
                  run={run}
                  onError={onError}
                  leading={<SecurityIndicator {...tab} />}
                  trailing={
                    <ZoomControl
                      {...tab}
                      toolViewportOverride={toolViewportOverride}
                    />
                  }
                />
              </div>
              <div
                className={classNames(
                  styles.slot,
                  styles.secondary,
                  styles.downloadsSlot,
                )}
              >
                <DownloadsButton {...tab} />
              </div>
              <div className={classNames(styles.slot, styles.followSlot)}>
                <FollowAgentToggle {...tab} />
              </div>
              <div className={styles.slot}>
                <BrowserMenu {...tab} disabled={disabled} />
              </div>
              <div className={styles.progress}>
                <LoadingBar {...tab} />
              </div>
            </div>
          </div>
        )}
        <NewTabButton {...tab} />
        <div className={styles.content}>
          {children}
          <div className={styles.overlay}>
            {live && <FindBar {...tab} />}
            {live && <ShellInfoBars {...tab} />}
            {notices}
          </div>
          {live && (
            <>
              <TabModal
                open={modal !== null}
                label={pending.dialog ? "Page dialog" : "Sign in"}
              >
                {modal}
              </TabModal>
              <ContextMenu
                {...tab}
                run={run}
                onError={onError}
                editableActions={editableActions}
                openInNewWindow={(newTabId, chatId) => {
                  dispatch(
                    showBrowserTabInNewWindow({
                      chatId,
                      tabId: newTabId,
                      besideTabId: tabId,
                    }),
                  );
                }}
              />
            </>
          )}
        </div>
      </div>
    </ShellCommandsContext.Provider>
  );
}
