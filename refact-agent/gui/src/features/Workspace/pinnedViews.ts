import {
  closeLeaf,
  collectLeafIds,
  collectTabIds,
  findLeaf,
  type LeafPane,
  type PaneNode,
} from "../ChatPanes/panesTree";
import type { TabDragPayload } from "../ChatPanes/tabDrag";
import type { PaneDropTarget } from "./paneDropTarget";
import {
  isBrowserTabSurface,
  isChatBoundSurface,
  isChatSurface,
  type ChatSurfaceKey,
  type SurfaceKey,
} from "./surfaceKey";
import type { PaneGroup } from "./workspaceSlice";

export const isPinnedView = (key: SurfaceKey): boolean =>
  isChatBoundSurface(key) && !key.startsWith("app:standalone:");

// The outermost branch with exactly one chat owns its attached views.
export function chatScope(
  root: PaneNode,
  leafId: string,
): {
  root: PaneNode;
  chatKey: ChatSurfaceKey;
} | null {
  if (!findLeaf(root, leafId)) return null;
  const chats = collectTabIds(root).filter(isChatSurface);
  if (chats.length === 1) return { root, chatKey: chats[0] };
  if (chats.length > 1 && root.kind === "split") {
    for (const child of root.children) {
      const owner = chatScope(child, leafId);
      if (owner) return owner;
    }
  }
  return null;
}

export function replacePaneNode(
  node: PaneNode,
  id: string,
  replacement: PaneNode,
): PaneNode {
  if (node.id === id) return replacement;
  if (node.kind === "leaf") return node;
  const children = node.children.map((child) =>
    replacePaneNode(child, id, replacement),
  );
  return children.every((child, index) => child === node.children[index])
    ? node
    : { ...node, children };
}

export function paneNodeIds(node: PaneNode): string[] {
  return node.kind === "leaf"
    ? [node.id]
    : [node.id, ...node.children.flatMap(paneNodeIds)];
}

export type MovePinnedViewPayload = {
  tabId: SurfaceKey;
  leafId: string;
  targetLeafId: string | null;
  surfaceKey: SurfaceKey;
  edge: Exclude<PaneDropTarget, "center">;
};

export function pinnedViewDrag(
  tabId: SurfaceKey,
  leafId: string,
  key: SurfaceKey,
): TabDragPayload {
  return {
    type: "surface",
    id: `pin:${JSON.stringify([tabId, leafId])}:${key}`,
  };
}

export function draggedPinnedView(
  payload: TabDragPayload,
  tabId: SurfaceKey,
  root: PaneNode,
): LeafPane | undefined {
  if (payload.type !== "surface" || !payload.id.startsWith("pin:")) return;
  for (const id of collectLeafIds(root)) {
    const source = findLeaf(root, id);
    if (
      source?.activeTabId &&
      isPinnedView(source.activeTabId) &&
      payload.id === pinnedViewDrag(tabId, id, source.activeTabId).id
    )
      return source;
  }
}

export function movePinnedView(
  group: PaneGroup,
  { tabId, leafId, targetLeafId, surfaceKey, edge }: MovePinnedViewPayload,
  maxLeaves: number,
): PaneGroup {
  const { root } = group;
  const source = findLeaf(root, leafId);
  const tabs = collectTabIds(root);
  const ids = paneNodeIds(root);
  const scope = chatScope(root, leafId)?.root;
  if (
    !source ||
    source.activeTabId !== surfaceKey ||
    !source.tabIds.includes(surfaceKey) ||
    !isPinnedView(surfaceKey) ||
    !tabs.includes(tabId) ||
    !scope ||
    (targetLeafId !== null && !findLeaf(scope, targetLeafId)) ||
    new Set(tabs).size !== tabs.length ||
    new Set(ids).size !== ids.length
  )
    return group;

  const moving = isBrowserTabSurface(surfaceKey)
    ? source.tabIds.filter(isBrowserTabSurface)
    : [surfaceKey];
  const remaining = source.tabIds.filter((key) => !moving.includes(key));
  if (remaining.length && collectLeafIds(root).length >= maxLeaves)
    return group;
  if (!remaining.length && leafId === targetLeafId) return group;

  const without = remaining.length
    ? replacePaneNode(scope, leafId, {
        ...source,
        tabIds: remaining,
        activeTabId: remaining[0],
      })
    : closeLeaf(scope, leafId);
  const target =
    targetLeafId === null ? without : findLeaf(without, targetLeafId);
  if (!target) return group;
  const freshId = (prefix: string) => {
    let index = 1;
    while (ids.includes(`${prefix}:${index}`)) index++;
    return `${prefix}:${index}`;
  };
  const pane: LeafPane = remaining.length
    ? {
        ...source,
        id: freshId("pinned"),
        tabIds: moving,
      }
    : source;
  const split: PaneNode = {
    kind: "split",
    id: freshId("pinned-split"),
    dir: edge === "left" || edge === "right" ? "row" : "col",
    children:
      edge === "left" || edge === "top" ? [pane, target] : [target, pane],
    sizes: [0.5, 0.5],
  };
  return {
    root: replacePaneNode(
      root,
      scope.id,
      targetLeafId === null
        ? split
        : replacePaneNode(without, targetLeafId, split),
    ),
    focusedLeafId: pane.id,
  };
}
