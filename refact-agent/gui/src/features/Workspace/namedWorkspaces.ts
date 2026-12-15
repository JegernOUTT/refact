import { createAction, createSelector, nanoid } from "@reduxjs/toolkit";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import { collectTabIds, findLeafByTab } from "../ChatPanes/panesTree";
import type { SurfaceKey } from "./surfaceKey";
import type { WorkspaceLayout, WorkspaceState } from "./workspaceSlice";

export const DEFAULT_WORKSPACE_ID = "default";
export const DEFAULT_WORKSPACE_NAME = "Default";

export type NamedWorkspace = {
  id: string;
  name: string;
  layout: WorkspaceLayout;
};

export type WorkspaceCatalog = {
  activeId: string;
  activeName: string;
  activeIndex: number;
  previousId?: string;
  inactive: NamedWorkspace[];
};

type WorkspaceRoot = { workspace: WorkspaceState };

export const switchWorkspace = createAction<
  string,
  "workspace/switchWorkspace"
>("workspace/switchWorkspace");
export const createWorkspace = createAction(
  "workspace/createWorkspace",
  ({ name, copy = false }: { name: string; copy?: boolean }) => ({
    payload: { id: nanoid(), name: name.trim(), copy },
  }),
);
export const renameWorkspace = createAction<{ id: string; name: string }>(
  "workspace/renameWorkspace",
);
export const removeWorkspace = createAction<
  string,
  "workspace/removeWorkspace"
>("workspace/removeWorkspace");
export const toggleWorkspaceZoom = createAction("workspace/toggleZoom");

export const workspaceHasSurface = (layout: WorkspaceLayout, key: SurfaceKey) =>
  layout.tabs.includes(key) ||
  Object.values(layout.groups).some((g) => g && findLeafByTab(g.root, key));

export const selectActiveWorkspaceId = ({ workspace }: WorkspaceRoot) =>
  workspace.catalog?.activeId ?? DEFAULT_WORKSPACE_ID;
export const selectPreviousWorkspaceId = ({ workspace }: WorkspaceRoot) =>
  workspace.catalog?.previousId;
export const selectWorkspaceZoom = ({ workspace }: WorkspaceRoot) =>
  workspace.zoomedSurface ?? null;

function activeLayout(state: WorkspaceState): WorkspaceLayout {
  const { catalog: _catalog, zoomedSurface: _zoomed, ...layout } = state;
  return layout;
}

function entries(state: WorkspaceState): NamedWorkspace[] {
  const catalog = state.catalog;
  const items = catalog?.inactive.slice() ?? [];
  items.splice(catalog?.activeIndex ?? 0, 0, {
    id: catalog?.activeId ?? DEFAULT_WORKSPACE_ID,
    name: catalog?.activeName ?? DEFAULT_WORKSPACE_NAME,
    layout: activeLayout(state),
  });
  return items;
}

export const selectNamedWorkspaces = createSelector(
  [(state: WorkspaceRoot) => state.workspace],
  entries,
);

export function activateWorkspace(
  items: NamedWorkspace[],
  id: string,
  previousId?: string,
): WorkspaceState {
  const index = items.findIndex((item) => item.id === id);
  const [item] = items.splice(index, 1);
  return {
    ...item.layout,
    catalog: {
      activeId: item.id,
      activeName: item.name,
      activeIndex: index,
      inactive: items,
      previousId,
    },
  };
}

export function updateCatalog(
  state: WorkspaceState,
  action: ReturnType<
    | typeof switchWorkspace
    | typeof createWorkspace
    | typeof renameWorkspace
    | typeof removeWorkspace
  >,
): WorkspaceState {
  const items = entries(state);
  const active = state.catalog?.activeId ?? DEFAULT_WORKSPACE_ID;
  const previous = state.catalog?.previousId;
  if (switchWorkspace.match(action)) {
    if (
      action.payload === active ||
      !items.some((item) => item.id === action.payload)
    )
      return state;
    return activateWorkspace(items, action.payload, active);
  }
  if (removeWorkspace.match(action)) {
    const index = items.findIndex((item) => item.id === action.payload);
    if (index <= 0) return state;
    const [removed] = items.splice(index, 1);
    const owned = new Set([
      ...removed.layout.tabs,
      ...Object.values(removed.layout.groups).flatMap((group) =>
        group ? collectTabIds(group.root) : [],
      ),
    ]);
    const drafts = [...owned].filter(
      (key) =>
        key.startsWith("chat:") &&
        isLocalDraftChatId(key.slice(5)) &&
        !items.some((item) => workspaceHasSurface(item.layout, key)),
    );
    if (drafts.length) {
      const { layout } = items[0];
      items[0] = {
        ...items[0],
        layout: {
          ...layout,
          tabs: [...layout.tabs, ...drafts],
          activeTabId: layout.activeTabId ?? drafts[0],
        },
      };
    }
    return activateWorkspace(
      items,
      active === action.payload ? DEFAULT_WORKSPACE_ID : active,
      previous === action.payload || active === action.payload
        ? undefined
        : previous,
    );
  }
  const { id } = action.payload;
  const name = action.payload.name.trim();
  if (
    !name ||
    name.length > 64 ||
    items.some(
      (item) =>
        item.id !== id && item.name.toLowerCase() === name.toLowerCase(),
    )
  )
    return state;
  if (createWorkspace.match(action)) {
    if (items.some((item) => item.id === id)) return state;
    const layout: WorkspaceLayout = action.payload.copy
      ? activeLayout(state)
      : {
          tabs: [],
          groups: {},
          activeTabId: null,
          panelsForced: state.panelsForced,
          dock: state.dock && { ...state.dock, open: false },
          drawer: state.drawer && { ...state.drawer, open: false },
        };
    items.push({ id, name, layout });
    return activateWorkspace(items, id, active);
  }
  const index = items.findIndex((item) => item.id === id);
  if (index <= 0) return state;
  items[index] = { ...items[index], name };
  return activateWorkspace(items, active, previous);
}
