import {
  AppWindow,
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  ChevronDown,
  Globe,
  GripVertical,
  Pin,
  PinOff,
  Plus,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Button, Icon, IconButton, Menu, Popover } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { hasUsableEngineEndpoint } from "../../services/refact/apiUrl";
import { useAppsCatalog } from "../../services/refact/apps";
import { canSubscribe } from "../../services/refact/eventBus/account";
import { openRequestedApp } from "../Apps/appWorkspacePersistence";
import {
  browserTabOwnerChatId,
  browserTabTitle,
} from "../Browser/browserTabTitle";
import {
  openBrowserTabForChat,
  selectProjectBrowserStatus,
} from "../Browser/browserViews";
import { useProjectBrowserTabActions } from "../Browser/useProjectBrowserTabActions";
import {
  collectLeafIds,
  collectTabIds,
  findLeaf,
  type LeafPane,
} from "../ChatPanes/panesTree";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import { beginPointerDragGesture } from "../ChatPanes/pointerDrag";
import {
  isBrowserTabSurface,
  isValidBrowserTabId,
  type SurfaceKey,
} from "./surfaceKey";
import { chatScope, isPinnedView, pinnedViewDrag } from "./pinnedViews";
import type { useTabDisplay } from "./tabDisplay";
import {
  closePaneTab,
  isBrowserViewHeldByVisibleChat,
  MAX_GROUP_LEAVES,
  positionPinnedView,
  selectGroupForTab,
  setPaneActive,
} from "./workspaceSlice";
import styles from "./PinnedViews.module.css";

type PinProps = {
  chatId: string;
  leaf: LeafPane;
  tabId: SurfaceKey;
  display: ReturnType<typeof useTabDisplay>;
};

