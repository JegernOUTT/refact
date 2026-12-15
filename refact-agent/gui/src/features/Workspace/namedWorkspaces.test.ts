import { afterEach, describe, it, expect } from "vitest";
import { setUpStore } from "../../app/store";
import { portableWorkspace } from "./sharedLayout";
import {
  createChatWithId,
  newOrdinaryChat,
  switchToThread,
} from "../Chat/Thread";
import { getDraftMessage, saveDraftMessage } from "../../utils/threadStorage";
import { setCurrentProjectInfo } from "../Chat/currentProject";
import { adoptFreshChat } from "../Chat/Thread/draftSettings";
import { push } from "../Pages/pagesSlice";
import { collectTabIds, findLeafByTab } from "../ChatPanes/panesTree";
import {
  loadPersistedChatTabs,
  loadPersistedWorkspace,
  savePersistedChatTabs,
  savePersistedWorkspace,
  setProjectStorageNamespace,
} from "../../utils/chatUiPersistence";
import {
  createWorkspace,
  removeWorkspace,
  renameWorkspace,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
  selectPreviousWorkspaceId,
  switchWorkspace,
  toggleWorkspaceZoom,
  workspaceHasSurface,
} from "./namedWorkspaces";
import {
  closePaneTab,
  focusPane,
  selectBrowserViewOwners,
  hydrateWorkspace,
  openTab,
  pruneBrowserTabSurfaces,
  selectVisibleSurfaceKeys,
  setDockOpen,
  setDockWidth,
  setDrawerHeight,
  showBrowserTabForChat,
  workspaceSlice,
} from "./workspaceSlice";

function setup() {
  const store = setUpStore({ pages: [{ name: "history" }] });
  store.dispatch(
    setCurrentProjectInfo({
      name: "catalog",
      workspaceRoots: ["/project/catalog"],
    }),
  );
  store.dispatch(createChatWithId({ id: "alpha" }));
  store.dispatch(push({ name: "chat" }));
  return { dispatch: store.dispatch, getState: () => store.getState() };
}

afterEach(() => {
  localStorage.clear();
  setProjectStorageNamespace(undefined);
});

