import classNames from "classnames";
import {
  type CSSProperties,
  type DragEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { useStore } from "react-redux";
import type { RootState } from "../../app/store";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { useDashboardLayout } from "../Dashboard/hooks/useDashboardLayout";
import {
  collectLeafIds,
  collectTabIds,
  findLeaf,
  findLeafByTab,
  type LeafPane,
  type PaneNode,
  type SplitNode,
} from "../ChatPanes/panesTree";
import {
  addSurfaceToPane,
  crossesPinnedGroup,
  focusPane,
  MAX_GROUP_LEAVES,
  positionPinnedView,
  resizeGroupSplit,
  selectGroupForTab,
  splitPaneWithSurface,
} from "./workspaceSlice";
import {
  isChatBoundSurface,
  isFileSurface,
  isChatSurface,
  isSplittableSurface,
  type SurfaceKey,
} from "./surfaceKey";
import {
  hasSplittableTabDrag,
  readTabDragSurfaceKey,
  surfaceKeyFromTabDragPayload,
  type TabDragPayload,
} from "../ChatPanes/tabDrag";
import {
  usePointerDragHost,
  usePointerDropZone,
} from "../ChatPanes/usePointerDrag";
import { pointerDragController, type Point } from "../ChatPanes/pointerDrag";
import { resolvePaneDropTarget, type PaneDropTarget } from "./paneDropTarget";
import { selectWorkspaceZoom } from "./namedWorkspaces";
import { chatScope, draggedPinnedView, isPinnedView } from "./pinnedViews";
import { PinnedViewHeader, PinViewButton } from "./PinnedViews.tsx";
import { SurfacePane } from "./SurfacePane";
import { panePanelId } from "./paneTabIds";
import { useTabDisplay } from "./tabDisplay";
import {
  PaneHeaderActions,
  PaneHeaderProvider,
  PaneSurfaceActivityProvider,
} from "./PaneHeaderContext";
import styles from "./GroupSplitView.module.css";

const MIN_RESIZE_FRACTION = 0.12;

type PaneDropEdge = Exclude<PaneDropTarget, "center">;

const paneDropDirections: Record<PaneDropEdge, "row" | "col"> = {
  left: "row",
  right: "row",
  top: "col",
  bottom: "col",
};

const paneDropPlacements: Record<PaneDropEdge, "before" | "after"> = {
  left: "before",
  right: "after",
  top: "before",
  bottom: "after",
};

type PaneSlotStyle = CSSProperties & {
  "--pane-flex": number;
};

type DividerProps = {
  dir: SplitNode["dir"];
  dragging: boolean;
  value: number;
  onPointerDown: (event: ReactPointerEvent<HTMLDivElement>) => void;
  onPointerMove: (event: ReactPointerEvent<HTMLDivElement>) => void;
  onPointerEnd: (event: ReactPointerEvent<HTMLDivElement>) => void;
  onKeyDown: (event: ReactKeyboardEvent<HTMLDivElement>) => void;
};

type SplitViewProps = {
  node: SplitNode;
  tabId: SurfaceKey;
  focusedLeafId: string;
  stacked: boolean;
  enteringLeaves: ReadonlySet<string>;
};

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, value));
}

function normalizedSizes(sizes: number[], count: number): number[] {
  if (count === 0) return [];
  if (sizes.length !== count) {
    return Array.from({ length: count }, () => 1 / count);
  }

  const positive = sizes.map((size) =>
    Number.isFinite(size) && size > 0 ? size : 0,
  );
  const total = positive.reduce((sum, size) => sum + size, 0);
  if (total <= 0) return Array.from({ length: count }, () => 1 / count);
  return positive.map((size) => size / total);
}

function resizeAtDivider(
  sizes: number[],
  dividerIndex: number,
  pointerFraction: number,
): number[] {
  if (!Number.isFinite(pointerFraction)) return sizes;

  const next = [...sizes];
  const before = next
    .slice(0, dividerIndex)
    .reduce((sum, size) => sum + size, 0);
  const pairTotal = next[dividerIndex] + next[dividerIndex + 1];
  if (pairTotal <= 0) return sizes;

  const minimum = Math.min(MIN_RESIZE_FRACTION, pairTotal / 2);
  const boundary = clamp(
    pointerFraction,
    before + minimum,
    before + pairTotal - minimum,
  );

  next[dividerIndex] = boundary - before;
  next[dividerIndex + 1] = before + pairTotal - boundary;
  return normalizedSizes(next, next.length);
}

