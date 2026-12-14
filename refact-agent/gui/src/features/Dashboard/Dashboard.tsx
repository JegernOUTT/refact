import React, { useCallback, useMemo, useRef, useState } from "react";
import { canSubscribe } from "../../services/refact/eventBus/account";
import { SharingMarkers } from "../Sharing/NamedAccess/SharedWith";
import { FilterBar } from "./components/FilterBar/FilterBar";
import { StreamSection } from "./components/Stream";
import { BuddyDashboardScene } from "../Buddy/BuddyDashboardScene";
import styles from "./Dashboard.module.css";
import { ErrorState, LoadingState } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { selectBackendStatus } from "../Connection";
import {
  selectChatsSection,
  selectTasksSection,
} from "../Sidebar/sidebarSlice";
import { push } from "../Pages/pagesSlice";
import { restoreChat } from "../Chat/Thread";
import { selectHost } from "../Config/configSlice";
import {
  DEFAULT_WORKSPACE_ID,
  selectActiveWorkspaceId,
  switchWorkspace,
} from "../Workspace/namedWorkspaces";
import { WorkspaceSwitcher } from "../Workspace/WorkspaceSwitcher";
import type { ChatHistoryItem } from "../History/historySlice";
import { type StreamFilter } from "./streamSelectors";

const OfflineState: React.FC = () => {
  const backendStatus = useAppSelector(selectBackendStatus);
  const message =
    backendStatus === "offline"
      ? "Refact engine unavailable"
      : backendStatus === "unknown"
        ? "Connecting to Refact…"
        : "Reconnecting to Refact…";

  return (
    <LoadingState
      label={message}
      variant="full"
      className={styles.offlineState}
    />
  );
};

export const Dashboard: React.FC = () => {
  const containerRef = useRef<HTMLDivElement>(null);
  const dispatch = useAppDispatch();
  const backendStatus = useAppSelector(selectBackendStatus);
  const host = useAppSelector(selectHost);
  const activeWorkspace = useAppSelector(selectActiveWorkspaceId);
  const chatsSection = useAppSelector(selectChatsSection);
  const tasksSection = useAppSelector(selectTasksSection);
  const history = useAppSelector((state) => state.history.chats, {
    devModeChecks: { stabilityCheck: "never" },
  });
  const historyLoading = useAppSelector((state) => state.history.isLoading);
  const historyError = useAppSelector((state) => state.history.loadError);

  const [filter, setFilter] = useState<StreamFilter>({
    kind: "all",
    query: "",
  });

  const isOffline = backendStatus !== "online";
  const chatsLoading = chatsSection.status === "loading" || historyLoading;
  const tasksLoading = tasksSection.status === "loading";
  const tasksError = tasksSection.error;
  const chatsError = historyError;

  const handleOpenChat = useCallback(
    (chatId: string, workspaceId = DEFAULT_WORKSPACE_ID) => {
      if (workspaceId !== activeWorkspace)
        dispatch(switchWorkspace(workspaceId));
      const item = history[chatId] as ChatHistoryItem | undefined;
      if (item) {
        dispatch(restoreChat(item));
      }
      dispatch(push({ name: "chat" }));
    },
    [activeWorkspace, dispatch, history],
  );

  const handleOpenTask = useCallback(
    (taskId: string) => {
      dispatch(push({ name: "task workspace", taskId }));
    },
    [dispatch],
  );

  const streamFilter = useMemo<StreamFilter>(() => filter, [filter]);

  const isLoading = chatsLoading || tasksLoading;
  const loadError = tasksError ?? chatsError;

  return (
    <div ref={containerRef} className={`${styles.dashboard} rf-enter`}>
      {isOffline ? (
        <OfflineState />
      ) : (
        <div className={`${styles.page} rf-stagger`}>
          {canSubscribe("buddy.state") && <BuddyDashboardScene />}
          <FilterBar filter={filter} onFilterChange={setFilter} />
          {host === "web" && <WorkspaceSwitcher placement="home" />}

          {loadError ? (
            <ErrorState
              title="Failed to load your workspace"
              error={loadError}
              className={styles.stateBlock}
            />
          ) : isLoading ? (
            <LoadingState label="Loading" className={styles.stateBlock} />
          ) : (
            <SharingMarkers>
              <StreamSection
                filter={streamFilter}
                onOpenChat={handleOpenChat}
                onOpenTask={handleOpenTask}
              />
            </SharingMarkers>
          )}
        </div>
      )}
    </div>
  );
};
