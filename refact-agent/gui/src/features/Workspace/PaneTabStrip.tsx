import { useStore } from "react-redux";
import type { RootState } from "../../app/store";
import { useConfig } from "../../hooks/useConfig";
import {
  contentRouteForSurface,
  contentRouteHref,
  isPrimaryContentClick,
} from "../../utils/contentRoutes";
import { ChatActivityStatus } from "../../components/ChatActivity/ChatActivityStatus";
import { activityFromSessionState } from "../../utils/chatActivity";
import classNames from "classnames";
import {
  Columns3,
  Rows3,
  Ellipsis,
  X,
  FileDiff,
  FileText,
  GitBranch,
  AppWindow,
  Globe,
  Palette,
  Bot,
  LoaderCircle,
  Lock,
  TriangleAlert,
} from "lucide-react";
import {
  useId,
  useMemo,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import {
  Badge,
  FieldText,
  Icon,
  IconButton,
  Menu,
  Popover,
  StatusDot,
  Tooltip,
  VirtualList,
  type VirtualListHandle,
} from "../../components/ui";
import { useAppDispatch } from "../../hooks";
import {
  BrowserTabCloseConfirm,
  BrowserTabMenu,
  type BrowserTabMenuTarget,
} from "../Browser/shell/BrowserTabMenu";
import { useBrowserTabCommands } from "../Browser/shell/useBrowserTabCommands";
import { useTabDisplay, type TabDisplayInfo } from "./tabDisplay";
import { TabHoverDetails } from "./TabHoverDetails";
import { useTabMotion } from "./useTabMotion";
import { isPinnedView } from "./pinnedViews";
import { findLeafByTab, type LeafPane } from "../ChatPanes/panesTree";
import { beginPointerDragGesture } from "../ChatPanes/pointerDrag";
import {
  hasSplittableTabDrag,
  readTabDragSurfaceKey,
  setTabDragData,
  surfaceKeyFromTabDragPayload,
  type TabDragPayload,
} from "../ChatPanes/tabDrag";
import {
  usePointerDragHost,
  usePointerDropZone,
} from "../ChatPanes/usePointerDrag";
import {
  browserTabIdFromSurfaceKey,
  isSplittableSurface,
  type SurfaceKey,
} from "./surfaceKey";
import {
  addSurfaceToPane,
  crossesPinnedGroup,
  reorderTabs,
  closePane,
  closePaneTab,
  closeTab,
  setActiveTab,
  focusPane,
  reorderPaneTabs,
  setPaneActive,
  splitTab,
} from "./workspaceSlice";
import { PaneHeaderActions } from "./PaneHeaderContext";
import { panePanelId, paneTabId } from "./paneTabIds";
import {
  fitPaneTabs,
  paneTabCandidates,
  type PaneTabFitChange,
} from "./paneTabFit";
import styles from "./PaneTabStrip.module.css";

type LocalTab = {
  key: SurfaceKey;
  title: string;
  file: boolean;
  display: TabDisplayInfo;
};
export type PaneNavigationEntry = {
  key: string;
  surfaceKey: SurfaceKey;
  display?: TabDisplayInfo;
  onActivate: () => void;
  onClose?: () => void;
  controlsId?: string;
  onDropSurface?: (key: SurfaceKey) => void;
};
type RenderTab = LocalTab & { navigation?: PaneNavigationEntry };
export type PaneTabOwner = { tabId: SurfaceKey; leaf: LeafPane };

export function BrowserTabIcon({ display }: { display: TabDisplayInfo }) {
  if (display.crashed)
    return (
      <Icon
        icon={TriangleAlert}
        size="sm"
        tone="danger"
        aria-label="Tab crashed"
      />
    );
  if (display.busy)
    return (
      <Icon
        icon={LoaderCircle}
        size="sm"
        tone="muted"
        className="rf-spin"
        aria-label="Loading"
      />
    );
  if (display.faviconUrl)
    return <img className={styles.favicon} src={display.faviconUrl} alt="" />;
  return <Icon icon={Globe} size="sm" tone="muted" />;
}

export function BrowserTabMarkers({ display }: { display: TabDisplayInfo }) {
  return (
    <>
      {display.agentActive ? (
        <StatusDot
          status="running"
          pulse
          role="img"
          aria-label="Agent is using this tab"
        />
      ) : display.agentTab ? (
        <Icon
          icon={Bot}
          size="sm"
          tone="muted"
          aria-label="This chat's agent tab"
        />
      ) : null}
      {display.privateTab && (
        <Icon
          icon={Lock}
          size="sm"
          tone="muted"
          aria-label="Only you can use this tab"
        />
      )}
    </>
  );
}

function TabDisplayContent({
  display,
  titleClassName,
}: {
  display: TabDisplayInfo;
  titleClassName?: string;
}) {
  const browser = display.kind === "browser";
  const icon =
    display.kind === "file"
      ? FileText
      : display.kind === "gitdiff" || display.kind === "worktreediff"
        ? FileDiff
        : display.kind === "git"
          ? GitBranch
          : display.kind === "app"
            ? AppWindow
            : display.kind === "design"
              ? Palette
              : null;
  return (
    <>
      {browser ? (
        <BrowserTabIcon display={display} />
      ) : icon ? (
        <Icon icon={icon} size="sm" tone="muted" />
      ) : (
        <ChatActivityStatus
          activity={
            display.activity ?? activityFromSessionState(display.session_state)
          }
          compact
        />
      )}
      {(display.kind === "buddy" || display.is_buddy_chat) &&
        display.title.trim().toLowerCase() !== "buddy" && (
          <Badge tone="accent" size="xs" variant="outline">
            Buddy
          </Badge>
        )}
      {(display.kind === "task" || display.is_task_chat) &&
        display.title.trim().toLowerCase() !== "task" && (
          <Badge tone="muted" size="xs" variant="outline">
            Task
          </Badge>
        )}
      <span className={titleClassName}>{display.title}</span>
      {browser && <BrowserTabMarkers display={display} />}
      {display.unreadNotificationCount > 0 && (
        <Badge
          tone="warning"
          size="xs"
          aria-label={`${display.unreadNotificationCount} unread process notifications`}
        >
          {display.unreadNotificationCount > 9
            ? "9+"
            : display.unreadNotificationCount}
        </Badge>
      )}
    </>
  );
}

function restorePaneTabFocus(workspaceOnly = false) {
  requestAnimationFrame(() => {
    const fallback = document.querySelector<HTMLElement>(
      workspaceOnly
        ? '[aria-label="Workspace tabs"] [role="tab"][aria-selected="true"]'
        : '[role="tablist"] [role="tab"][aria-selected="true"]',
    );
    fallback?.focus();
  });
}

function LocalTabButton({
  tab,
  leaf,
  tabId,
  active,
  activate,
  keys,
  close,
  focusable,
  headerLeafId = leaf.id,
  hasOwner = true,
  minimumWidth,
  openMenu,
}: {
  tab: RenderTab;
  leaf: LeafPane;
  tabId: SurfaceKey;
  active: boolean;
  activate: (key: SurfaceKey, focus?: boolean) => void;
  keys: string[];
  close: (tab: RenderTab) => void;
  focusable: boolean;
  headerLeafId?: string;
  hasOwner?: boolean;
  minimumWidth?: number;
  openMenu?: (x: number, y: number) => void;
}) {
  const dispatch = useAppDispatch();
  const pointerEnabled = usePointerDragHost();
  const store = useStore<RootState>();
  const config = useConfig();
  const route = contentRouteForSurface(tab.navigation?.surfaceKey ?? tab.key);
  const href =
    config.host === "web" && route ? contentRouteHref(route) : undefined;
  const cleanup = useRef<() => void>();
  useEffect(() => () => cleanup.current?.(), []);
  const drop = (key: SurfaceKey | null) => {
    const workspace = store.getState().workspace;
    if (key && isPinnedView(key)) {
      // A drop can reposition an existing pin, never create one.
      const group = workspace.groups[tabId];
      if (!group || !findLeafByTab(group.root, key)) return;
    }
    if (key && crossesPinnedGroup(workspace, tabId, key, leaf.id)) {
      dispatch(reorderTabs({ sourceKey: key, targetKey: tabId }));
      return;
    }
    if (tab.navigation !== undefined) {
      if (key) tab.navigation.onDropSurface?.(key);
      return;
    }
    if (!hasOwner || !key || !isSplittableSurface(key)) return;
    const fromIndex = leaf.tabIds.indexOf(key);
    if (fromIndex >= 0) {
      dispatch(
        reorderPaneTabs({
          tabId,
          leafId: leaf.id,
          fromIndex,
          toIndex: leaf.tabIds.indexOf(tab.key),
        }),
      );
    } else {
      dispatch(addSurfaceToPane({ tabId, leafId: leaf.id, surfaceKey: key }));
      dispatch(
        reorderPaneTabs({
          tabId,
          leafId: leaf.id,
          fromIndex: leaf.tabIds.length,
          toIndex: leaf.tabIds.indexOf(tab.key),
        }),
      );
    }
  };
  const canDrop = tab.navigation ? !!tab.navigation.onDropSurface : hasOwner;
  const surfaceKey = tab.navigation?.surfaceKey ?? tab.key;
  const pointerDrop = usePointerDropZone({
    enabled: pointerEnabled && canDrop,
    accepts: (payload: TabDragPayload) => {
      const key = surfaceKeyFromTabDragPayload(payload);
      return (
        canDrop &&
        key !== surfaceKey &&
        key !== null &&
        isSplittableSurface(key)
      );
    },
    onDrop: (payload) => drop(surfaceKeyFromTabDragPayload(payload)),
  });
  return (
    <div
      ref={pointerDrop.ref}
      className={classNames(
        styles.tab,
        active && styles.active,
        styles.entering,
        pointerDrop.isOver && styles.dropTarget,
      )}
      role="presentation"
      style={{ minWidth: minimumWidth }}
      data-pane-tab-key={tab.key}
      onPointerDownCapture={(event) => {
        if (event.button !== 1) return;
        event.preventDefault();
        event.stopPropagation();
      }}
      onMouseDownCapture={(event) => {
        if (event.button !== 1) return;
        event.preventDefault();
        event.stopPropagation();
      }}
      onAuxClick={(event) => {
        if (event.button !== 1) return;
        event.preventDefault();
        event.stopPropagation();
        if (!tab.navigation || tab.navigation.onClose) close(tab);
      }}
      onDragOver={(event) => {
        if (!canDrop) return;
        if (!hasSplittableTabDrag(event.dataTransfer)) return;
        event.preventDefault();
        event.stopPropagation();
        event.dataTransfer.dropEffect = "move";
      }}
      onDrop={(event) => {
        if (!canDrop) return;
        event.preventDefault();
        event.stopPropagation();
        drop(readTabDragSurfaceKey(event.dataTransfer));
      }}
    >
      <Tooltip>
        <Tooltip.Trigger asChild>
          <a
            href={href}
            role="tab"
            id={paneTabId(headerLeafId, tab.key)}
            aria-selected={active}
            aria-controls={
              tab.navigation
                ? tab.navigation.controlsId
                : hasOwner
                  ? panePanelId(leaf.id, tab.key)
                  : undefined
            }
            tabIndex={focusable ? 0 : -1}
            title={tab.display.tooltip ?? tab.title}
            className={styles.tabButton}
            draggable={!pointerEnabled && isSplittableSurface(surfaceKey)}
            onDragStart={(event) => {
              if (!isSplittableSurface(surfaceKey)) {
                event.preventDefault();
                return;
              }
              event.stopPropagation();
              event.dataTransfer.effectAllowed = "move";
              const dragKey = tab.navigation?.surfaceKey ?? tab.key;
              setTabDragData(event.dataTransfer, "surface", dragKey, dragKey);
            }}
            onPointerDown={(event) => {
              if (!pointerEnabled || !isSplittableSurface(surfaceKey)) return;
              cleanup.current?.();
              cleanup.current = beginPointerDragGesture(event, () => ({
                payload: {
                  type: "surface",
                  id: tab.navigation?.surfaceKey ?? tab.key,
                  surfaceKey: tab.navigation?.surfaceKey ?? tab.key,
                },
                label: tab.title,
              }));
            }}
            onClick={(event) => {
              if (href && !isPrimaryContentClick(event)) return;
              event.preventDefault();
              activate(tab.key);
            }}
            onContextMenu={
              openMenu &&
              ((event) => {
                event.preventDefault();
                openMenu(event.clientX, event.clientY);
              })
            }
            onKeyDown={(event) => {
              if (
                openMenu &&
                (event.key === "ContextMenu" ||
                  (event.shiftKey && event.key === "F10"))
              ) {
                event.preventDefault();
                const rect = event.currentTarget.getBoundingClientRect();
                openMenu(rect.left, rect.bottom);
                return;
              }
              const index = keys.indexOf(tab.key);
              const next =
                event.key === "Home"
                  ? 0
                  : event.key === "End"
                    ? keys.length - 1
                    : event.key === "ArrowRight"
                      ? (index + 1) % keys.length
                      : event.key === "ArrowLeft"
                        ? (index + keys.length - 1) % keys.length
                        : null;
              if (next !== null) {
                event.preventDefault();
                activate(keys[next], true);
              }
            }}
          >
            <TabDisplayContent
              display={tab.display}
              titleClassName={styles.title}
            />
          </a>
        </Tooltip.Trigger>
        <Tooltip.Content
          side="bottom"
          align="start"
          maxWidth="min(24rem, calc(100vw - 24px))"
        >
          <TabHoverDetails display={tab.display} />
        </Tooltip.Content>
      </Tooltip>
      {(!tab.navigation || tab.navigation.onClose) && (
        <button
          type="button"
          className={styles.close}
          aria-label={`Close ${tab.title}`}
          onPointerDown={(event) => event.stopPropagation()}
          onClick={(event) => {
            event.stopPropagation();
            close(tab);
          }}
        >
          <Icon icon={X} size="sm" />
        </button>
      )}
    </div>
  );
}

function TabSearch({
  tabs,
  hidden,
  select,
}: {
  tabs: RenderTab[];
  hidden: RenderTab[];
  select: (key: string) => void;
}) {
  const listId = useId();
  const list = useRef<VirtualListHandle>(null);
  const [query, setQuery] = useState("");
  const [cursor, setCursor] = useState(0);
  const term = query.trim().toLocaleLowerCase();
  const matches = term
    ? tabs.filter(
        ({ title, display }) =>
          title.toLocaleLowerCase().includes(term) ||
          display.tooltip?.toLocaleLowerCase().includes(term),
      )
    : hidden;
  const index = Math.min(cursor, matches.length - 1);
  useEffect(() => {
    if (index >= 0) list.current?.scrollIntoView({ index });
  }, [index, term]);
  return (
    <>
      <FieldText
        role="combobox"
        aria-label="Search tabs"
        aria-controls={listId}
        aria-expanded="true"
        aria-autocomplete="list"
        aria-activedescendant={index >= 0 ? `${listId}-${index}` : undefined}
        placeholder="Search tabs…"
        value={query}
        onChange={(value) => {
          setQuery(value);
          setCursor(0);
        }}
        onKeyDown={(event) => {
          if (event.nativeEvent.isComposing || index < 0) return;
          if (event.key === "Enter") {
            event.preventDefault();
            select(matches[index].key);
          } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
            event.preventDefault();
            const step = event.key === "ArrowDown" ? 1 : -1;
            setCursor((index + step + matches.length) % matches.length);
          }
        }}
      />
      <VirtualList
        id={listId}
        role="listbox"
        aria-label="Matching tabs"
        className={styles.results}
        density="compact"
        listRef={list}
        height={`min(45dvh, ${Math.max(
          1,
          Math.min(matches.length, 9),
        )} * var(--rf-control-h))`}
        items={matches}
        emptyMessage="No matching tabs"
        getItemKey={(tab) => tab.key}
        renderItem={(tab, i) => (
          <div
            id={`${listId}-${i}`}
            role="option"
            aria-posinset={i + 1}
            aria-setsize={matches.length}
            aria-selected={i === index}
            className={styles.result}
            title={tab.display.tooltip ?? tab.title}
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => select(tab.key)}
          >
            <TabDisplayContent
              display={tab.display}
              titleClassName={styles.title}
            />
            {tab.display.filePath && (
              <span className={styles.path}>{tab.display.filePath}</span>
            )}
          </div>
        )}
      />
    </>
  );
}

