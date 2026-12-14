import { useEffect } from "react";
import { useStore } from "react-redux";
import type { RootState } from "../../app/store";
import { openLocalWorkspace } from "../../utils/contentRoutes";
import { selectCurrentPage } from "../Pages/pagesSlice";
import {
  selectNamedWorkspaces,
  selectPreviousWorkspaceId,
  selectWorkspaceZoom,
  toggleWorkspaceZoom,
  workspaceHasSurface,
} from "./namedWorkspaces";

import { useAppDispatch, useAppSelector } from "../../hooks";
import { shortcutKey } from "../Browser/shell/keyRouting";
import { selectCapabilities, selectHost } from "../Config/configSlice";
import { openGitLog } from "./GitPanel/gitPanelSlice";
import { toggleTerminalWorkbench } from "./TerminalPanel/terminalSlice";
import {
  selectFocusedWorkspaceChatId,
  selectPanelsForced,
  setDockOpen,
  setDockSection,
  toggleDock,
  type WorkspaceDockSection,
} from "./workspaceSlice";
import { resolveWorkspaceDockAvailability } from "./workspaceAvailability";

const TEXT_ENTRY_INPUT_TYPES = new Set([
  "text",
  "search",
  "email",
  "url",
  "password",
  "number",
  "tel",
]);

/** The browser page declined one of these shortcuts (page-first): run it as if the key reached the workspace. */
export const WORKSPACE_SHORTCUT_EVENT = "refact:workspace-shortcut";

export type WorkspaceShortcutKey = Pick<
  KeyboardEvent,
  "key" | "code" | "altKey" | "ctrlKey" | "metaKey" | "shiftKey"
> & { repeat?: boolean };

type ShortcutInput = WorkspaceShortcutKey &
  Pick<KeyboardEvent, "defaultPrevented" | "repeat" | "isComposing"> & {
    target: EventTarget | null;
    preventDefault: () => void;
  };

/**
 * Runs a Workspace shortcut the browser page did not prevent, with the key's own metadata (an auto-repeat
 * never toggles); returns whether the workspace handled it.
 */
export function dispatchWorkspaceShortcut(key: WorkspaceShortcutKey): boolean {
  const { key: name, code, altKey, ctrlKey, metaKey, shiftKey } = key;
  return !window.dispatchEvent(
    new CustomEvent<WorkspaceShortcutKey>(WORKSPACE_SHORTCUT_EVENT, {
      detail: {
        key: name,
        code,
        altKey,
        ctrlKey,
        metaKey,
        shiftKey,
        repeat: key.repeat === true,
      },
      cancelable: true,
    }),
  );
}

function ownsWorkspaceShortcut(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  if (target instanceof HTMLElement && target.isContentEditable) return true;
  if (
    target.closest(
      'textarea, select, [contenteditable]:not([contenteditable="false"]), .xterm',
    )
  ) {
    return true;
  }
  const input = target.closest("input");
  return (
    input instanceof HTMLInputElement && TEXT_ENTRY_INPUT_TYPES.has(input.type)
  );
}

