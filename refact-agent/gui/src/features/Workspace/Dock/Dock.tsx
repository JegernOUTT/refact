import { PythonWorkspacePanel } from "../PythonWorkspace/PythonWorkspacePanel";
import classNames from "classnames";
import { X } from "lucide-react";
import {
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import { IconButton, Sheet, useMediaQuery } from "../../../components/ui";
import {
  COLLAPSE_ANIMATION_MS,
  useDelayedUnmount,
} from "../../../components/shared/useDelayedUnmount";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { useInternalNavigation } from "../../../hooks/useInternalNavigation";
import { AgentWorkSection } from "../WorkPanel/AgentWorkSection";
import { selectCapabilities } from "../../Config/configSlice";
import { FilesPanel } from "../FilesPanel";
import { GitDock } from "../GitPanel";
import { WORKSPACE_NARROW_QUERY } from "../workspaceBreakpoints";
import {
  normalizeDockWidth,
  selectFocusedWorkspaceChatId,
  selectPanelsForced,
  selectWorkspaceDock,
  setDockOpen,
  setDockSection,
  setDockWidth,
  type WorkspaceDockSection,
} from "../workspaceSlice";
import styles from "./Dock.module.css";
import { AppsDockPanel } from "../../Apps/AppsCatalog";
import { BrowserDockPanel } from "../../Browser/BrowserDockPanel";
import { ActiveChatsSection } from "./ActiveChatsSection";

type DockStyle = CSSProperties & {
  "--workspace-dock-w": string;
};

export function Dock({ enteringNarrow = false }: { enteringNarrow?: boolean }) {
  const dispatch = useAppDispatch();
  const capabilities = useAppSelector(selectCapabilities);
  const panelsForced = useAppSelector(selectPanelsForced);
  const dock = useAppSelector(selectWorkspaceDock);
  const focusedChatId = useAppSelector(selectFocusedWorkspaceChatId);
  const navigation = useInternalNavigation({ scope: focusedChatId ?? "" });
  const isNarrow = useMediaQuery(WORKSPACE_NARROW_QUERY);
  const sheetRef = useRef<HTMLDivElement>(null);
  const sheetOpenerRef = useRef<HTMLElement | null>(null);
  const sheetClosedByEscapeRef = useRef(false);
  const [sheetMounted, setSheetMounted] = useState(false);
  useLayoutEffect(() => {
    if (!isNarrow || enteringNarrow) {
      setSheetMounted(false);
      return;
    }
    if (dock.open) {
      const active = document.activeElement;
      if (!sheetRef.current?.contains(active)) {
        sheetOpenerRef.current =
          active instanceof HTMLElement && active !== document.body
            ? active
            : null;
      }
      sheetClosedByEscapeRef.current = false;
      setSheetMounted(true);
      return;
    }
    const sheet: Partial<Animatable> | null = sheetRef.current;
    const exit = sheet
      ?.getAnimations?.()
      .find(
        (animation) =>
          "animationName" in animation &&
          animation.animationName === styles["dock-sheet-out"] &&
          animation.playState === "running",
      );
    if (!exit) {
      setSheetMounted(false);
      return;
    }
    const finish = () => setSheetMounted(false);
    exit.addEventListener("finish", finish);
    exit.addEventListener("cancel", finish);
    return () => {
      exit.removeEventListener("finish", finish);
      exit.removeEventListener("cancel", finish);
    };
  }, [dock.open, enteringNarrow, isNarrow]);
  const dockRef = useRef<HTMLElement>(null);
  const liveWidthRef = useRef(dock.width);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  const [dragging, setDragging] = useState(false);
  const { shouldRender, isAnimatingOpen } = useDelayedUnmount(
    dock.open,
    COLLAPSE_ANIMATION_MS,
  );
  const availableSections = useMemo<WorkspaceDockSection[]>(() => {
    const result: WorkspaceDockSection[] = [];
    if (capabilities.filesPanel || panelsForced) result.push("files");
    if (capabilities.gitPanel || panelsForced) result.push("git");
    result.push("agents", "activity", "apps", "browser", "python");
    return result;
  }, [capabilities.filesPanel, capabilities.gitPanel, panelsForced]);
  const activeSection = availableSections.includes(dock.section)
    ? dock.section
    : availableSections[0];

  useEffect(() => {
    if (activeSection !== dock.section) {
      dispatch(setDockSection(activeSection));
    }
  }, [activeSection, dispatch, dock.section]);

  const handleNavigation = useCallback(
    (childChatId: string) => {
      void navigation
        .navigate(`refact://chat/${childChatId}`, {
          chatId: focusedChatId ?? undefined,
        })
        .then((opened) => {
          if (opened && isNarrow) dispatch(setDockOpen(false));
        });
    },
    [dispatch, focusedChatId, isNarrow, navigation],
  );

  const handleAgentNavigation = useCallback(
    (childChatId: string) => {
      if (!focusedChatId) return;
      void navigation
        .navigateKnownAgent(childChatId, focusedChatId)
        .then((opened) => {
          if (opened && isNarrow) dispatch(setDockOpen(false));
        });
    },
    [dispatch, focusedChatId, isNarrow, navigation],
  );

  const handleResizePointerDown = useCallback(
    (event: ReactPointerEvent<HTMLDivElement>) => {
      if (event.button !== 0) return;
      const dockElement = dockRef.current;
      if (!dockElement) return;

      event.preventDefault();
      dragCleanupRef.current?.();
      const startX = event.clientX;
      const startWidth = dockElement.getBoundingClientRect().width;
      setDragging(true);
      document.body.style.cursor = "col-resize";
      document.body.style.userSelect = "none";

      const handlePointerMove = (moveEvent: PointerEvent) => {
        const next = normalizeDockWidth(
          startWidth + moveEvent.clientX - startX,
        );
        liveWidthRef.current = next;
        dockElement.style.setProperty("--workspace-dock-w", `${next}px`);
      };

      const detach = () => {
        dragCleanupRef.current = null;
        setDragging(false);
        document.body.style.cursor = "";
        document.body.style.userSelect = "";
        window.removeEventListener("pointermove", handlePointerMove);
        window.removeEventListener("pointerup", handlePointerUp);
        window.removeEventListener("pointercancel", handlePointerUp);
      };

      const handlePointerUp = () => {
        detach();
        dispatch(setDockWidth(liveWidthRef.current));
      };

      dragCleanupRef.current = detach;
      window.addEventListener("pointermove", handlePointerMove);
      window.addEventListener("pointerup", handlePointerUp);
      window.addEventListener("pointercancel", handlePointerUp);
    },
    [dispatch],
  );

  useEffect(() => () => dragCleanupRef.current?.(), []);

  const content = (withClose: boolean) => (
    <div className={styles.panelInner}>
      {withClose && (
        <div className={styles.sheetHeader}>
          <Sheet.Close asChild>
            <IconButton
              aria-label="Close workspace panel"
              className={styles.sheetClose}
              icon={X}
              size="sm"
              variant="ghost"
            />
          </Sheet.Close>
        </div>
      )}
      <div
        key={activeSection}
        className={classNames(styles.content, "rf-enter")}
        data-testid="workspace-dock-section"
        data-section={activeSection}
      >
        {navigation.showProgress && (
          <div role="status">Opening linked target...</div>
        )}
        {navigation.error && <div role="alert">{navigation.error}</div>}
        {activeSection === "python" ? (
          <PythonWorkspacePanel chatId={focusedChatId} />
        ) : null}
        {activeSection === "apps" ? <AppsDockPanel /> : null}
        {activeSection === "browser" ? <BrowserDockPanel /> : null}
        {activeSection === "files" ? <FilesPanel /> : null}
        {activeSection === "git" ? <GitDock /> : null}
        {activeSection === "agents" ? (
          <AgentWorkSection
            chatId={focusedChatId}
            onNavigate={handleNavigation}
            onAgentNavigate={handleAgentNavigation}
          />
        ) : null}
        {activeSection === "activity" ? (
          <ActiveChatsSection onOpenChat={handleNavigation} />
        ) : null}
      </div>
    </div>
  );

  if (isNarrow) {
    return (
      <Sheet
        modal={false}
        open={(dock.open || sheetMounted) && !enteringNarrow}
        onOpenChange={(open) => dispatch(setDockOpen(open))}
      >
        <Sheet.Content
          ref={sheetRef}
          className={classNames(
            styles.sheet,
            !dock.open && styles.sheetClosing,
          )}
          onEscapeKeyDown={() => {
            sheetClosedByEscapeRef.current = true;
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            if (sheetRef.current && sheetRef.current !== event.target) return;
            const opener = sheetOpenerRef.current;
            sheetOpenerRef.current = null;
            if (
              sheetClosedByEscapeRef.current &&
              opener?.isConnected &&
              document.activeElement === document.body
            ) {
              opener.focus({ preventScroll: true });
            }
          }}
          scrollable={false}
          side="left"
        >
          <Sheet.Title className={styles.srOnly}>Workspace dock</Sheet.Title>
          <Sheet.Description className={styles.srOnly}>
            Browse workspace files and sections.
          </Sheet.Description>
          {content(true)}
        </Sheet.Content>
      </Sheet>
    );
  }

  if (!dock.open && !shouldRender) return null;

  return (
    <aside
      aria-label="Workspace dock"
      className={styles.dock}
      data-state={isAnimatingOpen ? "open" : "closed"}
      data-testid="workspace-dock"
      ref={dockRef}
      style={{ "--workspace-dock-w": `${dock.width}px` } as DockStyle}
    >
      {content(false)}
      <div
        aria-label="Resize workspace dock"
        aria-orientation="vertical"
        className={styles.splitter}
        data-dragging={dragging || undefined}
        onPointerDown={handleResizePointerDown}
        role="separator"
      >
        <div className={styles.splitterHandle} />
      </div>
    </aside>
  );
}
