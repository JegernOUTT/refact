import { Dropdown, DropdownNavigationOptions } from "./Dropdown";
import classNames from "classnames";
import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";

import {
  createChatWithId,
  newOrdinaryChat,
} from "../../features/Chat/Thread/actions";
import {
  clearThreadPauseReasons,
  closeThread,
  selectRuntimeById,
  selectChatId,
  setThreadConfirmationStatus,
  switchToThread,
} from "../../features/Chat/Thread";
import {
  popBackTo,
  push,
  selectCurrentPage,
} from "../../features/Pages/pagesSlice";
import { v4 as uuidv4 } from "uuid";
import { selectApiKey, selectHost } from "../../features/Config/configSlice";
import { useAccountNavigation } from "../../features/Users/AccountNavigation";
import { useAppSelector } from "../../hooks/useAppSelector";
import { setError } from "../../features/Errors/errorsSlice";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { createFreshChat } from "../../services/refact/chatCommands";
import { openTask } from "../../features/Tasks";
import {
  selectTabs,
  selectWorkspaceGroups,
  selectWorkspaceFocusedChatId,
} from "../../features/Workspace/workspaceSlice";
import { collectTabIds } from "../../features/ChatPanes/panesTree";
import { isFileSurface } from "../../features/Workspace/surfaceKey";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import { useCreateTaskMutation } from "../../services/refact/tasks";
import { EngineStatusChip } from "../ConnectionStatus";
import { NewSplitButton } from "./NewSplitButton";
import { MIN_PANE_TAB_WIDTH } from "../../features/Workspace/usePaneTabGeometry";
import { WorkspaceToolbarTabs } from "../../features/Workspace/WorkspacePaneTabs";
import {
  DEFAULT_WORKSPACE_ID,
  selectActiveWorkspaceId,
  selectWorkspaceZoom,
  switchWorkspace,
  toggleWorkspaceZoom,
  workspaceHasSurface,
} from "../../features/Workspace/namedWorkspaces";
import { Maximize2, Minimize2 } from "lucide-react";
import { IconButton, Tooltip } from "../ui";
import {
  needsCompactEngine,
  type PaneTabFitChange,
} from "../../features/Workspace/paneTabFit";
import styles from "./Toolbar.module.css";

export type DashboardTab = {
  type: "dashboard";
};

export type ChatTab = {
  type: "chat";
  id: string;
};

export type TaskTab = {
  type: "task";
  taskId: string;
  taskName: string;
};

export type BuddyTab = {
  type: "buddy";
};

export type Tab = DashboardTab | ChatTab | TaskTab | BuddyTab;

export type ToolbarProps = {
  activeTab: Tab;
};

const useAppStore = useStore.withTypes<AppStore>();

