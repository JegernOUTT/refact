import { useCallback, useContext, useMemo } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import { useAppSelector } from "../../../hooks";
import { selectHost } from "../../Config/configSlice";
import { dispatchWorkspaceShortcut } from "../../Workspace/useWorkspaceShortcuts";
import {
  browserKeyPlatform,
  routeBrowserKey,
  type BrowserKeyAction,
  type BrowserKeyEvent,
  type BrowserKeyHost,
  type BrowserKeyPlatform,
} from "./keyRouting";
import { ShellCommandsContext, type ShellCommandBus } from "./shellCommands";

/** The page's input sink; keys it receives are routed by BrowserTabFrame. */
export const PAGE_INPUT_SELECTOR = "[data-browser-page-input]";
/** Overlays that own their keys (page dialogs, sign-in, menus). */
const OVERLAY_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="menu"]';

/**
 * Runs what the shell does for a key: a shell command on the surface's bus, or the Workspace shortcut the
 * page did not prevent. Returns whether someone handled it (false: forward the key to the page).
 */
export function runBrowserKeyAction(
  bus: ShellCommandBus | null,
  action: BrowserKeyAction,
  key: BrowserKeyEvent,
): boolean {
  if (action === "workspace") return dispatchWorkspaceShortcut(key);
  if (action === "contextMenu") return false;
  return bus?.dispatch(action) ?? false;
}

export type BrowserKeyContextValue = {
  platform: BrowserKeyPlatform;
  host: BrowserKeyHost;
  bus: ShellCommandBus | null;
};

/** Platform, host and (inside a BrowserShell) the command bus that page keys are routed with. */
export function useBrowserKeyContext(): BrowserKeyContextValue {
  const host = useAppSelector(selectHost);
  const bus = useContext(ShellCommandsContext);
  const platform = useMemo(() => browserKeyPlatform(), []);
  return useMemo(() => ({ platform, host, bus }), [platform, host, bus]);
}

/**
 * Shortcuts while focus is in the browser surface but not in the page (toolbar, address bar, find bar):
 * shell keys and page-first keys run their command, reserved shell keys are swallowed, everything else keeps
 * its default handling.
 */
export function useShellShortcuts(commands: ShellCommandBus) {
  const host = useAppSelector(selectHost);
  const platform = useMemo(() => browserKeyPlatform(), []);
  return useCallback(
    (event: ReactKeyboardEvent<HTMLElement>) => {
      if (event.defaultPrevented || event.nativeEvent.isComposing) return;
      if (
        event.target instanceof Element &&
        event.target.closest(`${PAGE_INPUT_SELECTOR}, ${OVERLAY_SELECTOR}`)
      )
        return;
      const decision = routeBrowserKey(event.nativeEvent, {
        platform,
        host,
        focus: "shell",
      });
      if (decision.route !== "shell" || decision.command === "contextMenu")
        return;
      if (decision.command === null) {
        event.preventDefault();
        event.stopPropagation();
        return;
      }
      const handled = commands.dispatch(decision.command);
      if (handled || decision.command !== "escape") event.preventDefault();
      if (handled) event.stopPropagation();
    },
    [commands, host, platform],
  );
}
