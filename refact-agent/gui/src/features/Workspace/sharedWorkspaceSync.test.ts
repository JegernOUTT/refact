import { afterEach, describe, expect, it, vi } from "vitest";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { setUpStore } from "../../app/store";
import {
  accountChanged,
  setEventBusAccount,
} from "../../services/refact/eventBus/account";
import {
  getProjectStorageNamespace,
  loadPersistedChatTabs,
  loadPersistedWorkspace,
  setProjectStorageNamespace,
} from "../../utils/chatUiPersistence";
import {
  openLocalWorkspace,
  selectContentRoute,
} from "../../utils/contentRoutes";
import { push } from "../Pages/pagesSlice";
import {
  beginPendingSubmission,
  pendingSubmissionScope,
} from "../Chat/PendingSubmission/state";
import { openRailApp } from "../Apps/appsSlice";
import { findLeafByTab } from "../ChatPanes/panesTree";
import {
  applyChatEvent,
  createChatWithId,
  newOrdinaryChat,
} from "../Chat/Thread";
import {
  adoptFreshChat,
  replaceDraftSettings,
} from "../Chat/Thread/draftSettings";
import {
  selectCurrentThreadId,
  selectOpenThreadIds,
  selectRuntimeById,
} from "../Chat/Thread/selectors";
import { setCurrentProjectInfo } from "../Chat/currentProject";
import { openFileInFilesPanel } from "./FilesPanel/filesPanelSlice";
import {
  createWorkspace,
  removeWorkspace,
  renameWorkspace,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
  switchWorkspace,
  toggleWorkspaceZoom,
} from "./namedWorkspaces";
import {
  portableWorkspace,
  type SavedWorkspace,
  type SharedWorkspace,
} from "./sharedLayout";
import {
  sharedWorkspaceApi,
  WorkspaceRequestError,
  type WorkspaceApi,
} from "./sharedWorkspaceApi";
import { createWorkspaceSync } from "./sharedWorkspaceSync";
import { workspaceRecovery } from "./workspaceRecovery";
import {
  closePaneTab,
  selectFocusedWorkspaceSurfaceKey,
  selectVisibleSurfaceKeys,
  selectVisibleThreadIds,
  selectWorkspaceDock,
  setDockOpen,
  showBrowserTabForChat,
  setDockWidth,
  splitPaneWithSurface,
  setActiveTab,
} from "./workspaceSlice";

function entry(
  id = "default",
  name = "Default",
  chat = "alpha",
): SavedWorkspace {
  const key = `chat:${chat}`;
  return {
    id,
    name,
    revision: 1,
    layout: {
      tabs: [key],
      activeTabId: key,
      groups: {
        [key]: {
          root: { kind: "leaf", id: "n0", tabIds: [key], activeTabId: key },
          focusedLeafId: "n0",
        },
      },
    },
  };
}

// Side by side; each pane shows its first chat, and the first pane has focus.
function panes(...chats: string[][]) {
  const leaves = chats.map((ids, index) => {
    const tabIds = ids.map((id) => `chat:${id}`);
    return {
      kind: "leaf" as const,
      id: `n${chats.length > 1 ? index + 1 : 0}`,
      tabIds,
      activeTabId: tabIds[0],
    };
  });
  return {
    root:
      leaves.length === 1
        ? leaves[0]
        : {
            kind: "split" as const,
            id: "n0",
            dir: "row" as const,
            children: leaves,
            sizes: leaves.map(() => 1 / leaves.length),
          },
    focusedLeafId: leaves[0].id,
  };
}

function layout(
  active: string,
  groups: Record<string, ReturnType<typeof panes>>,
) {
  const named = Object.entries(groups).map(
    ([id, group]) => [`chat:${id}`, group] as const,
  );
  return {
    tabs: named.map(([key]) => key),
    activeTabId: `chat:${active}`,
    groups: Object.fromEntries(named),
  };
}

function service(...values: SavedWorkspace[]) {
  const data = new Map(values.map((item) => [item.id, item]));
  const list = vi.fn<WorkspaceApi["list"]>(() =>
    Promise.resolve({ workspaces: [...data.values()], etag: undefined }),
  );
  const save = vi.fn<WorkspaceApi["save"]>(
    (item: SharedWorkspace, revision) => {
      if ((data.get(item.id)?.revision ?? 0) !== revision)
        return Promise.reject(new WorkspaceRequestError(409));
      const updated = { ...item, revision: revision + 1 };
      data.set(item.id, updated);
      return Promise.resolve(updated);
    },
  );
  const remove = vi.fn<WorkspaceApi["remove"]>((id, revision) => {
    if (data.get(id)?.revision !== revision)
      return Promise.reject(new WorkspaceRequestError(409));
    data.delete(id);
    return Promise.resolve();
  });
  return { data, list, save, remove };
}
const cleanups: (() => void)[] = [];
function client(api: WorkspaceApi, project = "alpha", seed = false) {
  const store = setUpStore({ pages: [{ name: "history" }] });
  store.dispatch(
    setCurrentProjectInfo({
      name: project,
      workspaceRoots: [`/project/${project}`],
    }),
  );
  if (seed)
    store.dispatch(
      createChatWithId({ id: "old-chat", title: "Private title" }),
    );
  const sync = createWorkspaceSync(store, api, () => true);
  cleanups.push(() => sync.stop());
  return { store, sync };
}

async function poll(sync: ReturnType<typeof createWorkspaceSync>) {
  const now = performance.now();
  vi.spyOn(performance, "now").mockReturnValue(now + 5000);
  await sync.refresh();
}

afterEach(() => {
  cleanups.splice(0).forEach((stop) => stop());
  setProjectStorageNamespace(undefined);
  setEventBusAccount(null);
  localStorage.clear();
  sessionStorage.clear();
  window.history.replaceState(null, "", "/");
  vi.restoreAllMocks();
});