function PaneDivider({
  dir,
  dragging,
  value,
  onPointerDown,
  onPointerMove,
  onPointerEnd,
  onKeyDown,
}: DividerProps) {
  const vertical = dir === "row";

  return (
    <div
      className={classNames(
        styles.divider,
        vertical ? styles.verticalDivider : styles.horizontalDivider,
      )}
      data-testid={
        vertical ? "workspace-vertical-divider" : "workspace-horizontal-divider"
      }
      data-dragging={dragging || undefined}
      role="separator"
      aria-orientation={vertical ? "vertical" : "horizontal"}
      aria-label="Resize workspace panes"
      aria-valuenow={Math.round(value * 100)}
      aria-valuemin={0}
      aria-valuemax={100}
      tabIndex={0}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerEnd}
      onPointerCancel={onPointerEnd}
      onLostPointerCapture={onPointerEnd}
      onKeyDown={onKeyDown}
    >
      <div className={styles.dividerHandle} />
    </div>
  );
}

function LeafView({
  leaf,
  tabId,
  focused,
  entering,
}: {
  leaf: LeafPane;
  tabId: SurfaceKey;
  focused: boolean;
  entering: boolean;
}) {
  const dispatch = useAppDispatch();
  const store = useStore<RootState>();
  const pointerDragEnabled = usePointerDragHost();
  const resolveDisplay = useTabDisplay();
  const group = useAppSelector((state) => selectGroupForTab(state, tabId));
  const canSplit =
    group && collectLeafIds(group.root).length < MAX_GROUP_LEAVES;
  const zoom = useAppSelector(selectWorkspaceZoom);
  const scope = group ? chatScope(group.root, leaf.id) : null;
  const hasPinnedViews =
    !zoom && Boolean(scope && collectTabIds(scope.root).some(isPinnedView));
  const [nativeTarget, setNativeTarget] = useState<PaneDropTarget | null>(null);
  const paneRef = useRef<HTMLElement | null>(null);
  const nativeSource = useRef<SurfaceKey | null>(null);
  const pointerSource = useRef<SurfaceKey | null>(null);
  const pointerPoint = useRef<Point>({ x: 0, y: 0 });
  const pointerSnapshot = useSyncExternalStore(
    pointerDragController.subscribe,
    pointerDragController.getSnapshot,
    pointerDragController.getSnapshot,
  );
  if (pointerSnapshot.active) pointerPoint.current = pointerSnapshot.point;
  const surfaceKey =
    leaf.activeTabId ?? (leaf.tabIds.length > 0 ? leaf.tabIds[0] : null);

  const pinned = hasPinnedViews && surfaceKey && isPinnedView(surfaceKey);
  const draftId = useAppSelector((state) =>
    surfaceKey && isChatSurface(surfaceKey)
      ? selectRuntimeById(state, surfaceKey.slice(5))?.client_draft_id
      : undefined,
  );
  const file = surfaceKey && isFileSurface(surfaceKey) ? surfaceKey : undefined;
  const recentFiles = useRef<{ active?: string; previous?: string }>({});
  const warmFile =
    file &&
    (file === recentFiles.current.active
      ? recentFiles.current.previous
      : recentFiles.current.active);
  useLayoutEffect(() => {
    recentFiles.current = { active: file, previous: warmFile };
  }, [file, warmFile]);

  const handleFocusPane = useCallback(() => {
    if (!zoom) dispatch(focusPane({ tabId, leafId: leaf.id }));
  }, [dispatch, leaf.id, tabId, zoom]);

  const targetAt = useCallback(
    (point: Point, sourceKey?: SurfaceKey | null) => {
      const pane = paneRef.current;
      if (!pane) return null;
      const target = resolvePaneDropTarget(pane.getBoundingClientRect(), point);
      if (sourceKey && isChatBoundSurface(sourceKey))
        return target === "center" ? null : target;
      const controls = pane.querySelector<HTMLElement>("[data-pane-controls]");
      const controlRect = controls?.getBoundingClientRect();
      if (
        controls &&
        getComputedStyle(controls).opacity !== "0" &&
        controlRect &&
        controlRect.width > 0 &&
        controlRect.height > 0 &&
        point.x >= controlRect.left &&
        point.x <= controlRect.right &&
        point.y >= controlRect.top &&
        point.y <= controlRect.bottom
      ) {
        return null;
      }
      if (target === "center" && (sourceKey === surfaceKey || pinned))
        return null;
      return target === "center" || canSplit ? target : null;
    },
    [canSplit, surfaceKey, pinned],
  );

  const acceptsSurface = useCallback(
    (key: SurfaceKey | null): key is SurfaceKey =>
      !zoom &&
      key !== null &&
      isSplittableSurface(key) &&
      !isChatBoundSurface(key) &&
      !crossesPinnedGroup(store.getState().workspace, tabId, key, leaf.id) &&
      (key !== surfaceKey || leaf.tabIds.length > 1),
    [store, tabId, surfaceKey, leaf.id, leaf.tabIds.length, zoom],
  );

  const performDrop = useCallback(
    (key: SurfaceKey, target: PaneDropTarget | null) => {
      if (!target || !acceptsSurface(key)) return;
      if (target === "center") {
        dispatch(addSurfaceToPane({ tabId, leafId: leaf.id, surfaceKey: key }));
      } else {
        dispatch(
          splitPaneWithSurface({
            tabId,
            leafId: leaf.id,
            surfaceKey: key,
            dir: paneDropDirections[target],
            placement: paneDropPlacements[target],
          }),
        );
      }
    },
    [acceptsSurface, dispatch, leaf.id, tabId],
  );

  useEffect(() => {
    const clear = () => {
      nativeSource.current = null;
      setNativeTarget(null);
      document.body.removeAttribute("data-rf-native-tab-drag");
    };
    const start = (event: globalThis.DragEvent) => {
      clear();
      const source =
        event.target instanceof Element
          ? event.target.closest("[data-pane-tab-key], [data-tab-surface-key]")
          : null;
      nativeSource.current =
        source?.getAttribute("data-pane-tab-key") ??
        source?.getAttribute("data-tab-surface-key") ??
        null;
      if (nativeSource.current && isSplittableSurface(nativeSource.current)) {
        document.body.setAttribute("data-rf-native-tab-drag", "true");
      }
    };
    const clearOutside = (event: globalThis.DragEvent) => {
      if (
        !(
          event.target instanceof Node &&
          paneRef.current?.contains(event.target)
        )
      )
        setNativeTarget(null);
    };
    const rememberPoint = (event: PointerEvent) => {
      pointerPoint.current = { x: event.clientX, y: event.clientY };
    };
    const keydown = (event: KeyboardEvent) => {
      if (event.key === "Escape") clear();
    };
    window.addEventListener("dragstart", start, true);
    window.addEventListener("dragover", clearOutside, true);
    window.addEventListener("dragend", clear, true);
    window.addEventListener("drop", clear, true);
    window.addEventListener("blur", clear);
    window.addEventListener("keydown", keydown, true);
    window.addEventListener("pointerup", rememberPoint, true);
    return () => {
      window.removeEventListener("dragstart", start, true);
      window.removeEventListener("dragover", clearOutside, true);
      window.removeEventListener("dragend", clear, true);
      window.removeEventListener("drop", clear, true);
      window.removeEventListener("blur", clear);
      window.removeEventListener("keydown", keydown, true);
      window.removeEventListener("pointerup", rememberPoint, true);
      document.body.removeAttribute("data-rf-native-tab-drag");
    };
  }, []);

  const handlePaneDragOver = useCallback(
    (event: DragEvent<HTMLElement>) => {
      const key =
        readTabDragSurfaceKey(event.dataTransfer) ?? nativeSource.current;
      if (
        !(
          hasSplittableTabDrag(event.dataTransfer) ||
          Array.from(event.dataTransfer.types).includes(
            "application/x-refact-surface-tab",
          )
        ) ||
        !acceptsSurface(key)
      ) {
        setNativeTarget(null);
        return;
      }
      const target = targetAt({ x: event.clientX, y: event.clientY }, key);
      setNativeTarget(target);
      if (target) {
        event.preventDefault();
        event.dataTransfer.dropEffect = "move";
      }
    },
    [acceptsSurface, targetAt],
  );

  const handlePaneDragLeave = useCallback((event: DragEvent<HTMLElement>) => {
    if (
      event.relatedTarget instanceof Node &&
      event.currentTarget.contains(event.relatedTarget)
    )
      return;
    setNativeTarget(null);
  }, []);

  const handlePaneDrop = useCallback(
    (event: DragEvent) => {
      setNativeTarget(null);
      const key = readTabDragSurfaceKey(event.dataTransfer);
      if (!acceptsSurface(key)) return;
      event.preventDefault();
      event.stopPropagation();
      performDrop(key, targetAt({ x: event.clientX, y: event.clientY }, key));
    },
    [acceptsSurface, performDrop, targetAt],
  );

  const paneAccepts = useCallback(
    (payload: TabDragPayload) => {
      const source = group && draggedPinnedView(payload, tabId, group.root);
      pointerSource.current =
        source?.activeTabId ?? surfaceKeyFromTabDragPayload(payload);
      return source
        ? Boolean(
            scope && source.id !== leaf.id && findLeaf(scope.root, source.id),
          )
        : acceptsSurface(pointerSource.current);
    },
    [acceptsSurface, group, scope, tabId, leaf.id],
  );

  const panePointerDrop = usePointerDropZone({
    enabled: !zoom && (pointerDragEnabled || hasPinnedViews),
    accepts: paneAccepts,
    onDrop: (payload) => {
      if (!paneAccepts(payload)) return;
      const key = pointerSource.current;
      const target = targetAt(pointerPoint.current, key);
      if (!key || !target) return;
      const source = group && draggedPinnedView(payload, tabId, group.root);
      if (source && target !== "center") {
        dispatch(
          positionPinnedView({
            tabId,
            leafId: source.id,
            targetLeafId: leaf.id,
            surfaceKey: key,
            edge: target,
          }),
        );
      } else {
        performDrop(key, target);
      }
      setNativeTarget(null);
    },
  });

  const previewTarget = pointerSnapshot.active
    ? panePointerDrop.isOver
      ? targetAt(pointerSnapshot.point, pointerSource.current)
      : null
    : nativeTarget;
  const { ref: pointerDropRef } = panePointerDrop;
  const setPaneRef = useCallback(
    (node: HTMLElement | null) => {
      paneRef.current = node;
      pointerDropRef(node);
    },
    [pointerDropRef],
  );

  return (
    <PaneHeaderProvider>
      <section
        ref={setPaneRef}
        className={classNames(
          styles.pane,
          surfaceKey && isChatSurface(surfaceKey) && styles.chatPane,
          pinned && styles.pinnedPane,
          entering && styles.paneEntering,
        )}
        aria-label={`Workspace pane ${leaf.id}`}
        data-focused={focused || undefined}
        data-pane-entering={entering || undefined}
        data-workspace-leaf-id={leaf.id}
        onMouseDownCapture={(event) => {
          if (event.button === 0) handleFocusPane();
        }}
        onPointerDownCapture={(event) => {
          if (event.button === 0) handleFocusPane();
        }}
        onClick={handleFocusPane}
        onFocusCapture={handleFocusPane}
        onDragOverCapture={handlePaneDragOver}
        onDragLeave={handlePaneDragLeave}
        onDrop={handlePaneDrop}
      >
        <div data-pane-tab-header={leaf.id} className={styles.tabHeader} />
        <div
          className={styles.paneControls}
          data-pane-controls
          data-chat-pin={
            !zoom && surfaceKey && isChatSurface(surfaceKey) ? true : undefined
          }
          aria-label="Workspace pane controls"
        >
          {!zoom && surfaceKey && isChatSurface(surfaceKey) && (
            <PinViewButton
              chatId={surfaceKey.slice(5)}
              tabId={tabId}
              leaf={leaf}
              display={resolveDisplay}
            />
          )}
          {pinned && surfaceKey && (
            <PinnedViewHeader
              tabId={tabId}
              leaf={leaf}
              surfaceKey={surfaceKey}
              display={resolveDisplay}
            />
          )}
          <PaneHeaderActions className={styles.fileActions} />
        </div>
        {previewTarget ? (
          <div className={styles.previewBody} aria-hidden="true">
            <div
              className={styles.dropPreview}
              data-testid="workspace-pane-drop-preview"
              data-drop-target={previewTarget}
            >
              {previewTarget === "center" ? (
                <span className={styles.joinHint}>Join tabs</span>
              ) : null}
            </div>
          </div>
        ) : null}
        {leaf.tabIds
          .filter(
            (key) => key === surfaceKey || (!zoom && !isChatBoundSurface(key)),
          )
          .map((key) => (
            <div
              key={key === surfaceKey && draftId ? `chat:${draftId}` : key}
              className={styles.paneBody}
              hidden={key !== surfaceKey}
              role="tabpanel"
              id={panePanelId(leaf.id, key)}
              aria-label={resolveDisplay(key).title}
            >
              {key === surfaceKey || key === warmFile ? (
                <PaneSurfaceActivityProvider
                  active={key === surfaceKey}
                  focused={focused && key === surfaceKey}
                >
                  <SurfacePane
                    surfaceKey={key}
                    focused={focused && key === surfaceKey}
                  />
                </PaneSurfaceActivityProvider>
              ) : null}
            </div>
          ))}
        {leaf.tabIds.length === 0 ? (
          <div className={styles.paneBody}>
            <SurfacePane surfaceKey={null} />
          </div>
        ) : null}
      </section>
    </PaneHeaderProvider>
  );
}

