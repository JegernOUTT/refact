import { useEffect, useMemo, useState } from "react";
import { shallowEqual } from "react-redux";
import { isAppCatalog } from "../../services/refact/apps";
import { selectBusProjection } from "../../services/refact/eventBus/store";
import type { RootState } from "../../app/store";
import { visibleText } from "../../components/ChatContent/ToolCard/safeText";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  browserFaviconBlob,
  tabsApi,
  type BrowserFaviconRequest,
} from "../../services/refact/browserShell/tabs";
import type { ShellTabState } from "../../services/refact/browserShellEvents";
import {
  browserAgentStepLabel,
  browserTabOwnerChatId,
  browserTabTitle,
  mostRecentChatTab,
  nonBlank,
  type BrowserTabTitleSource,
} from "../Browser/browserTabTitle";
import { selectBrowserTabHintNames } from "../Browser/browserViews";
import {
  selectAgentActivity,
  selectShellTabs,
} from "../Browser/shell/browserShellSlice";
import { useProjectBrowserProjection } from "../Browser/useProjectBrowserStatus";
import {
  selectThreadDisplayMetadata,
  selectTabsDisplayData,
  type TabDisplayData,
} from "../Chat/Thread";
import { selectOpenTasksFromRoot, type OpenTask } from "../Tasks/tasksSlice";
import type { ChatActivity } from "../../utils/chatActivity";
import {
  worktreeDiffDescriptorFromSurfaceKey,
  gitDiffDescriptorFromSurfaceKey,
  isMainSurfaceKind,
  parseSurfaceKey,
  type MainSurfaceKind,
  type SurfaceKey,
} from "./surfaceKey";
import {
  gitDiffTitle,
  gitDiffTooltip,
  joinRepoPath,
} from "./GitPanel/diff/gitDiffDescriptor";
import { selectBrowserViewOwners } from "./workspaceSlice";

type TabSurfaceKind =
  | "app"
  | "browser"
  | "chat"
  | "task"
  | "buddy"
  | "dashboard"
  | "design"
  | "file"
  | "worktreediff"
  | "gitdiff"
  | MainSurfaceKind;

const MAIN_SURFACE_INFO = {
  git: { title: "Git" },
} as const;

const pathBasename = (path: string): string => {
  const normalized = path.replace(/\\/g, "/");
  return normalized.slice(normalized.lastIndexOf("/") + 1) || path;
};

export type TabDisplayInfo = {
  title: string;
  tooltip?: string;
  kind: TabSurfaceKind;
  mode?: string;
  filePath?: string;
  project?: string;
  root?: string;
  branch?: string;
  taskId?: string;
  context?: string;
  session_state?: string;
  activity?: ChatActivity;
  is_buddy_chat?: boolean;
  is_task_chat?: boolean;
  unreadNotificationCount: number;
  url?: string;
  faviconUrl?: string;
  busy?: boolean;
  agentActive?: boolean;
  agentTab?: boolean;
  privateTab?: boolean;
  crashed?: boolean;
  ownerChat?: string;
  agentStep?: string;
};

export type BrowserTabDisplaySource = BrowserTabTitleSource &
  Pick<
    TabDisplayInfo,
    | "faviconUrl"
    | "busy"
    | "agentActive"
    | "agentTab"
    | "privateTab"
    | "crashed"
    | "ownerChat"
    | "agentStep"
  >;

function fallbackSurfaceTitle(surfaceKey: SurfaceKey): string {
  try {
    const parsed = parseSurfaceKey(surfaceKey);
    if (parsed.kind === "dashboard") return "Dashboard";
    if (parsed.kind === "buddy") return "Buddy";
    if (parsed.kind === "gitdiff") return "Diff";
    const prefix = parsed.kind[0].toUpperCase();
    return `${prefix}${parsed.kind.slice(1)} ${parsed.id}`;
  } catch {
    return surfaceKey;
  }
}

function taskSessionState(task: OpenTask | undefined): string | undefined {
  const activeChat = task?.activeChat;
  if (activeChat?.type === "planner") {
    return task?.plannerChats.find(
      (planner) => planner.id === activeChat.chatId,
    )?.sessionState;
  }
  return task?.plannerChats[0]?.sessionState;
}

function threadContext(
  runtime: ReturnType<typeof selectThreadDisplayMetadata>[string],
): Partial<TabDisplayInfo> {
  return {
    mode: runtime?.mode,
    project: runtime?.project,
    root: runtime?.root,
    branch: runtime?.branch,
    taskId: runtime?.taskId,
  };
}

