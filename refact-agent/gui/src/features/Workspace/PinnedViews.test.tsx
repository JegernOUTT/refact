import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { fireEvent, render, screen } from "../../utils/test-utils";
import {
  collectTabIds,
  findLeaf,
  findLeafByTab,
  type LeafPane,
  type PaneNode,
} from "../ChatPanes/panesTree";
import { createChatWithId, newOrdinaryChat } from "../Chat/Thread";
import {
  adoptFreshChat,
  replaceDraftSettings,
} from "../Chat/Thread/draftSettings";
import * as browserActions from "../Browser/useProjectBrowserTabActions";
import { openBrowserTabForChat } from "../Browser/browserViews";
import { change } from "../Pages/pagesSlice";
import { pointerDragController } from "../ChatPanes/pointerDrag";
import { GroupSplitView } from "./GroupSplitView";
import { toggleWorkspaceZoom } from "./namedWorkspaces";
import { movePinnedView } from "./pinnedViews";
import {
  addSurfaceToPane,
  bindSurfaceToChat,
  pinAppToChat,
  selectVisibleSurfaceKeys,
  selectWorkspaceFocusedChatId,
  setPaneActive,
  splitPaneWithSurface,
} from "./workspaceSlice";

vi.hoisted(() => vi.resetModules());
vi.mock("./SurfacePane", () => ({
  SurfacePane: ({ surfaceKey }: { surfaceKey: string }) => (
    <input aria-label={`Draft ${surfaceKey}`} />
  ),
}));
vi.mock("./tabDisplay", () => ({
  useTabDisplay: () => (key: string) => ({ title: key.split(":")[1] }),
}));
vi.mock("../Dashboard/hooks/useDashboardLayout", () => ({
  useDashboardLayout: () => "wide",
}));

const tabId = "chat:owner";
const leaf = (id: string, ...tabIds: string[]): LeafPane => ({
  kind: "leaf",
  id,
  tabIds,
  activeTabId: tabIds[0],
});
const row = (...children: PaneNode[]): PaneNode => ({
  kind: "split",
  dir: "row",
  id: "row",
  children,
  sizes: children.map(() => 1 / children.length),
});
const chat = leaf("chat", tabId);
const app = leaf("app", "app:stats");
const browser = leaf("browser", "browser:home", "browser:docs");
const root = row(chat, app, browser);
const group = { root, focusedLeafId: chat.id };
const move = {
  tabId,
  leafId: browser.id,
  targetLeafId: app.id,
  surfaceKey: "browser:home",
  edge: "bottom",
} as const;

function setup(node = root) {
  const seed = setUpStore();
  seed.dispatch(change({ name: "chat" }));
  for (const id of ["two", "three", "owner"])
    seed.dispatch(createChatWithId({ id, title: id }));
  const initial = seed.getState();
  const store = setUpStore({
    ...initial,
    chat: {
      ...initial.chat,
      threads: Object.fromEntries(
        Object.entries(initial.chat.threads).map(([id, runtime]) => [
          id,
          runtime ? { ...runtime, snapshot_received: true } : undefined,
        ]),
      ),
    },
    apps: {
      ...initial.apps,
      views: {
        "app:stats": {
          appId: "stats",
          name: "Stats",
          bindingId: "stats",
          chatId: "owner",
        },
        "app:other": {
          appId: "other",
          name: "Other",
          bindingId: "other",
          chatId: "foreign",
        },
      },
    },
    workspace: {
      ...initial.workspace,
      activeTabId: tabId,
      tabs: [tabId],
      groups: { [tabId]: { root: node, focusedLeafId: "chat" } },
    },
  });
  const view = render(<GroupSplitView tabId={tabId} />, { store });
  const tree = () => {
    const active = store.getState().workspace.groups[tabId];
    if (!active) throw new Error("Missing owner");
    return active.root;
  };
  return { ...view, tree };
}
afterEach(() => {
  act(() => pointerDragController.cancel());
  setEventBusAccount(null);
});