function TabOverflow({
  tabs,
  hidden,
  activate,
}: {
  tabs: RenderTab[];
  hidden: RenderTab[];
  activate: (key: string, focus: boolean) => void;
}) {
  const trigger = useRef<HTMLButtonElement>(null);
  const selection = useRef<string | null>(null);
  const [open, setOpen] = useState(false);
  const onCloseAutoFocus = (event: Event) => {
    const key = selection.current;
    selection.current = null;
    if (!key) return;
    event.preventDefault();
    trigger.current?.focus();
    activate(key, true);
  };
  const button = (
    <button
      type="button"
      ref={trigger}
      data-pane-tab-overflow="true"
      className={styles.overflow}
      aria-label={`${hidden.length} more pane tabs`}
    >
      +{hidden.length}
    </button>
  );
  if (hidden.length <= 8)
    return (
      <Menu>
        <Menu.Trigger asChild>{button}</Menu.Trigger>
        <Menu.Content onCloseAutoFocus={onCloseAutoFocus}>
          {hidden.map((tab) => (
            <Menu.Item
              title={tab.display.tooltip ?? tab.title}
              key={tab.key}
              onSelect={() => {
                selection.current = tab.key;
              }}
            >
              <TabDisplayContent
                display={tab.display}
                titleClassName={styles.title}
              />
            </Menu.Item>
          ))}
        </Menu.Content>
      </Menu>
    );
  return (
    <Popover open={open} onOpenChange={setOpen} responsive={false}>
      <Popover.Trigger asChild>{button}</Popover.Trigger>
      <Popover.Content
        align="end"
        maxWidth="24rem"
        onCloseAutoFocus={onCloseAutoFocus}
      >
        <TabSearch
          tabs={tabs}
          hidden={hidden}
          select={(key) => {
            selection.current = key;
            setOpen(false);
          }}
        />
      </Popover.Content>
    </Popover>
  );
}

