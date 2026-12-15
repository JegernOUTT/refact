import { updateConfig } from "../Config/configSlice";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks";
import type { ShellTabState } from "../../services/refact/browserShellEvents";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import {
  applyShellFixture,
  shellHistory,
  shellTab,
} from "../Browser/shell/testUtils";
import { NOTHING_TO_REOPEN } from "../Browser/shell/useBrowserTabCommands";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../Browser/browserViews";
import { createChatWithId } from "../Chat/Thread";
import { findLeaf } from "../ChatPanes/panesTree";
import { setTabDragData } from "../ChatPanes/tabDrag";
import { getInformationMessage } from "../Errors/informationSlice";
import { PaneTabStrip } from "./PaneTabStrip";
import { displayInfoForSurface } from "./tabDisplay";
import { GroupSplitView } from "./GroupSplitView";
import { WorkspaceToolbarTabs } from "./WorkspacePaneTabs";
import {
  addSurfaceToPane,
  openTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "./workspaceSlice";
import { closeTask, openTask } from "../Tasks/tasksSlice";
import { change } from "../Pages/pagesSlice";

const a = "file:/project/alpha.ts";
const b = "file:/project/beta.ts";

function setup() {
  const store = setUpStore();
  store.dispatch(change({ name: "chat" }));
  store.dispatch(openTab(a));
  store.dispatch(openTab(b));
  store.dispatch(addSurfaceToPane({ tabId: a, leafId: "root", surfaceKey: b }));
  return store;
}

function transfer(): DataTransfer {
  const data = new Map<string, string>();
  return {
    get types() {
      return [...data.keys()];
    },
    setData: (type: string, value: string) => data.set(type, value),
    getData: (type: string) => data.get(type) ?? "",
    effectAllowed: "move",
    dropEffect: "move",
  } as unknown as DataTransfer;
}

describe("compact pane tabs", () => {
  it("renders a singleton group, switches with roving keys, retains panels and closes a local file", async () => {
    const store = setup();
    render(
      <>
        <WorkspaceToolbarTabs />
        <GroupSplitView tabId={a} />
      </>,
      { store },
    );
    const alpha = screen.getByRole("tab", { name: "alpha.ts" });
    const beta = screen.getByRole("tab", { name: "beta.ts" });
    const panel = document.querySelector(`[data-surface-key="${b}"]`);
    expect(beta).toHaveAttribute("aria-selected", "true");
    const inactivePanel = document.getElementById(
      alpha.getAttribute("aria-controls") ?? "",
    );
    expect(inactivePanel).toHaveAttribute("role", "tabpanel");
    expect(inactivePanel).toHaveAttribute("hidden");
    expect(
      inactivePanel?.querySelector(`[data-surface-key="${a}"]`),
    ).toBeNull();
    fireEvent.keyDown(beta, { key: "Home" });
    expect(alpha).toHaveFocus();
    expect(alpha).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(alpha, { key: "ArrowLeft" });
    expect(beta).toHaveFocus();
    expect(document.querySelector(`[data-surface-key="${b}"]`)).toBe(panel);
    fireEvent.click(screen.getByRole("button", { name: "Close alpha.ts" }));
    await waitFor(() =>
      expect(screen.queryByRole("tab", { name: "alpha.ts" })).toBeNull(),
    );
    expect(store.getState().workspace.tabs).toEqual([b]);
  });

  it("associates whitespace file tabs with panels and restores focus after keyboard close", async () => {
    const store = setUpStore();
    const spaced = "file:/project/my file.ts";
    store.dispatch(openTab(a));
    store.dispatch(openTab(spaced));
    const { user } = render(
      <>
        <WorkspaceToolbarTabs />
        <GroupSplitView tabId={a} />
      </>,
      { store },
    );
    const tab = screen.getByRole("tab", { name: "my file.ts" });
    expect(tab.id).not.toMatch(/\s/);
    const panel = document.getElementById(
      tab.getAttribute("aria-controls") ?? "",
    );
    expect(panel).toHaveAttribute("role", "tabpanel");
    expect(panel).toHaveAccessibleName("my file.ts");
    expect(panel).toHaveAccessibleName("my file.ts");
    screen.getByRole("button", { name: "Close my file.ts" }).focus();
    await user.keyboard("{Enter}");
    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveFocus(),
    );
    expect(screen.queryByRole("tab", { name: "my file.ts" })).toBeNull();
    expect(store.getState().workspace.tabs).toEqual([a]);
    expect(store.getState().workspace.groups[a]?.root).toMatchObject({
      kind: "leaf",
      tabIds: [a],
      activeTabId: a,
    });
  });

  it("focuses the next visible neighbor after keyboard close of a middle tab", async () => {
    const store = setup();
    store.dispatch(openTab("file:/project/gamma.ts"));
    const { user } = render(<WorkspaceToolbarTabs />, { store });
    await user.click(screen.getByRole("tab", { name: "beta.ts" }));
    screen.getByRole("button", { name: "Close beta.ts" }).focus();
    await user.keyboard("{Enter}");

    expect(screen.queryByRole("tab", { name: "beta.ts" })).toBeNull();
    expect(screen.getByRole("tab", { name: "gamma.ts" })).toHaveFocus();
  });

  it.each(["alpha.ts", "beta.ts"])(
    "non-web middle-click closes %s without activating it and focuses the surviving tab",
    (title) => {
      const store = setup();
      store.dispatch(
        updateConfig({ host: "ide", capabilities: { filesPanel: true } }),
      );
      render(
        <>
          <WorkspaceToolbarTabs />
          <GroupSplitView tabId={a} />
        </>,
        { store },
      );
      const tab = screen.getByRole("tab", { name: title });
      const survivor = title === "alpha.ts" ? "beta.ts" : "alpha.ts";
      expect(fireEvent.pointerDown(tab, { button: 1 })).toBe(false);
      expect(fireEvent.mouseDown(tab, { button: 1 })).toBe(false);
      expect(screen.getByRole("tab", { name: "beta.ts" })).toHaveAttribute(
        "aria-selected",
        "true",
      );
      expect(
        fireEvent(
          tab,
          new MouseEvent("auxclick", {
            button: 1,
            bubbles: true,
            cancelable: true,
          }),
        ),
      ).toBe(false);
      expect(screen.queryByRole("tab", { name: title })).toBeNull();
      expect(screen.getByRole("tab", { name: survivor })).toHaveAttribute(
        "aria-selected",
        "true",
      );
      expect(screen.getByRole("tab", { name: survivor })).toHaveFocus();
      expect(store.getState().workspace.tabs).toEqual([
        title === "alpha.ts" ? b : a,
      ]);
    },
  );

  it("web content tabs expose copyable hrefs and preserve modified primary navigation while middle-click closes", () => {
    const store = setup();
    store.dispatch(updateConfig({ host: "web" }));
    render(<WorkspaceToolbarTabs />, { store });
    const alpha = screen.getByRole("tab", { name: "alpha.ts" });
    expect(alpha.tagName).toBe("A");
    expect(alpha).toHaveAttribute("href", "/#/file/%2Fproject%2Falpha.ts");
    const before = store.getState().workspace;
    expect(fireEvent.click(alpha, { ctrlKey: true })).toBe(true);
    expect(fireEvent.click(alpha, { metaKey: true })).toBe(true);
    expect(store.getState().workspace).toBe(before);
    expect(fireEvent.pointerDown(alpha, { button: 1 })).toBe(false);
    expect(fireEvent.mouseDown(alpha, { button: 1 })).toBe(false);
    expect(screen.getByRole("tab", { name: "beta.ts" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(
      fireEvent(
        alpha,
        new MouseEvent("auxclick", {
          button: 1,
          bubbles: true,
          cancelable: true,
        }),
      ),
    ).toBe(false);
    expect(screen.queryByRole("tab", { name: "alpha.ts" })).toBeNull();
    expect(store.getState().workspace.tabs).toEqual([b]);
  });

  it("handles middle-click on the close icon once through the normal navigation close path", () => {
    const onClose = vi.fn();
    const onActivate = vi.fn();
    render(
      <PaneTabStrip
        leaf={{ kind: "leaf", id: "root", tabIds: [a], activeTabId: a }}
        tabId={a}
        navigationEntries={[
          { key: "buddy", surfaceKey: "buddy:home", onActivate, onClose },
        ]}
      />,
    );
    const close = screen.getByRole("button", { name: "Close Buddy" });
    const icon = close.querySelector("svg");
    expect(icon).not.toBeNull();
    const target = icon ?? close;
    expect(fireEvent.pointerDown(target, { button: 1 })).toBe(false);
    expect(fireEvent.mouseDown(target, { button: 1 })).toBe(false);
    fireEvent(target, new MouseEvent("auxclick", { button: 1, bubbles: true }));
    expect(onClose).toHaveBeenCalledOnce();
    expect(onActivate).not.toHaveBeenCalled();
    expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveFocus();
  });

  it("preserves non-middle events and does not close non-closable navigation tabs", () => {
    const onActivate = vi.fn();
    const onClose = vi.fn();
    render(
      <PaneTabStrip
        leaf={{ kind: "leaf", id: "root", tabIds: [a], activeTabId: a }}
        tabId={a}
        navigationEntries={[
          { key: "buddy", surfaceKey: "buddy:home", onActivate, onClose },
          { key: "git", surfaceKey: "git:main", onActivate },
        ]}
      />,
    );
    const buddy = screen.getByRole("tab", { name: "Idle Buddy" });
    for (const button of [0, 2]) {
      expect(fireEvent.pointerDown(buddy, { button })).toBe(true);
      expect(fireEvent.mouseDown(buddy, { button })).toBe(true);
      expect(
        fireEvent(
          buddy,
          new MouseEvent("auxclick", {
            button,
            bubbles: true,
            cancelable: true,
          }),
        ),
      ).toBe(true);
    }
    fireEvent.click(buddy);
    expect(onActivate).toHaveBeenCalledOnce();
    fireEvent(
      screen.getByRole("tab", { name: "Git" }),
      new MouseEvent("auxclick", { button: 1, bubbles: true }),
    );
    expect(onClose).not.toHaveBeenCalled();
    expect(onActivate).toHaveBeenCalledOnce();
  });

  it("uses native payloads for tab reordering rather than pane splitting", () => {
    const store = setup();
    render(
      <>
        <WorkspaceToolbarTabs />
        <GroupSplitView tabId={a} />
      </>,
      { store },
    );
    const dataTransfer = transfer();
    fireEvent.dragStart(screen.getByRole("tab", { name: "alpha.ts" }), {
      dataTransfer,
    });
    expect(dataTransfer.types).toContain("application/x-refact-surface-tab");
    setTabDragData(dataTransfer, "file", "/project/alpha.ts", a);
    fireEvent.drop(screen.getByRole("tab", { name: "beta.ts" }), {
      dataTransfer,
    });
    const group = store.getState().workspace.groups[a];
    expect(group?.root.kind).toBe("leaf");
    expect(group && findLeaf(group.root, "root")?.tabIds).toEqual([b, a]);
  });

  it("shrinks titles before overflow and removes fit contributions on unmount", () => {
    const onFitChange = vi.fn();
    const width = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockReturnValue(170);
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        return {
          width: this.className.includes("title") ? 100 : 180,
          height: 30,
          left: 0,
          right: 180,
          top: 0,
          bottom: 30,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        };
      });
    try {
      const { unmount } = render(
        <PaneTabStrip
          leaf={{ kind: "leaf", id: "root", tabIds: [a, b], activeTabId: b }}
          tabId={a}
          hidePaneActions
          onFitChange={onFitChange}
        />,
      );
      expect(screen.getByRole("tab", { name: "alpha.ts" })).toBeInTheDocument();
      expect(screen.getByRole("tab", { name: "beta.ts" })).toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: /more pane tabs/ }),
      ).toBeNull();
      const element = onFitChange.mock.calls[0][0] as HTMLElement;
      expect(onFitChange).toHaveBeenCalledWith(element, 360);
      unmount();
      expect(onFitChange).toHaveBeenLastCalledWith(element, null);
    } finally {
      width.mockRestore();
      rect.mockRestore();
    }
  });

  it("bounds measurement and searches all tabs by path beyond the measured set", async () => {
    const keys = Array.from(
      { length: 400 },
      (_, index) => `file:/project/${index}/notes.ts`,
    );
    const onActivateLeaf = vi.fn();
    const { user, container, rerender } = render(
      <PaneTabStrip
        leaf={{
          kind: "leaf",
          id: "root",
          tabIds: keys,
          activeTabId: keys[399],
        }}
        tabId={a}
        hidePaneActions
        onActivateLeaf={onActivateLeaf}
      />,
    );
    expect(
      container.querySelectorAll('[aria-hidden="true"] > span'),
    ).toHaveLength(32);
    expect(screen.getAllByRole("tab").length).toBeLessThanOrEqual(32);
    expect(screen.getByRole("tab", { selected: true })).toHaveAttribute(
      "title",
      "/project/399/notes.ts",
    );
    screen.getByRole("button", { name: /more pane tabs/ }).focus();
    await user.keyboard("{Enter}");
    const search = await screen.findByRole("combobox", { name: "Search tabs" });
    await waitFor(() => expect(search).toHaveFocus());
    await user.keyboard("missing");
    expect(screen.getByText("No matching tabs")).toBeInTheDocument();
    await user.clear(search);
    await user.keyboard("PROJECT/37{ArrowDown}{Enter}");
    await waitFor(() => expect(onActivateLeaf).toHaveBeenCalledWith(keys[370]));
    rerender(
      <PaneTabStrip
        leaf={{
          kind: "leaf",
          id: "root",
          tabIds: keys,
          activeTabId: keys[370],
        }}
        tabId={a}
        hidePaneActions
        onActivateLeaf={onActivateLeaf}
      />,
    );
    const selected = screen.getByRole("tab", { selected: true });
    expect(selected).toHaveAttribute("title", "/project/370/notes.ts");
    fireEvent.keyDown(selected, { key: "ArrowRight" });
    expect(onActivateLeaf).toHaveBeenLastCalledWith(keys[371]);
  });

  it("measures overflow and retains the active tab with keyboard access to hidden tabs", () => {
    const store = setup();
    const width = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockReturnValue(150);
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        return {
          width: this.className.includes("title") ? 0 : 100,
          height: 30,
          left: 0,
          right: 100,
          top: 0,
          bottom: 30,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        };
      });
    try {
      render(
        <>
          <WorkspaceToolbarTabs />
          <GroupSplitView tabId={a} />
        </>,
        { store },
      );
      expect(
        screen.getByRole("button", { name: "1 more pane tabs" }),
      ).toBeInTheDocument();
      expect(screen.queryByRole("tab", { name: "alpha.ts" })).toBeNull();
      expect(
        screen
          .getByRole("tab", { name: "beta.ts" })
          .closest("[data-pane-tab-key]"),
      ).toHaveStyle({ minWidth: "50px" });
      fireEvent.keyDown(screen.getByRole("tab", { name: "beta.ts" }), {
        key: "Home",
      });
      expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveFocus();
      expect(screen.queryByRole("tab", { name: "beta.ts" })).toBeNull();
    } finally {
      width.mockRestore();
      rect.mockRestore();
    }
  });
});

