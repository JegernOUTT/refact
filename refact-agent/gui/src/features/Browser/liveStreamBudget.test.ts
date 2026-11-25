import { createElement } from "react";
import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import { useAppSelector } from "../../hooks";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
} from "../../utils/test-utils";
import {
  openTab,
  selectBrowserWindows,
  setPaneActive,
  showBrowserTabForChat,
  splitPaneWithSurface,
} from "../Workspace/workspaceSlice";
import {
  createLiveStreamBudget,
  LIVE_STREAM_LIMIT,
  useLiveStreamSlot,
} from "./liveStreamBudget";
import {
  createShellCommandBus,
  type ShellCommandBus,
} from "./shell/shellCommands";

describe("live stream budget", () => {
  it("keeps two panes live and pauses the third", () => {
    const budget = createLiveStreamBudget();
    expect(LIVE_STREAM_LIMIT).toBe(2);
    for (const pane of ["a", "b", "c"]) budget.join(pane);
    expect(["a", "b", "c"].map((pane) => budget.state(pane))).toEqual([
      "live",
      "live",
      "paused",
    ]);
  });

  it("resumes a paused pane by taking the least recently used live slot", () => {
    const budget = createLiveStreamBudget();
    for (const pane of ["a", "b", "c"]) budget.join(pane);
    budget.touch("a");
    budget.resume("c");
    expect(["a", "b", "c"].map((pane) => budget.state(pane))).toEqual([
      "live",
      "paused",
      "live",
    ]);
    budget.resume("b");
    expect(["a", "b", "c"].map((pane) => budget.state(pane))).toEqual([
      "paused",
      "live",
      "live",
    ]);
  });

  it("hands a freed slot to the most recently used paused pane", async () => {
    const budget = createLiveStreamBudget();
    const leaveA = budget.join("a");
    budget.join("b");
    budget.join("c");
    budget.join("d");
    budget.touch("c");
    leaveA();
    await Promise.resolve();
    expect(["a", "b", "c", "d"].map((pane) => budget.state(pane))).toEqual([
      "out",
      "live",
      "live",
      "paused",
    ]);
  });

  it("keeps a window's slot when one of its surfaces replaces another", async () => {
    const budget = createLiveStreamBudget();
    const leaveFirst = budget.join("w1");
    budget.join("w2");
    budget.join("w3");
    leaveFirst();
    budget.join("w1");
    await Promise.resolve();
    expect(["w1", "w2", "w3"].map((pane) => budget.state(pane))).toEqual([
      "live",
      "live",
      "paused",
    ]);
  });
});

function Pane({ name, bus }: { name: string; bus: ShellCommandBus }) {
  const slot = useLiveStreamSlot(true, bus);
  return createElement(
    "div",
    { "aria-label": name, "data-live": String(slot.live) },
    slot.paused
      ? createElement(
          "button",
          { type: "button", onClick: slot.resume },
          `Resume ${name}`,
        )
      : null,
  );
}

describe("useLiveStreamSlot", () => {
  const live = (name: string) =>
    screen.getByLabelText(name).getAttribute("data-live");

  it("pauses the third visible pane and resumes it on request or activity", async () => {
    const buses = [
      createShellCommandBus(),
      createShellCommandBus(),
      createShellCommandBus(),
    ];
    const store = setUpStore();
    const view = render(
      createElement(
        "div",
        null,
        createElement(Pane, { name: "one", bus: buses[0] }),
        createElement(Pane, { name: "two", bus: buses[1] }),
        createElement(Pane, { name: "three", bus: buses[2] }),
      ),
      { store },
    );
    expect([live("one"), live("two"), live("three")]).toEqual([
      "true",
      "true",
      "false",
    ]);
    act(() => buses[0].signal("userActivity"));
    fireEvent.click(screen.getByRole("button", { name: "Resume three" }));
    expect([live("one"), live("two"), live("three")]).toEqual([
      "true",
      "false",
      "true",
    ]);
    act(() => buses[1].signal("userActivity"));
    expect([live("one"), live("two"), live("three")]).toEqual([
      "false",
      "true",
      "true",
    ]);
    view.rerender(
      createElement(
        "div",
        null,
        createElement(Pane, { name: "one", bus: buses[0] }),
        createElement(Pane, { name: "three", bus: buses[2] }),
      ),
    );
    await act(async () => {
      await Promise.resolve();
    });
    expect([live("one"), live("three")]).toEqual(["true", "true"]);
  });

  it("keeps separate budgets for separate stores", () => {
    const bus = createShellCommandBus();
    for (let index = 0; index < 3; index += 1)
      render(createElement(Pane, { name: `pane-${index}`, bus }), {
        store: setUpStore(),
      });
    expect(["pane-0", "pane-1", "pane-2"].map((name) => live(name))).toEqual([
      "true",
      "true",
      "true",
    ]);
  });
});

