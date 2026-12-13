import { WorkspaceAppSurface } from "../Apps/AppSurface";
import classNames from "classnames";
import { MessageSquare } from "lucide-react";
import { lazy, Suspense, useCallback } from "react";

import {
  ChatSharingProvider,
  NamedAccess,
} from "../Sharing/NamedAccess/NamedAccess";
import { LockedResource } from "../Sharing/NamedAccess/LockedResource";
import { getEventBusAccount } from "../../services/refact/eventBus/account";
import { useBusProjection } from "../../services/refact/eventBus/store";
import { taskDetailInterest } from "../../services/refact/tasks";
import { EmptyState, Spinner } from "../../components/ui";
import { useAppSelector, useConfig } from "../../hooks";
import { ProjectBrowserTabSurface } from "../Browser/ProjectBrowserTabSurface";
import { Chat } from "../Chat/Chat";
import { ChatThreadProvider } from "../Chat/Thread";
import { selectCapabilities } from "../Config/configSlice";
import { DesignSurface } from "../Design";
import { ReviewChatSurface } from "../Review";
import { FileViewer } from "./FilesPanel";
import { GitPanel } from "./GitPanel";
import {
  worktreeDiffDescriptorFromSurfaceKey,
  gitDiffDescriptorFromSurfaceKey,
  isGitSurface,
  parseSurfaceKey,
  type SurfaceKey,
} from "./surfaceKey";
import type { BuddyPage, TaskWorkspacePage } from "../Pages/pagesSlice";
import { useWorkspaceSurfaceRouteContext } from "./WorkspaceSurfaceRoutes";
import { selectPanelsForced } from "./workspaceSlice";
import styles from "./SurfacePane.module.css";

const TaskWorkspace = lazy(() =>
  import("../Tasks/TaskWorkspace").then((module) => ({
    default: module.TaskWorkspace,
  })),
);
const BuddyHome = lazy(() =>
  import("../Buddy/BuddyHome").then((module) => ({
    default: module.BuddyHome,
  })),
);

const WorktreeDiffSurface = lazy(() =>
  import("../Worktrees/WorktreeDiffSurface").then((module) => ({
    default: module.WorktreeDiffSurface,
  })),
);

const GitDiffViewer = lazy(() => import("./GitPanel/diff/GitDiffViewer"));

function TaskSurface({
  taskId,
  cardId,
  focused,
}: {
  taskId: string;
  cardId?: string;
  focused: boolean;
}) {
  const member = getEventBusAccount()?.role === "user";
  const detail = useBusProjection(
    member ? taskDetailInterest(taskId) : undefined,
  );
  if (detail.error?.status === 403) return <LockedResource kind="task" />;
  if (member && detail.isLoading) return <Spinner label="Loading task" />;
  return (
    <>
      <NamedAccess taskId={taskId} />
      <TaskWorkspace
        taskId={taskId}
        cardId={cardId}
        embedded
        focused={focused}
      />
    </>
  );
}

export type SurfacePaneProps = {
  surfaceKey?: SurfaceKey | null;
  focused?: boolean;
  buddyRouteContext?: BuddyPage;
  taskRouteContext?: TaskWorkspacePage;
};