export const Toolbar = ({ activeTab }: ToolbarProps) => {
  const host = useAppSelector(selectHost);
  const isHome = useAppSelector(
    (state) => selectCurrentPage(state)?.name === "history",
  );
  const zoomed = useAppSelector(selectWorkspaceZoom) !== null;
  const canZoom = useAppSelector((state) => {
    const chatId = selectWorkspaceFocusedChatId(state);
    return (
      chatId !== null && workspaceHasSurface(state.workspace, `chat:${chatId}`)
    );
  });
  const zoomLabel = zoomed ? "Restore layout" : "Zoom chat";
  const { manageProjectSettings } = useAccountNavigation(host);
  const toolbarRef = useRef<HTMLDivElement>(null);
  const tabsRef = useRef<HTMLDivElement>(null);
  const stripWidths = useRef(new Map<HTMLElement, number>());
  const scheduleFit = useRef<() => void>();
  const [compactEngine, setCompactEngine] = useState(false);
  const compactRef = useRef(compactEngine);
  compactRef.current = compactEngine;
  const onFitChange = useCallback<PaneTabFitChange>((element, width) => {
    if (width === null) stripWidths.current.delete(element);
    else stripWidths.current.set(element, width);
    scheduleFit.current?.();
  }, []);
  useLayoutEffect(() => {
    if (!manageProjectSettings) return;
    let frame = 0;
    const measure = () => {
      frame = 0;
      const slot = tabsRef.current;
      const label = toolbarRef.current?.querySelector<HTMLElement>(
        "[data-engine-label]",
      );
      if (!slot || !label) return;
      const chip = label.parentElement;
      const savings =
        label.getBoundingClientRect().width +
        (chip ? parseFloat(getComputedStyle(chip).columnGap) || 0 : 0);
      const expandedRight =
        slot.getBoundingClientRect().right - (compactRef.current ? savings : 0);
      const strips = Array.from(
        stripWidths.current,
        ([element, naturalWidth]) => ({
          left: element.getBoundingClientRect().left,
          right: element.getBoundingClientRect().right,
          naturalWidth,
        }),
      );
      const insufficientSlot =
        Boolean(slot.firstElementChild) &&
        expandedRight - slot.getBoundingClientRect().left < MIN_PANE_TAB_WIDTH;
      setCompactEngine(
        insufficientSlot || needsCompactEngine(strips, expandedRight),
      );
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(measure);
    };
    scheduleFit.current = schedule;
    const observer = new ResizeObserver(schedule);
    if (toolbarRef.current) observer.observe(toolbarRef.current);
    if (tabsRef.current) observer.observe(tabsRef.current);
    const label = toolbarRef.current?.querySelector<HTMLElement>(
      "[data-engine-label]",
    );
    if (label) observer.observe(label);
    schedule();
    return () => {
      scheduleFit.current = undefined;
      observer.disconnect();
      cancelAnimationFrame(frame);
    };
  }, [manageProjectSettings, isHome, zoomed]);
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const { openSettings } = useEventsBusForIDE();
  const activeChatId = activeTab.type === "chat" ? activeTab.id : null;
  const [createTask] = useCreateTaskMutation();

  const handleNavigation = useCallback(
    (to: DropdownNavigationOptions | "chat") => {
      if (to === "settings") {
        openSettings();
      } else if (to === "general settings") {
        dispatch(push({ name: "general settings" }));
      } else if (to === "users") {
        dispatch(push({ name: "users" }));
      } else if (to === "stats") {
        dispatch(push({ name: "stats dashboard" }));
      } else if (to === "performance") {
        dispatch(push({ name: "performance" }));
      } else if (to === "knowledge graph") {
        dispatch(push({ name: "knowledge graph" }));
      } else if (to === "code intel") {
        dispatch(push({ name: "code intel" }));
      } else if (to === "bug report") {
        dispatch(push({ name: "bug report" }));
      } else if (to === "chat") {
        dispatch(popBackTo({ name: "history" }));
        dispatch(push({ name: "chat" }));
      }
    },
    [dispatch, openSettings],
  );

  const openNewChat = useCallback(
    (reviewChatId?: string) => {
      // These values matter only when creating a chat. Read them at click time
      // instead of subscribing the toolbar to every streamed message.
      if (
        isHome &&
        selectActiveWorkspaceId(store.getState()) !== DEFAULT_WORKSPACE_ID
      ) {
        dispatch(switchWorkspace(DEFAULT_WORKSPACE_ID));
      }
      const state = store.getState();
      const currentChatId = selectChatId(state);
      const targetChatId = activeChatId ?? selectWorkspaceFocusedChatId(state);
      const toolbarChatId = targetChatId ?? currentChatId;
      const currentThread =
        targetChatId === null
          ? undefined
          : selectRuntimeById(state, toolbarChatId);

      if (currentThread && toolbarChatId !== currentChatId) {
        dispatch(switchToThread({ id: toolbarChatId, openTab: false }));
      }

      if (targetChatId !== null) {
        dispatch(clearThreadPauseReasons({ id: toolbarChatId }));
        dispatch(
          setThreadConfirmationStatus({
            id: toolbarChatId,
            wasInteracted: false,
            confirmationStatus: true,
          }),
        );
      }

      if (
        currentThread &&
        currentThread.thread.messages.length === 0 &&
        !state.workspace.catalog &&
        !selectTabs(state).some(isFileSurface) &&
        !Object.values(selectWorkspaceGroups(state)).some((group) =>
          group ? collectTabIds(group.root).some(isFileSurface) : false,
        )
      ) {
        dispatch(closeThread({ id: toolbarChatId }));
      }

      if (reviewChatId) {
        dispatch(createChatWithId({ id: reviewChatId, mode: "review" }));
      } else {
        dispatch(newOrdinaryChat());
      }
      handleNavigation("chat");
    },
    [activeChatId, dispatch, handleNavigation, isHome, store],
  );

  const creatingReview = useRef(false);
  const onCreateNewReview = useCallback(() => {
    if (creatingReview.current) return;
    creatingReview.current = true;
    const state = store.getState();
    void createFreshChat(
      state.config,
      selectApiKey(state) ?? undefined,
      uuidv4(),
      {},
      "review",
    )
      .then(({ chat_id }) => {
        if (sameSettingsConnection(state, store.getState()))
          openNewChat(chat_id);
      })
      .catch((error: unknown) => {
        if (sameSettingsConnection(state, store.getState())) {
          dispatch(
            setError(
              error instanceof Error
                ? error.message
                : "Could not create a review.",
            ),
          );
        }
      })
      .finally(() => {
        creatingReview.current = false;
      });
  }, [dispatch, openNewChat, store]);

  const onCreateNewTask = useCallback(() => {
    void createTask({ name: "New Task" })
      .unwrap()
      .then((task) => {
        dispatch(openTask({ id: task.id, name: task.name }));
        dispatch(push({ name: "task workspace", taskId: task.id }));
      })
      .catch(() => undefined);
  }, [createTask, dispatch]);

  return (
    <div
      ref={toolbarRef}
      className={styles.toolbar}
      role="toolbar"
      aria-label="Workspace toolbar"
    >
      <div ref={tabsRef} className={styles.toolbarTabs}>
        {!isHome && !zoomed && (
          <WorkspaceToolbarTabs onFitChange={onFitChange} />
        )}
      </div>
      {host === "web" && activeTab.type === "chat" && (canZoom || zoomed) && (
        <Tooltip content={`${zoomLabel} · Alt+Z`}>
          <IconButton
            aria-label={zoomLabel}
            className={styles.iconButton}
            icon={zoomed ? Minimize2 : Maximize2}
            size="sm"
            onClick={() => dispatch(toggleWorkspaceZoom())}
          />
        </Tooltip>
      )}

      {manageProjectSettings && (
        <>
          <div
            className={classNames(
              styles.toolbarDivider,
              styles.connectionDivider,
            )}
          />

          <div
            className={classNames(
              styles.toolbarSection,
              styles.connectionSection,
            )}
          >
            <EngineStatusChip compact={compactEngine} />
          </div>
        </>
      )}

      <div className={styles.toolbarDivider} />

      <div className={classNames(styles.toolbarSection, styles.actionSection)}>
        <NewSplitButton
          onCreateNewChat={() => openNewChat()}
          onCreateNewTask={onCreateNewTask}
          onCreateNewReview={
            manageProjectSettings ? onCreateNewReview : undefined
          }
        />
      </div>

      <div className={styles.toolbarDivider} />

      <div className={classNames(styles.toolbarSection, styles.menuSection)}>
        <Dropdown handleNavigation={handleNavigation} />
      </div>
    </div>
  );
};
