import {
  type CSSProperties,
  type ReactNode,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { findLeaf, type LeafPane, type PaneNode } from "../ChatPanes/panesTree";
import { push, selectCurrentPage } from "../Pages/pagesSlice";
import {
  PaneTabStrip,
  type PaneNavigationEntry,
  type PaneTabOwner,
} from "./PaneTabStrip";
import {
  isChatBoundSurface,
  isSplittableSurface,
  type SurfaceKey,
} from "./surfaceKey";
import {
  closeTab,
  closePaneTab,
  selectActiveTabId,
  selectWorkspaceFocusedChatId,
  selectTabs,
  selectWorkspaceGroups,
  setActiveTab,
} from "./workspaceSlice";
import { paneTabId } from "./paneTabIds";
import { usePaneTabGeometry } from "./usePaneTabGeometry";
import type { PaneTabFitChange } from "./paneTabFit";
import styles from "./WorkspacePaneTabs.module.css";

function PaneTabHost({
  children,
  target,
  section,
  paneId,
  focused,
}: {
  children: ReactNode;
  target?: HTMLElement;
  section?: { left: number; width: number };
  paneId: string;
  focused: boolean;
}) {
  const toolbarRef = useRef<HTMLDivElement>(null);
  const [host] = useState(() => document.createElement("div"));
  useLayoutEffect(() => {
    const destination = section
      ? toolbarRef.current
      : target ?? toolbarRef.current;
    if (!destination || host.parentElement === destination) return;
    const active = document.activeElement;
    const focusedControl =
      active instanceof HTMLElement &&
      host.contains(active) &&
      active.matches('[role="tab"], button')
        ? active
        : null;
    host.className = styles.host;
    destination.appendChild(host);
    focusedControl?.focus({ preventScroll: true });
  }, [host, section, target]);
  useLayoutEffect(() => () => host.remove(), [host]);
  return (
    <>
      <div
        ref={toolbarRef}
        hidden={!section && Boolean(target)}
        className={section ? styles.section : styles.fallback}
        data-toolbar-pane-id={section ? paneId : undefined}
        data-focused={focused}
        style={
          section
            ? ({
                "--toolbar-pane-left": `${section.left}px`,
                "--toolbar-pane-width": `${section.width}px`,
              } as CSSProperties)
            : undefined
        }
      />
      {createPortal(children, host)}
    </>
  );
}

export function WorkspaceToolbarTabs({
  onFitChange,
}: {
  onFitChange?: PaneTabFitChange;
}) {
  const dispatch = useAppDispatch();
  const tabs = useAppSelector(selectTabs);
  const groups = useAppSelector(selectWorkspaceGroups);
  const activeTabId = useAppSelector(selectActiveTabId);
  const page = useAppSelector(selectCurrentPage);
  const focusedChatId = useAppSelector(selectWorkspaceFocusedChatId);
  const navigable = (key: SurfaceKey) =>
    !isChatBoundSurface(key) || key.startsWith("app:standalone:");
  const ownerBySurface: Record<SurfaceKey, PaneTabOwner> = {};
  const leaves: LeafPane[] = [];
  const surfaceKeys: SurfaceKey[] = [];
  const visit = (node: PaneNode, tabId: SurfaceKey) => {
    if (node.kind === "split") {
      node.children.forEach((child) => visit(child, tabId));
      return;
    }
    const tabIds = node.tabIds.filter(navigable);
    if (
      tabId === activeTabId &&
      (node.tabIds.length === 0 || tabIds.length > 0)
    )
      leaves.push({ ...node, tabIds });
    for (const key of tabIds) {
      if (key in ownerBySurface) continue;
      ownerBySurface[key] = { tabId, leaf: node };
      surfaceKeys.push(key);
    }
  };
  for (const tabId of Array.from(new Set([...tabs, ...Object.keys(groups)]))) {
    const group = groups[tabId];
    if (group) visit(group.root, tabId);
  }
  for (const key of tabs) {
    if (!(key in ownerBySurface) && navigable(key) && isSplittableSurface(key))
      surfaceKeys.push(key);
  }
  const activeGroup = activeTabId ? groups[activeTabId] : undefined;
  const focusedLeaf = activeGroup
    ? findLeaf(activeGroup.root, activeGroup.focusedLeafId)
    : null;
  const focusedKey =
    focusedLeaf?.activeTabId ?? focusedLeaf?.tabIds[0] ?? activeTabId;
  const selectedKey =
    focusedKey && !navigable(focusedKey) && focusedChatId
      ? `chat:${focusedChatId}`
      : focusedKey;
  const focusedPane =
    leaves.find((pane) => selectedKey && pane.tabIds.includes(selectedKey)) ??
    leaves[0];
  const projectPanes =
    activeGroup &&
    page?.name === "chat" &&
    leaves.length > 0 &&
    !(activeGroup.root.kind === "split" && leaves.length === 1);
  const { slotRef, sections, targets } = usePaneTabGeometry(
    projectPanes ? activeTabId : null,
    JSON.stringify(leaves.map((pane) => pane.id)),
  );
  const leaf: LeafPane = {
    kind: "leaf",
    id: "toolbar",
    tabIds: surfaceKeys,
    activeTabId:
      selectedKey && surfaceKeys.includes(selectedKey) ? selectedKey : null,
  };
  const [focusKey, setFocusKey] = useState<SurfaceKey | null>(null);
  useLayoutEffect(() => {
    if (!focusKey) return;
    document.getElementById(paneTabId("toolbar", focusKey))?.focus();
    setFocusKey(null);
  }, [focusKey]);
  const activate = (key: SurfaceKey) => {
    dispatch(setActiveTab(key));
    if (page?.name !== "chat") dispatch(push({ name: "chat" }));
  };
  const selected = page && page.name !== "chat" ? null : undefined;
  const strip = (
    <PaneTabStrip
      onFitChange={onFitChange}
      leaf={leaf}
      tabId={activeTabId ?? "workspace-navigation"}
      selectedNavigationKey={selected}
      onActivateLeaf={activate}
      onFocusTab={setFocusKey}
      hidePaneActions
      ownerBySurface={ownerBySurface}
      tablistLabel="Workspace tabs"
    />
  );
  const foreignEntries: PaneNavigationEntry[] = surfaceKeys
    .filter(
      (key) =>
        projectPanes &&
        (!(key in ownerBySurface) || ownerBySurface[key].tabId !== activeTabId),
    )
    .map((key) => ({
      key,
      surfaceKey: key,
      onActivate: () => activate(key),
      onClose: () => {
        const owner = ownerBySurface[key];
        if (key in ownerBySurface)
          dispatch(
            closePaneTab({
              tabId: owner.tabId,
              leafId: owner.leaf.id,
              surfaceKey: key,
            }),
          );
        else dispatch(closeTab(key));
      },
    }));
  return (
    <div
      ref={slotRef}
      className={styles.band}
      role="group"
      aria-label="Workspace toolbar tabs"
    >
      {projectPanes ? (
        leaves.map((pane, index) => {
          const section = sections?.find((item) => item.id === pane.id);
          const target = targets[pane.id];
          const focused = pane === focusedPane;
          const active = focused ? selectedKey : pane.activeTabId;
          const content = (
            <PaneTabStrip
              onFitChange={section ? onFitChange : undefined}
              leaf={{ ...pane, id: "toolbar", activeTabId: active }}
              tabId={activeTabId ?? "workspace-navigation"}
              navigationEntries={focused ? foreignEntries : []}
              selectedNavigationKey={
                active && !pane.tabIds.includes(active) ? null : undefined
              }
              onActivateLeaf={activate}
              onFocusTab={setFocusKey}
              hidePaneActions
              ownerBySurface={ownerBySurface}
              tablistLabel={
                index === 0
                  ? "Workspace tabs"
                  : `Workspace tabs: pane ${index + 1}`
              }
            />
          );
          return (
            <PaneTabHost
              key={pane.id}
              paneId={pane.id}
              focused={focused}
              section={section}
              target={target}
            >
              {content}
            </PaneTabHost>
          );
        })
      ) : (
        <div className={styles.fallback}>{strip}</div>
      )}
    </div>
  );
}
