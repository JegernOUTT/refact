import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { render, screen } from "../../../utils/test-utils";
import {
  createShellCommandBus,
  ShellCommandsContext,
  useShellCommand,
  useShellCommands,
  useShellSignal,
  type ShellContextMenuRequest,
} from "./shellCommands";
import { renderWithShell } from "./testUtils";

describe("shell command bus", () => {
  it("runs the newest handler first and passes a declined command to the previous one", () => {
    const bus = createShellCommandBus();
    const calls: string[] = [];
    expect(bus.dispatch("reload")).toBe(false);
    expect(bus.handles("reload")).toBe(false);
    const first = bus.register("reload", () => {
      calls.push("first");
    });
    const second = bus.register("reload", () => {
      calls.push("second");
      return false;
    });
    expect(bus.handles("reload")).toBe(true);
    expect(bus.dispatch("reload")).toBe(true);
    expect(calls).toEqual(["second", "first"]);
    second();
    expect(bus.dispatch("reload")).toBe(true);
    expect(calls).toEqual(["second", "first", "first"]);
    first();
    expect(bus.dispatch("reload")).toBe(false);
    expect(bus.handles("reload")).toBe(false);
  });

  it("returns false when every handler declines and passes the context menu request", () => {
    const bus = createShellCommandBus();
    const seen: ShellContextMenuRequest[] = [];
    bus.register("contextMenu", (request) => {
      seen.push(request);
      return false;
    });
    const request: ShellContextMenuRequest = {
      x: 10,
      y: 20,
      clientX: 110,
      clientY: 120,
      modifiers: ["Shift"],
      source: "pointer",
    };
    expect(bus.dispatch("contextMenu", request)).toBe(false);
    expect(seen).toEqual([request]);
  });

  it("delivers signals to current listeners only", () => {
    const bus = createShellCommandBus();
    const navigated = vi.fn();
    const activity = vi.fn();
    const stop = bus.onSignal("navigated", navigated);
    bus.onSignal("userActivity", activity);
    bus.signal("navigated");
    stop();
    bus.signal("navigated");
    expect(navigated).toHaveBeenCalledTimes(1);
    expect(activity).not.toHaveBeenCalled();
  });
});

describe("shell command hooks", () => {
  function Counter({ enabled }: { enabled: boolean }) {
    const [count, setCount] = useState(0);
    useShellCommand(
      "zoomIn",
      () => {
        setCount(count + 1);
      },
      enabled,
    );
    return <output aria-label="zoom">{count}</output>;
  }

  it("calls the latest handler while mounted and enabled", () => {
    const { commands, rerender } = renderWithShell(<Counter enabled />);
    act(() => {
      expect(commands.dispatch("zoomIn")).toBe(true);
    });
    act(() => {
      commands.dispatch("zoomIn");
    });
    expect(screen.getByRole("status", { name: "zoom" })).toHaveTextContent("2");
    rerender(
      <ShellCommandsContext.Provider value={commands}>
        <Counter enabled={false} />
      </ShellCommandsContext.Provider>,
    );
    expect(commands.dispatch("zoomIn")).toBe(false);
  });

  it("unregisters on unmount and follows signals with the latest listener", () => {
    const listener = vi.fn();
    function Listener() {
      useShellSignal("navigated", listener);
      useShellCommand("stop", () => undefined);
      return null;
    }
    const { commands, unmount } = renderWithShell(<Listener />);
    commands.signal("navigated");
    expect(listener).toHaveBeenCalledTimes(1);
    expect(commands.handles("stop")).toBe(true);
    unmount();
    commands.signal("navigated");
    expect(listener).toHaveBeenCalledTimes(1);
    expect(commands.handles("stop")).toBe(false);
  });

  it("refuses to run outside a browser shell", () => {
    function Orphan() {
      useShellCommands();
      return null;
    }
    const error = vi
      .spyOn(console, "error")
      .mockImplementation(() => undefined);
    expect(() => render(<Orphan />)).toThrow(
      "useShellCommands needs a BrowserShell",
    );
    error.mockRestore();
  });
});