function WindowSurface({
  tabId,
  bus,
}: {
  tabId: string;
  bus: ShellCommandBus;
}) {
  const slot = useLiveStreamSlot(true, bus, tabId);
  return createElement("div", {
    "aria-label": `Surface ${tabId}`,
    "data-live": String(slot.live),
  });
}

function BrowserWindows({
  chatId,
  buses,
}: {
  chatId: string;
  buses: Map<string, ShellCommandBus>;
}) {
  const windows = useAppSelector(selectBrowserWindows).filter(
    (browserWindow) => browserWindow.chatId === chatId,
  );
  return createElement(
    "div",
    null,
    windows.map((browserWindow) =>
      browserWindow.activeTabId
        ? createElement(WindowSurface, {
            key: browserWindow.activeTabId,
            tabId: browserWindow.activeTabId,
            bus:
              buses.get(browserWindow.activeTabId) ?? createShellCommandBus(),
          })
        : null,
    ),
  );
}

describe("live stream slots of browser windows", () => {
  it("keeps a live window live when its visible tab changes", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    store.dispatch(openTab(`chat:${chatId}`));
    for (const tabId of ["a1", "a2", "b1", "c1"])
      store.dispatch(showBrowserTabForChat({ chatId, tabId }));
    const leafOf = (tabId: string) => {
      const found = selectBrowserWindows(store.getState()).find((item) =>
        item.tabIds.includes(tabId),
      );
      if (!found) throw new Error(`no window for ${tabId}`);
      return found;
    };
    for (const tabId of ["b1", "c1"])
      store.dispatch(
        splitPaneWithSurface({
          tabId: `chat:${chatId}`,
          leafId: leafOf(tabId).leafId,
          surfaceKey: `browser:${tabId}`,
          dir: "row",
        }),
      );
    store.dispatch(
      setPaneActive({
        tabId: `chat:${chatId}`,
        leafId: leafOf("a1").leafId,
        surfaceKey: "browser:a1",
      }),
    );
    const visible = () =>
      selectBrowserWindows(store.getState()).map((item) => item.activeTabId);
    expect(selectBrowserWindows(store.getState())).toHaveLength(3);
    expect(leafOf("a1").tabIds).toEqual(["a1", "a2"]);
    expect(visible()[0]).toBe("a1");
    const buses = new Map(
      ["a1", "a2", "b1", "c1"].map((tabId) => [tabId, createShellCommandBus()]),
    );
    render(createElement(BrowserWindows, { chatId, buses }), { store });
    const live = (tabId: string | null) =>
      screen.getByLabelText(`Surface ${tabId}`).getAttribute("data-live");
    const [, second, third] = visible();
    expect([live("a1"), live(second), live(third)]).toEqual([
      "true",
      "true",
      "false",
    ]);
    act(() => {
      store.dispatch(
        setPaneActive({
          tabId: `chat:${chatId}`,
          leafId: leafOf("a2").leafId,
          surfaceKey: "browser:a2",
        }),
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(visible()).toEqual(["a2", second, third]);
    expect([live("a2"), live(second), live(third)]).toEqual([
      "true",
      "true",
      "false",
    ]);
  });
});
