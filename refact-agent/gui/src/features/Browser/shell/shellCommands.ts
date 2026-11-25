import { createContext, useContext, useEffect, useRef, useState } from "react";
import type { ProjectBrowserModifier } from "../../../services/refact/browser";

export const SHELL_COMMANDS = [
  "focusAddress",
  "find",
  "findNext",
  "findPrev",
  "zoomIn",
  "zoomOut",
  "zoomReset",
  "openZoom",
  "openSecurity",
  "reload",
  "hardReload",
  "stop",
  "back",
  "forward",
  "newTab",
  "newWindow",
  "closeTab",
  "reopenClosedTab",
  "toggleFollow",
  "openDownloads",
  "openMenu",
  "escape",
  "contextMenu",
] as const;

export type ShellCommand = (typeof SHELL_COMMANDS)[number];

/** Opens the page context menu: CSS page point plus the viewport point to anchor the menu. */
export type ShellContextMenuRequest = {
  x: number;
  y: number;
  clientX: number;
  clientY: number;
  modifiers: ProjectBrowserModifier[];
  source: "pointer" | "keyboard";
  spatial_revision?: string;
  viewer_id?: string;
};

export type ShellCommandArgs = {
  [C in ShellCommand]: C extends "contextMenu"
    ? [ShellContextMenuRequest]
    : C extends "openDownloads" | "find" | "openSecurity" | "openZoom"
      ? [returnFocus?: () => void]
      : [];
};

/** Return `false` to decline, so an earlier handler (or the page) gets the command. */
export type ShellCommandHandler<C extends ShellCommand> = (
  ...args: ShellCommandArgs[C]
) => unknown;

export type ShellSignal = "userActivity" | "navigated";

export type ShellCommandBus = {
  register: <C extends ShellCommand>(
    command: C,
    handler: ShellCommandHandler<C>,
  ) => () => void;
  dispatch: <C extends ShellCommand>(
    command: C,
    ...args: ShellCommandArgs[C]
  ) => boolean;
  handles: (command: ShellCommand) => boolean;
  signal: (signal: ShellSignal) => void;
  onSignal: (signal: ShellSignal, listener: () => void) => () => void;
};

type AnyHandler = (...args: ShellCommandArgs[ShellCommand]) => unknown;

/** A command bus whose newest handler runs first; a handler that declines passes it on. */
export function createShellCommandBus(): ShellCommandBus {
  const handlers = new Map<ShellCommand, AnyHandler[]>();
  const listeners = new Map<ShellSignal, Set<() => void>>();
  return {
    register: (command, handler) => {
      const entry = handler as AnyHandler;
      handlers.set(command, [...(handlers.get(command) ?? []), entry]);
      return () => {
        const remaining = (handlers.get(command) ?? []).filter(
          (candidate) => candidate !== entry,
        );
        if (remaining.length) handlers.set(command, remaining);
        else handlers.delete(command);
      };
    },
    dispatch: (command, ...args) => {
      const stack = handlers.get(command) ?? [];
      for (let index = stack.length - 1; index >= 0; index -= 1)
        if (stack[index](...args) !== false) return true;
      return false;
    },
    handles: (command) => handlers.has(command),
    signal: (signal) => {
      for (const listener of [...(listeners.get(signal) ?? [])]) listener();
    },
    onSignal: (signal, listener) => {
      const set = listeners.get(signal) ?? new Set();
      listeners.set(signal, set.add(listener));
      return () => {
        set.delete(listener);
      };
    },
  };
}

export const ShellCommandsContext = createContext<ShellCommandBus | null>(null);

export function useShellCommandBus(): ShellCommandBus {
  const [bus] = useState(createShellCommandBus);
  return bus;
}

export function useShellCommands(): ShellCommandBus {
  const bus = useContext(ShellCommandsContext);
  if (!bus) throw new Error("useShellCommands needs a BrowserShell");
  return bus;
}

export function useShellCommand<C extends ShellCommand>(
  command: C,
  handler: ShellCommandHandler<C>,
  enabled = true,
): void {
  const bus = useShellCommands();
  const latest = useRef(handler);
  latest.current = handler;
  useEffect(() => {
    if (!enabled) return;
    const run = ((...args: ShellCommandArgs[C]) =>
      latest.current(...args)) as ShellCommandHandler<C>;
    return bus.register(command, run);
  }, [bus, command, enabled]);
}

export function useShellSignal(
  signal: ShellSignal,
  listener: () => void,
): void {
  const bus = useShellCommands();
  const latest = useRef(listener);
  latest.current = listener;
  useEffect(() => bus.onSignal(signal, () => latest.current()), [bus, signal]);
}