describe("named workspaces", () => {
  it("retains an intentionally empty sibling and its focus in both saved layouts", () => {
    const { dispatch, getState } = setup();
    dispatch(createWorkspace({ name: "Review", copy: true }));
    dispatch(
      workspaceSlice.actions.splitTab({ tabId: "chat:alpha", dir: "row" }),
    );
    const group = getState().workspace.groups["chat:alpha"];
    expect(group?.root.kind).toBe("split");
    expect(loadPersistedWorkspace().groups["chat:alpha"]).toEqual(group);
    const shared = portableWorkspace(
      selectNamedWorkspaces(getState())[1],
      "/project/catalog",
    );
    expect(shared.layout.groups["chat:alpha"]).toMatchObject({
      focusedLeafId: "n2",
      root: {
        kind: "split",
        children: [
          { tabIds: ["chat:alpha"] },
          { tabIds: [], activeTabId: null },
        ],
      },
    });
  });
  it("keeps Default first and immutable and validates names, ids, and previous selection", () => {
    const { dispatch, getState } = setup();
    const initial = getState().workspace;
    dispatch(removeWorkspace("default"));
    dispatch(renameWorkspace({ id: "default", name: "No" }));
    dispatch(createWorkspace({ name: "   " }));
    dispatch(createWorkspace({ name: " DEFAULT " }));
    dispatch(switchWorkspace("unknown"));
    expect(getState().workspace).toBe(initial);
    const second = createWorkspace({ name: "  Review  " });
    dispatch(second);
    expect(selectActiveWorkspaceId(getState())).toBe(second.payload.id);
    expect(selectPreviousWorkspaceId(getState())).toBe("default");
    expect(getState().workspace.activeTabId).toMatch(/^chat:draft:/);
    dispatch(createWorkspace({ name: "Research" }));
    dispatch(switchWorkspace("default"));
    dispatch(renameWorkspace({ id: second.payload.id, name: "research" }));
    expect(selectNamedWorkspaces(getState()).map((item) => item.name)).toEqual([
      "Default",
      "Review",
      "Research",
    ]);
    dispatch(removeWorkspace(second.payload.id));
    expect(selectNamedWorkspaces(getState()).map((item) => item.name)).toEqual([
      "Default",
      "Research",
    ]);
  });
  it("round-trips two independent layouts and never repopulates a named layout with the union of open threads", () => {
    const { dispatch, getState } = setup();
    dispatch(setDockOpen(true));
    dispatch(setDockWidth(342));
    dispatch(setDrawerHeight(271));
    dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "trail" }));
    const original = getState().workspace.groups;
    const second = createWorkspace({ name: "Review" });
    dispatch(second);
    expect(getState().workspace.dock).toMatchObject({
      open: false,
      width: 342,
    });
    dispatch(createChatWithId({ id: "beta" }));
    expect(workspaceHasSurface(getState().workspace, "chat:alpha")).toBe(false);
    const saved = loadPersistedWorkspace();
    expect(saved.catalog?.inactive[0].layout.groups).toEqual(original);
    const recovered = workspaceSlice.reducer(
      undefined,
      hydrateWorkspace({
        ...saved,
        openThreadIds: loadPersistedChatTabs().openThreadIds,
      }),
    );
    expect(workspaceHasSurface(recovered, "chat:alpha")).toBe(false);
    expect(workspaceHasSurface(recovered, "chat:beta")).toBe(true);
    expect(recovered.dock?.open).toBe(false);
    dispatch(switchWorkspace("default"));
    expect(getState().workspace.groups).toEqual(original);
    expect(getState().workspace.dock).toMatchObject({ open: true, width: 342 });
    expect(getState().workspace.drawer?.height).toBe(271);
    expect(getState().chat.current_thread_id).toBe("alpha");
    dispatch(switchWorkspace(second.payload.id));
    expect(getState().chat.current_thread_id).toBe("beta");
    dispatch(removeWorkspace(second.payload.id));
    expect(getState().chat.current_thread_id).toBe("alpha");
    expect(selectActiveWorkspaceId(getState())).toBe("default");
    setProjectStorageNamespace("unrelated");
    expect(loadPersistedWorkspace().catalog).toBeUndefined();
  });
  it("keeps shared chat runtimes until the last layout closes the chat and clears linked views with their owner", () => {
    const { dispatch, getState } = setup();
    dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "trail" }));
    dispatch(createWorkspace({ name: "Copy", copy: true }));
    const group = getState().workspace.groups["chat:alpha"];
    if (!group) throw Error("missing copied chat");
    dispatch(
      closePaneTab({
        tabId: "chat:alpha",
        leafId: findLeafByTab(group.root, "chat:alpha")?.id ?? "",
        surfaceKey: "chat:alpha",
      }),
    );
    expect(getState().workspace.tabs).toEqual([]);
    expect(getState().chat.open_thread_ids).toContain("alpha");
    dispatch(switchWorkspace("default"));
    expect(getState().workspace.groups["chat:alpha"]).toEqual(group);
    dispatch(pruneBrowserTabSurfaces({ liveTabIds: [] }));
    expect(workspaceHasSurface(getState().workspace, "browser:trail")).toBe(
      false,
    );
    const left = getState().workspace.groups["chat:alpha"];
    if (!left) throw Error("missing original chat");
    dispatch(
      closePaneTab({
        tabId: "chat:alpha",
        leafId: left.focusedLeafId,
        surfaceKey: "chat:alpha",
      }),
    );
    expect(getState().chat.open_thread_ids).not.toContain("alpha");
  });
  it("zooms an attachment's owner without rewriting geometry or saving transient zoom", () => {
    const { dispatch, getState } = setup();
    dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "trail" }));
    const group = getState().workspace.groups["chat:alpha"];
    if (!group) throw Error("missing linked chat");
    const leaf = findLeafByTab(group.root, "browser:trail");
    if (!leaf) throw Error("missing view");
    dispatch(focusPane({ tabId: "chat:alpha", leafId: leaf.id }));
    const before = getState().workspace;
    dispatch(toggleWorkspaceZoom());
    expect(selectVisibleSurfaceKeys(getState())).toEqual(["chat:alpha"]);
    expect(loadPersistedWorkspace().zoomedSurface).toBeUndefined();
    dispatch(toggleWorkspaceZoom());
    expect(getState().workspace).toEqual(before);
    dispatch(toggleWorkspaceZoom());
    dispatch(createChatWithId({ id: "next" }));
    expect(getState().workspace.zoomedSurface).toBeUndefined();
  });
  it("does not let an automatic browser hint move a view out of a different workspace", () => {
    const { dispatch, getState } = setup();
    dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "trail" }));
    dispatch(createWorkspace({ name: "Inspect" }));
    dispatch(createChatWithId({ id: "beta" }));
    const before = getState().workspace;
    dispatch(
      showBrowserTabForChat({
        chatId: "beta",
        tabId: "trail",
        automatic: true,
      }),
    );
    dispatch(
      showBrowserTabForChat({ chatId: "alpha", tabId: "new", automatic: true }),
    );
    expect(getState().workspace).toBe(before);
    dispatch(switchToThread({ id: "alpha" }));
    expect(workspaceHasSurface(getState().workspace, "browser:trail")).toBe(
      true,
    );
    dispatch(pruneBrowserTabSurfaces({ liveTabIds: [] }));
    dispatch(switchWorkspace("default"));
    expect(workspaceHasSurface(getState().workspace, "browser:trail")).toBe(
      false,
    );
  });
  it("adopts a draft in every saved layout and does not copy catalog metadata recursively", () => {
    const store = setup();
    store.dispatch(newOrdinaryChat());
    const draftId = store.getState().chat.current_thread_id;
    const reducer = workspaceSlice.reducer;
    const copy = reducer(
      store.getState().workspace,
      createWorkspace({ name: "Copied", copy: true }),
    );
    const workspace = reducer(
      copy,
      adoptFreshChat({
        draftId,
        chatId: "persisted",
        creationId: "first",
        revision: "1",
      }),
    );
    for (const { layout } of selectNamedWorkspaces({ workspace })) {
      expect(workspaceHasSurface(layout, "chat:" + draftId)).toBe(false);
      expect(workspaceHasSurface(layout, "chat:persisted")).toBe(true);
      expect(layout).not.toHaveProperty("catalog");
    }
  });
  it("restores a new workspace’s unsent draft as a local chat and rescues it on removal", () => {
    const { dispatch, getState } = setup();
    const review = createWorkspace({ name: "Review" });
    dispatch(review);
    const id = getState().chat.current_thread_id;
    expect(id).toMatch(/^draft:/);
    saveDraftMessage(id, "Still working");
    dispatch(switchWorkspace("default"));
    setProjectStorageNamespace(undefined);
    const fresh = setUpStore({ pages: [{ name: "history" }] });
    fresh.dispatch(
      setCurrentProjectInfo({
        name: "catalog",
        workspaceRoots: ["/project/catalog"],
      }),
    );
    fresh.dispatch(switchWorkspace(review.payload.id));
    fresh.dispatch(push({ name: "chat" }));
    const restored = fresh.getState().chat;
    expect(restored.current_thread_id).toBe(id);
    expect(restored.threads[id]?.draft_settings).toEqual({ seed: {} });
    expect(getDraftMessage(restored.current_thread_id)).toBe("Still working");
    fresh.dispatch(removeWorkspace(review.payload.id));
    expect(selectActiveWorkspaceId(fresh.getState())).toBe("default");
    expect(workspaceHasSurface(fresh.getState().workspace, `chat:${id}`)).toBe(
      true,
    );
    expect(fresh.getState().chat.threads[id]?.draft_settings).toBeDefined();
  });
  it("won't split an attached chat from its views on a cross-group drop in either direction", () => {
    const { dispatch, getState } = setup();
    dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "trail" }));
    dispatch(createChatWithId({ id: "beta" }));
    const before = getState().workspace;
    for (const [tabId, surfaceKey] of [
      ["chat:alpha", "chat:beta"],
      ["chat:beta", "chat:alpha"],
    ]) {
      const group = before.groups[tabId];
      const leafId = group && findLeafByTab(group.root, tabId)?.id;
      if (!leafId) throw Error("Missing target");
      const payload = { tabId, leafId, surfaceKey, dir: "row" as const };
      for (const action of [
        workspaceSlice.actions.addSurfaceToPane(payload),
        workspaceSlice.actions.splitPaneWithSurface(payload),
        workspaceSlice.actions.splitTab(payload),
      ]) {
        const next = workspaceSlice.reducer(before, action);
        expect(next.groups).toEqual(before.groups);
        expect(selectBrowserViewOwners({ workspace: next })).toEqual({
          trail: "alpha",
        });
      }
    }
  });
  it("round-trips more than fifty chat IDs and thirty top-level linked layouts", () => {
    setProjectStorageNamespace("scale");
    const ids = Array.from({ length: 72 }, (_, i) => `t${i}`);
    savePersistedChatTabs({
      openThreadIds: ids,
      currentThreadId: ids[0],
      tabs: ids.map((id) => ({ id })),
    });
    let layout = workspaceSlice.getInitialState();
    for (const id of ids) {
      layout = workspaceSlice.reducer(layout, openTab(`chat:${id}`));
      layout = workspaceSlice.reducer(
        layout,
        showBrowserTabForChat({ chatId: id, tabId: `b${id}` }),
      );
    }
    savePersistedWorkspace(layout);
    expect(loadPersistedChatTabs().openThreadIds).toEqual(ids);
    const restored = loadPersistedWorkspace();
    expect(restored.tabs).toHaveLength(72);
    expect(
      Object.values(restored.groups).flatMap((g) =>
        g ? collectTabIds(g.root) : [],
      ),
    ).toHaveLength(144);
  });
});
