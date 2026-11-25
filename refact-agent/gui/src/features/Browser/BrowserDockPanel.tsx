import { Plus, X } from "lucide-react";
import { useState } from "react";
import { Badge, Button, IconButton, Tooltip } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import type { RootState } from "../../app/store";
import { browserApi } from "../../services/refact/browser";
import { tabsApi } from "../../services/refact/browserShell/tabs";
import { makeBrowserTabSurfaceKey } from "../Workspace/surfaceKey";
import { BrowserTabIcon, BrowserTabMarkers } from "../Workspace/PaneTabStrip";
import { useTabDisplay } from "../Workspace/tabDisplay";
import {
  selectBrowserWindows,
  selectFocusedWorkspaceChatId,
  setActiveTab,
} from "../Workspace/workspaceSlice";
import {
  browserTabOwnerChatId,
  browserUrlLabel,
  nonBlank,
} from "./browserTabTitle";
import { openBrowserTabForChat } from "./browserViews";
import { BrowserTabCloseConfirm } from "./shell/BrowserTabMenu";
import {
  browserTabErrorMessage,
  NEW_TAB_MISSING,
  useBrowserTabCommands,
} from "./shell/useBrowserTabCommands";
import { useProjectBrowserStatus } from "./useProjectBrowserStatus";
import styles from "./BrowserDockPanel.module.css";

const selectChatTitles = (state: RootState) => state.chat.threads;
const selectHistoryChats = (state: RootState) => state.history.chats;

export const BROWSER_DOCK_TASK_CHAT_NOTE =
  "Browser tabs can only be shown next to workspace chats. New tabs added here are still used by the focused chat.";