describe("linked view placement", () => {
  it.each(["top", "bottom", "left", "right"] as const)(
    "moves a whole browser window to the %s of a nested target even at the limit",
    (edge) => {
      const result = movePinnedView(group, { ...move, edge }, 3);
      const nested = result.root.kind === "split" && result.root.children[1];
      expect(nested).toMatchObject({
        kind: "split",
        dir: ["left", "right"].includes(edge) ? "row" : "col",
        children: ["top", "left"].includes(edge)
          ? [browser, app]
          : [app, browser],
      });
      expect(result.focusedLeafId).toBe("browser");
      expect(collectTabIds(result.root).sort()).toEqual(
        collectTabIds(root).sort(),
      );
    },
  );
  it("rejects stale sources, targets, non-linked moves and competing owners without losing surfaces", () => {
    for (const payload of [
      { ...move, tabId: "chat:foreign" },
      { ...move, targetLeafId: "missing" },
      { ...move, surfaceKey: "browser:docs" },
      { ...move, leafId: "chat", surfaceKey: tabId },
    ])
      expect(movePinnedView(group, payload, 6)).toBe(group);
    const conflict = {
      ...group,
      root: row(chat, browser, app, leaf("another", "chat:other")),
    };
    expect(movePinnedView(conflict, move, 6)).toBe(conflict);
    const mixed = {
      ...group,
      root: row(chat, leaf("browser", "browser:home", "app:extra"), app),
    };
    expect(movePinnedView(mixed, move, 3)).toBe(mixed);
    expect(
      findLeaf(movePinnedView(mixed, move, 4).root, "browser")?.tabIds,
    ).toEqual(["app:extra"]);
  });
  it("can place an app across the whole layout without flattening the other views", async () => {
    const { user, tree } = setup();
    await user.click(screen.getByRole("button", { name: "Position stats" }));
    await user.click(
      await screen.findByRole("button", { name: "Below Entire layout" }),
    );
    expect(tree()).toMatchObject({
      dir: "col",
      children: [{ dir: "row", children: [chat, browser] }, app],
    });
  });
  it("positions an app relative to another view via the clickable picker", async () => {
    const { user, tree } = setup();
    await user.click(screen.getByRole("button", { name: "Position stats" }));
    await user.click(await screen.findByRole("button", { name: "Above home" }));
    expect(tree()).toMatchObject({
      children: [chat, { dir: "col", children: [app, browser] }],
    });
  });
  it("previews and applies a pinned drag on the web without making it a regular tab", () => {
    const { tree } = setup();
    const pane = screen.getByLabelText("Workspace pane app");
    screen.getByLabelText("Workspace pane chat").getBoundingClientRect = () =>
      ({
        left: -300,
        right: 0,
        width: 300,
        height: 300,
        top: 0,
        bottom: 300,
      }) as DOMRect;
    pane.getBoundingClientRect = () =>
      ({
        left: 0,
        top: 0,
        width: 300,
        height: 300,
        right: 300,
        bottom: 300,
      }) as DOMRect;
    fireEvent(
      screen.getByRole("button", { name: "Position home" }),
      new MouseEvent("pointerdown", {
        button: 0,
        clientX: 450,
        clientY: 15,
        bubbles: true,
      }),
    );
    fireEvent(
      window,
      new MouseEvent("pointermove", { clientX: 430, clientY: 25 }),
    );
    fireEvent(
      window,
      new MouseEvent("pointermove", { clientX: 150, clientY: 290 }),
    );
    expect(pane).toBe(screen.getByLabelText("Workspace pane app"));
    expect(pointerDragController.getSnapshot()).toMatchObject({
      active: true,
      point: { x: 150, y: 290 },
    });
    expect(screen.getByTestId("workspace-pane-drop-preview")).toHaveAttribute(
      "data-drop-target",
      "bottom",
    );
    fireEvent(
      window,
      new MouseEvent("pointerup", { clientX: 150, clientY: 290 }),
    );
    expect(tree()).toMatchObject({
      children: [chat, { dir: "col", children: [app, browser] }],
    });
  });
  it("keeps peer chat panes through pin, placement, focus, zoom, and unpin", async () => {
    const right = {
      ...row(leaf("two", "chat:two"), leaf("three", "chat:three")),
      id: "right",
      dir: "col" as const,
    };
    const { user, tree, store } = setup(row(chat, right));
    const thirdEditor = screen.getByLabelText("Draft chat:three");
    act(() => {
      store.dispatch(openBrowserTabForChat({ chatId: "owner", tabId: "home" }));
      store.dispatch(
        pinAppToChat({ chatId: "owner", surfaceKey: "app:stats" }),
      );
      store.dispatch(openBrowserTabForChat({ chatId: "two", tabId: "peer" }));
    });
    const secondEditor = screen.getByLabelText("Draft chat:two");
    expect(screen.getByLabelText("Draft chat:three")).toBe(thirdEditor);
    await user.click(secondEditor);
    expect(selectWorkspaceFocusedChatId(store.getState())).toBe("two");
    expect(screen.getByLabelText("Draft browser:home")).toBeInTheDocument();
    expect(screen.getByLabelText("Draft app:stats")).toBeInTheDocument();
    expect(screen.getByLabelText("Draft browser:peer")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Position stats" }));
    expect(screen.queryByRole("button", { name: "Below two" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Below three" })).toBeNull();
    await user.click(
      await screen.findByRole("button", { name: "Below This chat's layout" }),
    );
    const positioned = tree();
    expect(positioned).toMatchObject({
      id: "row",
      dir: "row",
      sizes: [0.5, 0.5],
      children: [{ dir: "col" }, { id: "right", dir: "col" }],
    });
    expect(screen.getByLabelText("Draft chat:two")).toBe(secondEditor);
    expect(screen.getByLabelText("Draft chat:three")).toBe(thirdEditor);

    const browserPane = screen.getByLabelText("Draft browser:home");
    await user.click(browserPane);
    const beforeZoom = tree();
    act(() => {
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual([tabId]);
    expect(screen.queryByLabelText("Draft chat:two")).toBeNull();
    act(() => {
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(tree()).toBe(beforeZoom);
    expect(screen.getByLabelText("Draft chat:two")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Unpin peer" }));
    expect(screen.queryByLabelText("Draft browser:peer")).toBeNull();
    expect(screen.getByLabelText("Draft browser:home")).toBeInTheDocument();
    expect(selectWorkspaceFocusedChatId(store.getState())).toBe("two");
  });

  it("keeps an owned pin visible while another pane switches between its chat tabs", () => {
    const shared = row(
      { ...row(chat, browser), id: "owner-scope" },
      leaf("peer", "chat:two", "chat:three"),
    );
    const { store } = setup(shared);
    const pinned = screen.getByLabelText("Draft browser:home");
    act(() => {
      store.dispatch(
        setPaneActive({ tabId, leafId: "peer", surfaceKey: "chat:three" }),
      );
    });
    expect(selectWorkspaceFocusedChatId(store.getState())).toBe("three");
    expect(screen.getByLabelText("Draft chat:three")).toBeInTheDocument();
    expect(screen.getByLabelText("Draft browser:home")).toBe(pinned);
  });

  it("blocks attempts to detach pinned views or their chat into a peer's pane", () => {
    const nested = { ...root, id: "owner-scope" };
    const shared = row(nested, leaf("two", "chat:two"));
    const { store, tree } = setup(shared);
    for (const action of [
      addSurfaceToPane({ tabId, leafId: "two", surfaceKey: tabId }),
      addSurfaceToPane({ tabId, leafId: "chat", surfaceKey: "chat:two" }),
      splitPaneWithSurface({
        tabId,
        leafId: "two",
        surfaceKey: "browser:home",
        dir: "row",
      }),
    ]) {
      act(() => {
        store.dispatch(action);
      });
      expect(tree()).toEqual(shared);
    }
    const before = store.getState().workspace.groups[tabId];
    if (!before) throw new Error("Missing owner group");
    expect(movePinnedView(before, { ...move, targetLeafId: "two" }, 6)).toBe(
      before,
    );
    expect(findLeafByTab(tree(), "browser:home")).toEqual(browser);
  });

  it("switches browser tabs locally and unpins only the active view", async () => {
    const { user, tree } = setup();
    await user.click(screen.getByRole("button", { name: "Switch tabs: home" }));
    await user.click(await screen.findByRole("menuitem", { name: "docs" }));
    expect(screen.queryByLabelText("Draft browser:home")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Unpin docs" }));
    expect(findLeaf(tree(), "browser")).toEqual(
      leaf("browser", "browser:home"),
    );
  });
  it.each(["admin", "user"] as const)(
    "shows only permitted browser actions in the %s pin menu",
    async (role) => {
      setEventBusAccount({ id: "signed-in", role });
      const { user } = setup(chat);
      await user.click(screen.getByRole("button", { name: "Pin a view" }));
      await screen.findByRole("menuitem", { name: "Stats" });
      expect(
        screen.queryByRole("menuitem", { name: "New browser tab" }) !== null,
      ).toBe(role === "admin");
    },
  );
  it("disables pinning without loading browser actions until the first message", async () => {
    const store = setUpStore({ pages: [{ name: "chat" }] });
    store.dispatch(newOrdinaryChat());
    const draftId = store.getState().chat.current_thread_id;
    const browser = vi.spyOn(browserActions, "useProjectBrowserTabActions");
    const { user, rerender } = render(
      <GroupSplitView tabId={`chat:${draftId}`} />,
      { store },
    );
    const pin = screen.getByRole("button", { name: "Pin a view" });
    expect(pin).toBeDisabled();
    expect(pin).toHaveAccessibleDescription(/first message/i);
    await user.click(pin);
    expect(screen.queryByRole("menu")).toBeNull();
    expect(browser).not.toHaveBeenCalled();

    act(() => {
      store.dispatch(
        replaceDraftSettings({
          chatId: draftId,
          draft: { seed: {}, creating: "first" },
        }),
      );
      store.dispatch(
        adoptFreshChat({
          draftId,
          chatId: "saved",
          creationId: "first",
          revision: "1",
        }),
      );
    });
    rerender(<GroupSplitView tabId="chat:saved" />);
    await user.click(screen.getByRole("button", { name: "Pin a view" }));
    expect(
      await screen.findByRole("menuitem", { name: "New browser tab" }),
    ).toBeInTheDocument();
    expect(browser).toHaveBeenCalled();
    browser.mockRestore();
  });
  it("offers a hidden binding for this chat but not another chat", async () => {
    const { user, tree, store } = setup();
    await user.click(screen.getByRole("button", { name: "Unpin stats" }));
    expect(collectTabIds(tree())).not.toContain("app:stats");
    expect(store.getState().apps.views["app:stats"]?.bindingId).toBe("stats");
    await user.click(screen.getByRole("button", { name: "Pin a view" }));
    expect(
      await screen.findByRole("menuitem", { name: "Stats" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("menuitem", { name: "Other" })).toBeNull();
  });
  it("keeps the editor mounted while zooming and restores the saved tree", () => {
    const { store, tree } = setup();
    const input = screen.getByLabelText("Draft chat:owner");
    fireEvent.change(input, { target: { value: "unsent" } });
    act(() => {
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(screen.queryByRole("separator")).toBeNull();
    expect(screen.queryByLabelText("Pin a view")).toBeNull();
    expect(screen.getAllByRole("textbox")).toEqual([input]);
    act(() => {
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(screen.getByLabelText("Draft chat:owner")).toBe(input);
    expect(input).toHaveValue("unsent");
    expect(tree()).toEqual(root);
  });
  it("makes a restored app sharing a chat leaf reachable without a global tab", async () => {
    const { user, tree } = setup(leaf("chat", tabId, "app:stats"));
    await user.click(screen.getByRole("button", { name: "Pin a view" }));
    await user.click(await screen.findByRole("menuitem", { name: "stats" }));
    expect(screen.getByLabelText("Draft app:stats")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Position stats" }));
    await user.click(
      await screen.findByRole("button", { name: "Left of owner" }),
    );
    expect(tree()).toMatchObject({
      dir: "row",
      children: [{ tabIds: ["app:stats"] }, chat],
    });
  });
  it("projects the chat behind a file while preserving the file selection", () => {
    const file = "file:/file";
    const hiddenChat = leaf("chat", file, tabId);
    const { store, tree } = setup(hiddenChat);
    act(() => {
      store.dispatch(bindSurfaceToChat({ surfaceKey: file, chatId: "owner" }));
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(screen.getByLabelText("Draft chat:owner")).toBeInTheDocument();
    expect(screen.queryByLabelText(`Draft ${file}`)).toBeNull();
    act(() => {
      store.dispatch(toggleWorkspaceZoom());
    });
    expect(screen.getByLabelText(`Draft ${file}`)).toBeInTheDocument();
    expect(tree()).toEqual(hiddenChat);
  });
  it("evicts visited chats and keeps at most one additional editor", () => {
    const { store } = setup(
      leaf(
        "chat",
        tabId,
        "chat:two",
        "chat:three",
        "file:/one",
        "file:/two",
        "file:/three",
      ),
    );
    const show = (surfaceKey: string) =>
      act(() => {
        store.dispatch(setPaneActive({ tabId, leafId: "chat", surfaceKey }));
      });
    show("chat:two");
    show("chat:three");
    expect(screen.getAllByRole("textbox", { hidden: true })).toHaveLength(1);
    show("file:/one");
    show("file:/two");
    show("file:/three");
    expect(screen.getAllByRole("textbox", { hidden: true })).toHaveLength(2);
    expect(screen.queryByLabelText("Draft file:/one")).toBeNull();
  });
});
