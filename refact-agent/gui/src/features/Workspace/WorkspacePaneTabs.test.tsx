import { describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { setUpStore } from "../../app/store";
import {
  fireEvent,
  render,
  screen,
  within,
  waitFor,
} from "../../utils/test-utils";
import { appViewOpened } from "../Apps/appsSlice";
import { createChatWithId } from "../Chat/Thread";
import { setTabDragData } from "../ChatPanes/tabDrag";
import { collectTabIds, findLeaf } from "../ChatPanes/panesTree";
import { updateConfig } from "../Config/configSlice";
import { push } from "../Pages/pagesSlice";
import { openTask } from "../Tasks/tasksSlice";
import { panePanelId, paneTabId } from "./paneTabIds";
import { makeGitDiffSurfaceKey } from "./surfaceKey";
import {
  bindSurfaceToChat,
  openTab,
  restoreAppWorkspace,
  setActiveTab,
  showBrowserTabForChat,
  splitTab,
} from "./workspaceSlice";
import { WorkspaceSurfaceRoutes } from "./WorkspaceSurfaceRoutes";
import { projectPaneTabGeometry } from "./usePaneTabGeometry";
import { WorkspaceToolbarTabs } from "./WorkspacePaneTabs";

const root = "chat:alpha";
const file = "file:/repo/example.ts";
const diff = makeGitDiffSurfaceKey({
  root: "/repo",
  path: "changed.ts",
  old_path: null,
  left: { rev: "HEAD", path: "changed.ts" },
  right: { rev: "WORKTREE", path: "changed.ts" },
  kind: "working",
});

function setup(host: "web" | "jetbrains" = "web") {
  const store = setUpStore({
    pages: [{ name: "history" }, { name: "buddy" }, { name: "chat" }],
    config: { host, lspPort: 8001, themeProps: {} },
  });
  store.dispatch(createChatWithId({ id: "alpha", title: "Alpha" }));
  store.dispatch(openTab(root));
  store.dispatch(openTab(file));
  store.dispatch(bindSurfaceToChat({ surfaceKey: file, chatId: "alpha" }));
  store.dispatch(openTask({ id: "task-one", name: "Release" }));
  store.dispatch(openTab("buddy:home"));
  for (const key of ["git:main", diff, "design:main"])
    store.dispatch(openTab(key));
  store.dispatch(setActiveTab(file));
  return store;
}

function getGroup(store: ReturnType<typeof setup>) {
  const group = store.getState().workspace.groups[root];
  if (!group) throw new Error("Expected canonical group");
  return group;
}

describe("pane header geometry", () => {
  it("projects mixed top leaves with different heights and leaves lower panes local", () => {
    const slot = { left: 0, right: 600, top: 0, bottom: 30 };
    expect(
      projectPaneTabGeometry(slot, [
        { id: "left", left: 0, right: 300, top: 30, bottom: 800 },
        { id: "upper", left: 300, right: 600, top: 30, bottom: 400 },
        { id: "lower", left: 300, right: 600, top: 400, bottom: 800 },
      ]),
    ).toEqual([
      { id: "left", left: 0, width: 300 },
      { id: "upper", left: 300, width: 300 },
    ]);
  });

  it("keeps other horizontal boundaries when a clipped pane needs its own header", () => {
    expect(
      projectPaneTabGeometry({ left: 0, right: 340, top: 0, bottom: 30 }, [
        { id: "left", left: 0, right: 300, top: 30, bottom: 800 },
        { id: "right", left: 300, right: 600, top: 30, bottom: 800 },
      ]),
    ).toEqual([{ id: "left", left: 0, width: 300 }]);
  });
});

describe("WorkspacePaneTabs", () => {
  it("keeps a header for an empty split without duplicating the chat", () => {
    const store = setUpStore({ pages: [{ name: "chat" }] });
    store.dispatch(createChatWithId({ id: "alpha", title: "Alpha" }));
    store.dispatch(splitTab({ tabId: root, dir: "row" }));
    render(<WorkspaceToolbarTabs />, { store });

    const rows = screen.getAllByRole("tablist");
    expect(rows).toHaveLength(2);
    expect(
      within(rows[0]).getByRole("tab", { selected: true }),
    ).toHaveTextContent("Alpha");
    expect(within(rows[1]).queryByRole("tab")).toBeNull();
  });

  it.each(["browser:preview", "app:board"])(
    "keeps one owning chat selected and other tabs reachable while %s is focused",
    (focused) => {
      const store = setUpStore({ pages: [{ name: "chat" }] });
      for (const id of ["alpha", "beta"]) {
        store.dispatch(createChatWithId({ id, title: id }));
        store.dispatch(openTab(`chat:${id}`));
      }
      store.dispatch(openTab("app:standalone:canvas"));
      store.dispatch(
        restoreAppWorkspace({
          chatId: "alpha",
          focusedLeafId: "board",
          root: {
            kind: "split",
            id: "split",
            dir: "row",
            sizes: [0.5, 0.5],
            children: [
              {
                kind: "leaf",
                id: "board",
                tabIds: ["app:board"],
                activeTabId: "app:board",
              },
              { kind: "leaf", id: "owner", tabIds: [root], activeTabId: root },
            ],
          },
        }),
      );
      for (const tabId of ["preview", "docs"]) {
        store.dispatch(showBrowserTabForChat({ chatId: "alpha", tabId }));
      }
      store.dispatch(setActiveTab(focused));
      const before = store.getState().workspace;
      expect(
        findLeaf(getGroup(store).root, getGroup(store).focusedLeafId)
          ?.activeTabId,
      ).toBe(focused);
      render(<WorkspaceToolbarTabs />, { store });
      expect(screen.getAllByRole("tablist")).toHaveLength(1);
      expect(screen.getAllByRole("tab")).toHaveLength(3);
      expect(screen.getByRole("tab", { selected: true })).toHaveTextContent(
        "alpha",
      );
      expect(screen.getByRole("tab", { name: "App" })).toHaveAttribute(
        "id",
        paneTabId("toolbar", "app:standalone:canvas"),
      );
      act(() => {
        store.dispatch(
          appViewOpened({
            key: "app:standalone:canvas",
            view: { appId: "canvas", scopeChatId: "alpha", name: "Canvas" },
          }),
        );
        store.dispatch(
          appViewOpened({
            key: "app:board",
            view: { appId: "board", chatId: "alpha", name: "Attached board" },
          }),
        );
      });
      expect(screen.getAllByRole("tablist")).toHaveLength(1);
      expect(screen.getAllByRole("tab")).toHaveLength(3);
      expect(screen.getByRole("tab", { selected: true })).toHaveTextContent(
        "alpha",
      );
      expect(screen.getByRole("tab", { name: "Canvas" })).toBeInTheDocument();
      expect(screen.queryByText("Attached board")).toBeNull();
      expect(store.getState().workspace).toBe(before);
      fireEvent.click(screen.getByRole("tab", { name: /beta/ }));
      expect(screen.getByRole("tab", { selected: true })).toHaveTextContent(
        "beta",
      );
      expect(screen.getByRole("tab", { name: /alpha/ })).toBeInTheDocument();
    },
  );

  it("restores keyboard focus when search switches to another chat group with linked views", async () => {
    const store = setUpStore({ pages: [{ name: "chat" }] });
    for (const id of ["alpha", "beta"]) {
      store.dispatch(createChatWithId({ id, title: id }));
      store.dispatch(openTab(`chat:${id}`));
    }
    store.dispatch(
      showBrowserTabForChat({ chatId: "alpha", tabId: "preview" }),
    );
    store.dispatch(setActiveTab("chat:beta"));
    for (let i = 0; i < 45; i++)
      store.dispatch(openTab(`file:/project/${i}.ts`));
    const { user } = render(<WorkspaceToolbarTabs />, { store });
    const trigger = screen.getByRole("button", { name: /more pane tabs/ });
    await user.click(trigger);
    const search = await screen.findByRole("combobox", { name: "Search tabs" });
    await waitFor(() => expect(search).toHaveFocus());
    await user.keyboard("alpha{Enter}");
    await waitFor(() =>
      expect(
        screen.getByRole("tab", { name: /alpha/, selected: true }),
      ).toHaveFocus(),
    );
    expect(
      screen.getByRole("button", { name: "15 more pane tabs" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("tab", { name: /browser/i })).toBeNull();
  });

  it("focuses the surviving pane after keyboard close of its sibling with a foreign chat tab", async () => {
    const store = setUpStore({ pages: [{ name: "chat" }] });
    for (const id of ["alpha", "beta", "gamma"]) {
      store.dispatch(createChatWithId({ id, title: id }));
      store.dispatch(openTab(`chat:${id}`));
    }
    store.dispatch(
      showBrowserTabForChat({ chatId: "gamma", tabId: "preview" }),
    );
    store.dispatch(setActiveTab(root));
    store.dispatch(
      splitTab({ tabId: root, dir: "row", surfaceKey: "chat:beta" }),
    );
    const { user } = render(<WorkspaceToolbarTabs />, { store });
    const sibling = screen.getByRole("tablist", {
      name: "Workspace tabs: pane 2",
    });
    expect(within(sibling).getByRole("tab", { name: /gamma/ })).toHaveAttribute(
      "id",
      paneTabId("toolbar", "nav:chat:gamma"),
    );
    within(sibling).getByRole("button", { name: "Close beta" }).focus();
    await user.keyboard("{Enter}");

    expect(screen.getAllByRole("tablist")).toHaveLength(1);
    expect(screen.getByRole("tab", { name: /gamma/ })).toBeInTheDocument();
    const survivor = screen.getByRole("tab", { name: /alpha/, selected: true });
    await waitFor(() => expect(survivor).toHaveFocus());
  });

  it("focuses the selected tab after keyboard close when the neighbor is outside the measured tabs", async () => {
    const store = setUpStore({ pages: [{ name: "chat" }] });
    for (let i = 1; i <= 96; i++)
      store.dispatch(openTab(`file:/project/${i}.ts`));
    store.dispatch(setActiveTab("file:/project/1.ts"));
    const { user } = render(<WorkspaceToolbarTabs />, { store });
    expect(screen.queryByRole("tab", { name: "96.ts" })).toBeNull();
    screen.getByRole("button", { name: /more pane tabs/ }).focus();
    await user.keyboard("{Enter}");
    const search = await screen.findByRole("combobox", { name: "Search tabs" });
    await waitFor(() => expect(search).toHaveFocus());
    await user.keyboard("96.ts{Enter}");
    await waitFor(() =>
      expect(
        screen.getByRole("tab", { name: "96.ts", selected: true }),
      ).toHaveFocus(),
    );
    screen.getByRole("button", { name: "Close 96.ts" }).focus();
    await user.keyboard("{Enter}");

    expect(screen.queryByRole("tab", { name: "96.ts" })).toBeNull();
    expect(screen.queryByRole("tab", { name: "95.ts" })).toBeNull();
    const first = screen.getByRole("tab", { name: "1.ts", selected: true });
    await waitFor(() => expect(first).toHaveFocus());
  });

  it("keeps every split leaf reachable in one strip outside the chat page", () => {
    const store = setup();
    store.dispatch(splitTab({ tabId: root, dir: "col", surfaceKey: root }));
    store.dispatch(push({ name: "history" }));
    render(<WorkspaceToolbarTabs />, { store });
    const band = screen.getByRole("tablist", { name: "Workspace tabs" });
    expect(screen.getAllByRole("tablist")).toHaveLength(1);
    expect(within(band).getAllByRole("tab")).toHaveLength(7);
    expect(within(band).queryByRole("tab", { selected: true })).toBeNull();
  });

  it("portals lower leaf tabs into their own header, preserving ownership and controls", async () => {
    const store = setup();
    store.dispatch(splitTab({ tabId: root, dir: "col", surfaceKey: root }));
    const sibling = getGroup(store).focusedLeafId;
    const before = store.getState().workspace;
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const top = this.dataset.workspaceLeafId === sibling ? 400 : 30;
        return {
          left: 0,
          right: 600,
          top,
          bottom: 800,
          width: 600,
          height: 800 - top,
          x: 0,
          y: top,
          toJSON: () => ({}),
        };
      });
    try {
      const view = render(
        <>
          <WorkspaceToolbarTabs />
          <div data-workspace-group-tab-id={root}>
            <section data-workspace-leaf-id="root">
              <div data-pane-tab-header="root" />
            </section>
            <section data-workspace-leaf-id={sibling}>
              <div data-pane-tab-header={sibling} />
              <div role="tabpanel" id={panePanelId(sibling, root)} />
            </section>
          </div>
        </>,
        { store },
      );
      await waitFor(() =>
        expect(
          view.container.querySelector(
            `[data-pane-tab-header="${sibling}"] [role="tab"]`,
          ),
        ).not.toBeNull(),
      );
      expect(screen.getAllByRole("tab")).toHaveLength(7);
      const lowerTab = screen.getByRole("tab", { name: /Alpha/ });
      expect(lowerTab.closest("[data-pane-tab-header]")).toHaveAttribute(
        "data-pane-tab-header",
        sibling,
      );
      expect(lowerTab).toHaveAttribute(
        "aria-controls",
        panePanelId(sibling, root),
      );
      expect(
        screen
          .getByRole("tab", { name: "example.ts" })
          .closest("[data-toolbar-pane-id]"),
      ).toHaveAttribute("data-toolbar-pane-id", "root");
      expect(store.getState().workspace).toEqual(before);
      fireEvent.click(screen.getByRole("tab", { name: "example.ts" }));
      expect(getGroup(store).focusedLeafId).toBe("root");
      expect(collectTabIds(getGroup(store).root)).toEqual(
        before.groups[root] ? collectTabIds(before.groups[root].root) : [],
      );
    } finally {
      rect.mockRestore();
    }
  });

  it("projects actual leaf sections into one top band while preserving owners and toolbar IDs", async () => {
    const store = setup();
    store.dispatch(splitTab({ tabId: root, dir: "row", surfaceKey: root }));
    const group = getGroup(store);
    const sibling = group.focusedLeafId;
    const before = store.getState().workspace;
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const id = this.dataset.workspaceLeafId;
        const left = id === "root" ? 332 : id === sibling ? 881 : 36;
        const right = id === "root" ? 881 : id === sibling ? 1430 : 1167;
        return {
          left,
          right,
          top: 36,
          bottom: 800,
          width: right - left,
          height: 764,
          x: left,
          y: 36,
          toJSON: () => ({}),
        };
      });
    try {
      const view = render(
        <>
          <WorkspaceSurfaceRoutes>
            <WorkspaceToolbarTabs />
          </WorkspaceSurfaceRoutes>
          <div data-workspace-group-tab-id={root}>
            <section data-workspace-leaf-id="root" />
            <section data-workspace-leaf-id={sibling} />
          </div>
        </>,
        { store },
      );
      await waitFor(() =>
        expect(
          view.container.querySelectorAll("[data-toolbar-pane-id]"),
        ).toHaveLength(2),
      );
      const sections = view.container.querySelectorAll<HTMLElement>(
        "[data-toolbar-pane-id]",
      );
      expect(sections[0].style.getPropertyValue("--toolbar-pane-left")).toBe(
        "296px",
      );
      expect(sections[1].style.getPropertyValue("--toolbar-pane-width")).toBe(
        "286px",
      );
      expect(screen.getByRole("tab", { name: "example.ts" }).id).toBe(
        paneTabId("toolbar", file),
      );
      expect(screen.getAllByRole("tab", { selected: true })).toHaveLength(2);
      expect(screen.getAllByRole("tab")).toHaveLength(7);
      expect(store.getState().workspace).toEqual(before);
      await view.user.click(screen.getByRole("tab", { name: "example.ts" }));
      expect(getGroup(store).focusedLeafId).toBe("root");
    } finally {
      rect.mockRestore();
    }
  });

  it("places every previous tab kind beside local chat/file tabs in one band without mutating workspace", () => {
    const store = setup();
    const before = store.getState().workspace;
    render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    const band = screen.getByRole("tablist", { name: "Workspace tabs" });
    for (const name of [
      "Alpha",
      "example.ts",
      "Git",
      "Design",
      "Release",
      "Buddy",
    ])
      expect(
        within(band).getByRole("tab", { name: new RegExp(name) }),
      ).toBeVisible();
    expect(within(band).getAllByRole("tab")).toHaveLength(7);
    expect(screen.getAllByRole("tablist")).toHaveLength(1);
    expect(
      screen.queryByRole("navigation", { name: "Workspace tabs" }),
    ).not.toBeInTheDocument();
    expect(store.getState().workspace).toEqual(before);
  });

  it("activates actual task/Buddy pane tabs without changing owners, order or file context", async () => {
    const store = setup();
    const before = collectTabIds(getGroup(store).root);
    const view = render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    for (const [name, key] of [
      [/Release/, "task:task-one"],
      [/Buddy/, "buddy:home"],
      [/example.ts/, file],
      [/Alpha/, root],
    ] as const) {
      await view.user.click(screen.getByRole("tab", { name }));
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(findLeaf(getGroup(store).root, "root")?.activeTabId).toBe(key);
      expect(collectTabIds(getGroup(store).root)).toEqual(before);
      expect(getGroup(store).focusedLeafId).toBe("root");
      expect(store.getState().workspace.contextChatByTab?.[file]).toBe("alpha");
    }
  });

  it("collects every leaf once and activates the actual owner without flattening", async () => {
    const store = setup();
    store.dispatch(splitTab({ tabId: root, dir: "row", surfaceKey: root }));
    const before = getGroup(store);
    const view = render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    expect(screen.getAllByRole("tab")).toHaveLength(7);
    const tab = screen.getByRole("tab", { name: "example.ts" });
    expect(tab.id).toBe(paneTabId("toolbar", file));
    expect(tab).toHaveAttribute("aria-controls", panePanelId("root", file));
    await view.user.click(tab);
    const after = getGroup(store);
    expect(after.focusedLeafId).toBe("root");
    expect(after.root).toEqual(before.root);
    expect(store.getState().workspace.activeTabId).toBe(root);
    fireEvent.click(screen.getByRole("button", { name: "Close example.ts" }));
    expect(findLeaf(getGroup(store).root, "root")?.tabIds ?? []).not.toContain(
      file,
    );
    expect(
      findLeaf(getGroup(store).root, before.focusedLeafId)?.tabIds,
    ).toContain(root);
  });

  it("moves a cross-leaf native drop into the actual target owner", () => {
    const store = setup();
    store.dispatch(splitTab({ tabId: root, dir: "row", surfaceKey: root }));
    render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    const data = new Map<string, string>();
    const dataTransfer = {
      get types() {
        return [...data.keys()];
      },
      setData: (key: string, value: string) => data.set(key, value),
      getData: (key: string) => data.get(key) ?? "",
    } as unknown as DataTransfer;
    setTabDragData(dataTransfer, "chat", "alpha", root);
    fireEvent.drop(screen.getByRole("tab", { name: "example.ts" }), {
      dataTransfer,
    });
    expect(findLeaf(getGroup(store).root, "root")?.tabIds).toEqual([
      root,
      file,
      "task:task-one",
      "buddy:home",
      "git:main",
      diff,
      "design:main",
    ]);
    expect(
      collectTabIds(getGroup(store).root).filter((key) => key === root),
    ).toHaveLength(1);
    expect(screen.getByRole("tab", { name: /Alpha/ })).toHaveAttribute(
      "aria-controls",
      panePanelId("root", root),
    );
  });

  it("retains the actual selected surface and reaches hidden entries at 240px", async () => {
    const store = setup();
    const width = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockReturnValue(240);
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
      const view = render(
        <WorkspaceSurfaceRoutes>
          <WorkspaceToolbarTabs />
        </WorkspaceSurfaceRoutes>,
        { store },
      );
      expect(screen.getByRole("tab", { name: "example.ts" })).toHaveAttribute(
        "aria-selected",
        "true",
      );
      await view.user.click(
        screen.getByRole("button", { name: /more pane tabs/ }),
      );
      await view.user.click(screen.getByRole("menuitem", { name: /Release/ }));
      await screen.findByRole("tab", { name: /Release/, selected: true });
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(findLeaf(getGroup(store).root, "root")?.activeTabId).toBe(
        "task:task-one",
      );
    } finally {
      width.mockRestore();
      rect.mockRestore();
    }
  });

  it("bridges auxiliary routes into the same pane band without toolbar-owned controls", async () => {
    const store = setup();
    store.dispatch(push({ name: "task workspace", taskId: "task-one" }));
    const before = collectTabIds(getGroup(store).root);
    const view = render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    expect(screen.getAllByRole("tablist")).toHaveLength(1);
    expect(screen.getByRole("tab", { name: /Release/ })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(screen.getByRole("tab", { name: "example.ts" })).toHaveAttribute(
      "aria-selected",
      "false",
    );
    expect(
      screen.queryByRole("button", { name: "Pane actions" }),
    ).not.toBeInTheDocument();
    expect(collectTabIds(getGroup(store).root)).toEqual(before);
    await view.user.click(screen.getByRole("tab", { name: "example.ts" }));
    expect(findLeaf(getGroup(store).root, "root")?.activeTabId).toBe(file);
    expect(store.getState().pages.at(-1)?.name).toBe("chat");
    expect(screen.getAllByRole("tablist")).toHaveLength(1);
  });

  it("closes actual task and Buddy surfaces with task lifecycle cleanup", async () => {
    const store = setup();
    store.dispatch(push({ name: "task workspace", taskId: "task-one" }));
    const view = render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    await view.user.click(
      screen.getByRole("button", { name: "Close Release" }),
    );
    await screen.findByRole("tab", { name: /Alpha/ });
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(store.getState().tasksUI.openTasks).toHaveLength(0);
    expect(collectTabIds(getGroup(store).root)).not.toContain("task:task-one");
    expect(store.getState().pages.at(-1)?.name).toBe("chat");
    act(() => {
      store.dispatch(push({ name: "buddy" }));
    });
    await view.user.click(screen.getByRole("button", { name: "Close Buddy" }));
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(store.getState().pages.at(-1)?.name).toBe("chat");
    expect(
      screen.queryByRole("tab", { name: /Buddy/ }),
    ).not.toBeInTheDocument();
  });

  it.each(["git:main", diff, "design:main"])(
    "closing %s preserves remaining pane order and bound file context",
    async (key) => {
      const store = setup();
      store.dispatch(setActiveTab(key));
      const before = collectTabIds(getGroup(store).root);
      const view = render(
        <WorkspaceSurfaceRoutes>
          <WorkspaceToolbarTabs />
        </WorkspaceSurfaceRoutes>,
        { store },
      );
      const selected = screen.getByRole("tab", { selected: true });
      const close = selected.parentElement?.querySelector<HTMLButtonElement>(
        'button[aria-label^="Close "]',
      );
      if (!close) throw new Error("Expected selected tab close button");
      await view.user.click(close);
      await new Promise((resolve) => setTimeout(resolve, 300));
      expect(collectTabIds(getGroup(store).root)).not.toContain(key);
      expect(store.getState().workspace.activeTabId).toBe(root);
      expect(collectTabIds(getGroup(store).root)).toEqual(
        before.filter((surface) => surface !== key),
      );
      expect(store.getState().workspace.contextChatByTab?.[file]).toBe("alpha");
      expect(findLeaf(getGroup(store).root, "root")?.activeTabId).toBe(root);
    },
  );

  it("does not select a fake editor on history or create a chat for auxiliary-only state", () => {
    const store = setUpStore({ pages: [{ name: "history" }] });
    store.dispatch(openTask({ id: "task-one", name: "Release" }));
    const before = store.getState();
    render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    expect(screen.getAllByRole("tab")).toHaveLength(1);
    expect(
      screen.queryByRole("tab", { selected: true }),
    ).not.toBeInTheDocument();
    expect(store.getState().workspace).toEqual(before.workspace);
    expect(store.getState().chat).toEqual(before.chat);
  });

  it("preserves tab navigation for IDE hosts without adding pane controls", () => {
    const store = setup();
    store.dispatch(updateConfig({ host: "vscode" }));
    store.dispatch(push({ name: "buddy" }));
    render(
      <WorkspaceSurfaceRoutes>
        <WorkspaceToolbarTabs />
      </WorkspaceSurfaceRoutes>,
      { store },
    );
    expect(
      screen.getByRole("tablist", { name: "Workspace tabs" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /Buddy/ })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(
      screen.queryByRole("button", { name: "Pane actions" }),
    ).not.toBeInTheDocument();
  });
});
