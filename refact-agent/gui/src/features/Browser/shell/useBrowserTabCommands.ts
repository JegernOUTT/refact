import { useCallback, useState } from "react";
import { useStore } from "react-redux";
import type { AppDispatch, AppStore, RootState } from "../../../app/store";
import { useCopyToClipboard } from "../../../hooks/useCopyToClipboard";
import { browserApi } from "../../../services/refact/browser";
import {
  browserShellError,
  browserShellErrorMessage,
  isShellTabGone,
} from "../../../services/refact/browserShellApi";
import {
  tabsApi,
  type BrowserTabAccess,
} from "../../../services/refact/browserShell/tabs";
import { setInformation } from "../../Errors/informationSlice";
import {
  isValidBrowserTabId,
  makeBrowserTabSurfaceKey,
} from "../../Workspace/surfaceKey";
import {
  canInsertBrowserTab,
  closeTab,
  insertBrowserTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  splitPaneWithSurface,
  type BrowserTabPlacement,
  type BrowserWindow,
} from "../../Workspace/workspaceSlice";
import {
  BROWSER_VIEW_CAP_NOTICE,
  browserTabCloseFinished,
  browserTabCloseStarted,
  selectBrowserAgentRecentlyActive,
  selectProjectBrowserStatus,
} from "../browserViews";
import { selectShellRuntimeId, selectShellTab } from "./browserShellSlice";

export const NEW_TAB_MISSING =
  "The browser did not report the new tab, so it could not be shown.";
export const NOTHING_TO_REOPEN = "There is no recently closed tab to reopen.";
export const NEW_WINDOW_CAP_NOTICE =
  "The workspace has too many panes for another browser window, so the tab opened in this window.";

/** How long a closing tab gets to disappear or raise its leave-page prompt. */
export const CLOSE_SETTLE_MS = 5_000;
/** How long a bulk close waits for the user to answer a leave-page prompt. */
export const LEAVE_PROMPT_ANSWER_MS = 10 * 60_000;

const useAppStore = useStore.withTypes<AppStore>();

const tabGone = (
  state: RootState,
  runtimeId: string | null | undefined,
  tabId: string,
): boolean =>
  runtimeId && selectShellRuntimeId(state) === runtimeId
    ? !selectShellTab(state, runtimeId, tabId)
    : !selectProjectBrowserStatus(state)?.tabs.some(
        (tab) => tab.tab_id === tabId,
      );

const leavePromptPending = (
  state: RootState,
  runtimeId: string | null | undefined,
  tabId: string,
): boolean =>
  selectShellTab(state, runtimeId, tabId)?.dialog?.kind === "beforeunload";

type CloseOutcome = "closed" | "answered" | "unsettled" | "unanswered";

/** Resolves true once `done` holds for the store's state, false after `timeoutMs`. */
const storeWaiter =
  (store: AppStore) =>
  (done: (state: RootState) => boolean, timeoutMs: number) =>
    new Promise<boolean>((resolve) => {
      if (done(store.getState())) {
        resolve(true);
        return;
      }
      let unsubscribe: () => void = () => undefined;
      const timer = window.setTimeout(() => {
        unsubscribe();
        resolve(false);
      }, timeoutMs);
      unsubscribe = store.subscribe(() => {
        if (!done(store.getState())) return;
        window.clearTimeout(timer);
        unsubscribe();
        resolve(true);
      });
    });

/** Waits until a closing tab is gone, or its leave-page prompt was raised and answered. */
async function settleClose(
  store: AppStore,
  runtimeId: string | null | undefined,
  tabId: string,
): Promise<CloseOutcome> {
  const waitUntil = storeWaiter(store);
  const gone = (state: RootState) => tabGone(state, runtimeId, tabId);
  const prompting = (state: RootState) =>
    leavePromptPending(state, runtimeId, tabId);
  if (
    !(await waitUntil(
      (state) => gone(state) || prompting(state),
      CLOSE_SETTLE_MS,
    ))
  )
    return "unsettled";
  if (gone(store.getState())) return "closed";
  if (
    !(await waitUntil(
      (state) => gone(state) || !prompting(state),
      LEAVE_PROMPT_ANSWER_MS,
    ))
  )
    return "unanswered";
  return gone(store.getState()) ? "closed" : "answered";
}