export function PaneTabStrip({
  leaf,
  tabId,
  navigationEntries = [],
  selectedNavigationKey,
  onActivateLeaf,
  onFocusTab,
  onFitChange,
  hidePaneActions = false,
  ownerBySurface,
  tablistLabel = "Pane tabs",
}: {
  leaf: LeafPane;
  tabId: SurfaceKey;
  navigationEntries?: PaneNavigationEntry[];
  selectedNavigationKey?: string | null;
  onActivateLeaf?: (surfaceKey: SurfaceKey) => void;
  onFocusTab?: (surfaceKey: SurfaceKey) => void;
  hidePaneActions?: boolean;
  ownerBySurface?: Record<SurfaceKey, PaneTabOwner>;
  tablistLabel?: string;
  onFitChange?: PaneTabFitChange;
}) {
  const dispatch = useAppDispatch();
  const resolveDisplay = useTabDisplay();
  const browserCommands = useBrowserTabCommands();
  const [tabMenu, setTabMenu] = useState<BrowserTabMenuTarget | null>(null);
  const header = useRef<HTMLDivElement>(null);
  const measures = useRef<HTMLDivElement>(null);
  const actions = useRef<HTMLDivElement>(null);
  const preview = useRef<HTMLDivElement>(null);
  const overflowMeasure = useRef<HTMLButtonElement>(null);
  const [visibleKeys, setVisibleKeys] = useState<SurfaceKey[]>([]);
  const [minimums, setMinimums] = useState<Record<string, number>>({});
  const [focusKey, setFocusKey] = useState<SurfaceKey | null>(null);
  const activeKey =
    selectedNavigationKey === undefined
      ? leaf.activeTabId ?? leaf.tabIds[0]
      : selectedNavigationKey === null
        ? undefined
        : `nav:${selectedNavigationKey}`;
  const tabs: RenderTab[] = [
    ...leaf.tabIds.map((key): LocalTab => {
      const display = resolveDisplay(key);
      return {
        key,
        file: display.kind === "file",
        title: display.title,
        display,
      };
    }),
    ...navigationEntries.map((navigation) => {
      const display =
        navigation.display ?? resolveDisplay(navigation.surfaceKey);
      return {
        key: `nav:${navigation.key}`,
        file: false,
        title: display.title,
        display,
        navigation,
      };
    }),
  ];
  const keySignature = JSON.stringify(tabs.map((tab) => tab.key));
  const keys = useMemo<string[]>(
    () => JSON.parse(keySignature) as string[],
    [keySignature],
  );
  const candidates = useMemo(
    () => paneTabCandidates(keys, activeKey),
    [keys, activeKey],
  );
  const candidateKeys = new Set(candidates);
  const measured = tabs.filter((tab) => candidateKeys.has(tab.key));
  const visible = new Set(visibleKeys);
  if (activeKey) visible.add(activeKey);
  const renderedTabs = measured.filter((tab) => visible.has(tab.key));
  const motion = useTabMotion<RenderTab>(
    renderedTabs.map((tab) => tab.key),
    `${tabId}:${leaf.id}`,
  );
  const labels = JSON.stringify(
    measured.map((tab) => [
      tab.key,
      tab.display,
      Boolean(tab.navigation?.onClose),
    ]),
  );
  useLayoutEffect(() => {
    const measure = () => {
      if (!header.current || !measures.current) return;
      const width = header.current.clientWidth;
      const nodes = Array.from(measures.current.children);
      const widths = nodes.map((node) => node.getBoundingClientRect().width);
      const hasUnmeasured = candidates.length < keys.length;
      const naturalWidth = widths.reduce((sum, value) => sum + value, 0);
      onFitChange?.(
        header.current,
        hasUnmeasured ? Math.max(width + 1, naturalWidth) : naturalWidth,
      );
      if (!width) {
        setVisibleKeys(candidates);
        return;
      }
      const floors = nodes.map((node, index) => {
        const title = node.querySelector<HTMLElement>(`.${styles.title}`);
        return title
          ? widths[index] -
              title.getBoundingClientRect().width +
              Math.min(
                title.getBoundingClientRect().width,
                parseFloat(getComputedStyle(title).minWidth) || 0,
              )
          : widths[index];
      });
      const remaining =
        width -
        (actions.current?.getBoundingClientRect().width ?? 0) -
        (preview.current?.getBoundingClientRect().width ?? 0);
      const selected = fitPaneTabs(
        floors,
        remaining,
        overflowMeasure.current?.getBoundingClientRect().width ?? 0,
        candidates.indexOf(activeKey ?? ""),
        hasUnmeasured,
      );
      const tabSpace = Math.max(
        0,
        remaining -
          (selected.length < keys.length
            ? overflowMeasure.current?.getBoundingClientRect().width ?? 0
            : 0),
      );
      const nextMinimums = Object.fromEntries(
        candidates.map((key, index) => [
          key,
          selected.length === 1 && selected[0] === index
            ? Math.min(floors[index], tabSpace)
            : floors[index],
        ]),
      );
      setMinimums((previous) =>
        JSON.stringify(previous) === JSON.stringify(nextMinimums)
          ? previous
          : nextMinimums,
      );
      setVisibleKeys(selected.map((index) => candidates[index]));
    };
    measure();
    const observer = new ResizeObserver(measure);
    if (header.current) observer.observe(header.current);
    if (preview.current) observer.observe(preview.current);
    const element = header.current;
    return () => {
      observer.disconnect();
      if (element) onFitChange?.(element, null);
    };
  }, [
    activeKey,
    candidates,
    labels,
    hidePaneActions,
    keys.length,
    onFitChange,
  ]);
  useLayoutEffect(() => {
    if (!focusKey) return;
    const target =
      document.getElementById(paneTabId(leaf.id, focusKey)) ??
      header.current?.querySelector<HTMLElement>(
        '[role="tab"][aria-selected="true"]',
      );
    target?.focus();
    setFocusKey(null);
  }, [focusKey, leaf.id, visibleKeys]);
  const closingFocus = useRef<SurfaceKey | null>(null);
  useLayoutEffect(() => {
    const closing = closingFocus.current;
    if (!closing || keys.includes(closing)) return;
    closingFocus.current = null;
    const focused = document.activeElement;
    if (activeKey && (!focused || focused === document.body))
      setFocusKey(activeKey);
  }, [activeKey, keys]);
  const activate = (surfaceKey: SurfaceKey, focus = false) => {
    const navigation = tabs.find((tab) => tab.key === surfaceKey)?.navigation;
    if (navigation) navigation.onActivate();
    else {
      const owner = ownerBySurface?.[surfaceKey] ?? { tabId, leaf };
      if (ownerBySurface && !(surfaceKey in ownerBySurface))
        dispatch(setActiveTab(surfaceKey));
      else
        dispatch(
          setPaneActive({
            tabId: owner.tabId,
            leafId: owner.leaf.id,
            surfaceKey,
          }),
        );
      onActivateLeaf?.(surfaceKey);
    }
    if (focus) {
      if (onFocusTab) onFocusTab(navigation?.surfaceKey ?? surfaceKey);
      else setFocusKey(surfaceKey);
    }
  };
  const browserTabOf = (tab: RenderTab) =>
    tab.navigation ? null : browserTabIdFromSurfaceKey(tab.key);
  const close = (tab: RenderTab) => {
    const browserTabId = browserTabOf(tab);
    if (browserTabId) {
      const wrapper = document.getElementById(paneTabId(leaf.id, tab.key))
        ?.parentElement;
      if (wrapper?.contains(document.activeElement))
        closingFocus.current = tab.key;
      browserCommands.close(browserTabId);
      return;
    }
    motion.close(
      tab.key,
      () => {
        const remaining = keys.filter((key) => key !== tab.key);
        const successor =
          activeKey !== tab.key && activeKey
            ? activeKey
            : remaining[Math.min(keys.indexOf(tab.key), remaining.length - 1)];
        if (tab.navigation) tab.navigation.onClose?.();
        else {
          const owner = ownerBySurface?.[tab.key] ?? { tabId, leaf };
          if (ownerBySurface && !(tab.key in ownerBySurface))
            dispatch(closeTab(tab.key));
          else
            dispatch(
              closePaneTab({
                tabId: owner.tabId,
                leafId: owner.leaf.id,
                surfaceKey: tab.key,
              }),
            );
        }
        // Foreign navigation entries don't keep a closing pane mounted.
        const closesPane = !tab.navigation && leaf.tabIds.length === 1;
        if (successor && !closesPane) setFocusKey(successor);
        else restorePaneTabFocus(!!ownerBySurface);
      },
      tab,
    );
  };
  const hidden = tabs.filter((tab) => !visible.has(tab.key));
  const split = (dir: "row" | "col") => {
    dispatch(focusPane({ tabId, leafId: leaf.id }));
    dispatch(splitTab({ tabId, dir }));
  };
  return (
    <div
      ref={header}
      className={styles.header}
      aria-label={
        ownerBySurface ? "Workspace tab controls" : "Workspace pane controls"
      }
    >
      <div
        ref={motion.list}
        role="tablist"
        aria-label={tablistLabel}
        className={styles.tabs}
      >
        {renderedTabs.map((tab) => {
          const browserTabId = browserTabOf(tab);
          return (
            <LocalTabButton
              key={tab.key}
              minimumWidth={minimums[tab.key]}
              tab={tab}
              leaf={ownerBySurface?.[tab.key]?.leaf ?? leaf}
              tabId={ownerBySurface?.[tab.key]?.tabId ?? tabId}
              headerLeafId={leaf.id}
              hasOwner={!ownerBySurface || tab.key in ownerBySurface}
              active={activeKey === tab.key}
              focusable={
                activeKey === tab.key ||
                (!activeKey && renderedTabs[0]?.key === tab.key)
              }
              activate={activate}
              keys={keys}
              close={close}
              openMenu={
                browserTabId
                  ? (x, y) => setTabMenu({ tabId: browserTabId, x, y })
                  : undefined
              }
            />
          );
        })}
        {motion.ghosts.map((ghost) => (
          <div
            key={`exit:${ghost.key}`}
            data-pane-tab-ghost={ghost.key}
            aria-hidden="true"
            className={classNames(styles.tab, styles.ghost)}
            style={{
              left: ghost.left,
              top: ghost.top,
              width: ghost.width,
              height: ghost.height,
            }}
          >
            <span className={styles.tabButton}>
              <TabDisplayContent
                display={ghost.content.display}
                titleClassName={styles.title}
              />
            </span>
            <span className={styles.close}>
              <Icon icon={X} size="sm" />
            </span>
          </div>
        ))}
      </div>
      {hidden.length > 0 && (
        <TabOverflow tabs={tabs} hidden={hidden} activate={activate} />
      )}
      {!hidePaneActions && (
        <div ref={preview} className={styles.previewActions}>
          <PaneHeaderActions />
        </div>
      )}
      {!hidePaneActions && (
        <div ref={actions} className={styles.actions}>
          <Menu>
            <Menu.Trigger asChild>
              <IconButton
                icon={Ellipsis}
                size="sm"
                variant="plain"
                aria-label="Pane actions"
              />
            </Menu.Trigger>
            <Menu.Content align="end">
              <Menu.Item disabled={!activeKey} onSelect={() => split("row")}>
                <Icon icon={Columns3} size="sm" />
                Split Right
              </Menu.Item>
              <Menu.Item disabled={!activeKey} onSelect={() => split("col")}>
                <Icon icon={Rows3} size="sm" />
                Split Down
              </Menu.Item>
              <Menu.Separator />
              <Menu.Item
                disabled={!activeKey}
                onSelect={() => {
                  if (!activeKey) return;
                  const tab = tabs.find((item) => item.key === activeKey);
                  if (tab) close(tab);
                }}
              >
                Close tab
              </Menu.Item>
              <Menu.Item
                onSelect={() => {
                  dispatch(closePane({ tabId, leafId: leaf.id }));
                  restorePaneTabFocus(!!ownerBySurface);
                }}
              >
                Close Pane
              </Menu.Item>
            </Menu.Content>
          </Menu>
        </div>
      )}
      <div className={styles.measure} aria-hidden="true" ref={measures}>
        {measured.map((tab) => (
          <span key={tab.key} className={styles.tab}>
            <span className={styles.tabButton}>
              <TabDisplayContent
                display={tab.display}
                titleClassName={styles.title}
              />
            </span>
            {(!tab.navigation || tab.navigation.onClose) && (
              <span className={styles.close}>
                <Icon icon={X} size="sm" />
              </span>
            )}
          </span>
        ))}
      </div>
      <button
        ref={overflowMeasure}
        className={classNames(styles.measure, styles.overflow)}
        aria-hidden="true"
        tabIndex={-1}
      >
        +{tabs.length}
      </button>
      <BrowserTabMenu
        target={tabMenu}
        commands={browserCommands}
        onClose={() => setTabMenu(null)}
        restoreFocus={(browserTabId) =>
          document
            .getElementById(paneTabId(leaf.id, `browser:${browserTabId}`))
            ?.focus()
        }
      />
      <BrowserTabCloseConfirm commands={browserCommands} />
    </div>
  );
}