export function displayInfoForSurface(
  surfaceKey: SurfaceKey,
  tabsById: ReadonlyMap<string, TabDisplayData>,
  threads: ReturnType<typeof selectThreadDisplayMetadata>,
  tasksById: ReadonlyMap<string, OpenTask>,
  browserTabs: ReadonlyMap<string, BrowserTabDisplaySource> = new Map(),
): TabDisplayInfo {
  let parsed: ReturnType<typeof parseSurfaceKey>;
  try {
    parsed = parseSurfaceKey(surfaceKey);
  } catch {
    return {
      title: fallbackSurfaceTitle(surfaceKey),
      kind: "dashboard",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "app")
    return { title: "App", kind: "app", unreadNotificationCount: 0 };

  if (parsed.kind === "browser") {
    const tab = browserTabs.get(parsed.id);
    const url = nonBlank(tab?.url);
    return {
      title: browserTabTitle(tab),
      tooltip: url && visibleText(url),
      url: url && visibleText(url),
      kind: "browser",
      unreadNotificationCount: 0,
      faviconUrl: tab?.faviconUrl,
      busy: tab?.busy,
      agentActive: tab?.agentActive,
      agentTab: tab?.agentTab,
      privateTab: tab?.privateTab,
      crashed: tab?.crashed,
      ownerChat: tab?.ownerChat,
      agentStep: tab?.agentStep,
    };
  }

  if (parsed.kind === "task") {
    const task = tasksById.get(parsed.id);
    const planner =
      task?.plannerChats.find((item) => item.id === task.activeChat?.chatId) ??
      task?.plannerChats[0];
    const runtime = task?.activeChat
      ? threads[task.activeChat.chatId]
      : undefined;
    return {
      ...threadContext(runtime),
      mode: runtime?.mode ?? planner?.mode,
      taskId: task?.id,
      activity: runtime?.activity,
      title: task?.name ?? fallbackSurfaceTitle(surfaceKey),
      kind: "task",
      session_state: runtime?.runtimeSessionState ?? taskSessionState(task),
      unreadNotificationCount: task?.activeChat
        ? tabsById.get(task.activeChat.chatId)?.unreadNotificationCount ?? 0
        : 0,
    };
  }

  if (parsed.kind === "buddy") {
    return {
      title: "Buddy",
      kind: "buddy",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "dashboard") {
    return {
      title: "Dashboard",
      kind: "dashboard",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "design") {
    return {
      title: parsed.id === "main" ? "Design" : `Design ${parsed.id}`,
      kind: "design",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "file") {
    return {
      title: pathBasename(parsed.id),
      tooltip: parsed.id,
      filePath: parsed.id,
      kind: "file",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "worktreediff") {
    const descriptor = worktreeDiffDescriptorFromSurfaceKey(surfaceKey);
    return {
      title: `Diff · ${descriptor?.label ?? "Worktree"}`,
      tooltip: descriptor?.root ?? descriptor?.worktreeId,
      root: descriptor?.root,
      kind: "worktreediff",
      unreadNotificationCount: 0,
    };
  }

  if (parsed.kind === "gitdiff") {
    const descriptor = gitDiffDescriptorFromSurfaceKey(surfaceKey);
    return {
      title: descriptor ? gitDiffTitle(descriptor) : "Diff",
      tooltip: descriptor ? gitDiffTooltip(descriptor) : undefined,
      filePath: descriptor
        ? joinRepoPath(descriptor.root, descriptor.path)
        : undefined,
      root: descriptor?.root,
      context: descriptor ? gitDiffTooltip(descriptor) : undefined,
      kind: "gitdiff",
      unreadNotificationCount: 0,
    };
  }

  if (isMainSurfaceKind(parsed.kind)) {
    return {
      title: MAIN_SURFACE_INFO[parsed.kind].title,
      kind: parsed.kind,
      unreadNotificationCount: 0,
    };
  }

  const chatId = surfaceKey.slice("chat:".length);
  const tab = tabsById.get(chatId);
  if (tab) {
    const title = nonBlank(tab.title) ?? "New Chat";
    return {
      ...tab,
      title,
      ...threadContext(threads[chatId]),
      mode: threads[chatId]?.mode ?? tab.mode,
      tooltip: title,
      kind: "chat",
      activity: threads[chatId]?.activity ?? tab.activity,
    };
  }

  const runtime = threads[chatId];
  return {
    ...threadContext(runtime),
    title: runtime?.title ?? fallbackSurfaceTitle(surfaceKey),
    kind: "chat",
    session_state: runtime?.runtimeSessionState,
    activity: runtime?.activity ?? "idle",
    is_buddy_chat: Boolean(runtime?.is_buddy_chat),
    is_task_chat: Boolean(runtime?.is_task_chat),
    unreadNotificationCount: 0,
  };
}

export type TabDisplayInput = TabDisplayInfo;

const selectHistoryChats = (state: RootState) => state.history.chats;

const NO_FAVICONS: ReadonlyMap<string, string> = new Map();

/** Object URLs of the shell tabs' favicons, fetched while the caller is mounted and revoked when replaced or unmounted. */
function useBrowserFavicons(
  runtimeId: string | null | undefined,
  tabs: readonly ShellTabState[],
): ReadonlyMap<string, string> {
  const dispatch = useAppDispatch();
  const key = JSON.stringify(
    runtimeId
      ? tabs.flatMap((tab): BrowserFaviconRequest[] =>
          tab.favicon_rev === null
            ? []
            : [
                {
                  runtime_id: runtimeId,
                  tab_id: tab.tab_id,
                  rev: tab.favicon_rev,
                },
              ],
        )
      : [],
  );
  const requests = useMemo(
    () => JSON.parse(key) as BrowserFaviconRequest[],
    [key],
  );
  useEffect(() => {
    const subscriptions = requests.map((request) =>
      dispatch(tabsApi.endpoints.browserFavicon.initiate(request)),
    );
    return () => {
      for (const subscription of subscriptions) subscription.unsubscribe();
    };
  }, [dispatch, requests]);
  const favicons = useAppSelector(
    (state) =>
      requests.map(
        (request) =>
          tabsApi.endpoints.browserFavicon.select(request)(state).data,
      ),
    shallowEqual,
  );
  const [urls, setUrls] = useState(NO_FAVICONS);
  useEffect(() => {
    const created = new Map<string, string>();
    requests.forEach((request, index) => {
      const favicon = favicons[index];
      if (favicon)
        created.set(
          request.tab_id,
          URL.createObjectURL(browserFaviconBlob(favicon)),
        );
    });
    setUrls(created.size > 0 ? created : NO_FAVICONS);
    return () => {
      for (const url of created.values()) URL.revokeObjectURL(url);
    };
  }, [requests, favicons]);
  return urls;
}

export function useTabDisplay() {
  const views = useAppSelector((state) => state.apps.views);
  const catalog = useAppSelector((state) =>
    selectBusProjection<unknown>(state, { topic: "apps.catalog" }),
  );
  const appNames = useMemo(
    () =>
      isAppCatalog(catalog)
        ? new Map(
            catalog.apps.map(({ manifest }) => [
              manifest.app_id,
              manifest.name,
            ]),
          )
        : undefined,
    [catalog],
  );
  const tabs = useAppSelector(selectTabsDisplayData);
  const threads = useAppSelector(selectThreadDisplayMetadata);
  const history = useAppSelector(selectHistoryChats);
  const tasks = useAppSelector(selectOpenTasksFromRoot);
  const { status: browserStatus } = useProjectBrowserProjection();
  const browserNames = useAppSelector(selectBrowserTabHintNames);
  const viewOwners = useAppSelector(selectBrowserViewOwners);
  const runtimeId = browserStatus?.runtime_id;
  const shellTabs = useAppSelector((state) =>
    selectShellTabs(state, runtimeId),
  );
  const activities = useAppSelector(
    (state) =>
      shellTabs.map((tab) => selectAgentActivity(state, runtimeId, tab.tab_id)),
    shallowEqual,
  );
  const favicons = useBrowserFavicons(runtimeId, shellTabs);
  const tabsById = new Map(tabs.map((tab) => [tab.id, tab]));
  const tasksById = new Map(tasks.map((task) => [task.id, task]));
  const chatTitle = (chatId: string | null) =>
    chatId
      ? nonBlank(threads[chatId]?.title) ??
        nonBlank(chatId in history ? history[chatId].title : undefined) ??
        "Untitled chat"
      : undefined;
  const browserTabs = new Map<string, BrowserTabDisplaySource>(
    Object.entries(browserNames).map(([tabId, name]) => [tabId, { name }]),
  );
  for (const tab of browserStatus?.tabs ?? [])
    browserTabs.set(tab.tab_id, {
      ...tab,
      name: tab.name ?? browserNames[tab.tab_id],
      ownerChat: chatTitle(browserTabOwnerChatId(tab)),
    });
  shellTabs.forEach((tab, index) => {
    const activity = activities[index];
    const current = tab.agent;
    const agentActive = current !== null;
    const step =
      (current &&
      activity?.batch_id === current.batch_id &&
      activity.phase !== "end"
        ? activity.step
        : null) ?? current?.step;
    const viewChat = viewOwners[tab.tab_id] as string | undefined;
    browserTabs.set(tab.tab_id, {
      name:
        tab.owner.name ??
        browserTabs.get(tab.tab_id)?.name ??
        browserNames[tab.tab_id],
      title: tab.title,
      url: tab.url,
      faviconUrl: favicons.get(tab.tab_id),
      busy: tab.loading,
      agentActive,
      agentTab:
        tab.agent_access === "shared" &&
        viewChat !== undefined &&
        mostRecentChatTab(browserStatus?.tabs ?? [], viewChat)?.tab_id ===
          tab.tab_id,
      privateTab: tab.agent_access === "user_only",
      crashed: tab.crashed,
      ownerChat: chatTitle(tab.owner.last_chat ?? tab.owner.opened_by_chat),
      agentStep: agentActive && step ? browserAgentStepLabel(step) : undefined,
    });
  });
  return (key: SurfaceKey) =>
    views[key]
      ? {
          title: appNames?.get(views[key].appId) ?? views[key].name,
          kind: "app" as const,
          unreadNotificationCount: 0,
        }
      : displayInfoForSurface(key, tabsById, threads, tasksById, browserTabs);
}