export function useWorkspaceShortcuts() {
  const dispatch = useAppDispatch();
  const store = useStore<RootState>();
  const host = useAppSelector(selectHost);
  const capabilities = useAppSelector(selectCapabilities);
  const panelsForced = useAppSelector(selectPanelsForced);
  const focusedChatId = useAppSelector(selectFocusedWorkspaceChatId);

  useEffect(() => {
    if (host !== "web") return;

    const {
      files: filesAvailable,
      git: gitAvailable,
      activity: activityAvailable,
      terminal: terminalAvailable,
    } = resolveWorkspaceDockAvailability(host, capabilities, panelsForced);

    const handleShortcut = (event: ShortcutInput) => {
      if (
        event.defaultPrevented ||
        event.repeat ||
        event.isComposing ||
        ownsWorkspaceShortcut(event.target)
      )
        return;
      const state = store.getState();
      const inChat = selectCurrentPage(state)?.name === "chat";
      if (!event.ctrlKey && !event.metaKey && !event.shiftKey) {
        const zoom = selectWorkspaceZoom(state);
        const zoomKey = event.altKey && shortcutKey(event) === "z";
        const restoreKey = !event.altKey && event.key === "Escape" && zoom;
        if (
          inChat &&
          (zoomKey || restoreKey) &&
          (zoom !== null ||
            (focusedChatId &&
              workspaceHasSurface(state.workspace, `chat:${focusedChatId}`)))
        ) {
          event.preventDefault();
          dispatch(toggleWorkspaceZoom());
          return;
        }
        const digit = shortcutKey(event);
        if (event.altKey && /^[0-8]$/.test(digit)) {
          const id =
            digit === "0"
              ? selectPreviousWorkspaceId(state)
              : selectNamedWorkspaces(state)[Number(digit) - 1]?.id;
          if (id) {
            event.preventDefault();
            dispatch(openLocalWorkspace(id));
          }
          return;
        }
      }
      if (selectWorkspaceZoom(state)) return;
      if (isGitLogShortcut(event) && gitAvailable) {
        event.preventDefault();
        void dispatch(openGitLog());
        return;
      }
      if (event.altKey || event.shiftKey || !(event.ctrlKey || event.metaKey)) {
        return;
      }

      const key = shortcutKey(event);
      if (key === "b") {
        event.preventDefault();
        dispatch(toggleDock());
        return;
      }
      if (key === "j" && terminalAvailable && focusedChatId) {
        event.preventDefault();
        dispatch(toggleTerminalWorkbench({ chatId: focusedChatId }));
        return;
      }

      let section: WorkspaceDockSection;
      if (key === "1") section = "files";
      else if (key === "2") section = "git";
      else if (key === "3") section = "agents";
      else if (key === "4") section = "activity";
      else if (key === "5") section = "python";
      else return;
      const sectionAvailable =
        (section === "files" && filesAvailable) ||
        (section === "git" && gitAvailable) ||
        section === "agents" ||
        section === "python" ||
        (section === "activity" && activityAvailable);
      if (!sectionAvailable) return;
      event.preventDefault();
      dispatch(setDockSection(section));
      dispatch(setDockOpen(true));
    };

    const handleKeyDown = (event: KeyboardEvent) =>
      handleShortcut({
        key: event.key,
        code: event.code,
        altKey: event.altKey,
        ctrlKey: event.ctrlKey,
        metaKey: event.metaKey,
        shiftKey: event.shiftKey,
        defaultPrevented: event.defaultPrevented,
        repeat: event.repeat,
        isComposing: event.isComposing,
        target: event.target,
        preventDefault: () => event.preventDefault(),
      });
    const handleDeclined = (event: Event) => {
      if (!(event instanceof CustomEvent)) return;
      const detail = event.detail as WorkspaceShortcutKey;
      handleShortcut({
        ...detail,
        defaultPrevented: false,
        repeat: detail.repeat === true,
        isComposing: false,
        target: null,
        preventDefault: () => event.preventDefault(),
      });
    };

    window.addEventListener("keydown", handleKeyDown);
    window.addEventListener(WORKSPACE_SHORTCUT_EVENT, handleDeclined);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
      window.removeEventListener(WORKSPACE_SHORTCUT_EVENT, handleDeclined);
    };
  }, [capabilities, dispatch, focusedChatId, host, panelsForced, store]);
}

/** Alt+9 (JetBrains "Git" tool window). Uses `code` so macOS Option works. */
function isGitLogShortcut(event: ShortcutInput): boolean {
  return (
    !event.defaultPrevented &&
    !event.repeat &&
    !event.isComposing &&
    event.altKey &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.shiftKey &&
    (event.code === "Digit9" || event.key === "9")
  );
}
