import type { RootState } from "../../app/store";
import {
  canSubscribe,
  getEventBusAccount,
} from "../../services/refact/eventBus/account";
import { projectWorkspaceLayout } from "../../utils/chatUiPersistence";
import {
  collectTabIds,
  findLeaf,
  findLeafByTab,
  type PaneNode,
} from "../ChatPanes/panesTree";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import {
  activateWorkspace,
  DEFAULT_WORKSPACE_ID,
  DEFAULT_WORKSPACE_NAME,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
  type NamedWorkspace,
} from "./namedWorkspaces";
import { sharedWorkspacesReceived } from "./sharedWorkspaceStatus";
import {
  isAppSurface,
  isBrowserTabSurface,
  isChatSurface,
  isFileSurface,
} from "./surfaceKey";
import {
  insertBrowserTabInWorkspace,
  selectBrowserWindows,
  type WorkspaceLayout,
} from "./workspaceSlice";

export type SharedLayout = Pick<
  WorkspaceLayout,
  "tabs" | "activeTabId" | "groups"
>;
export type SharedWorkspace = {
  id: string;
  name: string;
  layout: SharedLayout;
};
export type SavedWorkspace = SharedWorkspace & {
  revision: number;
  projection?: string;
};

export const shareableSurface = (key: string) =>
  (/^(?:chat|task|app(?::standalone)?):[A-Za-z0-9_-]{1,128}$/u.test(key) &&
    !Object.prototype.hasOwnProperty.call(
      Object.prototype,
      key.slice(key.lastIndexOf(":") + 1),
    )) ||
  isBrowserTabSurface(key) ||
  key === "git:main" ||
  key === "buddy:home" ||
  /^file:(?:\/|[a-zA-Z]:[\\/])/u.test(key);

export function isLocalWorkspaceFile(key: string, projectRoot: string) {
  if (!isFileSurface(key)) return false;
  const path = key.slice("file:".length).replace(/\\/gu, "/");
  const prefix = projectRoot.endsWith("/") ? projectRoot : `${projectRoot}/`;
  if (!projectRoot || !path.startsWith(prefix)) return true;
  return path
    .slice(prefix.length)
    .split("/")
    .some((part) => /^(?:\.refact|\.git|\.\.)$/iu.test(part));
}

const sharedByCaller = (key: string, projectRoot: string) =>
  shareableSurface(key) &&
  !isLocalWorkspaceFile(key, projectRoot) &&
  (!isBrowserTabSurface(key) || getEventBusAccount() === null) &&
  (!isAppSurface(key) || canSubscribe("apps.views"));

export function portableWorkspace(
  { id, name, layout }: NamedWorkspace,
  projectRoot: string,
  previous?: SharedLayout,
): SharedWorkspace {
  const projected = projectWorkspaceLayout(
    layout,
    (key) => sharedByCaller(key, projectRoot),
    previous,
  );
  for (const [key, group] of Object.entries(projected.groups)) {
    if (!group) continue;
    let index = 0;
    let focusedLeafId = "";
    const encode = (node: PaneNode): PaneNode => {
      const id = `n${index++}`;
      if (node.kind === "split")
        return {
          kind: "split",
          id,
          dir: node.dir,
          children: node.children.map(encode),
          sizes: node.sizes,
        };
      if (node.id === group.focusedLeafId) focusedLeafId = id;
      return {
        kind: "leaf",
        id,
        tabIds: node.tabIds,
        activeTabId: node.activeTabId,
      };
    };
    const root = encode(group.root);
    projected.groups[key] = { root, focusedLeafId };
  }
  return { id, name, layout: projected };
}

export function surfaces(layout: SharedLayout) {
  return new Set([
    ...layout.tabs,
    ...Object.values(layout.groups).flatMap((group) =>
      group ? collectTabIds(group.root) : [],
    ),
  ]);
}

function chatIds(entries: NamedWorkspace[]) {
  const result = new Set<string>();
  for (const { layout } of entries)
    for (const key of surfaces(layout))
      if (isChatSurface(key)) result.add(key.slice(5));
  return result;
}

type Group = SharedLayout["groups"][string];

function visibleTabs(group: Group): string[] {
  const visit = (node: PaneNode): string[] => {
    if (node.kind === "split") return node.children.flatMap(visit);
    return node.activeTabId ? [node.activeTabId] : [];
  };
  return group ? visit(group.root) : [];
}

// A peer's update brings its arrangement, but each open browser tab keeps
// showing what it showed while that is still in the layout: what had focus,
// then the panes beside it, then those of its background tabs.
function keepSelection(remote: SharedLayout, local: SharedLayout) {
  const active = local.activeTabId ?? "";
  const group = local.groups[active];
  const focused =
    group && findLeaf(group.root, group.focusedLeafId)?.activeTabId;
  const onScreen = group
    ? [...(focused ? [focused] : []), ...visibleTabs(group)]
    : [active];
  const shown = [
    ...onScreen,
    ...Object.values(local.groups).flatMap(visibleTabs),
  ];
  const tabOf = (surface: string) =>
    Object.entries(remote.groups).find(
      ([, group]) => group && findLeafByTab(group.root, surface),
    )?.[0] ?? remote.tabs.find((key) => key === surface);
  const kept = onScreen.find(tabOf) ?? active;
  const show = (node: PaneNode): PaneNode =>
    node.kind === "split"
      ? { ...node, children: node.children.map(show) }
      : {
          ...node,
          activeTabId:
            shown.find((tab) => node.tabIds.includes(tab)) ?? node.activeTabId,
        };
  const groups: SharedLayout["groups"] = {};
  for (const [key, group] of Object.entries(remote.groups))
    if (group)
      groups[key] = {
        root: show(group.root),
        focusedLeafId:
          findLeafByTab(group.root, kept)?.id ?? group.focusedLeafId,
      };
  return { ...remote, activeTabId: tabOf(kept) ?? remote.activeTabId, groups };
}