export type OpenBrowserTabRequest = {
  /** The tab whose window gets the new tab, placed right after it. */
  beside: string;
  url?: string;
  /** Sends `beside` as the opener (links opened from the page). */
  opener?: boolean;
  background?: boolean;
  /** "new" moves the new tab into a new window next to `beside`'s window. */
  window?: "same" | "new";
};

export const browserTabErrorMessage = (error: unknown): string =>
  error instanceof Error ? error.message : browserShellErrorMessage(error);

export const selectBrowserWindowOf = (
  state: RootState,
  tabId: string,
): BrowserWindow | undefined =>
  selectBrowserWindows(state).find((window) => window.tabIds.includes(tabId));

/** Splits the tab's view off into a new browser window next to its current one. */
export const moveBrowserTabToNewWindow =
  (tabId: string) =>
  (dispatch: AppDispatch, getState: () => RootState): boolean => {
    const current = selectBrowserWindowOf(getState(), tabId);
    if (!current || current.tabIds.length < 2) return false;
    dispatch(
      splitPaneWithSurface({
        tabId: current.groupKey,
        leafId: current.leafId,
        surfaceKey: makeBrowserTabSurfaceKey(tabId),
        dir: "row",
      }),
    );
    return selectBrowserWindowOf(getState(), tabId)?.leafId !== current.leafId;
  };

const placeTab =
  (placement: BrowserTabPlacement) =>
  (dispatch: AppDispatch, getState: () => RootState): boolean => {
    if (!canInsertBrowserTab(getState().workspace, placement)) {
      dispatch(setInformation(BROWSER_VIEW_CAP_NOTICE));
      return false;
    }
    dispatch(insertBrowserTab(placement));
    return true;
  };

/** Shows a new tab in a new browser window next to `besideTabId`'s window and focuses it. */
export const showBrowserTabInNewWindow =
  ({
    chatId,
    tabId,
    besideTabId,
  }: {
    chatId: string;
    tabId: string;
    besideTabId: string;
  }) =>
  (dispatch: AppDispatch): boolean => {
    if (
      !dispatch(
        placeTab({ chatId, tabId, afterTabId: besideTabId, activate: true }),
      )
    )
      return false;
    if (dispatch(moveBrowserTabToNewWindow(tabId))) return true;
    dispatch(setInformation(NEW_WINDOW_CAP_NOTICE));
    return false;
  };

/** Opens a new user tab for the chat that shows `beside` and places it next to that tab. */
export function useOpenBrowserTab() {
  const store = useAppStore();
  const [tabOp] = tabsApi.useBrowserTabOpMutation();
  return useCallback(
    async ({
      beside,
      url,
      opener = false,
      background = false,
      window: target = "same",
    }: OpenBrowserTabRequest): Promise<string> => {
      const chatId = selectBrowserViewOwners(store.getState())[beside] as
        | string
        | undefined;
      const status = await tabOp({
        op: "new",
        initiator: "user",
        ...(url ? { url } : {}),
        ...(chatId ? { chat_id: chatId } : {}),
        ...(opener ? { opener_tab_id: beside } : {}),
        ...(background ? { background: true } : {}),
      }).unwrap();
      const tabId = status.new_tab_id;
      if (!tabId) throw new Error(NEW_TAB_MISSING);
      if (chatId)
        store.dispatch(
          target === "new"
            ? showBrowserTabInNewWindow({ chatId, tabId, besideTabId: beside })
            : placeTab({
                chatId,
                tabId,
                afterTabId: beside,
                activate: !background,
              }),
        );
      return tabId;
    },
    [store, tabOp],
  );
}