export function SurfacePane({
  surfaceKey,
  focused = true,
  buddyRouteContext,
  taskRouteContext,
}: SurfacePaneProps) {
  const routeContext = useWorkspaceSurfaceRouteContext(surfaceKey);
  const taskContext =
    taskRouteContext ??
    (routeContext?.name === "task workspace" ? routeContext : undefined);
  const buddyContext =
    buddyRouteContext ??
    (routeContext?.name === "buddy" ? routeContext : undefined);
  const config = useConfig();
  const capabilities = useAppSelector(selectCapabilities);
  const panelsForced = useAppSelector(selectPanelsForced);
  const backFromChat = useCallback(() => undefined, []);

  if (!surfaceKey) {
    return (
      <div className={classNames(styles.placeholder, "rf-enter-rise")}>
        <EmptyState
          icon={MessageSquare}
          title="No surface selected"
          description="Open or drag a workspace tab into this pane."
          variant="full"
        />
      </div>
    );
  }

  try {
    const parsed = parseSurfaceKey(surfaceKey);

    if (parsed.kind === "task" || parsed.kind === "buddy") {
      return (
        <div
          className={classNames(styles.surfacePane, styles.workspaceSurface)}
          data-surface-key={surfaceKey}
        >
          <Suspense fallback={<Spinner label="Loading workspace" />}>
            {parsed.kind === "task" ? (
              <TaskSurface
                taskId={parsed.id}
                cardId={
                  taskContext?.taskId === parsed.id
                    ? taskContext.cardId
                    : undefined
                }
                focused={focused}
              />
            ) : (
              <BuddyHome embedded routeContext={buddyContext} />
            )}
          </Suspense>
        </div>
      );
    }

    if (parsed.kind === "chat") {
      return (
        <div className={styles.surfacePane} data-surface-key={surfaceKey}>
          <ChatThreadProvider chatId={parsed.id}>
            <ChatSharingProvider chatId={parsed.id}>
              <ReviewChatSurface chatId={parsed.id}>
                <Chat
                  host={config.host}
                  tabbed={config.tabbed}
                  backFromChat={backFromChat}
                  chatId={parsed.id}
                />
              </ReviewChatSurface>
            </ChatSharingProvider>
          </ChatThreadProvider>
        </div>
      );
    }

    if (parsed.kind === "app")
      return (
        <div className={styles.surfacePane} data-surface-key={surfaceKey}>
          <WorkspaceAppSurface surfaceKey={surfaceKey} />
        </div>
      );

    if (parsed.kind === "file") {
      if (!capabilities.filesPanel && !panelsForced) return null;
      return (
        <div
          className={classNames(styles.surfacePane, styles.fileSurface)}
          data-surface-key={surfaceKey}
        >
          <FileViewer key={parsed.id} path={parsed.id} />
        </div>
      );
    }

    if (parsed.kind === "design") {
      return (
        <div
          className={classNames(styles.surfacePane, styles.panelSurface)}
          data-surface-key={surfaceKey}
        >
          <DesignSurface surfaceId={parsed.id} />
        </div>
      );
    }

    if (parsed.kind === "browser") {
      return (
        <div className={styles.surfacePane} data-surface-key={surfaceKey}>
          <ProjectBrowserTabSurface key={parsed.id} tabId={parsed.id} />
        </div>
      );
    }

    if (parsed.kind === "worktreediff") {
      const descriptor = worktreeDiffDescriptorFromSurfaceKey(surfaceKey);
      if (!descriptor) return null;
      return (
        <div
          className={classNames(styles.surfacePane, styles.panelSurface)}
          data-surface-key={surfaceKey}
        >
          <Suspense fallback={<Spinner label="Loading worktree diff" />}>
            <WorktreeDiffSurface
              key={surfaceKey}
              descriptor={descriptor}
              surfaceKey={surfaceKey}
            />
          </Suspense>
        </div>
      );
    }

    if (parsed.kind === "gitdiff") {
      if (!capabilities.gitPanel && !panelsForced) return null;
      const descriptor = gitDiffDescriptorFromSurfaceKey(surfaceKey);
      if (!descriptor) return null;
      return (
        <div
          className={classNames(styles.surfacePane, styles.panelSurface)}
          data-surface-key={surfaceKey}
        >
          <Suspense fallback={<Spinner label="Loading diff viewer" />}>
            <GitDiffViewer
              key={surfaceKey}
              descriptor={descriptor}
              surfaceKey={surfaceKey}
            />
          </Suspense>
        </div>
      );
    }

    if (isGitSurface(surfaceKey)) {
      if (!capabilities.gitPanel && !panelsForced) return null;
      return (
        <div
          className={classNames(styles.surfacePane, styles.panelSurface)}
          data-surface-key={surfaceKey}
        >
          <Suspense fallback={<Spinner label="Loading Git panel" />}>
            <GitPanel />
          </Suspense>
        </div>
      );
    }

    return null;
  } catch {
    return null;
  }
}