describe("shared workspaces", () => {
  it("opens Default locally but not through the shared link opener, and saves a separate named copy", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    expect(await sync.open("team", () => false)).toBe(true);
    expect(await sync.open("default", () => false)).toBe(false);
    expect(selectActiveWorkspaceId(store.getState())).toBe("team");
    store.dispatch(openLocalWorkspace("default"));
    expect(selectVisibleThreadIds(store.getState())).toEqual(["alpha"]);
    const copy = createWorkspace({ name: "Review", copy: true });
    store.dispatch(openLocalWorkspace(copy));
    await sync.save();
    expect(api.data.get(copy.payload.id)).toEqual(
      entry(copy.payload.id, "Review"),
    );
    store.dispatch(createChatWithId({ id: "extra" }));
    await sync.save();
    expect(api.data.get(copy.payload.id)?.revision).toBe(2);
    expect(api.data.get("default")).toEqual(entry());
  });

  it.each(["save", "refresh"] as const)(
    "keeps the first adopted chat when the first admin opens the owner’s empty Default before %s",
    async (action) => {
      const singleUser = client(service());
      await singleUser.sync.refresh();
      singleUser.sync.stop();
      setProjectStorageNamespace(undefined);

      const api = service();
      const { store, sync } = client(api);
      await sync.refresh();
      const admin = client(api, "independent-cache");
      await admin.sync.refresh();
      admin.sync.stop();
      expect(api.data.get("default")?.layout.tabs).toEqual([]);
      store.dispatch(openLocalWorkspace("default"));
      const draftId = selectCurrentThreadId(store.getState());
      expect(draftId).toMatch(/^draft:/);
      store.dispatch(
        replaceDraftSettings({
          chatId: draftId,
          draft: { seed: {}, creating: "create" },
        }),
      );
      store.dispatch(
        adoptFreshChat({
          draftId,
          chatId: "first",
          creationId: "create",
          revision: "1",
        }),
      );
      expect(selectCurrentThreadId(store.getState())).toBe("first");
      await sync[action]();
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "chat:first",
      );
      expect(selectOpenThreadIds(store.getState())).toEqual(["first"]);
      expect(api.data.get("default")).toMatchObject({
        revision: 2,
        layout: { tabs: ["chat:first"] },
      });
      expect(api.save.mock.calls.map(([, revision]) => revision)).toEqual([
        0, 1,
      ]);
      expect(store.getState().workspaceSync.issue).toBeUndefined();
      expect(workspaceRecovery("/").detached.size).toBe(0);
    },
  );

  it("yields an empty Default initialization to a peer without offering a blank conflict copy", async () => {
    const api = service();
    api.save.mockImplementationOnce(() => {
      api.data.set("default", entry());
      return Promise.reject(new WorkspaceRequestError(409));
    });
    const { store, sync } = client(api);
    await sync.refresh();
    await sync.refresh();
    expect(api.save).toHaveBeenCalledTimes(1);
    expect(api.data.get("default")).toEqual(entry());
    expect(selectVisibleThreadIds(store.getState())).toEqual(["alpha"]);
    expect(store.getState().workspaceSync.issue).toBeUndefined();
    expect(workspaceRecovery("/").detached.size).toBe(0);
  });

  it.each([false, true])(
    "only recovers real edits when a peer wins after a failed Default initialization (edited: %s)",
    async (edited) => {
      const api = service();
      api.save.mockRejectedValueOnce(new WorkspaceRequestError(503));
      const a = client(api);
      await a.sync.refresh();
      expect(a.store.getState().workspaceSync.issue).toBe("save");
      if (edited) a.store.dispatch(createChatWithId({ id: "mine" }));
      a.sync.stop();
      api.data.set("default", entry());
      setProjectStorageNamespace(undefined);
      const b = client(api);
      await b.sync.refresh();
      expect(selectVisibleThreadIds(b.store.getState())).toEqual(["alpha"]);
      expect(api.save).toHaveBeenCalledTimes(1);
      expect(b.store.getState().workspaceSync.issue).toBe(
        edited ? "conflict" : undefined,
      );
      const copies = [...workspaceRecovery("/").detached];
      expect(copies.map((edit) => edit.local?.layout.tabs)).toEqual(
        edited ? [["chat:mine"]] : [],
      );
    },
  );

  it("keeps drafts and artifacts without seeding personal Default from a shared cache", async () => {
    const api = service(entry());
    const a = client(api);
    await a.sync.refresh();
    a.store.dispatch(newOrdinaryChat());
    const draft = selectCurrentThreadId(a.store.getState());
    a.sync.stop();
    api.data.clear();
    setProjectStorageNamespace(undefined);
    const b = client(api);
    expect(selectOpenThreadIds(b.store.getState())).toContain("alpha");
    await b.sync.refresh();
    expect(selectOpenThreadIds(b.store.getState())).toEqual([draft]);
    expect(api.save).not.toHaveBeenCalled();
    const path =
      "/project/alpha/.refact/trajectories/mine/python/mine/artifacts/report.html";
    b.store.dispatch(openLocalWorkspace("default"));
    b.store.dispatch(openFileInFilesPanel({ path }));
    expect(selectFocusedWorkspaceSurfaceKey(b.store.getState())).toBe(
      `file:${path}`,
    );
    api.data.set("team", entry("team", "Team", "beta"));
    await b.sync.refresh();
    expect(selectFocusedWorkspaceSurfaceKey(b.store.getState())).toBe(
      `file:${path}`,
    );
    expect(api.save).not.toHaveBeenCalled();
    b.store.dispatch(createChatWithId({ id: "mine" }));
    await b.sync.save();
    expect(api.data.get("default")?.layout.tabs).toEqual(["chat:mine"]);
    expect(b.store.getState().workspaceSync.issue).toBeUndefined();
  });

  it("migrates a restricted user's private local Default once when personal sync becomes available", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const api = service();
    api.list.mockResolvedValueOnce({
      workspaces: [],
      defaultUnavailable: true,
    });
    const a = client(api);
    await a.sync.refresh();
    a.store.dispatch(createChatWithId({ id: "mine" }));
    a.sync.stop();
    setProjectStorageNamespace(undefined);
    const b = client(api);
    await b.sync.refresh();
    expect(api.data.get("default")?.layout.tabs).toEqual(["chat:mine"]);
    expect(api.save).toHaveBeenCalledTimes(1);
    b.store.dispatch(createChatWithId({ id: "newer" }));
    b.sync.stop();
    setProjectStorageNamespace(undefined);
    const c = client(api);
    await c.sync.refresh();
    expect(api.data.get("default")?.revision).toBe(2);
    expect(selectOpenThreadIds(c.store.getState())).toContain("newer");
    expect(c.store.getState().workspaceSync.issue).toBeUndefined();
  });

  it.each([true, false])(
    "quarantines old Default edits without losing unrelated queued saves (existing: %s)",
    async (existing) => {
      const team = entry("team", "Team", "beta");
      const api = service(entry(), team);
      const a = client(api);
      await a.sync.refresh();
      a.sync.stop();
      if (!existing) api.data.delete("default");
      const key = `refact:workspace-edits:v1:${JSON.stringify([
        getProjectStorageNamespace(),
        "/",
      ])}`;
      const { id, name, layout } = entry("default", "Default", "legacy");
      sessionStorage.setItem(
        key,
        JSON.stringify([
          { base: existing ? entry() : null, local: { id, name, layout } },
          {
            base: team,
            local: { id: "team", name: "Later", layout: team.layout },
          },
        ]),
      );
      setProjectStorageNamespace(undefined);
      const b = client(api);
      await b.sync.refresh();
      expect(api.data.get("team")?.name).toBe("Later");
      expect(JSON.stringify(api.save.mock.calls)).not.toContain("chat:legacy");
      expect(selectOpenThreadIds(b.store.getState())).not.toContain("legacy");
      expect(b.store.getState().workspaceSync.canSaveCopy).toBe(true);
      expect(
        [...workspaceRecovery("/").detached].map((e) => e.local?.layout.tabs),
      ).toEqual([["chat:legacy"]]);
      await b.sync.recover(true);
      expect(b.store.getState().workspaceSync.issue).toBeUndefined();
    },
  );

  it("keeps the shared selection when the initial workspace draft is reselected", async () => {
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    const workspace = createWorkspace({ name: "Team" });
    store.dispatch(workspace);
    const draft = store.getState().chat.current_thread_id;
    expect(draft).toMatch(/^draft:/);
    store.dispatch(createChatWithId({ id: "first" }));
    store.dispatch(createChatWithId({ id: "second" }));
    await sync.save();
    const saved = api.data.get(workspace.payload.id);
    expect(saved?.layout.groups["chat:first"]?.root).toMatchObject({
      activeTabId: "chat:second",
      tabIds: ["chat:first", "chat:second"],
    });
    api.save.mockClear();
    store.dispatch(setActiveTab(`chat:${draft}`));
    expect(selectVisibleThreadIds(store.getState())).toEqual([draft]);
    await sync.save();
    expect(api.save).not.toHaveBeenCalled();
    expect(api.data.get(workspace.payload.id)).toEqual(saved);
  });

  it.each(["private app", "draft"])(
    "preserves the selected shared chat while a member uses a %s",
    async (kind) => {
      setEventBusAccount({ id: "alice", role: "user" });
      const team = entry("team", "Review", "first");
      const root = team.layout.groups["chat:first"]?.root;
      if (root?.kind !== "leaf") throw new Error("Missing chat pane");
      root.tabIds.push("chat:second");
      root.activeTabId = "chat:second";
      const api = service(entry(), team);
      const { store, sync } = client(api);
      await sync.open("team", () => false);
      expect(selectVisibleThreadIds(store.getState())).toEqual(["second"]);
      if (kind === "private app") {
        const appId = "11111111-1111-4111-8111-111111111111";
        store.dispatch(openRailApp({ appId, name: "Published app" }));
        expect(store.getState().workspace.activeTabId).toBe(
          `app:standalone:${appId}`,
        );
      } else {
        store.dispatch(newOrdinaryChat());
        expect(store.getState().chat.current_thread_id).toMatch(/^draft:/);
      }
      await sync.save();
      expect(api.save).not.toHaveBeenCalled();
      store.dispatch(renameWorkspace({ id: "team", name: "Reviewed" }));
      await sync.save();
      expect(api.data.get("team")).toEqual({
        ...team,
        name: "Reviewed",
        revision: 2,
      });
      store.dispatch(setActiveTab("chat:first"));
      await sync.save();
      expect(
        api.data.get("team")?.layout.groups["chat:first"]?.root,
      ).toMatchObject({ activeTabId: "chat:first" });
    },
  );

  it("keeps each browser tab on its own chat while a peer switches, opens and closes chats", async () => {
    const saved = entry("default", "Default", "first");
    const root = saved.layout.groups["chat:first"]?.root;
    if (root?.kind !== "leaf") throw new Error("Missing chat pane");
    root.tabIds.push("chat:second");
    const api = service(saved);
    const reader = client(api);
    const peer = client(api);
    for (const { store, sync } of [reader, peer]) {
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
    }
    const shown = ({ store }: typeof reader) =>
      selectVisibleThreadIds(store.getState());
    expect(shown(reader)).toEqual(["first"]);

    peer.store.dispatch(setActiveTab("chat:second"));
    await peer.sync.save();
    expect(
      api.data.get("default")?.layout.groups["chat:first"]?.root,
    ).toMatchObject({ activeTabId: "chat:second" });
    await reader.sync.refresh();
    expect(shown(reader)).toEqual(["first"]);
    expect(shown(peer)).toEqual(["second"]);
    const newcomer = client(api);
    await newcomer.sync.refresh();
    newcomer.store.dispatch(openLocalWorkspace("default"));
    expect(shown(newcomer)).toEqual(["second"]);

    peer.store.dispatch(createChatWithId({ id: "third" }));
    await peer.sync.save();
    await reader.sync.refresh();
    expect(shown(reader)).toEqual(["first"]);
    expect(
      reader.store.getState().workspace.groups["chat:first"]?.root,
    ).toMatchObject({
      tabIds: ["chat:first", "chat:second", "chat:third"],
      activeTabId: "chat:first",
    });

    const pane = peer.store.getState().workspace.groups["chat:first"]?.root;
    if (!pane) throw new Error("Missing peer pane");
    const leaf = findLeafByTab(pane, "chat:first");
    if (!leaf) throw new Error("Missing peer leaf");
    peer.store.dispatch(
      closePaneTab({
        tabId: "chat:first",
        leafId: leaf.id,
        surfaceKey: "chat:first",
      }),
    );
    await peer.sync.save();
    await reader.sync.refresh();
    expect(shown(reader)).toEqual(shown(peer));
    expect(shown(reader)).toEqual(["third"]);
    await reader.sync.save();
    expect(api.save).toHaveBeenCalledTimes(3);
  });

  it("keeps each browser tab's split panes and focus while a peer selects in them", async () => {
    const saved = entry("default", "Default", "first");
    const group = saved.layout.groups["chat:first"];
    if (!group) throw new Error("Missing chat pane");
    group.root = {
      kind: "split",
      id: "n0",
      dir: "row",
      sizes: [0.5, 0.5],
      children: [
        {
          kind: "leaf",
          id: "n1",
          tabIds: ["chat:first"],
          activeTabId: "chat:first",
        },
        {
          kind: "leaf",
          id: "n2",
          tabIds: ["chat:second", "chat:third"],
          activeTabId: "chat:second",
        },
      ],
    };
    group.focusedLeafId = "n1";
    const api = service(saved);
    const reader = client(api);
    const peer = client(api);
    for (const { store, sync } of [reader, peer]) {
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
    }
    peer.store.dispatch(setActiveTab("chat:third"));
    await peer.sync.save();
    expect(api.data.get("default")?.layout.groups["chat:first"]).toMatchObject({
      focusedLeafId: "n2",
    });
    await reader.sync.refresh();
    expect(selectVisibleThreadIds(reader.store.getState())).toEqual([
      "first",
      "second",
    ]);
    expect(selectFocusedWorkspaceSurfaceKey(reader.store.getState())).toBe(
      "chat:first",
    );
    expect(selectVisibleThreadIds(peer.store.getState())).toEqual([
      "first",
      "third",
    ]);
    expect(api.save).toHaveBeenCalledTimes(1);
  });

  it.each([
    {
      change: "closes the focused chat, which leads the group, and moves on",
      before: layout("first", { first: panes(["first"], ["second"]) }),
      after: layout("other", {
        second: panes(["second"]),
        other: panes(["other"]),
      }),
      shown: ["second"],
    },
    {
      change: "drops a chat from a background tab into the pane beside it",
      before: layout("first", {
        first: panes(["first"], ["second"]),
        third: panes(["third"], ["fourth"]),
      }),
      after: layout("first", {
        first: panes(["first"], ["third", "second"]),
        fourth: panes(["fourth"]),
      }),
      shown: ["first", "second"],
    },
    {
      change: "closes its chat, not the others of that tab",
      before: layout("first", { first: panes(["second", "first"]) }),
      after: layout("other", {
        first: panes(["first"]),
        other: panes(["other"]),
      }),
      shown: ["first"],
    },
    {
      change: "moves its focused chat into another tab",
      before: layout("first", {
        first: { ...panes(["first"], ["second"]), focusedLeafId: "n2" },
        other: panes(["other"]),
      }),
      after: layout("first", {
        first: panes(["first"]),
        other: panes(["other"], ["second"]),
      }),
      shown: ["other", "second"],
      focus: "second",
    },
  ])(
    "keeps what a browser tab shows when a peer $change",
    async ({ before, after, shown, focus = shown[0] }) => {
      const api = service({ ...entry(), layout: before });
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      api.data.set("default", { ...entry(), revision: 2, layout: after });
      await sync.refresh();
      expect(selectVisibleThreadIds(store.getState())).toEqual(shown);
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        `chat:${focus}`,
      );
    },
  );

  it("keeps a private draft beside a chat when a peer only selects another one", async () => {
    const before = layout("first", { first: panes(["first", "second"]) });
    const api = service({ ...entry(), layout: before });
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(newOrdinaryChat());
    const draft = store.getState().chat.current_thread_id;
    store.dispatch(
      splitPaneWithSurface({
        tabId: "chat:first",
        leafId: "n0",
        dir: "row",
        surfaceKey: `chat:${draft}`,
      }),
    );
    const shown = selectVisibleThreadIds(store.getState());
    expect(shown).toEqual(["first", draft]);

    const after = structuredClone(before);
    const { root } = after.groups["chat:first"];
    if (root.kind === "leaf") root.activeTabId = "chat:second";
    api.data.set("default", { ...entry(), revision: 2, layout: after });
    await sync.refresh();
    expect(selectVisibleThreadIds(store.getState())).toEqual(shown);
  });

  it("opens a workspace where its peers left it", async () => {
    const team = entry("team", "Team", "beta");
    const chats = { beta: panes(["beta"]), gamma: panes(["gamma"]) };
    const api = service(entry(), { ...team, layout: layout("beta", chats) });
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    api.data.set("team", {
      ...team,
      revision: 2,
      layout: layout("gamma", chats),
    });
    await sync.refresh();
    store.dispatch(openLocalWorkspace("team"));
    expect(selectVisibleThreadIds(store.getState())).toEqual(["gamma"]);
  });

  it("keeps a chat artifact open in Default without saving its private path or creating a draft", async () => {
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(setDockOpen(false));
    const path =
      "/project/alpha/.refact/trajectories/alpha/python/alpha/artifacts/report.html";
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    store.dispatch(openFileInFilesPanel({ path }));
    await sync.save();

    const state = store.getState();
    expect(selectFocusedWorkspaceSurfaceKey(state)).toBe(`file:${path}`);
    expect(selectCurrentThreadId(state)).toBe("alpha");
    expect(selectOpenThreadIds(state)).toEqual(["alpha"]);
    expect(selectWorkspaceDock(state).open).toBe(false);
    expect(state.workspaceSync.issue).toBeUndefined();
    expect(api.save).not.toHaveBeenCalled();
  });

  it("keeps Windows artifact paths local without hiding similarly named project directories", () => {
    const project = "C:/Work/project/";
    const file = String.raw`file:C:\Work\project\.refactor\report.md`;
    const artifact = String.raw`file:C:\Work\project\.REFACT\trajectories\alpha\python\alpha\artifacts\report.md`;
    const { layout } = portableWorkspace(
      {
        id: "default",
        name: "Default",
        layout: { tabs: [file, artifact], activeTabId: artifact, groups: {} },
      },
      project,
    );
    expect(layout).toEqual({ tabs: [file], activeTabId: file, groups: {} });
  });

  it("shares project files but keeps local files selected across a peer update", async () => {
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    const projectFile = "/project/alpha/artifacts/.gitignore";
    store.dispatch(openFileInFilesPanel({ path: projectFile }));
    const artifact =
      "/project/alpha/.refact/tasks/one/python/child/artifacts/plot.png";
    const local = [
      "/project/alpha/.git/config",
      "/project/alpha-other/report.html",
      artifact,
    ];
    for (const path of local) store.dispatch(openFileInFilesPanel({ path }));
    await sync.save();
    const saved = api.data.get("default");
    expect(saved?.layout.groups["chat:alpha"]?.root).toMatchObject({
      tabIds: ["chat:alpha", `file:${projectFile}`],
      activeTabId: `file:${projectFile}`,
    });
    api.data.set("default", { ...entry(), revision: 3 });
    await sync.refresh();
    expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
      `file:${artifact}`,
    );
    expect(api.save).toHaveBeenCalledTimes(1);
  });

  it.each([false, true])(
    "recovers old artifact denials without discarding other layout edits (mixed: %s)",
    async (mixed) => {
      const api = service(entry(), entry("team", "Review", "beta"));
      const first = client(api);
      await first.sync.refresh();
      first.sync.stop();
      const pending = workspaceRecovery("/");
      const { id, name, layout } = entry("team", "Review", "beta");
      const root = layout.groups["chat:beta"]?.root;
      if (root?.kind !== "leaf") throw new Error("Missing chat pane");
      const artifact =
        "file:/project/alpha/.refact/trajectories/beta/python/beta/artifacts/a.html";
      root.tabIds.push(artifact);
      root.activeTabId = artifact;
      pending.detached.add({
        base: entry(id, name, "beta"),
        local: { id, name: mixed ? "Edited" : name, layout },
        blocked: "denied",
      });
      expect(pending.persist()).toBe(true);
      const { store, sync } = client(api);
      await sync.refresh();
      expect(api.save).not.toHaveBeenCalled();
      expect(store.getState().workspaceSync.issue).toBe(
        mixed ? "denied" : undefined,
      );
      if (mixed) {
        await sync.saveCopy();
        expect(api.save).toHaveBeenCalledExactlyOnceWith(
          expect.objectContaining({
            name: "Edited (copy)",
            layout: entry(id, name, "beta").layout,
          }),
          0,
        );
      }
    },
  );

  const bindingId = "22222222-2222-4222-8222-222222222222";
  const appId = "11111111-1111-4111-8111-111111111111";
  const appKey = `app:${bindingId}`;
  function appSnapshot(pinned = true) {
    const snapshot = chatSnapshot("alpha");
    const chat = { kind: "leaf", tabs: [{ kind: "chat", ref: "self" }] };
    snapshot.thread.app_workspace = {
      schema_version: 1,
      revision: 7,
      bindings: [
        { binding_id: bindingId, app_id: appId, params: {}, state: {} },
      ],
      layout: pinned
        ? {
            kind: "split",
            direction: "horizontal",
            sizes: [0.7, 0.3],
            children: [
              chat,
              { kind: "leaf", tabs: [{ kind: "app", binding_id: bindingId }] },
            ],
          }
        : chat,
    };
    return applyChatEvent(snapshot);
  }

  it.each(["catalog", "chat"])(
    "restores the pinned app on refresh when the %s loads first",
    async (first) => {
      const api = service(entry());
      const { store, sync } = client(api);
      if (first === "chat") {
        store.dispatch(createChatWithId({ id: "alpha" }));
        store.dispatch(appSnapshot());
      }
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      if (first === "catalog") store.dispatch(appSnapshot());
      expect(store.getState().apps.views[appKey]).toMatchObject({
        chatId: "alpha",
        appId,
        bindingId,
      });
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
        "chat:alpha",
        appKey,
      ]);
      expect(
        store.getState().workspace.groups["chat:alpha"]?.root,
      ).toMatchObject({ sizes: [0.7, 0.3] });
      store.dispatch(setDockWidth(456));
      await sync.save();
      expect(api.save).not.toHaveBeenCalled();
    },
  );

  it.each(["unpinned", "workspace copy", "member"])(
    "does not infer a pin from a binding alone: %s",
    async (kind) => {
      if (kind === "member") setEventBusAccount({ id: "alice", role: "user" });
      const api =
        kind === "workspace copy"
          ? service(entry(), entry("team", "Team"))
          : service(entry());
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      store.dispatch(appSnapshot(kind !== "unpinned"));
      expect(store.getState().apps.views[appKey]?.chatId).toBe("alpha");
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
        "chat:alpha",
      ]);
      await sync.save();
      expect(api.save).not.toHaveBeenCalled();
    },
  );

  it.each(["remote before", "remote after", "local before"])(
    "honors an unpin (%s the first chat snapshot)",
    async (timing) => {
      const saved = entry();
      const group = saved.layout.groups["chat:alpha"];
      if (!group) throw new Error("Missing chat pane");
      group.root = {
        kind: "split",
        id: "n2",
        dir: "col",
        sizes: [0.4, 0.6],
        children: [
          { kind: "leaf", id: "n1", tabIds: [appKey], activeTabId: appKey },
          group.root,
        ],
      };
      const api = service(saved);
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      if (timing === "remote after") store.dispatch(appSnapshot());
      expect(store.getState().workspace.groups["chat:alpha"]).toEqual(group);
      if (timing === "local before") {
        store.dispatch(
          closePaneTab({
            tabId: "chat:alpha",
            leafId: "n1",
            surfaceKey: appKey,
          }),
        );
        await sync.save();
        expect(api.save).toHaveBeenCalledTimes(1);
        api.save.mockClear();
      } else {
        api.data.set("default", { ...entry(), revision: 2 });
        await sync.refresh();
      }
      store.dispatch(appSnapshot());
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
        "chat:alpha",
      ]);
      await sync.save();
      expect(api.save).not.toHaveBeenCalled();
    },
  );

  it("keeps recovered app panes when a peer renames the workspace", async () => {
    const api = service(
      entry("default", "Default", "beta"),
      entry("team", "Team"),
    );
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(appSnapshot());
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
      "chat:alpha",
      appKey,
    ]);
    api.data.set("team", { ...entry("team", "Renamed"), revision: 2 });
    await sync.refresh();
    expect(store.getState().workspace.catalog?.activeName).toBe("Renamed");
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
      "chat:alpha",
      appKey,
    ]);
    expect(api.save).not.toHaveBeenCalled();

    store.dispatch(renameWorkspace({ id: "team", name: "Reviewed" }));
    await sync.save();
    expect(api.data.get("team")?.layout.groups["chat:alpha"]?.root.kind).toBe(
      "split",
    );
    api.data.set("team", { ...entry("team", "Reviewed"), revision: 4 });
    await sync.refresh();
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual(["chat:alpha"]);
    expect(api.save).toHaveBeenCalledTimes(1);
  });

  it("keeps a neighboring split visible when recovering a pin from a tabbed chat", async () => {
    const saved = entry();
    const group = saved.layout.groups["chat:alpha"];
    if (group?.root.kind !== "leaf") throw new Error("Missing chat pane");
    group.root.tabIds.push("chat:beta");
    group.root = {
      kind: "split",
      id: "n2",
      dir: "col",
      sizes: [0.6, 0.4],
      children: [
        group.root,
        {
          kind: "leaf",
          id: "n1",
          tabIds: ["chat:gamma"],
          activeTabId: "chat:gamma",
        },
      ],
    };
    const api = service(saved);
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(appSnapshot());
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
      "chat:alpha",
      appKey,
      "chat:gamma",
    ]);
    expect(store.getState().workspace.groups["chat:alpha"]?.root).toMatchObject(
      { dir: "col", sizes: [0.6, 0.4] },
    );
    await sync.save();
    expect(api.save).not.toHaveBeenCalled();
    store.dispatch(setActiveTab("chat:beta"));
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual(["chat:beta"]);
  });

  it("still saves the host's browser layout", async () => {
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(showBrowserTabForChat({ chatId: "alpha", tabId: "tab-a" }));
    await sync.save();
    expect(
      api.data.get("default")?.layout.groups["chat:alpha"]?.root,
    ).toMatchObject({
      kind: "split",
      children: [{ tabIds: ["chat:alpha"] }, { tabIds: ["browser:tab-a"] }],
    });
  });
  it("keeps an admin's browser beside the chat without publishing it to a shared layout", async () => {
    setEventBusAccount({ id: "alice", role: "admin" });
    const team = entry("team", "Review", "beta");
    const api = service(entry(), team);
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(showBrowserTabForChat({ chatId: "beta", tabId: "tab-a" }));
    await sync.save();
    expect(api.save).not.toHaveBeenCalled();
    store.dispatch(renameWorkspace({ id: "team", name: "Reviewed" }));
    await sync.save();
    expect(api.data.get("team")).toEqual({
      ...team,
      name: "Reviewed",
      revision: 2,
    });
    const peer = entry("team", "Reviewed", "beta");
    peer.layout.tabs.push("chat:other");
    Object.assign(
      peer.layout.groups,
      entry("team", "Reviewed", "other").layout.groups,
    );
    api.data.set("team", { ...peer, revision: 3 });
    await sync.refresh();
    expect(store.getState().workspace.tabs).toEqual([
      "chat:beta",
      "chat:other",
    ]);
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
      "chat:beta",
      "browser:tab-a",
    ]);
    api.data.set("team", {
      ...entry("team", "Reviewed", "other"),
      revision: 4,
    });
    await sync.refresh();
    expect(store.getState().workspace.tabs).toEqual(["chat:other"]);
    expect(selectVisibleSurfaceKeys(store.getState())).toEqual(["chat:other"]);
  });
  it("keeps a member's published app local while the shared workspace changes", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    const appId = "11111111-1111-4111-8111-111111111111";
    const key = `app:standalone:${appId}`;
    store.dispatch(openRailApp({ appId, name: "Published app" }));
    expect(store.getState().workspace.activeTabId).toBe(key);
    await sync.save();
    expect(api.save).not.toHaveBeenCalled();
    api.data.set("team", { ...entry("team", "Peer", "gamma"), revision: 2 });
    await sync.refresh();
    expect(store.getState().workspace.tabs).toEqual(["chat:gamma", key]);
    expect(store.getState().workspace.activeTabId).toBe(key);
    store.dispatch(renameWorkspace({ id: "team", name: "Reviewed" }));
    await sync.save();
    expect(api.data.get("team")).toEqual({
      ...entry("team", "Reviewed", "gamma"),
      revision: 3,
    });
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("keeps edits made while a conflicted copy is being saved", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(renameWorkspace({ id: "team", name: "Edited" }));
    api.data.set("team", { ...entry("team", "Peer", "beta"), revision: 2 });
    await sync.refresh();
    const copying = sync.saveCopy();
    expect(api.save).toHaveBeenCalledTimes(1);
    store.dispatch(renameWorkspace({ id: "team", name: "Later" }));
    await copying;
    expect(store.getState().workspace.catalog?.activeName).toBe("Later");
    expect(store.getState().workspaceSync.canSaveCopy).toBe(true);
    await sync.saveCopy();
    expect([...api.data.values()].map((item) => item.name)).toEqual([
      "Default",
      "Peer",
      "Edited (copy)",
      "Later (copy)",
    ]);
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("evicts a visible conflict when copying is denied and access cannot be rechecked", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(renameWorkspace({ id: "team", name: "Edited" }));
    api.data.set("team", { ...entry("team", "Peer", "beta"), revision: 2 });
    await sync.refresh();
    expect(store.getState().workspace.catalog?.activeName).toBe("Edited");
    api.data.delete("team");
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
    await sync.saveCopy();
    expect(store.getState().workspaceSync.savedIds).toEqual(["default"]);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    expect(store.getState().workspaceSync.issue).toBe("load");
    await sync.recover(false);
    expect(store.getState().workspaceSync.issue).toBe("denied");
    expect(api.save).toHaveBeenCalledTimes(1);
  });
  it.each(["visible", "detached"])(
    "acknowledges a saved %s edit before a failed refresh and reload",
    async (mode) => {
      const api = service(entry(), entry("team", "Review", "beta"));
      const { store, sync } = client(api);
      await sync.open("team", () => false);
      store.dispatch(renameWorkspace({ id: "team", name: "Edited" }));
      if (mode === "detached") api.data.delete("team");
      else
        api.data.set("team", { ...entry("team", "Peer", "beta"), revision: 2 });
      await sync.refresh();
      expect(store.getState().workspaceSync.canSaveCopy).toBe(true);
      api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
      await sync.saveCopy();
      expect(store.getState().workspaceSync.issue).toBe("load");
      const names = () => [...api.data.values()].map((item) => item.name);
      expect(names()).toContain("Edited (copy)");
      expect(
        selectNamedWorkspaces(store.getState()).map((w) => w.name),
      ).toEqual(names());
      sync.stop();
      setProjectStorageNamespace(undefined);
      const next = client(api);
      await next.sync.refresh();
      expect(next.store.getState().workspaceSync.issue).toBeUndefined();
      expect(
        selectNamedWorkspaces(next.store.getState()).map((w) => w.name),
      ).toEqual(names());
      await next.sync.saveCopy();
      expect(api.save).toHaveBeenCalledTimes(1);
    },
  );
  it("hides denied changes immediately even if rechecking access fails", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(renameWorkspace({ id: "team", name: "Unsaved" }));
    api.data.delete("team");
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
    await sync.save();
    expect(store.getState().workspaceSync.issue).toBe("load");
    expect(store.getState().workspaceSync.savedIds).toEqual(["default"]);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    await sync.recover(false);
    expect(store.getState().workspaceSync.canSaveCopy).toBe(true);
    expect(api.save).toHaveBeenCalledTimes(1);
    await sync.recover(true);
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("saves a later edit of a refreshed layout without losing the displaced edit on reload", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.open("team", () => false);
    store.dispatch(createChatWithId({ id: "gamma" }));
    api.data.set("team", { ...entry("team", "Peer", "beta"), revision: 2 });
    await sync.refresh();
    expect(selectVisibleThreadIds(store.getState())).toEqual(["beta"]);
    expect(store.getState().workspaceSync.canSaveCopy).toBe(true);
    store.dispatch(renameWorkspace({ id: "team", name: "Reviewed" }));
    sync.stop();
    setProjectStorageNamespace(undefined);
    const b = client(api);
    await b.sync.refresh();
    expect(api.data.get("team")).toMatchObject({
      name: "Reviewed",
      revision: 3,
    });
    expect(JSON.stringify(api.data.get("team"))).not.toContain("gamma");
    expect(b.store.getState().workspaceSync.canSaveCopy).toBe(true);
    await b.sync.saveCopy();
    const copy = [...api.data.values()].find((item) =>
      item.name.includes("(copy)"),
    );
    expect(JSON.stringify(copy?.layout)).toContain("chat:gamma");
    expect(api.data.get("team")?.revision).toBe(3);
    expect(b.store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("echoes the server's file projection on conditional edits and removals, but never in a copy", async () => {
    const projection = "f".repeat(64);
    const remote = { ...entry("team", "Review", "beta"), projection };
    const fetch = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ workspaces: [entry(), remote] })),
      );
    const api = sharedWorkspaceApi(
      "/",
      new AbortController().signal,
      "off:owner",
    );
    const { store, sync } = client(api);
    await sync.refresh();
    expect(store.getState().workspaceSync.issue).toBeUndefined();
    store.dispatch(switchWorkspace("team"));
    const copy = createWorkspace({ name: "New copy", copy: true });
    store.dispatch(copy);
    fetch.mockResolvedValueOnce(
      new Response(JSON.stringify(entry(copy.payload.id, "New copy", "beta"))),
    );
    await sync.save();
    expect(
      JSON.parse(String(fetch.mock.calls.at(-1)?.[1]?.body)),
    ).not.toHaveProperty("projection");
    store.dispatch(renameWorkspace({ id: "team", name: "Edits" }));
    fetch.mockResolvedValueOnce(
      new Response(
        JSON.stringify({ ...entry("team", "Edits", "beta"), revision: 2 }),
      ),
    );
    await sync.save();
    expect(
      JSON.parse(String(fetch.mock.calls.at(-1)?.[1]?.body)),
    ).toMatchObject({ revision: 1, projection });
    fetch.mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          workspaces: [entry(), { ...remote, name: "Edits", revision: 2 }],
        }),
      ),
    );
    await sync.refresh();
    store.dispatch(removeWorkspace("team"));
    fetch.mockResolvedValueOnce(new Response(null, { status: 204 }));
    await sync.save();
    expect(fetch.mock.calls.at(-1)?.[0]).toBe(
      `${window.location.origin}/v1/workspaces/team?revision=2&projection=${projection}`,
    );
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("quarantines an edit if a poll sees removal, then saves a distinct copy only on request", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    expect(await sync.open("team", () => false)).toBe(true);
    store.dispatch(newOrdinaryChat());
    const draft = store.getState().chat.current_thread_id;
    api.data.delete("team");
    const polling = sync.refresh();
    store.dispatch(renameWorkspace({ id: "team", name: "My work" }));
    await polling;
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    expect(store.getState().chat.open_thread_ids).toContain(draft);
    expect(await sync.open("team", () => false)).toBe(false);
    expect(api.save).not.toHaveBeenCalled();
    expect(store.getState().workspaceSync.canSaveCopy).toBe(true);
    await sync.saveCopy();
    const copy = [...api.data.values()].find((item) => item.id !== "default");
    expect(copy?.id).not.toBe("team");
    expect(copy?.name).toContain("My work");
    expect(copy?.layout.tabs).toEqual(["chat:beta"]);
    expect(JSON.stringify(copy)).not.toContain(draft);
    expect(api.save).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ id: copy?.id }),
      0,
    );
    expect(api.data.has("team")).toBe(false);
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("never displays or recreates a revoked pending layout, even if saving a copy is denied", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(renameWorkspace({ id: "team", name: "Edited" }));
    api.data.delete("team");
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    await sync.save();
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    expect(store.getState().workspaceSync.savedIds).toEqual(["default"]);
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    await sync.saveCopy();
    expect(store.getState().workspaceSync.issue).toBe("denied");
    expect(
      selectNamedWorkspaces(store.getState()).map((item) => item.id),
    ).toEqual(["default"]);
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    await sync.recover(true);
    expect(api.save).toHaveBeenCalledTimes(2);
    expect(api.remove).not.toHaveBeenCalled();
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("retains a failed edit through reload and retries against its original revision only", async () => {
    const api = service(entry(), {
      ...entry("saved", "Before", "beta"),
      revision: 7,
    });
    const a = client(api);
    await a.sync.refresh();
    a.store.dispatch(renameWorkspace({ id: "saved", name: "One edit" }));
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(503));
    await a.sync.save();
    a.sync.stop();
    setProjectStorageNamespace(undefined);
    const b = client(api);
    await b.sync.refresh();
    expect(api.data.get("saved")).toMatchObject({
      name: "One edit",
      revision: 8,
    });
    expect(api.save).toHaveBeenLastCalledWith(
      expect.objectContaining({ name: "One edit" }),
      7,
      undefined,
    );
    b.sync.stop();
    setProjectStorageNamespace(undefined);
    const c = client(api);
    await c.sync.refresh();
    expect(api.save).toHaveBeenCalledTimes(2);
  });
  it("never upgrades a pending base to a peer revision across polls, reload or discard", async () => {
    const api = service(entry(), entry("team", "Original", "beta"));
    const a = client(api);
    await a.sync.refresh();
    a.store.dispatch(renameWorkspace({ id: "team", name: "Local edit" }));
    api.data.set("team", {
      ...entry("team", "Peer edit", "beta"),
      revision: 2,
    });
    await a.sync.refresh();
    expect(a.store.getState().workspaceSync.issue).toBe("conflict");
    a.sync.stop();
    setProjectStorageNamespace(undefined);
    const b = client(api);
    await b.sync.refresh();
    expect(b.store.getState().workspaceSync.issue).toBe("conflict");
    expect(selectNamedWorkspaces(b.store.getState()).at(-1)?.name).toBe(
      "Local edit",
    );
    await b.sync.refresh();
    await b.sync.recover(true);
    expect(api.save).not.toHaveBeenCalled();
    expect(selectNamedWorkspaces(b.store.getState()).at(-1)?.name).toBe(
      "Peer edit",
    );
    b.sync.stop();
    setProjectStorageNamespace(undefined);
    const c = client(api);
    await c.sync.refresh();
    expect(c.store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("keeps queued edits scoped to their project and verified account", async () => {
    const api = service(entry(), entry("team", "Before", "beta"));
    setEventBusAccount({ id: "alice", role: "user" });
    const a = client(api);
    await a.sync.refresh();
    a.store.dispatch(renameWorkspace({ id: "team", name: "Unsaved" }));
    a.sync.stop();
    const other = client(api, "other");
    await other.sync.refresh();
    other.sync.stop();
    setEventBusAccount({ id: "bob", role: "user" });
    setProjectStorageNamespace(undefined);
    const b = client(api);
    await b.sync.refresh();
    expect(api.save).not.toHaveBeenCalled();
    expect(selectNamedWorkspaces(b.store.getState()).at(-1)?.name).toBe(
      "Before",
    );
    b.sync.stop();
    setEventBusAccount({ id: "alice", role: "user" });
    setProjectStorageNamespace(undefined);
    const back = client(api);
    await back.sync.refresh();
    expect(api.data.get("team")?.name).toBe("Unsaved");
  });
  it("opens a freshly checked independent link without resolving another layout's conflict", async () => {
    const api = service(entry(), entry("team", "Original", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(renameWorkspace({ id: "team", name: "Edited" }));
    api.data.set("team", { ...entry("team", "Peer", "beta"), revision: 2 });
    await sync.save();
    api.data.set("link", entry("link", "Peer link", "gamma"));
    expect(await sync.open("link", () => false)).toBe(true);
    expect(selectVisibleThreadIds(store.getState())).toEqual(["gamma"]);
    expect(store.getState().workspaceSync.issue).toBe("conflict");
    expect(api.data.get("team")?.name).toBe("Peer");
    expect(api.save).toHaveBeenCalledTimes(1);
  });
  it("acknowledges the same concurrent split even when the API reorders node fields", async () => {
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(createChatWithId({ id: "beta" }));
    store.dispatch(
      splitPaneWithSurface({
        tabId: "chat:alpha",
        leafId: "n0",
        dir: "row",
        surfaceKey: "chat:beta",
      }),
    );
    const local = portableWorkspace(
      selectNamedWorkspaces(store.getState())[0],
      "/project/alpha",
    );
    expect(local.layout.groups["chat:alpha"]?.root.kind).toBe("split");
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(
      new Response(JSON.stringify({ workspaces: [{ ...local, revision: 2 }] })),
    );
    const parsed = await sharedWorkspaceApi(
      "/",
      new AbortController().signal,
      "off:owner",
    ).list();
    if (!parsed) throw new Error("Missing fixture catalog");
    api.list.mockResolvedValueOnce(parsed);
    await sync.refresh();
    expect(store.getState().workspaceSync.issue).toBeUndefined();
    expect(api.save).not.toHaveBeenCalled();
  });
  it("imports once, keeps draft text and node identifiers out of the wire layout, and never pushes a stale cache over the server", async () => {
    const api = service();
    const { store, sync } = client(api, "import", true);
    await sync.refresh();
    expect(api.save).toHaveBeenCalledTimes(1);
    expect(api.data.get("default")?.layout.tabs).toEqual(["chat:old-chat"]);
    store.dispatch(newOrdinaryChat());
    const draft = store.getState().chat.current_thread_id;
    expect(draft).toMatch(/^draft:/);
    store.dispatch(
      splitPaneWithSurface({
        tabId: "chat:old-chat",
        leafId: "root",
        dir: "row",
        surfaceKey: `chat:${draft}`,
      }),
    );
    expect(store.getState().workspace.groups["chat:old-chat"]?.root.kind).toBe(
      "split",
    );
    const remote = portableWorkspace(
      selectNamedWorkspaces(store.getState())[0],
      "/project/import",
    );
    expect(JSON.stringify(remote)).not.toMatch(
      /draft:|Private title|"id":"root|dock|liveEdits/,
    );
    expect(remote.layout.tabs).toEqual(["chat:old-chat"]);
    store.dispatch(setDockWidth(471));
    store.dispatch(toggleWorkspaceZoom());
    await sync.save();
    expect(api.save).toHaveBeenCalledTimes(1);
    sync.stop();
    api.data.set("default", { ...entry(), revision: 2 });
    setProjectStorageNamespace(undefined);
    const second = client(api, "import");
    expect(second.store.getState().chat.open_thread_ids).toContain(draft);
    expect(second.store.getState().chat.open_thread_ids).toContain("old-chat");
    await second.sync.refresh();
    expect(second.store.getState().chat.open_thread_ids).toContain(draft);
    expect(second.store.getState().chat.open_thread_ids).toContain("alpha");
    expect(second.store.getState().chat.open_thread_ids).not.toContain(
      "old-chat",
    );
    expect(api.save).toHaveBeenCalledTimes(1);
  });
  it("opens the latest layout in a fresh store, propagates a rename and deletion, and does not republish removed records", async () => {
    const api = service(entry());
    const { sync, store } = client(api);
    await sync.refresh();
    const make = createWorkspace({ name: "Audit", copy: true });
    store.dispatch(make);
    const { id } = make.payload;
    await sync.save();
    expect(api.data.get(id)?.layout.tabs).toEqual(["chat:alpha"]);
    const b = client(api, "other");
    expect(await b.sync.open(id, () => false)).toBe(true);
    expect(selectVisibleThreadIds(b.store.getState())).toEqual(["alpha"]);
    b.store.dispatch(renameWorkspace({ id, name: "Release" }));
    await b.sync.save();
    await sync.refresh();
    expect(store.getState().workspace.catalog?.activeName).toBe("Release");
    expect(api.save).toHaveBeenCalledTimes(2);
    store.dispatch(removeWorkspace(id));
    await sync.save();
    expect(api.remove).toHaveBeenCalledWith(id, 2, undefined);
    await b.sync.refresh();
    expect(selectActiveWorkspaceId(b.store.getState())).toBe("default");
    expect(await b.sync.open(id, () => false)).toBe(false);
    expect(api.save).toHaveBeenCalledTimes(2);
  });
  it("protects newer server changes and only discards the conflicted record on explicit reload", async () => {
    const api = service(entry(), entry("named", "Layout", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(switchWorkspace("named"));
    api.data.set("named", { ...entry("named", "Newer", "beta"), revision: 2 });
    store.dispatch(renameWorkspace({ id: "named", name: "Stale" }));
    await sync.save();
    expect(store.getState().workspaceSync.issue).toBe("conflict");
    expect(store.getState().workspace.catalog?.activeName).toBe("Stale");
    expect(api.data.get("named")?.name).toBe("Newer");
    const copy = createWorkspace({ name: "Preserve my changes", copy: true });
    store.dispatch(copy);
    await sync.recover(true);
    expect(api.data.get(copy.payload.id)?.name).toBe("Preserve my changes");
    expect(store.getState().workspaceSync.issue).toBeUndefined();
    expect(api.data.get("named")?.revision).toBe(2);
    expect(
      selectNamedWorkspaces(store.getState()).find(
        (item) => item.id === "named",
      )?.name,
    ).toBe("Newer");
  });
  it("serializes changes arriving during a save and never writes another account's reset", async () => {
    const api = service(entry(), entry("named", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    let finish!: (result: SavedWorkspace) => void;
    api.save.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    store.dispatch(renameWorkspace({ id: "named", name: "One" }));
    const saving = sync.save();
    expect(api.save).toHaveBeenCalledTimes(1);
    store.dispatch(renameWorkspace({ id: "named", name: "Two" }));
    const saved = { ...entry("named", "One", "beta"), revision: 2 };
    api.data.set("named", saved);
    finish(saved);
    await saving;
    expect(api.save).toHaveBeenLastCalledWith(
      expect.objectContaining({ name: "Two" }),
      2,
      undefined,
    );
    expect(api.data.get("named")?.revision).toBe(3);
    store.dispatch(accountChanged());
    await sync.save();
    expect(api.remove).not.toHaveBeenCalled();
    expect(api.save).toHaveBeenCalledTimes(2);
    expect(store.getState().workspaceSync.savedIds).toEqual([]);
  });
  it("rejects an inaccessible or cancelled URI, removes revoked entries, and never creates them on a later read", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    expect(await sync.open("team", () => true)).toBe(false);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(await sync.open("team", () => false)).toBe(true);
    api.data.delete("team");
    await sync.refresh();
    expect(await sync.open("team", () => false)).toBe(false);
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    expect(store.getState().workspaceSync.savedIds).toEqual(["default"]);
    expect(api.save).not.toHaveBeenCalled();
    expect(api.remove).not.toHaveBeenCalled();
  });
  it("never applies or writes a previous session's slow response", async () => {
    const api = service();
    const { store, sync } = client(api);
    const loading = sync.refresh();
    sync.stop();
    await loading;
    expect(api.save).not.toHaveBeenCalled();
    expect(store.getState().workspace.catalog).toBeUndefined();
  });
  it("reconciles on the next poll and saves the latest edit after a temporary outage", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(503));
    store.dispatch(renameWorkspace({ id: "team", name: "First" }));
    await sync.save();
    expect(store.getState().workspaceSync.issue).toBe("save");
    store.dispatch(renameWorkspace({ id: "team", name: "Latest" }));
    await sync.save();
    expect(api.save).toHaveBeenCalledTimes(1);

    api.list.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    await poll(sync);
    expect(store.getState().workspaceSync.issue).toBe("load");
    expect(api.save).toHaveBeenCalledTimes(1);
    const save = api.save.getMockImplementation();
    if (!save) throw new Error("Missing save fixture");
    const duringRetry = vi.fn();
    api.save.mockImplementationOnce((...args) => {
      duringRetry(store.getState().workspaceSync.issue);
      return save(...args);
    });
    await poll(sync);
    expect(duringRetry).toHaveBeenCalledWith("save");
    expect(api.list).toHaveBeenLastCalledWith(undefined);
    expect(api.save).toHaveBeenLastCalledWith(
      expect.objectContaining({ name: "Latest" }),
      1,
      undefined,
    );
    expect(api.data.get("team")).toMatchObject({ name: "Latest", revision: 2 });
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it.each(["Mine", "Peer"])(
    "checks a timed-out save against the server's %s revision before replaying it",
    async (name) => {
      const api = service(entry(), entry("team", "Team", "beta"));
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(renameWorkspace({ id: "team", name: "Mine" }));
      api.save.mockRejectedValueOnce(new DOMException("Timeout", "AbortError"));
      await sync.save();
      api.data.set("team", { ...entry("team", name, "beta"), revision: 2 });
      await poll(sync);
      expect(api.save).toHaveBeenCalledTimes(1);
      expect(store.getState().workspaceSync.issue).toBe(
        name === "Mine" ? undefined : "conflict",
      );
      expect(api.data.get("team")?.name).toBe(name);
    },
  );
  it("backs off repeated write failures without clearing the warning or delaying manual retry", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    const outage = new WorkspaceRequestError(503);
    api.save
      .mockRejectedValueOnce(outage)
      .mockRejectedValueOnce(outage)
      .mockRejectedValueOnce(outage);
    store.dispatch(renameWorkspace({ id: "team", name: "Ready" }));
    await sync.save();
    const issues = new Set<string | undefined>();
    const unsubscribe = store.subscribe(() =>
      issues.add(store.getState().workspaceSync.issue),
    );
    await sync.refresh();
    expect(api.list).toHaveBeenCalledTimes(1);
    await poll(sync);
    await poll(sync);
    await poll(sync);
    unsubscribe();
    expect(issues).toEqual(new Set(["save"]));
    expect(api.list).toHaveBeenCalledTimes(3);
    expect(api.save).toHaveBeenCalledTimes(3);
    await sync.recover(false);
    expect(api.data.get("team")?.name).toBe("Ready");
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it("does not repeat a rejected write when the catalog is full", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(507));
    store.dispatch(renameWorkspace({ id: "team", name: "Ready" }));
    await sync.save();
    await poll(sync);
    expect(api.save).toHaveBeenCalledTimes(1);
    expect(store.getState().workspaceSync.issue).toBe("save");
  });
  it("never replays an edit when the session stops during recovery", async () => {
    const api = service(entry(), entry("team", "Team", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    api.remove.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    store.dispatch(removeWorkspace("team"));
    await sync.save();
    const recovery = poll(sync);
    expect(api.list).toHaveBeenCalledTimes(2);
    sync.stop();
    await recovery;
    expect(api.remove).toHaveBeenCalledTimes(1);
    expect(api.data.has("team")).toBe(true);
  });
  it("reports a failed save, refreshes before retry, and preserves an unrelated tab change", async () => {
    const api = service(entry(), entry("review", "Review", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(setActiveTab("chat:alpha"));
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(503));
    store.dispatch(renameWorkspace({ id: "review", name: "Ready" }));
    await sync.save();
    expect(store.getState().workspaceSync.issue).toBe("save");
    api.data.set("default", {
      ...entry("default", "Default", "remote"),
      revision: 2,
    });
    await sync.recover(false);
    expect(api.data.get("review")?.name).toBe("Ready");
    expect(selectVisibleThreadIds(store.getState())).toEqual(["remote"]);
    expect(store.getState().workspaceSync.issue).toBeUndefined();
  });
  it.each(["chat", "task"] as const)(
    "keeps the focused %s closed on a live Default loss without guessing which grant was revoked",
    async (kind) => {
      setEventBusAccount({ id: "alice", role: "user" });
      const saved = entry();
      const key = `${kind}:focused`;
      const root = saved.layout.groups["chat:alpha"]?.root;
      if (root?.kind !== "leaf") throw new Error("Missing chat pane");
      root.tabIds.push(key);
      root.activeTabId = key;
      const api = service(saved);
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(key);
      const snapshot = chatSnapshot("alpha");
      store.dispatch(applyChatEvent(snapshot));
      expect(
        selectRuntimeById(store.getState(), "alpha")?.snapshot_received,
      ).toBe(true);
      api.list.mockResolvedValueOnce({
        workspaces: [],
        defaultUnavailable: true,
      });
      await sync.refresh();
      expect(selectOpenThreadIds(store.getState())).toEqual([]);
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([]);
      expect(selectRuntimeById(store.getState(), "alpha")).toBeNull();
      expect(store.getState().workspaceSync.closedResource).toEqual({
        kind,
        id: "focused",
        denied: false,
      });
      expect(selectContentRoute(store.getState())).toEqual({
        type: kind,
        id: "focused",
      });
      expect(JSON.stringify(loadPersistedWorkspace())).not.toContain(key);
      expect(loadPersistedChatTabs().openThreadIds).toEqual([]);
      api.list.mockResolvedValueOnce({
        workspaces: [entry("team", "Team", "other")],
        defaultUnavailable: true,
      });
      await sync.refresh();
      expect(store.getState().workspaceSync.closedResource?.id).toBe("focused");
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([]);
      expect(api.save).not.toHaveBeenCalled();
      await sync.refresh();
      expect(store.getState().workspaceSync.closedResource).toBeUndefined();
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(key);
      expect(
        selectRuntimeById(store.getState(), "alpha")?.snapshot_received,
      ).toBe(false);
    },
  );

  it.each(["draft", "dashboard", "account", "workspace"])(
    "releases a withdrawn Default view on explicit navigation to %s",
    async (target) => {
      setEventBusAccount({ id: "alice", role: "user" });
      const team = entry("team", "Team", "beta");
      const api = service(entry(), team);
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      store.dispatch(newOrdinaryChat());
      const draft = selectCurrentThreadId(store.getState());
      store.dispatch(setActiveTab("chat:alpha"));
      api.list.mockResolvedValue({
        workspaces: [team],
        defaultUnavailable: true,
      });
      await sync.refresh();
      expect(store.getState().workspaceSync.closedResource?.id).toBe("alpha");
      expect(selectOpenThreadIds(store.getState())).toContain(draft);
      if (target === "draft") store.dispatch(setActiveTab(`chat:${draft}`));
      if (target === "dashboard") store.dispatch(push({ name: "history" }));
      if (target === "account") store.dispatch(accountChanged());
      if (target === "workspace") store.dispatch(switchWorkspace("team"));
      expect(store.getState().workspaceSync.closedResource).toBeUndefined();
      await sync.refresh();
      expect(store.getState().workspaceSync.closedResource).toBeUndefined();
      expect(api.save).not.toHaveBeenCalled();
    },
  );

  it("does not mistake the prior readable Default for a regrant of a rejected new tab", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const api = service({
      ...entry(),
      layout: { tabs: [], groups: {}, activeTabId: null },
    });
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(createChatWithId({ id: "new-tab" }));
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    await sync.save();
    expect(store.getState().workspaceSync.issue).toBe("denied");
    expect(store.getState().workspaceSync.closedResource).toEqual({
      kind: "chat",
      id: "new-tab",
      denied: false,
    });
    expect(selectOpenThreadIds(store.getState())).not.toContain("new-tab");
    const copy = [...workspaceRecovery("/").detached];
    expect(copy).toHaveLength(1);
    expect(copy[0].local?.layout.tabs).toEqual(["chat:new-tab"]);
    api.data.set("default", {
      ...entry("default", "Default", "new-tab"),
      revision: 2,
    });
    await sync.refresh();
    expect(store.getState().workspaceSync.closedResource).toBeUndefined();
    expect(selectOpenThreadIds(store.getState())).toContain("new-tab");
    expect(api.save).toHaveBeenCalledTimes(1);
  });

  it("rechecks a reopened saved tab when removing it was denied", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const saved = entry();
    const root = saved.layout.groups["chat:alpha"]?.root;
    if (root?.kind !== "leaf") throw new Error("Missing chat pane");
    root.tabIds.push("chat:beta");
    const api = service(saved);
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(
      closePaneTab({
        tabId: "chat:alpha",
        leafId: "n0",
        surfaceKey: "chat:beta",
      }),
    );
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    api.list.mockResolvedValueOnce({
      workspaces: [],
      defaultUnavailable: true,
    });
    const pending = sync.save();
    expect(api.save).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(api.save.mock.calls[0][0])).not.toContain(
      "chat:beta",
    );
    store.dispatch(createChatWithId({ id: "beta" }));
    expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
      "chat:beta",
    );
    await pending;
    expect(store.getState().workspaceSync.closedResource).toEqual({
      kind: "chat",
      id: "beta",
      denied: false,
    });
    expect(selectOpenThreadIds(store.getState())).toEqual([]);
    expect(store.getState().workspaceSync.issue).toBe("denied");
  });

  it("retires a pending Send on withdrawal but keeps its text for re-admission", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    const pending = beginPendingSubmission(store, "alpha", {
      text: "my unsent text",
      attachmentCount: 0,
    });
    pending.sending("request");
    api.list.mockResolvedValueOnce({
      workspaces: [],
      defaultUnavailable: true,
    });
    await sync.refresh();
    expect(pending.isCurrentConnection()).toBe(false);
    pending.accepted();
    pending.release();
    await sync.refresh();
    expect(pendingSubmissionScope(store, "alpha").getSnapshot()).toMatchObject([
      { text: "my unsent text", phase: "unknown" },
    ]);
    expect(api.save).not.toHaveBeenCalled();
  });

  it("does not attribute an earlier rejected PUT to a later selection", async () => {
    setEventBusAccount({ id: "alice", role: "user" });
    const api = service(entry());
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(openLocalWorkspace("default"));
    store.dispatch(createChatWithId({ id: "sending" }));
    api.save.mockRejectedValueOnce(new WorkspaceRequestError(403));
    api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
    const pending = sync.save();
    store.dispatch(createChatWithId({ id: "later" }));
    await pending;
    expect(store.getState().workspaceSync.closedResource).toBeUndefined();
    expect(api.save).toHaveBeenCalledTimes(1);
    expect(JSON.stringify([...workspaceRecovery("/").detached])).toContain(
      "chat:later",
    );
  });

  it.each([403, 413])(
    "evicts a denied in-flight Default without claiming an item denial (HTTP %i)",
    async (status) => {
      setEventBusAccount({ id: "alice", role: "user" });
      const api = service(entry());
      const { store, sync } = client(api);
      await sync.refresh();
      store.dispatch(openLocalWorkspace("default"));
      store.dispatch(createChatWithId({ id: "next" }));
      let reject!: (error: WorkspaceRequestError) => void;
      api.save.mockImplementationOnce(
        () =>
          new Promise((_, fail) => {
            reject = fail;
          }),
      );
      const saving = sync.save();
      expect(api.save).toHaveBeenCalledTimes(1);
      api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
      reject(new WorkspaceRequestError(status));
      await saving;
      expect(store.getState().workspaceSync.issue).toBe("load");
      expect(selectOpenThreadIds(store.getState())).not.toContain("next");
      expect(store.getState().workspaceSync.closedResource).toEqual(
        status === 403
          ? { kind: "chat", id: "next", denied: false }
          : undefined,
      );
      api.list.mockResolvedValueOnce({
        workspaces: [],
        defaultUnavailable: true,
      });
      await sync.recover(false);
      expect(store.getState().workspaceSync.issue).toBe("denied");
      expect(store.getState().workspaceSync.closedResource?.id).toBe(
        status === 403 ? "next" : undefined,
      );
      store.dispatch(newOrdinaryChat());
      expect(store.getState().workspaceSync.closedResource).toBeUndefined();
      expect(selectCurrentThreadId(store.getState())).toMatch(/^draft:/);
      expect(api.save).toHaveBeenCalledTimes(1);
    },
  );

  it.each(["cold", "background", "named", "project", "local draft", "peer"])(
    "does not invent a lock on %s loss",
    async (reason) => {
      setEventBusAccount({ id: "alice", role: "user" });
      const team = entry("team", "Team", "beta");
      const api = service(entry(), team);
      const { store, sync } = client(api);
      if (reason !== "cold") await sync.refresh();
      if (reason !== "background")
        store.dispatch(
          openLocalWorkspace(reason === "named" ? "team" : "default"),
        );
      if (reason === "local draft") store.dispatch(newOrdinaryChat());
      if (reason === "project")
        api.list.mockRejectedValueOnce(new WorkspaceRequestError(403));
      else
        api.list.mockResolvedValueOnce({
          workspaces: [],
          defaultUnavailable: reason !== "peer",
        });
      await sync.refresh();
      expect(store.getState().workspaceSync.closedResource).toBeUndefined();
      expect(selectOpenThreadIds(store.getState())).not.toContain("alpha");
      expect(api.save).not.toHaveBeenCalled();
    },
  );

  it("clears a previously shared Default on a cold access loss, but keeps a private local Default on later starts", async () => {
    const api = service(entry());
    const a = client(api, "restricted");
    await a.sync.refresh();
    a.store.dispatch(newOrdinaryChat());
    const draft = a.store.getState().chat.current_thread_id;
    a.sync.stop();
    api.list.mockResolvedValue({ workspaces: [], defaultUnavailable: true });
    setProjectStorageNamespace(undefined);
    const b = client(api, "restricted");
    expect(b.store.getState().chat.open_thread_ids).toContain("alpha");
    await b.sync.refresh();
    expect(b.store.getState().chat.open_thread_ids).not.toContain("alpha");
    expect(b.store.getState().chat.open_thread_ids).toContain(draft);
    expect(b.store.getState().workspaceSync.defaultUnavailable).toBe(true);
    expect(await b.sync.open("default", () => false)).toBe(false);
    b.store.dispatch(createChatWithId({ id: "personal" }));
    await b.sync.save();
    b.sync.stop();
    setProjectStorageNamespace(undefined);
    const c = client(api, "restricted");
    await c.sync.refresh();
    expect(c.store.getState().chat.open_thread_ids).toContain("personal");
    expect(api.save).not.toHaveBeenCalled();
  });
  it("removes previously visible entries when access to the whole project is denied", async () => {
    const api = service(entry(), entry("team", "Review", "beta"));
    const { store, sync } = client(api);
    expect(await sync.open("team", () => false)).toBe(true);
    api.list.mockRejectedValueOnce(new WorkspaceRequestError(403));
    await sync.refresh();
    expect(store.getState().workspaceSync.issue).toBe("denied");
    expect(store.getState().workspaceSync.savedIds).toEqual([]);
    expect(selectNamedWorkspaces(store.getState()).map((w) => w.id)).toEqual([
      "default",
    ]);
    expect(store.getState().chat.open_thread_ids).not.toContain("beta");
    expect(api.remove).not.toHaveBeenCalled();
    await sync.recover(true);
    expect(store.getState().workspaceSync.savedIds).toContain("team");
    expect(api.save).not.toHaveBeenCalled();
  });
  it("does not reuse a pre-write ETag after a new layout vanishes before the next refresh", async () => {
    const api = service(entry());
    api.list.mockImplementation((etag) =>
      Promise.resolve(
        etag === '"base"'
          ? null
          : { workspaces: [...api.data.values()], etag: '"base"' },
      ),
    );
    const { store, sync } = client(api);
    await sync.refresh();
    const make = createWorkspace({ name: "Short lived", copy: true });
    store.dispatch(make);
    await sync.save();
    expect(api.data.delete(make.payload.id)).toBe(true);
    expect(await sync.open(make.payload.id, () => false)).toBe(false);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
  });
  it("a URL opened during a pending save still refreshes access before switching", async () => {
    const api = service(entry(), entry("mine", "Mine", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(renameWorkspace({ id: "mine", name: "New name" }));
    const saving = sync.save();
    api.data.set("linked", entry("linked", "New link", "gamma"));
    const opening = sync.open("linked", () => false);
    await saving;
    expect(await opening).toBe(true);
    expect(selectVisibleThreadIds(store.getState())).toEqual(["gamma"]);
  });
  it("does not overwrite a concurrent server edit if reloading a conflict fails once", async () => {
    const api = service(entry(), entry("team", "Initial", "beta"));
    const { store, sync } = client(api);
    await sync.refresh();
    store.dispatch(renameWorkspace({ id: "team", name: "My rename" }));
    api.data.set("team", {
      ...entry("team", "Peer rename", "beta"),
      revision: 2,
    });
    await sync.refresh();
    expect(store.getState().workspaceSync.issue).toBe("conflict");
    api.list.mockRejectedValueOnce(new WorkspaceRequestError(503));
    await sync.recover(true);
    expect(store.getState().workspaceSync.issue).toBe("load");
    await sync.recover(false);
    expect(api.data.get("team")?.name).toBe("Peer rename");
    expect(api.save).not.toHaveBeenCalled();
    expect(selectNamedWorkspaces(store.getState()).at(-1)?.name).toBe(
      "Peer rename",
    );
  });
  it("rejects malformed group references and inherited properties from the wire", async () => {
    const fetch = vi.spyOn(globalThis, "fetch");
    const api = sharedWorkspaceApi(
      "/",
      new AbortController().signal,
      "off:owner",
    );
    const malformed = entry();
    const group = malformed.layout.groups["chat:alpha"];
    if (!group) throw new Error("Missing fixture group");
    group.focusedLeafId = "not-in-tree";
    for (const item of [
      malformed,
      entry("bad", "Invalid", "__proto__"),
      entry("bad", "Invalid", "constructor"),
    ]) {
      fetch.mockResolvedValueOnce(
        new Response(JSON.stringify({ workspaces: [item] })),
      );
      await expect(api.list()).rejects.toThrow();
    }
  });
  it("uses only the current mount, rejects invalid catalogs, and handles conditional responses", async () => {
    window.history.replaceState(
      null,
      "",
      "/p/sample/?token=private#/workspace/test",
    );
    const fetch = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ workspaces: [entry()] }), {
          headers: { ETag: '"first"' },
        }),
      )
      .mockResolvedValueOnce(new Response(null, { status: 304 }))
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ workspaces: [entry(), entry()] })),
      );
    const api = sharedWorkspaceApi(
      "/p/sample/",
      new AbortController().signal,
      "on:user:a",
    );
    const a = await api.list();
    expect(a?.workspaces).toEqual([entry()]);
    expect(await api.list(a?.etag)).toBeNull();
    expect(fetch).toHaveBeenLastCalledWith(
      `${window.location.origin}/p/sample/v1/workspaces`,
      expect.objectContaining({
        headers: {
          "If-None-Match": '"first"',
          "x-refact-workspace-caller": "on:user:a",
        },
        redirect: "error",
        mode: "same-origin",
      }),
    );
    await expect(api.list()).rejects.toThrow();
    window.history.replaceState(null, "", "/p/other/");
    await expect(api.list()).rejects.toThrow();
    expect(fetch).toHaveBeenCalledTimes(3);
  });
});