function PaneNodeView({
  node,
  tabId,
  focusedLeafId,
  stacked,
  enteringLeaves,
}: {
  node: PaneNode;
  tabId: SurfaceKey;
  focusedLeafId: string;
  stacked: boolean;
  enteringLeaves: ReadonlySet<string>;
}) {
  if (node.kind === "leaf") {
    return (
      <LeafView
        leaf={node}
        tabId={tabId}
        focused={focusedLeafId === node.id}
        entering={enteringLeaves.has(node.id)}
      />
    );
  }

  return (
    <SplitView
      node={node}
      tabId={tabId}
      focusedLeafId={focusedLeafId}
      stacked={stacked}
      enteringLeaves={enteringLeaves}
    />
  );
}

function SplitView({
  node,
  tabId,
  focusedLeafId,
  stacked,
  enteringLeaves,
}: SplitViewProps) {
  const dispatch = useAppDispatch();
  const containerRef = useRef<HTMLDivElement>(null);
  const [draggingDivider, setDraggingDivider] = useState<number | null>(null);
  const sizes = normalizedSizes(node.sizes, node.children.length);
  const childSignature = JSON.stringify(node.children.map((child) => child.id));

  const resizeSession = useRef<{
    pointerId: number;
    dividerIndex: number;
    element: HTMLDivElement;
    sizes: number[];
    childIds: string[];
  } | null>(null);

  const endResize = useCallback(() => {
    const session = resizeSession.current;
    resizeSession.current = null;
    setDraggingDivider(null);
    if (session?.element.hasPointerCapture(session.pointerId)) {
      session.element.releasePointerCapture(session.pointerId);
    }
  }, []);

  useEffect(() => {
    window.addEventListener("blur", endResize);
    return () => {
      window.removeEventListener("blur", endResize);
      endResize();
    };
  }, [endResize, node.dir, stacked, childSignature]);

  const handleDividerPointerDown = (
    dividerIndex: number,
    event: ReactPointerEvent<HTMLDivElement>,
  ) => {
    if (event.button !== 0 || resizeSession.current) return;
    event.preventDefault();
    event.stopPropagation();
    event.currentTarget.focus();
    event.currentTarget.setPointerCapture(event.pointerId);
    resizeSession.current = {
      pointerId: event.pointerId,
      dividerIndex,
      element: event.currentTarget,
      sizes,
      childIds: node.children.map((child) => child.id),
    };
    setDraggingDivider(dividerIndex);
  };

  const handleDividerPointerMove = (
    event: ReactPointerEvent<HTMLDivElement>,
  ) => {
    const session = resizeSession.current;
    const container = containerRef.current;
    if (!session || session.pointerId !== event.pointerId || !container) return;
    if (JSON.stringify(session.childIds) !== childSignature) {
      endResize();
      return;
    }
    const rect = container.getBoundingClientRect();
    const length = node.dir === "row" ? rect.width : rect.height;
    if (!Number.isFinite(length) || length <= 0) return;
    const start = node.dir === "row" ? rect.left : rect.top;
    const pointer = node.dir === "row" ? event.clientX : event.clientY;
    dispatch(
      resizeGroupSplit({
        tabId,
        splitId: node.id,
        childIds: session.childIds,
        sizes: resizeAtDivider(
          session.sizes,
          session.dividerIndex,
          (pointer - start) / length,
        ),
      }),
    );
  };

  const handleDividerPointerEnd = (
    event: ReactPointerEvent<HTMLDivElement>,
  ) => {
    if (resizeSession.current?.pointerId === event.pointerId) endResize();
  };

  const handleDividerKeyDown = (
    dividerIndex: number,
    event: ReactKeyboardEvent<HTMLDivElement>,
  ) => {
    const decrease = node.dir === "row" ? "ArrowLeft" : "ArrowUp";
    const increase = node.dir === "row" ? "ArrowRight" : "ArrowDown";
    const boundary = sizes
      .slice(0, dividerIndex + 1)
      .reduce((sum, size) => sum + size, 0);
    let next: number;
    if (event.key === decrease) next = boundary - 0.02;
    else if (event.key === increase) next = boundary + 0.02;
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = 1;
    else if (event.key === "Escape" && resizeSession.current) {
      event.preventDefault();
      endResize();
      return;
    } else return;
    event.preventDefault();
    dispatch(
      resizeGroupSplit({
        tabId,
        splitId: node.id,
        childIds: node.children.map((child) => child.id),
        sizes: resizeAtDivider(sizes, dividerIndex, next),
      }),
    );
  };

  return (
    <div
      ref={containerRef}
      className={classNames(
        styles.split,
        node.dir === "row" ? styles.row : styles.col,
        stacked && styles.stackedSplit,
      )}
      data-resizing={draggingDivider !== null || undefined}
      data-pane-split-id={node.id}
      data-pane-split-dir={node.dir}
    >
      {node.children.map((child, index) => (
        <div
          key={child.id}
          className={styles.paneSlot}
          data-pane-index={index}
          style={{ "--pane-flex": sizes[index] } as PaneSlotStyle}
        >
          <PaneNodeView
            node={child}
            tabId={tabId}
            focusedLeafId={focusedLeafId}
            stacked={stacked}
            enteringLeaves={enteringLeaves}
          />
          {!stacked && index < node.children.length - 1 ? (
            <PaneDivider
              dir={node.dir}
              dragging={draggingDivider === index}
              value={sizes
                .slice(0, index + 1)
                .reduce((sum, size) => sum + size, 0)}
              onPointerDown={(event) => handleDividerPointerDown(index, event)}
              onPointerMove={handleDividerPointerMove}
              onPointerEnd={handleDividerPointerEnd}
              onKeyDown={(event) => handleDividerKeyDown(index, event)}
            />
          ) : null}
        </div>
      ))}
    </div>
  );
}