/** Tab strip and dock actions on browser tabs, including the close confirmation; failures go to `onError` or the information banner. */
export function useBrowserTabCommands(onError?: (message: string) => void) {
  const store = useAppStore();
  const [tabOp] = tabsApi.useBrowserTabOpMutation();
  const [navigate] = browserApi.useProjectBrowserNavigateMutation();
  const openTab = useOpenBrowserTab();
  const copy = useCopyToClipboard();
  const [confirming, setConfirming] = useState<string[] | null>(null);

  const report = useCallback(
    (error: unknown) => {
      const message = browserTabErrorMessage(error);
      if (onError) onError(message);
      else store.dispatch(setInformation(message));
    },
    [onError, store],
  );

  const hide = useCallback(
    (tabId: string) => {
      if (isValidBrowserTabId(tabId))
        store.dispatch(closeTab(makeBrowserTabSurfaceKey(tabId)));
    },
    [store],
  );

  const showAfter = useCallback(
    (beside: string, tabId: string | null) => {
      if (!tabId) throw new Error(NEW_TAB_MISSING);
      const chatId = selectBrowserViewOwners(store.getState())[beside] as
        | string
        | undefined;
      if (chatId)
        store.dispatch(
          placeTab({ chatId, tabId, afterTabId: beside, activate: true }),
        );
    },
    [store],
  );

  const closeNow = useCallback(
    async (tabIds: string[]) => {
      for (const tabId of tabIds) {
        const status = selectProjectBrowserStatus(store.getState());
        const open = status?.running ? status.tabs : [];
        store.dispatch(browserTabCloseStarted(tabId));
        try {
          if (open.length === 1 && open[0].tab_id === tabId) {
            await navigate({ url: "about:blank", tab_id: tabId }).unwrap();
            hide(tabId);
            continue;
          }
          const next = await tabOp({
            op: "close",
            tab_id: tabId,
            run_unload_handlers: true,
          }).unwrap();
          if (!next.tabs.some((tab) => tab.tab_id === tabId)) {
            hide(tabId);
            continue;
          }
          const outcome = await settleClose(store, next.runtime_id, tabId);
          if (outcome === "closed") hide(tabId);
          if (outcome === "unanswered") return;
        } catch (error) {
          if (isShellTabGone(error)) {
            hide(tabId);
            continue;
          }
          report(error);
          return;
        } finally {
          store.dispatch(browserTabCloseFinished(tabId));
        }
      }
    },
    [hide, navigate, report, store, tabOp],
  );

  const close = useCallback(
    (tabIds: string[]) => {
      if (tabIds.length === 0) return;
      const state = store.getState();
      const runtimeId = selectProjectBrowserStatus(state)?.runtime_id;
      const now = Date.now();
      if (
        tabIds.some((tabId) =>
          selectBrowserAgentRecentlyActive(state, runtimeId, tabId, now),
        )
      )
        setConfirming(tabIds);
      else void closeNow(tabIds);
    },
    [closeNow, store],
  );

  const windowTabs = useCallback(
    (tabId: string) =>
      selectBrowserWindowOf(store.getState(), tabId)?.tabIds ?? [tabId],
    [store],
  );

  const tabUrl = useCallback(
    (tabId: string) => {
      const state = store.getState();
      const status = selectProjectBrowserStatus(state);
      return (
        selectShellTab(state, status?.runtime_id, tabId)?.url ??
        status?.tabs.find((tab) => tab.tab_id === tabId)?.url
      );
    },
    [store],
  );

  return {
    confirming,
    confirmClose: () => {
      const tabIds = confirming;
      setConfirming(null);
      if (tabIds) void closeNow(tabIds);
    },
    cancelClose: () => setConfirming(null),
    close: (tabId: string) => close([tabId]),
    closeOthers: (tabId: string) =>
      close(windowTabs(tabId).filter((other) => other !== tabId)),
    closeToTheRight: (tabId: string) => {
      const tabs = windowTabs(tabId);
      close(tabs.slice(tabs.indexOf(tabId) + 1));
    },
    hide,
    newTabToTheRight: (tabId: string) =>
      void openTab({ beside: tabId }).catch(report),
    reload: (tabId: string) =>
      void navigate({ op: "reload", tab_id: tabId }).unwrap().catch(report),
    duplicate: (tabId: string) =>
      void tabOp({ op: "duplicate", tab_id: tabId })
        .unwrap()
        .then((status) => showAfter(tabId, status.new_tab_id))
        .catch(report),
    reopenClosed: (tabId: string) =>
      void tabOp({ op: "reopen_closed" })
        .unwrap()
        .then((status) => showAfter(tabId, status.new_tab_id))
        .catch((error: unknown) =>
          browserShellError(error).code === "nothing_to_reopen"
            ? report(new Error(NOTHING_TO_REOPEN))
            : report(error),
        ),
    copyUrl: (tabId: string) => {
      const url = tabUrl(tabId);
      if (url) copy(url);
    },
    moveToNewWindow: (tabId: string) =>
      store.dispatch(moveBrowserTabToNewWindow(tabId)),
    setAccess: (tabId: string, access: BrowserTabAccess) =>
      void tabOp({ op: "set_access", tab_id: tabId, agent_access: access })
        .unwrap()
        .catch(report),
  };
}

export type BrowserTabCommands = ReturnType<typeof useBrowserTabCommands>;