describe("rich pane navigation and motion", () => {
  afterEach(() => {
    delete document.documentElement.dataset.reducedMotion;
  });
  const leaf = {
    kind: "leaf" as const,
    id: "root",
    tabIds: [a],
    activeTabId: a,
  };

  it("resolves meaningful file and auxiliary titles", () => {
    const resolve = (key: string) =>
      displayInfoForSurface(key, new Map(), {}, new Map());
    expect(resolve(a)).toMatchObject({
      title: "alpha.ts",
      tooltip: "/project/alpha.ts",
      kind: "file",
    });
    expect(resolve("buddy:home").title).toBe("Buddy");
    expect(resolve("git:main").title).toBe("Git");
    expect(resolve("design:main").title).toBe("Design");
    expect(resolve("dashboard").title).toBe("Dashboard");
  });

  it("renders rich auxiliary content without changing leaf ownership before action", () => {
    const store = setup();
    const before = store.getState().workspace;
    const onActivate = vi.fn();
    const onActivateLeaf = vi.fn();
    render(
      <PaneTabStrip
        leaf={leaf}
        tabId={a}
        hidePaneActions
        selectedNavigationKey="task"
        onActivateLeaf={onActivateLeaf}
        navigationEntries={[
          {
            key: "task",
            surfaceKey: "task:demo",
            onActivate,
            display: {
              kind: "task",
              title: "Full meaningful task title",
              unreadNotificationCount: 12,
              activity: "working",
            },
          },
        ]}
      />,
      { store },
    );
    expect(store.getState().workspace).toBe(before);
    const task = screen.getByRole("tab", {
      name: /Full meaningful task title/,
    });
    expect(task).toHaveAttribute("title", "Full meaningful task title");
    expect(task).toHaveAttribute("aria-selected", "true");
    expect(
      screen.getAllByLabelText("12 unread process notifications")[0],
    ).toHaveTextContent("9+");
    expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveAttribute(
      "aria-selected",
      "false",
    );
    fireEvent.click(task);
    expect(onActivate).toHaveBeenCalledOnce();
    fireEvent.click(screen.getByRole("tab", { name: "alpha.ts" }));
    expect(onActivateLeaf).toHaveBeenCalledWith(a);
    expect(screen.queryByRole("button", { name: "Pane actions" })).toBeNull();
  });

  it("describes focused file tabs with full paths without replacing their accessible name", async () => {
    const { user } = render(<PaneTabStrip leaf={leaf} tabId={a} />);
    const tab = screen.getByRole("tab", { name: "alpha.ts" });
    await user.tab();
    const tooltip = await screen.findByRole("tooltip");
    expect(tab).toHaveFocus();
    expect(tab).toHaveAccessibleName("alpha.ts");
    expect(tab).toHaveAttribute("aria-describedby", tooltip.id);
    expect(tooltip).toHaveTextContent("/project/alpha.ts");
    expect(tooltip.querySelector("button, a, [tabindex]")).toBeNull();
    expect(tab.querySelector("button")).toBeNull();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("tooltip")).toBeNull();
  });

  it("shows rich metadata on hover while retaining visible activity, badges and unread counts", async () => {
    const { user } = render(
      <PaneTabStrip
        leaf={leaf}
        tabId={a}
        navigationEntries={[
          {
            key: "chat-details",
            surfaceKey: "chat:details",
            onActivate: vi.fn(),
            display: {
              title: "A complete chat title",
              kind: "chat",
              activity: "waiting_agents",
              mode: "task_planner",
              session_state: "executing_tools",
              is_task_chat: true,
              unreadNotificationCount: 12,
              project: "Example project",
              branch: "feature/details",
              root: "/project/worktree",
              taskId: "task-123",
            },
          },
        ]}
      />,
    );
    const tab = screen.getByRole("tab", { name: /A complete chat title/ });
    expect(tab).toHaveTextContent("Task");
    expect(tab).toHaveTextContent("9+");
    expect(
      tab.querySelector('[data-chat-activity="waiting_agents"]'),
    ).not.toBeNull();
    await user.hover(tab);
    const tooltip = await screen.findByRole("tooltip");
    for (const value of [
      "A complete chat title",
      "Chat · Task",
      "Waiting for subagents",
      "Executing tools",
      "12 unread process notifications",
      "Example project",
      "feature/details",
      "/project/worktree",
      "task-123",
    ])
      expect(tooltip).toHaveTextContent(value);
    expect(tooltip).not.toHaveTextContent("Task Planner");
    expect(tab).toHaveAttribute("aria-describedby", tooltip.id);
  });

  it("does not accept native drops on unowned workspace tabs", () => {
    render(<PaneTabStrip leaf={leaf} tabId={a} ownerBySurface={{}} />);
    const dataTransfer = transfer();
    setTabDragData(dataTransfer, "file", "/project/beta.ts", b);
    expect(
      fireEvent.dragOver(screen.getByRole("tab", { name: "alpha.ts" }), {
        dataTransfer,
      }),
    ).toBe(true);
    expect(
      fireEvent.drop(screen.getByRole("tab", { name: "alpha.ts" }), {
        dataTransfer,
      }),
    ).toBe(true);
  });

  it("dispatches close immediately and removes only an inert exit snapshot on cancellation", () => {
    const onClose = vi.fn();
    const { unmount } = render(
      <PaneTabStrip
        leaf={leaf}
        tabId={a}
        navigationEntries={[
          {
            key: "buddy",
            surfaceKey: "buddy:home",
            onActivate: vi.fn(),
            onClose,
          },
        ]}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Close Buddy" }));
    expect(onClose).toHaveBeenCalledOnce();
    const wrapper = document.querySelector('[data-pane-tab-ghost="nav:buddy"]');
    expect(wrapper).not.toBeNull();
    expect(wrapper).toHaveAttribute("aria-hidden", "true");
    expect(wrapper?.querySelector("button, [role=tab], [tabindex]")).toBeNull();
    act(() => {
      wrapper?.dispatchEvent(new Event("animationcancel", { bubbles: true }));
    });
    expect(document.querySelector("[data-pane-tab-ghost]")).toBeNull();
    expect(onClose).toHaveBeenCalledOnce();
    unmount();
  });

  it.each(["navigate Buddy", "focus another pane"])(
    "never loses closeTask on immediate %s and unmount",
    (handoff) => {
      vi.useFakeTimers();
      const store = setup();
      store.dispatch(openTask({ id: "closing-task", name: "Closing task" }));
      const onClose = vi.fn(() => store.dispatch(closeTask("closing-task")));
      const { rerender, unmount } = render(
        <PaneTabStrip
          leaf={leaf}
          tabId={a}
          navigationEntries={[
            {
              key: "closing-task",
              surfaceKey: "task:closing-task",
              onActivate: vi.fn(),
              onClose,
            },
          ]}
        />,
        { store },
      );
      const close = screen.getByRole("button", { name: "Close Closing task" });
      fireEvent.click(close);
      fireEvent.click(close);
      expect(onClose).toHaveBeenCalledOnce();
      expect(
        store
          .getState()
          .tasksUI.openTasks.some((task) => task.id === "closing-task"),
      ).toBe(false);
      expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveFocus();
      if (handoff === "navigate Buddy")
        act(() => {
          store.dispatch(change({ name: "buddy" }));
        });
      rerender(<PaneTabStrip leaf={{ ...leaf, id: "other-pane" }} tabId={a} />);
      unmount();
      act(() => {
        vi.runAllTimers();
      });
      expect(onClose).toHaveBeenCalledOnce();
      expect(
        store
          .getState()
          .tasksUI.openTasks.some((task) => task.id === "closing-task"),
      ).toBe(false);
      vi.useRealTimers();
    },
  );

  it("expires a visible exit snapshot within 200ms without replaying close", () => {
    vi.useFakeTimers();
    const onClose = vi.fn();
    const { unmount } = render(
      <PaneTabStrip
        leaf={leaf}
        tabId={a}
        navigationEntries={[
          {
            key: "buddy",
            surfaceKey: "buddy:home",
            onActivate: vi.fn(),
            onClose,
          },
        ]}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Close Buddy" }));
    expect(document.querySelector("[data-pane-tab-ghost]")).not.toBeNull();
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(document.querySelector("[data-pane-tab-ghost]")).toBeNull();
    expect(onClose).toHaveBeenCalledOnce();
    unmount();
    vi.useRealTimers();
  });

  it("bypasses delayed exit for HTML reduced motion and suppresses selection for null", () => {
    document.documentElement.dataset.reducedMotion = "on";
    const onClose = vi.fn();
    render(
      <PaneTabStrip
        leaf={leaf}
        tabId={a}
        selectedNavigationKey={null}
        navigationEntries={[
          {
            key: "buddy",
            surfaceKey: "buddy:home",
            onActivate: vi.fn(),
            onClose,
          },
        ]}
      />,
    );
    expect(
      screen
        .getAllByRole("tab")
        .every((tab) => tab.getAttribute("aria-selected") === "false"),
    ).toBe(true);
    expect(screen.getByRole("tab", { name: "alpha.ts" })).toHaveAttribute(
      "tabindex",
      "0",
    );
    fireEvent.click(screen.getByRole("button", { name: "Close Buddy" }));
    expect(onClose).toHaveBeenCalledOnce();
    expect(document.querySelector("[data-pane-tab-ghost]")).toBeNull();
  });
});

function BrowserWindowStrip({ chatId }: { chatId: string }) {
  const browserWindow = useAppSelector((state) =>
    selectBrowserWindows(state).find((item) => item.chatId === chatId),
  );
  const group = useAppSelector(
    (state) => state.workspace.groups[`chat:${chatId}`],
  );
  const leaf =
    group && browserWindow ? findLeaf(group.root, browserWindow.leafId) : null;
  return leaf ? <PaneTabStrip leaf={leaf} tabId={`chat:${chatId}`} /> : null;
}

async function browserStrip(
  shellTabs: ShellTabState[] | ((chatId: string) => ShellTabState[]),
) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].thread.title = "Research chat";
  const tabs = typeof shellTabs === "function" ? shellTabs(chatId) : shellTabs;
  const store = setUpStore({ chat });
  store.dispatch(openTab(`chat:${chatId}`));
  for (const tab of tabs)
    store.dispatch(showBrowserTabForChat({ chatId, tabId: tab.tab_id }));
  store.dispatch(showBrowserTabForChat({ chatId, tabId: tabs[0].tab_id }));
  const requests: { path: string; body: unknown }[] = [];
  let live = tabs.map((tab) => tab.tab_id);
  const status = (newTabId: string | null = null) => ({
    project_id: browserTestProjectId,
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: null,
    new_tab_id: newTabId,
    tabs: live.map((tabId, index) => ({
      tab_id: tabId,
      url: `https://example.test/${tabId}`,
      title: tabId,
      active: false,
      name: null,
      opened_by_chat: chatId,
      last_chat: chatId,
      last_used_ms: index,
    })),
  });
  const bus = browserEventBus(status());
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      const body = (await request.json()) as { op: string; tab_id?: string };
      requests.push({ path: "tab", body });
      if (body.op === "close") {
        live = live.filter((tabId) => tabId !== body.tab_id);
        bus.status(status());
      }
      if (body.op === "reopen_closed")
        return HttpResponse.json(
          { detail: "Nothing to reopen", code: "nothing_to_reopen" },
          { status: 404 },
        );
      if (body.op === "new" || body.op === "duplicate") {
        live = [...live, "t9"];
        bus.status(status());
        return HttpResponse.json(status("t9"));
      }
      return HttpResponse.json(status());
    }),
    http.post("*/v1/browser/project/navigate", async ({ request }) => {
      requests.push({ path: "navigate", body: await request.json() });
      return HttpResponse.json(status());
    }),
    http.get(
      "*/v1/browser/project/favicon",
      () =>
        new HttpResponse(new Uint8Array([1, 2]), {
          headers: { "Content-Type": "image/png" },
        }),
    ),
  );
  store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  bus.start(store);
  await waitFor(() =>
    expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
      tabs.length,
    ),
  );
  const history = shellHistory("runtime-a");
  applyShellFixture(store, history.snapshot(tabs));
  const view = render(<BrowserWindowStrip chatId={chatId} />, { store });
  return { ...view, store, chatId, requests, history };
}

