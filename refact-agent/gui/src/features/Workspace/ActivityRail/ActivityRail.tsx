import {
  isPythonRunExtra,
  isToolMessage,
} from "../../../services/refact/types";
import { usePythonWorkspace } from "../../../services/refact/pythonWorkspace";
import { AppRail } from "../../Apps/AppRail";
import { BrowserRail } from "../../Browser/BrowserRail";
import classNames from "classnames";
import {
  Activity,
  FlaskConical,
  Bot,
  Files,
  GitBranch,
  type LucideProps,
  type LucideIcon,
} from "lucide-react";
import { skipToken } from "@reduxjs/toolkit/query";
import { forwardRef, useCallback, useId } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";

import { Badge, Button, IconButton, Tooltip } from "../../../components/ui";
import { RefactIcon } from "../../../images/RefactIcon";
import { BuddyRailButton } from "../../Buddy/Companion/BuddyRailButton";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { useGetGitStatusQuery } from "../../../services/refact/gitRead";
import {
  closeThread,
  selectActiveBackgroundAgents,
  selectChatId,
  selectRuntimeById,
} from "../../Chat/Thread";
import { popBackTo, selectCurrentPage } from "../../Pages/pagesSlice";
import { collectTabIds } from "../../ChatPanes/panesTree";
import { isFileSurface } from "../surfaceKey";
import {
  selectCapabilities,
  selectHost,
  selectConfig,
} from "../../Config/configSlice";
import { changedFileCount } from "../GitPanel";
import { activeChatsNeedAttention } from "../Dock/activeChatsModel";
import { useActiveChats } from "../Dock/useActiveChats";
import {
  selectFocusedChatWorkspaceRoots,
  selectFocusedWorkspaceChatId,
  selectPanelsForced,
  selectTabs,
  selectWorkspaceGroups,
  selectWorkspaceFocusedChatId,
  selectWorkspaceDock,
  setDockOpen,
  setDockSection,
  setPanelsForced,
  type WorkspaceDockSection,
} from "../workspaceSlice";
import {
  isDockSectionAvailable,
  resolveWorkspaceDockAvailability,
} from "../workspaceAvailability";
import styles from "./ActivityRail.module.css";
import { DaemonConsoleIcon } from "./DaemonConsoleIcon";
import { WorkspaceSwitcher } from "../WorkspaceSwitcher";
import { canSubscribe } from "../../../services/refact/eventBus/account";
import { daemonConsoleUrl } from "./daemonConsoleUrl";

const isMac =
  typeof navigator !== "undefined" &&
  /Mac|iPod|iPhone|iPad/.test(navigator.platform);

const modifierLabel = isMac ? "⌘" : "Ctrl+";

const HomeLogo = forwardRef<SVGSVGElement, LucideProps>(function HomeLogo(
  { className, ...props },
  _ref,
) {
  return (
    <RefactIcon
      {...props}
      className={classNames(className, styles.homeLogo, "rf-status-pulse")}
      stroke="none"
    />
  );
});

type RailItem = {
  id: WorkspaceDockSection;
  icon: LucideIcon;
  label: string;
  shortcut: string;
};

const RAIL_ITEMS: RailItem[] = [
  { id: "files", icon: Files, label: "Files", shortcut: `${modifierLabel}1` },
  { id: "git", icon: GitBranch, label: "Git", shortcut: `${modifierLabel}2` },
  { id: "agents", icon: Bot, label: "Agents", shortcut: `${modifierLabel}3` },
  {
    id: "activity",
    icon: Activity,
    label: "Active chats",
    shortcut: `${modifierLabel}4`,
  },
  {
    id: "python",
    icon: FlaskConical,
    label: "Python workspace",
    shortcut: `${modifierLabel}5`,
  },
];

const countDescriptionFor = (
  section: WorkspaceDockSection,
  count: number,
): string => {
  if (section === "python")
    return `${count} ${count === 1 ? "artifact" : "artifacts"}`;
  if (section === "git") {
    return `${count} changed ${count === 1 ? "file" : "files"}`;
  }
  if (section === "activity") {
    return `${count} active ${count === 1 ? "chat" : "chats"}`;
  }
  return `${count} active ${count === 1 ? "agent" : "agents"}`;
};

const useAppStore = useStore.withTypes<AppStore>();