function PinOptions({
  chatId,
  leaf,
  tabId,
  display,
  close,
}: PinProps & { close: () => void }) {
  const dispatch = useAppDispatch();
  const ready = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const catalog = useAppsCatalog(ready);
  const views = useAppSelector((state) => state.apps.views);
  const workspace = useAppSelector((state) => state.workspace);
  const status = useAppSelector(selectProjectBrowserStatus);
  const browser = useProjectBrowserTabActions();
  const local = leaf.tabIds.filter(isPinnedView);
  const wasPending = useRef(false);
  useEffect(() => {
    if (wasPending.current && !browser.pending && !browser.error) close();
    wasPending.current = browser.pending;
  }, [browser.pending, browser.error, close]);
  const shown = new Set([
    ...workspace.tabs,
    ...Object.values(workspace.groups).flatMap((group) =>
      group ? collectTabIds(group.root) : [],
    ),
  ]);
  const group = workspace.groups[tabId];
  const scope = group ? chatScope(group.root, leaf.id) : null;
  const full = Boolean(
    scope && group && collectLeafIds(group.root).length >= MAX_GROUP_LEAVES,
  );
  const browserFull =
    full && !collectTabIds(scope?.root ?? leaf).some(isBrowserTabSurface);
  const hidden = status?.tabs.filter((tab) => {
    const owner = browserTabOwnerChatId(tab);
    return (
      (!owner || owner === chatId) &&
      isValidBrowserTabId(tab.tab_id) &&
      !shown.has(`browser:${tab.tab_id}`) &&
      !isBrowserViewHeldByVisibleChat(workspace, chatId, tab.tab_id)
    );
  });
  const published =
    catalog.data?.apps.filter((app) => app.active_revision) ?? [];
  const bindings = Object.entries(views).flatMap(([key, view]) =>
    view?.chatId === chatId && view.bindingId ? [{ ...view, key }] : [],
  );
  const apps = [
    ...bindings
      .filter((view) => !shown.has(view.key))
      .map((view) => ({
        appId: view.appId,
        name:
          published.find((app) => app.manifest.app_id === view.appId)?.manifest
            .name ?? view.name,
        bindingId: view.bindingId,
      })),
    ...published
      .filter(
        (app) => !bindings.some((view) => view.appId === app.manifest.app_id),
      )
      .map(({ manifest }) => ({
        appId: manifest.app_id,
        name: manifest.name,
        bindingId: undefined,
      })),
  ];
  return (
    <>
      {local.length > 0 && (
        <>
          <Menu.Label>In this pane</Menu.Label>
          {local.map((key) => (
            <Menu.Item
              key={key}
              onSelect={() =>
                dispatch(
                  setPaneActive({ tabId, leafId: leaf.id, surfaceKey: key }),
                )
              }
            >
              <span className="rf-truncate">{display(key).title}</span>
            </Menu.Item>
          ))}
          <Menu.Separator />
        </>
      )}
      {canSubscribe("browser.status") && (
        <>
          <Menu.Label>Browser</Menu.Label>
          {hidden?.map((tab) => (
            <Menu.Item
              key={tab.tab_id}
              disabled={browserFull}
              onSelect={() =>
                dispatch(openBrowserTabForChat({ chatId, tabId: tab.tab_id }))
              }
            >
              <Icon icon={Globe} size="sm" />
              <span className="rf-truncate">{browserTabTitle(tab)}</span>
            </Menu.Item>
          ))}
          <Menu.Item
            disabled={browserFull || browser.pending || !ready}
            onSelect={(event) => {
              event.preventDefault();
              void browser.createTabForChat(chatId, status);
            }}
          >
            <Icon icon={Plus} size="sm" />
            {browser.pending ? "Opening…" : "New browser tab"}
          </Menu.Item>
          {browser.error && (
            <Menu.Label role="alert">{browser.error}</Menu.Label>
          )}
          <Menu.Separator />
        </>
      )}
      <Menu.Label>Apps</Menu.Label>
      {apps.map(({ appId, name, bindingId }) => (
        <Menu.Item
          key={bindingId ?? appId}
          disabled={full}
          onSelect={() =>
            dispatch(openRequestedApp({ chatId, appId, name, bindingId }))
          }
        >
          <Icon icon={AppWindow} size="sm" />
          <span className="rf-truncate">{name}</span>
        </Menu.Item>
      ))}
      {!apps.length && (
        <Menu.Item disabled>
          {catalog.isLoading
            ? "Loading apps…"
            : catalog.isError
              ? "Apps unavailable"
              : "No apps to pin"}
        </Menu.Item>
      )}
      {full && <Menu.Label>Unpin a view to make room.</Menu.Label>}
    </>
  );
}

export function PinViewButton(props: PinProps) {
  const [open, setOpen] = useState(false);
  const draft = isLocalDraftChatId(props.chatId);
  const trigger = (
    <IconButton
      icon={Pin}
      size="sm"
      variant="plain"
      aria-label="Pin a view"
      disabled={draft}
      title={draft ? "Send your first message to pin a view." : "Pin a view"}
    />
  );
  if (draft) return trigger;
  return (
    <Menu open={open} onOpenChange={setOpen}>
      <Menu.Trigger asChild>{trigger}</Menu.Trigger>
      <Menu.Content align="end" maxWidth="var(--rf-nav-w)">
        <PinOptions {...props} close={() => setOpen(false)} />
      </Menu.Content>
    </Menu>
  );
}

const edges = [
  ["left", ArrowLeft, "Left of"],
  ["right", ArrowRight, "Right of"],
  ["top", ArrowUp, "Above"],
  ["bottom", ArrowDown, "Below"],
] as const;

type HeaderProps = {
  tabId: SurfaceKey;
  leaf: LeafPane;
  surfaceKey: SurfaceKey;
  display: ReturnType<typeof useTabDisplay>;
};