const windowTabs = (store: AppStore) =>
  selectBrowserWindows(store.getState()).map((item) => item.tabIds);

const closeRequest = (tabId: string) => ({
  path: "tab",
  body: { op: "close", tab_id: tabId, run_unload_handlers: true },
});

const one = shellTab("t1", { title: "One" });
const two = shellTab("t2", { title: "Two" });
const three = shellTab("t3", { title: "Three" });

describe("browser tabs in the pane strip", () => {
  it("reorders pinned tabs in their own window without switching tabs", async () => {
    const { store, chatId } = await browserStrip([one, two]);
    expect(windowTabs(store)).toEqual([["t1", "t2"]]);
    const dataTransfer = transfer();
    fireEvent.dragStart(screen.getByRole("tab", { name: /Two/ }), {
      dataTransfer,
    });
    fireEvent.drop(screen.getByRole("tab", { name: /One/ }), { dataTransfer });

    expect(selectBrowserWindows(store.getState())).toMatchObject([
      { chatId, tabIds: ["t2", "t1"], activeTabId: "t1" },
    ]);
  });

  it("does not move a pinned tab into another chat on drop", () => {
    const store = setUpStore();
    for (const chatId of ["source", "target"]) {
      store.dispatch(createChatWithId({ id: chatId }));
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: chatId }));
    }
    render(<BrowserWindowStrip chatId="target" />, { store });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      source: "source",
      target: "target",
    });

    const before = store.getState().workspace;
    const dataTransfer = transfer();
    setTabDragData(dataTransfer, "surface", "browser:source", "browser:source");
    fireEvent.drop(screen.getByRole("tab"), { dataTransfer });
    expect(store.getState().workspace).toEqual(before);
  });

  it.each(["browser:source", "app:source"])(
    "ignores a drop of %s missing from the workspace",
    (source) => {
      const store = setUpStore();
      store.dispatch(createChatWithId({ id: "target" }));
      store.dispatch(openTab("chat:target"));
      store.dispatch(showBrowserTabForChat({ chatId: "target", tabId: "t1" }));
      render(<BrowserWindowStrip chatId="target" />, { store });

      const before = store.getState().workspace;
      const dataTransfer = transfer();
      setTabDragData(dataTransfer, "surface", source, source);
      fireEvent.drop(screen.getByRole("tab"), { dataTransfer });
      expect(store.getState().workspace).toEqual(before);
    },
  );

  it("shows favicon, loading, crash, agent and private markers", async () => {
    await browserStrip([
      shellTab("t1", {
        title: "Shop",
        loading: true,
        agent_access: "user_only",
        agent: {
          chat_id: "agent-chat",
          root_chat_id: null,
          batch_id: "b1",
          since_ms: 1,
          step: null,
        },
      }),
      shellTab("t2", { title: "Broken", crashed: true }),
      shellTab("t3", { title: "Docs", favicon_rev: 1 }),
    ]);
    const shop = screen.getByRole("tab", { name: /Shop/ });
    expect(within(shop).getByLabelText("Loading")).toBeInTheDocument();
    expect(
      within(shop).getByLabelText("Agent is using this tab"),
    ).toBeInTheDocument();
    expect(
      within(shop).getByLabelText("Only you can use this tab"),
    ).toBeInTheDocument();
    const broken = screen.getByRole("tab", { name: /Broken/ });
    expect(within(broken).getByLabelText("Tab crashed")).toBeInTheDocument();
    expect(within(broken).queryByLabelText("Loading")).toBeNull();
    const docs = screen.getByRole("tab", { name: /Docs/ });
    await waitFor(() =>
      expect(docs.querySelector("img")?.getAttribute("src")).toMatch(/^blob:/),
    );
    expect(
      within(docs).getByLabelText("This chat's agent tab"),
    ).toBeInTheDocument();
    expect(within(docs).queryByLabelText("Agent is using this tab")).toBeNull();
  });

  it("describes the URL, owning chat and agent step on hover", async () => {
    const { user } = await browserStrip((chatId) => [
      shellTab("t1", {
        title: "Shop",
        url: "https://shop.test/cart",
        owner: { name: null, opened_by_chat: chatId, last_chat: chatId },
        agent: {
          chat_id: "agent-chat",
          root_chat_id: null,
          batch_id: "b1",
          since_ms: 1,
          step: { index: 2, action: "click", summary: "Checkout" },
        },
      }),
    ]);
    await user.hover(screen.getByRole("tab", { name: /Shop/ }));
    const tooltip = await screen.findByRole("tooltip");
    expect(tooltip).toHaveTextContent("https://shop.test/cart");
    expect(tooltip).toHaveTextContent("Research chat");
    expect(tooltip).toHaveTextContent("Step 2 · click: Checkout");
  });

  it("closes the Chrome tab from the close button and middle-click", async () => {
    const { store, requests } = await browserStrip([one, two, three]);
    fireEvent.click(screen.getByRole("button", { name: "Close One" }));
    await waitFor(() => expect(requests).toEqual([closeRequest("t1")]));
    await waitFor(() => expect(windowTabs(store)).toEqual([["t2", "t3"]]));
    fireEvent(
      screen.getByRole("tab", { name: /Two/ }),
      new MouseEvent("auxclick", {
        button: 1,
        bubbles: true,
        cancelable: true,
      }),
    );
    await waitFor(() =>
      expect(requests).toEqual([closeRequest("t1"), closeRequest("t2")]),
    );
  });

  it("gives focus back to the window's tabs after closing one from the keyboard", async () => {
    const { user, store } = await browserStrip([one, two]);
    screen.getByRole("button", { name: "Close Two" }).focus();
    await user.keyboard("{Enter}");
    await waitFor(() => expect(windowTabs(store)).toEqual([["t1"]]));
    await waitFor(() =>
      expect(screen.getByRole("tab", { name: /One/ })).toHaveFocus(),
    );
  });

  it("drops the agent marker and the close question once the agent moved on and ten seconds passed", async () => {
    const agent = {
      chat_id: "agent-chat",
      root_chat_id: null,
      batch_id: "b1",
      since_ms: 1,
      step: null,
    };
    const { store, requests, history } = await browserStrip([
      shellTab("t1", { title: "One", agent }),
      two,
    ]);
    const activity = (tabId: string, phase: "start" | "step" | "tab" | "end") =>
      history.next({
        type: "agent_activity",
        tab_id: tabId,
        chat_id: "agent-chat",
        root_chat_id: null,
        batch_id: "b1",
        phase,
        ...(phase === "end" ? { ok: true } : {}),
      });
    applyShellFixture(store, activity("t1", "start"));
    expect(
      within(screen.getByRole("tab", { name: /One/ })).getByLabelText(
        "Agent is using this tab",
      ),
    ).toBeInTheDocument();
    applyShellFixture(
      store,
      history.next({
        type: "tab_updated",
        tab_id: "t1",
        patch: { agent: null },
      }),
      activity("t1", "step"),
      history.next({ type: "tab_updated", tab_id: "t2", patch: { agent } }),
      activity("t2", "tab"),
      activity("t2", "end"),
      history.next({
        type: "tab_updated",
        tab_id: "t2",
        patch: { agent: null },
      }),
    );
    await waitFor(() =>
      expect(
        within(screen.getByRole("tab", { name: /One/ })).queryByLabelText(
          "Agent is using this tab",
        ),
      ).toBeNull(),
    );
    const later = vi.spyOn(Date, "now").mockReturnValue(Date.now() + 11_000);
    fireEvent.click(screen.getByRole("button", { name: "Close One" }));
    later.mockRestore();
    await waitFor(() => expect(requests).toEqual([closeRequest("t1")]));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("asks before closing a tab the agent used in the last ten seconds", async () => {
    const { store, requests, history } = await browserStrip([one, two]);
    applyShellFixture(
      store,
      history.next({
        type: "agent_activity",
        tab_id: "t1",
        chat_id: "agent-chat",
        root_chat_id: null,
        batch_id: "b1",
        phase: "end",
        ok: true,
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Close One" }));
    let dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("The agent used this tab");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(requests).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Close One" }));
    dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Close tab" }));
    await waitFor(() => expect(requests).toEqual([closeRequest("t1")]));
  });

  it("navigates the runtime's last tab to about:blank and hides it", async () => {
    const { store, requests } = await browserStrip([one]);
    fireEvent.click(screen.getByRole("button", { name: "Close One" }));
    await waitFor(() =>
      expect(requests).toEqual([
        { path: "navigate", body: { url: "about:blank", tab_id: "t1" } },
      ]),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
  });
});

describe("browser tab menu", () => {
  const openMenu = async (name: RegExp) => {
    fireEvent.contextMenu(screen.getByRole("tab", { name }), {
      clientX: 40,
      clientY: 12,
    });
    return screen.findByRole("menu");
  };
  const choose = async (tab: RegExp, item: string) => {
    const menu = await openMenu(tab);
    fireEvent.click(within(menu).getByRole("menuitem", { name: item }));
  };

  it("opens a new tab to the right and duplicates a tab next to it", async () => {
    const { store, requests, chatId } = await browserStrip([one, two]);
    await choose(/One/, "New tab to the right");
    await waitFor(() =>
      expect(windowTabs(store)).toEqual([["t1", "t9", "t2"]]),
    );
    expect(requests).toEqual([
      { path: "tab", body: { op: "new", initiator: "user", chat_id: chatId } },
    ]);
    expect(selectBrowserWindows(store.getState())[0].activeTabId).toBe("t9");
    await choose(/Two/, "Duplicate");
    await waitFor(() =>
      expect(requests[1]).toEqual({
        path: "tab",
        body: { op: "duplicate", tab_id: "t2" },
      }),
    );
  });

  it("reloads, copies the URL and changes agent access", async () => {
    const writeText = vi
      .spyOn(navigator.clipboard, "writeText")
      .mockResolvedValue(undefined);
    const { requests } = await browserStrip([one, two]);
    await choose(/One/, "Reload");
    await choose(/One/, "Copy URL");
    await choose(/One/, "Take over");
    await waitFor(() =>
      expect(requests).toEqual([
        { path: "navigate", body: { op: "reload", tab_id: "t1" } },
        {
          path: "tab",
          body: { op: "set_access", tab_id: "t1", agent_access: "user_only" },
        },
      ]),
    );
    expect(writeText).toHaveBeenCalledWith("https://example.test/t1");
    writeText.mockRestore();
  });

  it("moves a tab to a new window and hides a tab without closing it", async () => {
    const { store, requests } = await browserStrip([one, two, three]);
    await choose(/Two/, "Move to new window");
    expect(windowTabs(store)).toEqual([["t1", "t3"], ["t2"]]);
    await choose(/Three/, "Hide from window");
    expect(windowTabs(store)).toEqual([["t1"], ["t2"]]);
    expect(requests).toEqual([]);
  });

  it("closes the other tabs and the tabs to the right of a tab", async () => {
    const { requests, store } = await browserStrip([one, two, three]);
    await choose(/Two/, "Close to the right");
    await waitFor(() => expect(requests).toEqual([closeRequest("t3")]));
    await waitFor(() => expect(windowTabs(store)).toEqual([["t1", "t2"]]));
    await choose(/Two/, "Close others");
    await waitFor(() =>
      expect(requests).toEqual([closeRequest("t3"), closeRequest("t1")]),
    );
  });

  it("opens from the keyboard and gives focus back to the tab", async () => {
    const { user } = await browserStrip([one, two]);
    const tab = screen.getByRole("tab", { name: /One/ });
    tab.focus();
    await user.keyboard("{Shift>}{F10}{/Shift}");
    const menu = await screen.findByRole("menu");
    expect(
      within(menu).getByRole("menuitem", { name: "Hide from window" }),
    ).toBeInTheDocument();
    await user.keyboard("{Escape}");
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull());
    expect(tab).toHaveFocus();
  });

  it("reports that there is nothing to reopen", async () => {
    const { store, requests } = await browserStrip([one, two]);
    await choose(/One/, "Reopen closed tab");
    await waitFor(() =>
      expect(getInformationMessage(store.getState())).toBe(NOTHING_TO_REOPEN),
    );
    expect(requests).toEqual([{ path: "tab", body: { op: "reopen_closed" } }]);
  });
});