function withLocalTabs(
  remote: SharedLayout,
  projectRoot: string,
  local?: WorkspaceLayout,
): WorkspaceLayout {
  if (!local) return remote;
  const keys = [...surfaces(local)].filter(
    (key) => !sharedByCaller(key, projectRoot) && !isBrowserTabSurface(key),
  );
  const active = local.activeTabId
    ? local.groups[local.activeTabId]
    : undefined;
  const selected = keys.find((key) => {
    if (!active) return key === local.activeTabId;
    const leaf = findLeafByTab(active.root, key);
    return leaf?.activeTabId === key && leaf.id === active.focusedLeafId;
  });
  const result: WorkspaceLayout = {
    ...local,
    ...remote,
    tabs: [...remote.tabs, ...keys],
    groups: { ...remote.groups },
  };
  if (keys.length) {
    for (const key of keys)
      result.groups[key] = {
        root: { kind: "leaf", id: "root", tabIds: [key], activeTabId: key },
        focusedLeafId: "root",
      };
    if (selected !== undefined || !result.activeTabId)
      result.activeTabId = selected ?? keys[0];
  }
  if (getEventBusAccount()?.role === "admin") {
    for (const { chatId, tabIds, activeTabId } of selectBrowserWindows({
      workspace: local,
    })) {
      for (const tabId of tabIds) {
        insertBrowserTabInWorkspace(result, {
          chatId,
          tabId,
          activate: tabId === activeTabId,
          automatic: true,
        });
      }
    }
  }
  return result;
}

export function receiveCatalog(
  state: RootState,
  records: SharedWorkspace[],
  keepLocal: ReadonlySet<string>,
  projectRoot: string,
  previousCatalog: ReadonlyMap<string, SavedWorkspace>,
  live = false,
) {
  const local = selectNamedWorkspaces(state);
  const active = selectActiveWorkspaceId(state);
  const byId = new Map(local.map((entry) => [entry.id, entry]));
  const next: NamedWorkspace[] = records.flatMap((record) => {
    const { id, name } = record;
    const old = byId.get(id);
    if (keepLocal.has(id)) return old ? [old] : [];
    const layout =
      live && old && id === active
        ? keepSelection(record.layout, old.layout)
        : record.layout;
    const same =
      old &&
      JSON.stringify(portableWorkspace(old, projectRoot, layout).layout) ===
        JSON.stringify(layout);
    return [
      {
        id,
        name,
        layout: same
          ? old.layout
          : withLocalTabs(layout, projectRoot, old?.layout),
      },
    ];
  });
  for (const entry of local)
    if (keepLocal.has(entry.id) && !records.some((r) => r.id === entry.id))
      next.push(entry);
  const defaultIndex = next.findIndex(
    (entry) => entry.id === DEFAULT_WORKSPACE_ID,
  );
  const [base] =
    defaultIndex < 0
      ? [
          {
            id: DEFAULT_WORKSPACE_ID,
            name: DEFAULT_WORKSPACE_NAME,
            layout: { tabs: [], activeTabId: null, groups: {} },
          },
        ]
      : next.splice(defaultIndex, 1);
  next.unshift(base);
  const before = chatIds(local);
  const after = chatIds(next);
  const removed = [...before].filter((id) => !after.has(id));
  const rescued = removed.filter(isLocalDraftChatId).map((id) => `chat:${id}`);
  if (rescued.length)
    next[0] = {
      ...base,
      layout: {
        ...base.layout,
        tabs: [...base.layout.tabs, ...rescued],
        activeTabId: base.layout.activeTabId ?? rescued[0],
      },
    };
  const previous = state.workspace.catalog?.previousId;
  const workspace = activateWorkspace(
    next,
    next.some((entry) => entry.id === active) ? active : DEFAULT_WORKSPACE_ID,
    previous && next.some((entry) => entry.id === previous)
      ? previous
      : undefined,
  );
  const zoom = state.workspace.zoomedSurface;
  if (
    zoom &&
    workspace.catalog?.activeId === active &&
    surfaces(workspace).has(zoom)
  )
    workspace.zoomedSurface = zoom;
  return sharedWorkspacesReceived({
    workspace,
    catalogAppKeys: records.map(({ id, layout }) => {
      const previous = previousCatalog.get(id);
      const keys = surfaces(layout);
      if (previous) for (const key of surfaces(previous.layout)) keys.add(key);
      return { id, keys: [...keys].filter(isAppSurface) };
    }),
    chats: [...after].map((id) => ({
      id,
      title: Object.prototype.hasOwnProperty.call(state.history.chats, id)
        ? state.history.chats[id].title
        : undefined,
    })),
    removed: removed.filter((id) => !isLocalDraftChatId(id)),
  });
}