export function BrowserDockPanel() {
  const dispatch = useAppDispatch();
  const { status, error, loading, start, starting, startError } =
    useProjectBrowserStatus();
  const focusedChatId = useAppSelector(selectFocusedWorkspaceChatId);
  const viewChatId = useAppSelector((state) =>
    focusedChatId && state.chat.open_thread_ids.includes(focusedChatId)
      ? focusedChatId
      : null,
  );
  const windows = useAppSelector(selectBrowserWindows);
  const threads = useAppSelector(selectChatTitles);
  const history = useAppSelector(selectHistoryChats);
  const resolveDisplay = useTabDisplay();
  const [actionError, setActionError] = useState<string>();
  const commands = useBrowserTabCommands(setActionError);
  const [startBrowser] = browserApi.useProjectBrowserStartMutation();
  const [tabOp] = tabsApi.useBrowserTabOpMutation();
  const [creating, setCreating] = useState(false);
  const tabs = status?.tabs ?? [];
  const statusUrls = new Map(tabs.map((tab) => [tab.tab_id, tab.url]));
  const shown = new Set(
    windows.flatMap((browserWindow) => browserWindow.tabIds),
  );
  const hidden = tabs.filter((tab) => !shown.has(tab.tab_id));

  const chatTitle = (chatId: string | null) => {
    if (!chatId) return "No chat";
    return (
      nonBlank(threads[chatId]?.thread.title) ??
      nonBlank(chatId in history ? history[chatId].title : undefined) ??
      "Untitled chat"
    );
  };

  const createTab = async (chatId: string) => {
    setCreating(true);
    setActionError(undefined);
    try {
      if (!status?.running) await startBrowser(undefined).unwrap();
      const next = await tabOp({
        op: "new",
        chat_id: chatId,
        initiator: "user",
      }).unwrap();
      if (next.new_tab_id)
        dispatch(openBrowserTabForChat({ chatId, tabId: next.new_tab_id }));
      else setActionError(NEW_TAB_MISSING);
    } catch (cause) {
      setActionError(browserTabErrorMessage(cause));
    } finally {
      setCreating(false);
    }
  };

  const closeButton = (tabId: string, title: string) => (
    <Tooltip content="Close the browser tab">
      <IconButton
        className={styles.close}
        icon={X}
        size="sm"
        aria-label={`Close tab: ${title}`}
        onClick={() => {
          setActionError(undefined);
          commands.close(tabId);
        }}
      />
    </Tooltip>
  );

  const windowRows = windows.map((browserWindow, index) => {
    const title = chatTitle(browserWindow.chatId);
    const here = browserWindow.chatId === viewChatId;
    const label = `Window ${index + 1} · ${title}`;
    return (
      <section
        key={browserWindow.leafId}
        aria-label={label}
        className={styles.window}
      >
        <h3 className={styles.windowTitle}>
          <span className="rf-truncate">{label}</span>
          {here && (
            <Badge size="xs" tone="accent">
              This chat
            </Badge>
          )}
        </h3>
        <ul className={styles.list} aria-label={`Tabs in ${label}`}>
          {browserWindow.tabIds.map((tabId) => {
            const display = resolveDisplay(makeBrowserTabSurfaceKey(tabId));
            const active = browserWindow.activeTabId === tabId;
            const url = statusUrls.get(tabId);
            return (
              <li key={tabId} className={styles.item} data-here={active}>
                <button
                  type="button"
                  className={styles.open}
                  aria-current={active ? "true" : undefined}
                  title={`Show ${display.title}`}
                  onClick={() =>
                    dispatch(setActiveTab(makeBrowserTabSurfaceKey(tabId)))
                  }
                >
                  <span className={styles.titleLine}>
                    <BrowserTabIcon display={display} />
                    <span className={styles.title}>{display.title}</span>
                    <BrowserTabMarkers display={display} />
                  </span>
                  {display.url && (
                    <span className={styles.detail} title={display.url}>
                      {browserUrlLabel(url) || display.url}
                    </span>
                  )}
                </button>
                {closeButton(tabId, display.title)}
              </li>
            );
          })}
        </ul>
      </section>
    );
  });

  return (
    <section
      id="workspace-browser-panel"
      aria-label="Browser"
      className={styles.panel}
    >
      <header className={styles.header}>
        <h2>Browser</h2>
        {status?.running && (
          <Badge
            size="xs"
            tone="muted"
            aria-label={`${tabs.length} browser tabs`}
          >
            {tabs.length}
          </Badge>
        )}
        <Tooltip
          content={
            focusedChatId
              ? "New tab next to the focused chat"
              : "Open a chat to add a browser tab"
          }
        >
          <IconButton
            className={styles.newTab}
            icon={Plus}
            size="sm"
            aria-label="New tab"
            disabled={!focusedChatId || creating}
            onClick={() => {
              if (focusedChatId) void createTab(focusedChatId);
            }}
          />
        </Tooltip>
      </header>
      {actionError && <p role="alert">{actionError}</p>}
      {focusedChatId && !viewChatId && (
        <p className={styles.muted}>{BROWSER_DOCK_TASK_CHAT_NOTE}</p>
      )}
      {!status ? (
        error ? (
          <p role="alert">{error}</p>
        ) : loading ? (
          <p role="status">Checking project browser…</p>
        ) : null
      ) : !status.running ? (
        <div>
          {starting ? (
            <p role="status">Starting browser…</p>
          ) : (
            <>
              {startError && <p role="alert">{startError}</p>}
              <Button onClick={() => void start()}>Start browser</Button>
            </>
          )}
        </div>
      ) : tabs.length === 0 && status.busy ? (
        <p role="status">The browser is busy…</p>
      ) : tabs.length === 0 ? (
        <p className={styles.muted}>
          No browser tabs yet. Add one, or ask your assistant to browse.
        </p>
      ) : (
        <>
          {windowRows}
          {hidden.length > 0 && (
            <section aria-label="Not shown" className={styles.window}>
              <h3 className={styles.windowTitle}>
                <span className="rf-truncate">Not shown</span>
              </h3>
              <ul className={styles.list} aria-label="Browser tabs not shown">
                {hidden.map((tab) => {
                  const display = resolveDisplay(
                    makeBrowserTabSurfaceKey(tab.tab_id),
                  );
                  return (
                    <li key={tab.tab_id} className={styles.item}>
                      <button
                        type="button"
                        className={styles.open}
                        title={`Show ${display.title} next to the focused chat`}
                        disabled={!viewChatId}
                        onClick={() => {
                          if (viewChatId)
                            dispatch(
                              openBrowserTabForChat({
                                chatId: viewChatId,
                                tabId: tab.tab_id,
                              }),
                            );
                        }}
                      >
                        <span className={styles.titleLine}>
                          <BrowserTabIcon display={display} />
                          <span className={styles.title}>{display.title}</span>
                          <BrowserTabMarkers display={display} />
                        </span>
                        <span className={styles.detail} title={display.url}>
                          {browserUrlLabel(tab.url) || display.url}
                        </span>
                        <span className={styles.detail}>
                          {chatTitle(browserTabOwnerChatId(tab))}
                        </span>
                      </button>
                      {closeButton(tab.tab_id, display.title)}
                    </li>
                  );
                })}
              </ul>
            </section>
          )}
        </>
      )}
      <BrowserTabCloseConfirm commands={commands} />
    </section>
  );
}