function zoomTree(node: PaneNode, surfaceKey: SurfaceKey): PaneNode {
  if (node.kind === "leaf") return { ...node, activeTabId: surfaceKey };
  return {
    ...node,
    sizes: [1],
    children: node.children
      .filter((child) => findLeafByTab(child, surfaceKey))
      .map((child) => zoomTree(child, surfaceKey)),
  };
}

export function GroupSplitView({ tabId }: { tabId: SurfaceKey }) {
  const containerRef = useRef<HTMLDivElement>(null);
  const group = useAppSelector((state) => selectGroupForTab(state, tabId));
  const breakpoint = useDashboardLayout(containerRef);
  const zoom = useAppSelector(selectWorkspaceZoom);
  const zoomLeaf = zoom && group ? findLeafByTab(group.root, zoom) : null;
  const stacked = !zoomLeaf && breakpoint !== "wide";
  const leafSignature = JSON.stringify(group ? collectLeafIds(group.root) : []);
  const previousLeaves = useRef<Set<string>>();
  const enteringLeaves = useMemo(() => {
    const ids = JSON.parse(leafSignature) as string[];
    return new Set(
      previousLeaves.current
        ? ids.filter((id) => !previousLeaves.current?.has(id))
        : [],
    );
  }, [leafSignature]);
  useLayoutEffect(() => {
    previousLeaves.current = new Set(JSON.parse(leafSignature) as string[]);
  }, [leafSignature]);

  if (!group) return null;

  return (
    <div
      ref={containerRef}
      className={classNames(styles.layout, stacked && styles.stackedLayout)}
      data-breakpoint={breakpoint}
      data-stacked={stacked || undefined}
      data-workspace-group-tab-id={tabId}
    >
      <div className={styles.tree}>
        <PaneNodeView
          node={zoom && zoomLeaf ? zoomTree(group.root, zoom) : group.root}
          tabId={tabId}
          focusedLeafId={zoomLeaf?.id ?? group.focusedLeafId}
          stacked={stacked}
          enteringLeaves={enteringLeaves}
        />
      </div>
    </div>
  );
}