export function ActivityRail() {
  const railId = useId();
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const isHome = useAppSelector(
    (state) => selectCurrentPage(state)?.name === "history",
  );
  const host = useAppSelector(selectHost);
  const config = useAppSelector(selectConfig);
  const daemonUrl = daemonConsoleUrl(config, window.location.href);
  const capabilities = useAppSelector(selectCapabilities);
  const panelsForced = useAppSelector(selectPanelsForced);
  const dock = useAppSelector(selectWorkspaceDock);
  const focusedChatId = useAppSelector(selectFocusedWorkspaceChatId);
  const hasPythonActivity = useAppSelector((state) => {
    const runtime = focusedChatId
      ? selectRuntimeById(state, focusedChatId)
      : undefined;
    return Boolean(
      runtime &&
        (Object.keys(runtime.pythonRuns ?? {}).length > 0 ||
          runtime.thread.messages.some(
            (message) =>
              isToolMessage(message) && isPythonRunExtra(message.extra?.python),
          )),
    );
  });
  const {
    currentData: pythonWorkspace,
    isFetching: pythonWorkspaceRefreshing,
  } = usePythonWorkspace(
    focusedChatId &&
      (hasPythonActivity || (dock.open && dock.section === "python"))
      ? focusedChatId
      : undefined,
  );
  const contextRoots = useAppSelector(selectFocusedChatWorkspaceRoots);
  const availability = resolveWorkspaceDockAvailability(
    host,
    capabilities,
    panelsForced,
  );
  const { data: gitStatus } = useGetGitStatusQuery(
    availability.git ? contextRoots : skipToken,
  );
  const activeAgents = useAppSelector((state) =>
    focusedChatId ? selectActiveBackgroundAgents(state, focusedChatId) : null,
  );
  const activeChats = useActiveChats(availability.activity);
  const activeChatCount = activeChats.entries.length;
  const activeChatsAttention = activeChatsNeedAttention(activeChats.entries);
  const changedCount =
    gitStatus?.roots.reduce(
      (count, root) => count + changedFileCount(root),
      0,
    ) ?? 0;
  const agentCount = activeAgents?.length ?? 0;
  const artifactCount = pythonWorkspaceRefreshing
    ? 0
    : pythonWorkspace?.artifacts.length ?? 0;
  const isShowing = (section: WorkspaceDockSection) =>
    dock.open &&
    dock.section === section &&
    isDockSectionAvailable(section, availability);

  const goHome = useCallback(() => {
    const state = store.getState();
    if (selectCurrentPage(state)?.name === "chat") {
      const chatId = selectWorkspaceFocusedChatId(state) ?? selectChatId(state);
      const currentThread = selectRuntimeById(state, chatId);
      const hasOpenFiles =
        selectTabs(state).some(isFileSurface) ||
        Object.values(selectWorkspaceGroups(state)).some((group) =>
          group ? collectTabIds(group.root).some(isFileSurface) : false,
        );
      if (
        currentThread &&
        currentThread.thread.messages.length === 0 &&
        !state.workspace.catalog &&
        !hasOpenFiles
      ) {
        dispatch(closeThread({ id: chatId }));
      }
    }
    dispatch(popBackTo({ name: "history" }));
  }, [dispatch, store]);

  const handleSelect = useCallback(
    (section: WorkspaceDockSection) => {
      const showing =
        dock.open &&
        dock.section === section &&
        isDockSectionAvailable(section, availability);
      if (showing) {
        dispatch(setDockOpen(false));
        return;
      }
      if (!isDockSectionAvailable(section, availability)) {
        dispatch(setPanelsForced(true));
      }
      dispatch(setDockSection(section));
      dispatch(setDockOpen(true));
    },
    [availability, dispatch, dock.open, dock.section],
  );

  return (
    <nav aria-label="Workspace sections" className={styles.rail}>
      {daemonUrl && canSubscribe("daemon.identity") && (
        <div className={styles.slot}>
          <Tooltip content="Daemon console">
            <Button
              asChild
              aria-label="Daemon console"
              className={styles.daemonButton}
              leftIcon={DaemonConsoleIcon}
              size="sm"
              variant="ghost"
            >
              <a href={daemonUrl} />
            </Button>
          </Tooltip>
        </div>
      )}
      <div className={styles.slot}>
        <Tooltip content="Home">
          <IconButton
            aria-label="Home"
            aria-pressed={isHome}
            className={styles.button}
            icon={HomeLogo}
            onClick={goHome}
            size="sm"
            variant="ghost"
          />
        </Tooltip>
      </div>
      {host === "web" && (
        <div className={styles.slot}>
          <WorkspaceSwitcher placement="rail" className={styles.button} />
        </div>
      )}
      {RAIL_ITEMS.map((item) => {
        const badgeCount =
          item.id === "python"
            ? artifactCount
            : item.id === "agents"
              ? agentCount
              : item.id === "git"
                ? changedCount
                : item.id === "activity"
                  ? activeChatCount
                  : 0;
        const activitySuffix =
          item.id !== "activity"
            ? ""
            : `${activeChatsAttention ? ", needs attention" : ""}${
                activeChats.staleReason === "offline"
                  ? ", last known (engine offline)"
                  : activeChats.staleReason === "refresh_failed"
                    ? ", last known (refresh failed)"
                    : ""
              }`;
        const countDescription = `${countDescriptionFor(
          item.id,
          badgeCount,
        )}${activitySuffix}`;
        const descriptionId = `${railId}-${item.id}-count`;
        return (
          <div className={styles.slot} key={item.id}>
            <Tooltip
              content={`${item.label} ${item.shortcut}${
                badgeCount > 0 ? ` — ${countDescription}` : ""
              }`}
            >
              <IconButton
                aria-describedby={badgeCount > 0 ? descriptionId : undefined}
                aria-label={item.label}
                aria-pressed={isShowing(item.id)}
                className={styles.button}
                icon={item.icon}
                onClick={() => handleSelect(item.id)}
                size="sm"
                variant="ghost"
              />
            </Tooltip>
            {badgeCount > 0 ? (
              <Badge
                aria-hidden="true"
                className={classNames(styles.badge, "rf-enter-scale")}
                key={badgeCount}
                size="xs"
                tone={
                  item.id === "activity" && activeChatsAttention
                    ? "danger"
                    : "accent"
                }
              >
                {badgeCount > 99 ? "99+" : badgeCount}
              </Badge>
            ) : null}
            {badgeCount > 0 ? (
              <span className={styles.srOnly} id={descriptionId}>
                {countDescription}
              </span>
            ) : null}
          </div>
        );
      })}
      <AppRail className={styles.button} />
      {canSubscribe("browser.status") && (
        <BrowserRail className={styles.button} />
      )}
      {canSubscribe("buddy.state") && (
        <BuddyRailButton className={styles.bottomSlot} />
      )}
    </nav>
  );
}
