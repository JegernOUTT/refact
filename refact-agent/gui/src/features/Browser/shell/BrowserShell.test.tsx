import { act } from "react-dom/test-utils";
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "../../../utils/test-utils";
import { BrowserShell, type BrowserShellProps } from "./BrowserShell";
import { createShellCommandBus } from "./shellCommands";
import { applyShellFixture, shellHistory, shellTab } from "./testUtils";
import type { ShellNavigationRunner } from "./types";

function setup(props: Partial<BrowserShellProps> = {}) {
  const commands = createShellCommandBus();
  const run = vi.fn<ShellNavigationRunner>(() => Promise.resolve(true));
  const shell = (next: Partial<BrowserShellProps> = {}) => (
    <BrowserShell
      tabId="tab-1"
      runtimeId="runtime-a"
      url="https://example.test/start"
      live
      disabled={false}
      run={run}
      onError={() => undefined}
      commands={commands}
      {...props}
      {...next}
    >
      <div data-testid="page">page</div>
    </BrowserShell>
  );
  const view = render(shell());
  return {
    ...view,
    commands,
    run,
    rerenderShell: (next: Partial<BrowserShellProps>) =>
      view.rerender(shell(next)),
  };
}

describe("BrowserShell", () => {
  it("shows the toolbar only while the tab is live and never a Go button", () => {
    const { rerenderShell } = setup({ live: false });
    expect(screen.queryByRole("toolbar")).toBeNull();
    expect(screen.queryByLabelText("Address")).toBeNull();
    expect(screen.getByTestId("page")).toBeInTheDocument();
    rerenderShell({ live: true });
    const toolbar = screen.getByRole("toolbar", { name: "Browser toolbar" });
    expect(toolbar).toContainElement(screen.getByLabelText("Address"));
    expect(toolbar).toContainElement(
      screen.getByRole("button", { name: "Reload" }),
    );
    expect(screen.queryByRole("button", { name: "Go" })).toBeNull();
    expect(toolbar.querySelector("form")).toBeNull();
  });

  it("runs toolbar navigations through the surface runner and passes the busy state", () => {
    const { run, rerenderShell } = setup();
    fireEvent.click(screen.getByRole("button", { name: "Reload" }));
    expect(run).toHaveBeenCalledTimes(1);
    rerenderShell({ disabled: true });
    expect(screen.getByRole("button", { name: "Reload" })).toBeDisabled();
    expect(screen.getByLabelText("Address")).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Reload" }));
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("raises userActivity for pointer, key and wheel input anywhere in the surface", () => {
    const { commands } = setup();
    const activity = vi.fn();
    const stop = commands.onSignal("userActivity", activity);
    const page = screen.getByTestId("page");
    fireEvent.pointerDown(page);
    fireEvent.keyDown(page, { key: "a" });
    fireEvent.wheel(page);
    fireEvent.pointerDown(screen.getByRole("toolbar"));
    expect(activity).toHaveBeenCalledTimes(4);
    stop();
    fireEvent.pointerDown(page);
    expect(activity).toHaveBeenCalledTimes(4);
  });

  it("runs shell shortcuts pressed in its controls and leaves the page and overlays alone", () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/126.0",
    );
    const commands = createShellCommandBus();
    const ran: string[] = [];
    render(
      <BrowserShell
        tabId="tab-1"
        runtimeId="runtime-a"
        url="https://example.test/start"
        live
        disabled={false}
        run={() => Promise.resolve(true)}
        onError={() => undefined}
        commands={commands}
      >
        <textarea data-browser-page-input aria-label="Page" />
        <div role="dialog" aria-label="Prompt">
          <input aria-label="Answer" />
        </div>
      </BrowserShell>,
    );
    commands.register("focusAddress", () => ran.push("focusAddress"));
    commands.register("find", () => ran.push("find"));
    const reload = screen.getByRole("button", { name: "Reload" });
    const ctrl = (key: string, target: Element = reload) =>
      fireEvent.keyDown(target, {
        key,
        code: `Key${key.toUpperCase()}`,
        ctrlKey: true,
      });
    expect(ctrl("l")).toBe(false);
    expect(ctrl("f")).toBe(false);
    expect(ran).toEqual(["focusAddress", "find"]);
    expect(ctrl("c")).toBe(true);
    expect(fireEvent.keyDown(reload, { key: "x", code: "KeyX" })).toBe(true);
    expect(fireEvent.keyDown(reload, { key: "Escape" })).toBe(true);
    expect(ctrl("l", screen.getByLabelText("Page"))).toBe(true);
    expect(ctrl("l", screen.getByLabelText("Answer"))).toBe(true);
    expect(ran).toEqual(["focusAddress", "find"]);
    commands.register("escape", () => ran.push("escape"));
    expect(fireEvent.keyDown(reload, { key: "Escape" })).toBe(false);
    expect(ran).toEqual(["focusAddress", "find", "escape"]);
  });

  it("opens Find in the overlay column above the info bars, apart from the page", async () => {
    const { commands, store } = setup();
    act(() =>
      applyShellFixture(
        store,
        shellHistory().snapshot([
          shellTab("tab-1", {
            chooser: {
              chooser_id: "chooser-1",
              mode: "single",
              accept: [],
              directory: false,
              frame_origin: "https://example.test",
              opened_ms: 1,
            },
          }),
        ]),
      ),
    );
    const upload = screen.getByRole("group", { name: "File upload request" });
    act(() => {
      commands.dispatch("find");
    });
    const find = await screen.findByRole("group", { name: "Find controls" });
    const overlay = upload.parentElement;
    expect(overlay).not.toBeNull();
    expect(find.parentElement).toBe(overlay);
    expect(
      find.compareDocumentPosition(upload) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(overlay?.contains(screen.getByTestId("page"))).toBe(false);
  });
});