function PositionOptions({ tabId, leaf, surfaceKey, display }: HeaderProps) {
  const dispatch = useAppDispatch();
  const group = useAppSelector((state) => selectGroupForTab(state, tabId));
  const scope = group ? chatScope(group.root, leaf.id) : null;
  if (!group || !scope) return null;
  const ids = collectLeafIds(scope.root);
  const other = leaf.tabIds.find(
    (key) =>
      key !== surfaceKey &&
      !(isBrowserTabSurface(surfaceKey) && isBrowserTabSurface(key)),
  );
  if (other && collectLeafIds(group.root).length >= MAX_GROUP_LEAVES)
    return <>Unpin a view to make room.</>;
  return (
    <div className={styles.options}>
      <strong>Position relative to</strong>
      {(ids.length > 2 ? [null, ...ids] : ids).map((id) => {
        const target =
          id === null
            ? null
            : id === leaf.id
              ? other
              : findLeaf(scope.root, id)?.activeTabId;
        if (id !== null && !target) return null;
        const name = target
          ? display(target).title
          : scope.root === group.root
            ? "Entire layout"
            : "This chat's layout";
        return (
          <div key={id ?? "outer"} className={styles.row}>
            <span title={name} className="rf-truncate">
              {name}
            </span>
            {edges.map(([edge, icon, label]) => (
              <Popover.Close key={edge} asChild>
                <IconButton
                  size="sm"
                  icon={icon}
                  aria-label={`${label} ${name}`}
                  title={`${label} ${name}`}
                  onClick={() =>
                    dispatch(
                      positionPinnedView({
                        tabId,
                        leafId: leaf.id,
                        targetLeafId: id,
                        surfaceKey,
                        edge,
                      }),
                    )
                  }
                />
              </Popover.Close>
            ))}
          </div>
        );
      })}
    </div>
  );
}

export function PinnedViewHeader(props: HeaderProps) {
  const { tabId, leaf, surfaceKey, display } = props;
  const dispatch = useAppDispatch();
  const cleanup = useRef<() => void>();
  useEffect(() => () => cleanup.current?.(), []);
  const [open, setOpen] = useState(false);
  const title = display(surfaceKey).title;
  const multiple = leaf.tabIds.length > 1;
  const icon = isBrowserTabSurface(surfaceKey) ? Globe : AppWindow;
  return (
    <>
      <Popover open={open} onOpenChange={setOpen}>
        <Popover.Trigger asChild>
          <Button
            size="sm"
            variant="plain"
            leftIcon={GripVertical}
            className={multiple ? styles.handle : styles.dragTitle}
            title="Drag to move or click to position"
            aria-label={`Position ${title}`}
            onPointerDown={(event) => {
              cleanup.current?.();
              cleanup.current = beginPointerDragGesture(
                event,
                () => ({
                  payload: pinnedViewDrag(tabId, leaf.id, surfaceKey),
                  label: title,
                }),
                () => setOpen(false),
              );
            }}
          >
            {!multiple && (
              <>
                <Icon icon={icon} size="sm" />
                <span className="rf-truncate">{title}</span>
              </>
            )}
          </Button>
        </Popover.Trigger>
        <Popover.Content align="start" maxWidth="var(--rf-overlay-popover-max)">
          <PositionOptions {...props} />
        </Popover.Content>
      </Popover>
      {multiple && (
        <Menu>
          <Menu.Trigger asChild>
            <Button
              className={styles.selector}
              leftIcon={icon}
              rightIcon={ChevronDown}
              size="sm"
              variant="plain"
              aria-label={`Switch tabs: ${title}`}
            >
              <span className="rf-truncate">{title}</span>
            </Button>
          </Menu.Trigger>
          <Menu.Content maxWidth="var(--rf-nav-w)">
            {leaf.tabIds.map((key) => (
              <Menu.Item
                key={key}
                aria-current={key === surfaceKey}
                onSelect={() =>
                  dispatch(
                    setPaneActive({ tabId, leafId: leaf.id, surfaceKey: key }),
                  )
                }
              >
                <span className="rf-truncate">{display(key).title}</span>
              </Menu.Item>
            ))}
          </Menu.Content>
        </Menu>
      )}
      <IconButton
        icon={PinOff}
        size="sm"
        variant="plain"
        title="Unpin from this chat"
        aria-label={`Unpin ${title}`}
        onClick={() =>
          dispatch(closePaneTab({ tabId, leafId: leaf.id, surfaceKey }))
        }
      />
    </>
  );
}
