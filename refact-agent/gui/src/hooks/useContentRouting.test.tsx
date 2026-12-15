import { WorkspaceSurfaceRoutes } from "../features/Workspace/WorkspaceSurfaceRoutes";
import { setTaskActiveChat } from "../features/Tasks/tasksSlice";
import { act } from "react-dom/test-utils";
import { sidebarSectionSnapshotReceived } from "../features/Sidebar/sidebarSlice";
import React from "react";
import { Provider } from "react-redux";
import { fireEvent, renderHook, waitFor } from "@testing-library/react";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  onTestFinished,
  vi,
} from "vitest";
import { http, HttpResponse } from "msw";
import { coreBusFixture } from "../__tests__/coreBusFixture";
import { setUpStore } from "../app/store";
import {
  createChatWithId,
  newOrdinaryChat,
  switchToThread,
} from "../features/Chat/Thread";
import {
  adoptFreshChat,
  replaceDraftSettings,
} from "../features/Chat/Thread/draftSettings";
import { setCurrentProjectInfo } from "../features/Chat/currentProject";
import { change, push } from "../features/Pages/pagesSlice";
import { updateConfig } from "../features/Config/configSlice";
import {
  createWorkspace,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
  switchWorkspace,
} from "../features/Workspace/namedWorkspaces";
import {
  sharedWorkspacesReceived,
  workspaceSyncChanged,
} from "../features/Workspace/sharedWorkspaceStatus";
import { useWorkspaceShortcuts } from "../features/Workspace/useWorkspaceShortcuts";
import {
  openTab,
  setActiveTab,
  showBrowserTabForChat,
  selectFocusedWorkspaceSurfaceKey,
} from "../features/Workspace/workspaceSlice";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import type { TaskBoard, TaskDetailProjection } from "../services/refact/tasks";
import { openLocalWorkspace } from "../utils/contentRoutes";
import { server } from "../utils/mockServer";
import { useContentRouting } from "./useContentRouting";
import type { NavigationOutcome } from "./useInternalNavigation";

const forced = vi.hoisted(() => ({
  outcome: null as NavigationOutcome | null,
  calls: 0,
}));
vi.mock("./useInternalNavigation", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("./useInternalNavigation")>();
  const redux = await import("react-redux");
  const pages = await import("../features/Pages/pagesSlice");
  return {
    ...actual,
    useInternalNavigation: (
      options: Parameters<typeof actual.useInternalNavigation>[0],
    ) => {
      const navigation = actual.useInternalNavigation(options);
      const store = redux.useStore();
      const outcome = forced.outcome;
      if (!outcome) return navigation;
      const run = () => {
        forced.calls += 1;
        if (outcome === "superseded")
          store.dispatch(pages.change({ name: "chat" }));
        return Promise.resolve(outcome);
      };
      return {
        ...navigation,
        navigate: () => run().then((result) => result === "opened"),
        navigateWithOutcome: run,
      };
    },
  };
});

function setup(
  ready = true,
  restored = true,
  host: "web" | "vscode" = "web",
  filesPanel = true,
  bus?: ReturnType<typeof coreBusFixture>,
  options?: {
    store?: ReturnType<typeof setUpStore>;
    openWorkspace?: Parameters<typeof useContentRouting>[2];
  },
) {
  const store = options?.store ?? setUpStore();
  store.dispatch(updateConfig({ host, capabilities: { filesPanel } }));
  if (bus) {
    server.use(...bus.handlers);
    store.dispatch(updateConfig({ engineServed: true }));
    store.dispatch(startEventBus());
    onTestFinished(() => {
      store.dispatch(stopEventBus());
      bus.close();
    });
  }
  store.dispatch(change({ name: "history" }));
  store.dispatch(
    sidebarSectionSnapshotReceived({ section: "workspace", status: "ready" }),
  );
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={store}>
      <WorkspaceSurfaceRoutes>{children}</WorkspaceSurfaceRoutes>
    </Provider>
  );
  const hook = renderHook(
    ({ ready, restored }) => {
      useWorkspaceShortcuts();
      return useContentRouting(ready, restored, options?.openWorkspace);
    },
    { wrapper, initialProps: { ready, restored } },
  );
  return { ...hook, store };
}
function visit(hash: string) {
  window.history.pushState(null, "", `${window.location.pathname}${hash}`);
  window.dispatchEvent(new PopStateEvent("popstate"));
}

function seedWorkspace(store: ReturnType<typeof setUpStore>, saved = true) {
  const current = store.getState().workspace;
  store.dispatch(
    sharedWorkspacesReceived({
      workspace: {
        ...current,
        catalog: {
          activeId: "default",
          activeName: "Default",
          activeIndex: 0,
          inactive: [
            {
              id: "review",
              name: "Review",
              layout: { tabs: [], groups: {}, activeTabId: null },
            },
          ],
        },
      },
      chats: [],
      removed: [],
    }),
  );
  store.dispatch(
    workspaceSyncChanged({
      enabled: true,
      savedIds: saved ? ["default", "review"] : ["default"],
    }),
  );
}
beforeEach(() => window.history.replaceState(null, "", "/"));
afterEach(() => {
  forced.outcome = null;
  forced.calls = 0;
  vi.useRealTimers();
});

describe("useContentRouting", () => {
  it("returns to the preceding chat with one Back after a draft is sent", async () => {
    server.use(
      http.get("*/v1/trajectories/first", () =>
        HttpResponse.json({ id: "first", title: "First chat" }),
      ),
    );
    const { store, result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => {
      store.dispatch(createChatWithId({ id: "first" }));
      store.dispatch(change({ name: "chat" }));
    });
    await waitFor(() => expect(window.location.hash).toBe("#/chat/first"));
    act(() => {
      store.dispatch(newOrdinaryChat());
    });
    const draftId = store.getState().chat.current_thread_id;
    expect(draftId).toMatch(/^draft:/);
    expect(window.location.hash).toBe("");
    act(() => {
      store.dispatch(
        replaceDraftSettings({
          chatId: draftId,
          draft: { seed: {}, creating: "create" },
        }),
      );
      store.dispatch(
        adoptFreshChat({
          draftId,
          chatId: "second",
          creationId: "create",
          revision: "1",
        }),
      );
    });
    expect(store.getState().chat.current_thread_id).toBe("second");
    await waitFor(() => expect(window.location.hash).toBe("#/chat/second"));
    act(() => window.history.back());
    await waitFor(() => expect(window.location.hash).toBe("#/chat/first"));
    act(() => {
      window.dispatchEvent(new PopStateEvent("popstate"));
    });
    await waitFor(() =>
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "chat:first",
      ),
    );
  });

  it.each(["app:standalone:local", "browser:preview"])(
    "does not replay the previous chat after focusing %s and changing project",
    async (key) => {
      const { store, result } = setup();
      await waitFor(() => expect(result.current.pending).toBe(false));
      act(() => {
        store.dispatch(createChatWithId({ id: "previous" }));
        store.dispatch(change({ name: "chat" }));
      });
      await waitFor(() => expect(window.location.hash).toBe("#/chat/previous"));
      act(() => {
        if (key === "browser:preview") {
          store.dispatch(
            showBrowserTabForChat({ chatId: "previous", tabId: "preview" }),
          );
          store.dispatch(setActiveTab(key));
        } else store.dispatch(openTab(key));
      });
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(key);
      expect.soft(window.location.hash).toBe("");
      forced.outcome = "busy";
      act(() => {
        store.dispatch(setCurrentProjectInfo({ name: "other" }));
      });
      await waitFor(() => expect(result.current.pending).toBe(false));
      expect(forced.calls).toBe(0);
      expect(result.current.error).toBeNull();
    },
  );

  it.each(["project", "endpoint"])(
    "does not carry a pending file link into another %s",
    async (kind) => {
      const store = setUpStore();
      store.dispatch(setCurrentProjectInfo({ name: "first" }));
      window.history.replaceState(null, "", "/#/file/%2Ffirst%2Fprivate.ts");
      const { result } = setup(true, true, "web", false, undefined, { store });
      await waitFor(() =>
        expect(result.current.error).toContain("files cannot be opened"),
      );
      act(() => {
        if (kind === "project")
          store.dispatch(setCurrentProjectInfo({ name: "second" }));
        else
          store.dispatch(
            updateConfig({
              dev: false,
              engineServed: false,
              lspUrl: "http://127.0.0.1:37241",
            }),
          );
        store.dispatch(updateConfig({ capabilities: { filesPanel: true } }));
      });
      await waitFor(() => expect(result.current.pending).toBe(false));
      expect(store.getState().workspace.tabs).toHaveLength(0);
      expect(window.location.hash).toBe("#/dashboard");
    },
  );

  it("does not replay a workspace link after selecting Default and switching projects", async () => {
    const store = setUpStore();
    seedWorkspace(store);
    window.history.replaceState(null, "", "/#/workspace/review");
    const openWorkspace = vi.fn((id: string) => {
      store.dispatch(switchWorkspace(id));
      store.dispatch(change({ name: "chat" }));
      return Promise.resolve(true);
    });
    const { result } = setup(true, true, "web", true, undefined, {
      store,
      openWorkspace,
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(selectActiveWorkspaceId(store.getState())).toBe("review");
    act(() => store.dispatch(openLocalWorkspace("default")));
    await waitFor(() => expect(window.location.hash).toBe(""));
    act(() => {
      store.dispatch(setCurrentProjectInfo({ name: "other" }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(openWorkspace.mock.calls.map(([id]) => id)).toEqual(["review"]);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(window.location.hash).toBe("");
  });
  it("retains the workspace URI through a failed list until retry succeeds", async () => {
    const store = setUpStore();
    seedWorkspace(store);
    window.history.replaceState(null, "", "/p/test/#/workspace/review");
    let first = true;
    const openWorkspace = vi.fn((id: string) => {
      if (first) {
        first = false;
        store.dispatch(
          workspaceSyncChanged({ enabled: true, savedIds: [], issue: "load" }),
        );
        return Promise.resolve(false);
      }
      store.dispatch(switchWorkspace(id));
      store.dispatch(push({ name: "chat" }));
      return Promise.resolve(true);
    });
    const { result } = setup(true, true, "web", true, undefined, {
      store,
      openWorkspace,
    });
    await waitFor(() =>
      expect(store.getState().workspaceSync.issue).toBe("load"),
    );
    expect(window.location.hash).toBe("#/workspace/review");
    expect(result.current.error).toBeNull();
    act(() => seedWorkspace(store));
    await waitFor(() =>
      expect(selectActiveWorkspaceId(store.getState())).toBe("review"),
    );
    expect(window.location.hash).toBe("#/workspace/review");
    expect(openWorkspace).toHaveBeenCalledTimes(2);
  });

  it("opens a cold workspace link after readiness and drops the bootstrap query", async () => {
    window.history.replaceState(
      null,
      "",
      "/p/project-a/?token=secret&apiKey=private#/workspace/review",
    );
    const store = setUpStore();
    const openWorkspace = vi.fn((id: string, cancelled: () => boolean) => {
      if (cancelled()) return Promise.resolve(false);
      seedWorkspace(store);
      store.dispatch(switchWorkspace(id));
      store.dispatch(push({ name: "chat" }));
      return Promise.resolve(true);
    });
    const { result, rerender } = setup(false, false, "web", true, undefined, {
      store,
      openWorkspace,
    });
    expect(result.current.hasInitialTarget).toBe(true);
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(openWorkspace).not.toHaveBeenCalled();
    rerender({ ready: true, restored: true });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
    expect(openWorkspace).toHaveBeenCalledExactlyOnceWith(
      "review",
      expect.any(Function),
    );
    expect(selectActiveWorkspaceId(store.getState())).toBe("review");
    expect(window.location.pathname).toBe("/p/project-a/");
    expect(window.location.search).toBe("");
    expect(window.location.hash).toBe("#/workspace/review");
    expect(store.getState().workspace.activeTabId).toMatch(/^chat:draft:/);
  });

  it("rejects a legacy Default URL without opening a workspace or keeping its query", async () => {
    const store = setUpStore();
    seedWorkspace(store);
    store.dispatch(switchWorkspace("review"));
    const openWorkspace = vi.fn().mockResolvedValue(true);
    window.history.replaceState(
      null,
      "",
      "/p/test/?token=secret#/workspace/%64efault",
    );
    const { result } = setup(true, true, "web", true, undefined, {
      store,
      openWorkspace,
    });
    await waitFor(() =>
      expect(result.current.error).toContain("not recognised"),
    );
    expect(selectActiveWorkspaceId(store.getState())).toBe("review");
    expect(openWorkspace).not.toHaveBeenCalled();
    expect(window.location.hash).toBe("#/dashboard");
    expect(window.location.search).toBe("");
  });

  it.each(["unknown", "review"])(
    "does not create or activate %s if the opener denies access",
    async (id) => {
      const store = setUpStore();
      seedWorkspace(store, false);
      const openWorkspace = vi.fn().mockResolvedValue(false);
      window.history.replaceState(
        null,
        "",
        `/p/project-a/?token=secret#/workspace/${id}`,
      );
      const { result } = setup(true, true, "web", true, undefined, {
        store,
        openWorkspace,
      });
      const before = store.getState().workspace;
      await waitFor(() =>
        expect(result.current.error).toContain(
          "it is not saved or you do not have access to it",
        ),
      );
      expect(openWorkspace).toHaveBeenCalledExactlyOnceWith(
        id,
        expect.any(Function),
      );
      expect(store.getState().workspace).toBe(before);
      expect(
        selectNamedWorkspaces(store.getState()).map((item) => item.id),
      ).toEqual(["default", "review"]);
      expect(store.getState().pages.at(-1)?.name).toBe("history");
      expect(window.location.hash).toBe("#/dashboard");
      expect(window.location.search).toBe("");
    },
  );

  it.each(["", "#/file/%2Fworkspace%2Fmine.ts"])(
    "restores private Default (%s) on Back and the named workspace on Forward",
    async (hash) => {
      const store = setUpStore();
      seedWorkspace(store);
      const openWorkspace = vi.fn((id: string, cancelled: () => boolean) => {
        if (cancelled()) return Promise.resolve(false);
        store.dispatch(switchWorkspace(id));
        if (store.getState().pages.at(-1)?.name !== "chat")
          store.dispatch(push({ name: "chat" }));
        return Promise.resolve(true);
      });
      const { result } = setup(true, true, "web", true, undefined, {
        store,
        openWorkspace,
      });
      await waitFor(() => expect(result.current.pending).toBe(false));
      act(() => {
        store.dispatch(openLocalWorkspace("default"));
        if (hash) store.dispatch(openTab("file:/workspace/mine.ts"));
      });
      await waitFor(() => expect(window.location.hash).toBe(hash));
      const personalState: unknown = window.history.state;
      const personal = selectFocusedWorkspaceSurfaceKey(store.getState());
      expect(personal).toMatch(hash ? /^file:/ : /^chat:draft:/);
      fireEvent.keyDown(window, { key: "2", altKey: true });
      expect(selectActiveWorkspaceId(store.getState())).toBe("review");
      await waitFor(() =>
        expect(window.location.hash).toBe("#/workspace/review"),
      );
      const entryCount = window.history.length;
      act(() => {
        store.dispatch(createChatWithId({ id: "first-chat" }));
        store.dispatch(createChatWithId({ id: "second-chat" }));
        store.dispatch(switchToThread({ id: "first-chat" }));
      });
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "chat:first-chat",
      );
      expect(window.location.hash).toBe("#/workspace/review");
      expect(window.history.length).toBe(entryCount);
      act(() => window.history.back());
      await waitFor(() => expect(window.location.hash).toBe(hash));
      act(() => {
        const event = new PopStateEvent("popstate");
        Object.defineProperty(event, "state", { value: personalState });
        window.dispatchEvent(event);
      });
      await waitFor(() =>
        expect(selectActiveWorkspaceId(store.getState())).toBe("default"),
      );
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(personal);
      expect(store.getState().pages.at(-1)?.name).toBe("chat");
      act(() => window.history.forward());
      await waitFor(() =>
        expect(window.location.hash).toBe("#/workspace/review"),
      );
      act(() => {
        window.dispatchEvent(new PopStateEvent("popstate"));
      });
      await waitFor(() =>
        expect(selectActiveWorkspaceId(store.getState())).toBe("review"),
      );
      await waitFor(() => expect(result.current.pending).toBe(false));
      expect(window.location.hash).toBe("#/workspace/review");
      act(() => visit("#/file/%2Fworkspace%2Flinked.ts"));
      await waitFor(() => expect(result.current.pending).toBe(false));
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "file:/workspace/linked.ts",
      );
      expect(window.location.hash).toBe("#/file/%2Fworkspace%2Flinked.ts");
      fireEvent.keyDown(window, { key: "2", altKey: true });
      await waitFor(() =>
        expect(window.location.hash).toBe("#/workspace/review"),
      );
      expect(openWorkspace).toHaveBeenCalledTimes(1);
      expect(openWorkspace).toHaveBeenCalledWith(
        "review",
        expect.any(Function),
      );
    },
  );

  it("does not enqueue an intermediate content entry while a copied workspace saves", async () => {
    const store = setUpStore();
    seedWorkspace(store);
    const { result } = setup(true, true, "web", true, undefined, { store });
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => {
      store.dispatch(openLocalWorkspace("default"));
      store.dispatch(openTab("file:/workspace/review.ts"));
    });
    await waitFor(() =>
      expect(window.location.hash).toBe("#/file/%2Fworkspace%2Freview.ts"),
    );
    const count = window.history.length;
    const copy = createWorkspace({ name: "Copy", copy: true });
    act(() => {
      store.dispatch(openLocalWorkspace(copy));
    });
    expect(window.location.hash).toBe("#/file/%2Fworkspace%2Freview.ts");
    expect(window.history.length).toBe(count);
    act(() => {
      store.dispatch(
        workspaceSyncChanged({
          enabled: true,
          savedIds: ["default", "review", copy.payload.id],
        }),
      );
    });
    await waitFor(() =>
      expect(window.location.hash).toBe(`#/workspace/${copy.payload.id}`),
    );
    expect(window.history.length).toBe(count + 1);
  });

  it("uses the focused content route for local-only Default without awaiting a save", async () => {
    const store = setUpStore();
    seedWorkspace(store);
    store.dispatch(
      workspaceSyncChanged({
        enabled: true,
        savedIds: ["review"],
        defaultUnavailable: true,
      }),
    );
    const { result } = setup(true, true, "web", true, undefined, { store });
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => {
      store.dispatch(openLocalWorkspace("review"));
    });
    await waitFor(() =>
      expect(window.location.hash).toBe("#/workspace/review"),
    );
    act(() => {
      store.dispatch(openLocalWorkspace("default"));
      store.dispatch(openTab("file:/workspace/default.ts"));
    });
    await waitFor(() =>
      expect(window.location.hash).toBe("#/file/%2Fworkspace%2Fdefault.ts"),
    );
  });

  it("does not wait on a superseded workspace open before handling the newer address", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const store = setUpStore();
    seedWorkspace(store);
    const openWorkspace = vi.fn(
      async (id: string, cancelled: () => boolean) => {
        await held;
        if (cancelled()) return false;
        store.dispatch(switchWorkspace(id));
        store.dispatch(push({ name: "chat" }));
        return true;
      },
    );
    window.history.replaceState(null, "", "/#/workspace/review");
    const { result } = setup(true, true, "web", true, undefined, {
      store,
      openWorkspace,
    });
    await waitFor(() => expect(openWorkspace).toHaveBeenCalledTimes(1));
    act(() => visit("#/settings/privacy"));
    await waitFor(() => expect(result.current.pending).toBe(false));
    await act(() => {
      release();
      return held;
    });
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
    expect(result.current.error).toBeNull();
    expect(window.location.hash).toBe("#/settings/privacy");
  });

  it.each([
    "#/sign-in",
    "#/invite/test-code",
    "#/reset/test-code",
    "#/share/test-code",
  ])("leaves %s to its dedicated route owner", async (hash) => {
    window.history.replaceState(null, "", `/p/project-a/${hash}`);
    const { result, store } = setup();
    await act(async () => Promise.resolve());
    expect(result.current.hasInitialTarget).toBe(false);
    expect(result.current.pending).toBe(false);
    expect(result.current.error).toBeNull();
    expect(store.getState().pages.at(-1)?.name).toBe("history");
    expect(window.location.hash).toBe(hash);
  });

  it("waits for readiness then opens a direct page without pushing a duplicate", async () => {
    window.history.replaceState(null, "", "/?token=secret#/settings/privacy");
    const { result, rerender, store } = setup(false, false);
    expect(store.getState().pages.at(-1)?.name).toBe("history");
    rerender({ ready: true, restored: true });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
    expect(window.location.hash).toBe("#/settings/privacy");
    expect(window.location.search).toBe("");
  });
  it("keeps a chat opened from Home when the workspace reconnects", async () => {
    window.history.replaceState(null, "", "/#/settings/privacy");
    const { result, store, rerender } = setup();
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("privacy settings"),
    );
    act(() => visit("#/dashboard"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("history"),
    );
    act(() => {
      store.dispatch(createChatWithId({ id: "mine" }));
      store.dispatch(change({ name: "chat" }));
    });
    await waitFor(() => expect(window.location.hash).toBe("#/chat/mine"));
    rerender({ ready: false, restored: true });
    rerender({ ready: true, restored: true });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(store.getState().pages.at(-1)?.name).toBe("chat");
    expect(window.location.hash).toBe("#/chat/mine");
    act(() => visit("#/dashboard"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("history"),
    );
  });
  it("settles routing when an in-flight project switch is reversed", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let requests = 0;
    server.use(
      http.get("*/v1/trajectories/linked", async () => {
        if (++requests === 2) await held;
        return HttpResponse.json({ id: "linked", title: "Linked" });
      }),
    );
    window.history.replaceState(null, "", "/#/chat/linked");
    const { store, result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(store.getState().chat.current_thread_id).toBe("linked");
    const original = store.getState().current_project;
    act(() => {
      store.dispatch(change({ name: "history" }));
      store.dispatch(setCurrentProjectInfo({ name: "other" }));
    });
    await waitFor(() => expect(requests).toBe(2));
    expect(result.current.pending).toBe(true);
    act(() => {
      store.dispatch(setCurrentProjectInfo(original));
      store.dispatch(change({ name: "chat" }));
      release();
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
    act(() => {
      store.dispatch(change({ name: "history" }));
    });
    await waitFor(() => expect(window.location.hash).toBe("#/dashboard"));
  });
  it("tracks focus, restores Back/Forward destinations and preserves unrelated tabs", async () => {
    const { result, store } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => {
      store.dispatch(openTab("file:/workspace/a.ts"));
      store.dispatch(change({ name: "chat" }));
    });
    await waitFor(() =>
      expect(window.location.hash).toBe("#/file/%2Fworkspace%2Fa.ts"),
    );
    act(() => visit("#/settings/privacy"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("privacy settings"),
    );
    act(() => visit("#/file/%2Fworkspace%2Fa.ts"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("chat"),
    );
    expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
      "file:/workspace/a.ts",
    );
    expect(store.getState().workspace.tabs).not.toHaveLength(0);
  });
  it("uses validated metadata for legacy chat and fails safely on unavailable targets", async () => {
    server.use(
      http.get("*/v1/trajectories/linked", () =>
        HttpResponse.json({
          id: "linked",
          title: "Linked",
          model: "test",
          mode: "agent",
        }),
      ),
    );
    window.history.replaceState(null, "", "/?chat=linked&token=secret");
    const { store, result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(store.getState().chat.current_thread_id).toBe("linked");
    expect(window.location.href).not.toContain("secret");
    act(() => visit("#/app/absent"));
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toContain("unavailable");
    expect(store.getState().chat.current_thread_id).toBe("linked");
  });
  it("cancels held metadata when browser navigation changes destination", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let started = false;
    server.use(
      http.get("*/v1/trajectories/slow", async () => {
        started = true;
        await held;
        return HttpResponse.json({ id: "slow", title: "Slow" });
      }),
    );
    window.history.replaceState(null, "", "/#/chat/slow");
    const { result, store } = setup();
    await waitFor(() => expect(started).toBe(true));
    act(() => visit("#/settings/privacy"));
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => release());
    expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
    expect(window.location.hash).toBe("#/settings/privacy");
  });
  it("preserves task planner identity through surface routing and subsequent chat selections", async () => {
    const date = "2026-01-01T00:00:00Z";
    const bus = coreBusFixture([
      {
        topic: "task.detail",
        resource_id: "task-1",
        payload: {
          meta: {
            id: "task-1",
            name: "Task",
            status: "active",
            created_at: date,
            updated_at: date,
            cards_total: 0,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 0,
          },
          board_summary: {},
          planner_trajectories: ["planner-1", "planner-2"].map((id) => ({
            id,
            title: "Planner",
            mode: "TASK_PLANNER",
            created_at: date,
            updated_at: date,
          })),
          agent_trajectories: [],
        } satisfies TaskDetailProjection,
      },
      {
        topic: "task.board",
        resource_id: "task-1",
        payload: {
          schema_version: 1,
          rev: 1,
          cards: [],
          columns: [],
        } satisfies TaskBoard,
      },
    ]);
    server.use(
      http.get("*/v1/trajectories/:id", ({ params }) =>
        HttpResponse.json({
          id: params.id,
          title: "Planner",
          model: "test",
          mode: "task_planner",
          task_meta: { task_id: "task-1", role: "planner" },
        }),
      ),
    );
    window.history.replaceState(null, "", "/#/chat/planner-1");
    const { result, store } = setup(true, true, "web", true, bus);
    await waitFor(() => expect(result.current.pending).toBe(false));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("chat"),
    );
    expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
      "task:task-1",
    );
    expect(window.location.hash).toBe("#/chat/planner-1");
    act(() => {
      store.dispatch(
        setTaskActiveChat({
          taskId: "task-1",
          activeChat: { type: "planner", chatId: "planner-2" },
        }),
      );
    });
    await waitFor(() => expect(window.location.hash).toBe("#/chat/planner-2"));
    act(() => visit("#/task/task-1"));
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(window.location.hash).toBe("#/task/task-1");
  });

  it("reports an unrecognised address once and cleans it", async () => {
    window.history.replaceState(null, "", "/#/nonsense/route");
    const { result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBe(
      "The address was not recognised as a content link.",
    );
    expect(window.location.hash).not.toContain("nonsense");
  });

  it("names a failed chat link with the navigation reason and does not retry it", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/trajectories/:id", () => {
        requests += 1;
        return HttpResponse.json(
          { detail: "trajectory not found" },
          { status: 404 },
        );
      }),
    );
    window.history.replaceState(null, "", "/#/chat/abcdef0123456789");
    const { result, store } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    await waitFor(() =>
      expect(result.current.error).toBe(
        "Chat abcdef01… could not be opened: trajectory not found.",
      ),
    );
    expect(window.location.hash).not.toContain("abcdef0123456789");
    expect(requests).toBe(1);
    act(() => result.current.dismissError());
    expect(result.current.error).toBeNull();
    act(() => {
      store.dispatch(updateConfig({ capabilities: { filesPanel: false } }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
    expect(requests).toBe(1);
    expect(window.location.hash).not.toContain("abcdef0123456789");
  });

  it("dismiss leaves a clean address and Back does not re-show the failure", async () => {
    const { result, store } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => visit("#/settings/privacy"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("privacy settings"),
    );
    act(() => visit("#/file/relative.ts"));
    await waitFor(() =>
      expect(result.current.error).toBe(
        "File relative.ts could not be opened: the path is not a valid absolute path.",
      ),
    );
    expect(window.location.hash).toBe("#/settings/privacy");
    act(() => result.current.dismissError());
    expect(result.current.error).toBeNull();
    expect(window.location.hash).toBe("#/settings/privacy");
    act(() => visit("#/settings/shell"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("shell settings"),
    );
    act(() => window.history.back());
    await waitFor(() =>
      expect(window.location.hash).toBe("#/settings/privacy"),
    );
    act(() => {
      window.dispatchEvent(new PopStateEvent("popstate"));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
    expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
  });

  it("keeps unrelated query parameters when a hash link fails", async () => {
    server.use(
      http.get("*/v1/trajectories/:id", () =>
        HttpResponse.json({ detail: "trajectory not found" }, { status: 404 }),
      ),
    );
    window.history.replaceState(
      null,
      "",
      "/?project=alpha&chat=other#/chat/abcdef0123456789",
    );
    const { result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    await waitFor(() => expect(result.current.error).not.toBeNull());
    expect(window.location.hash).not.toContain("abcdef0123456789");
    expect(window.location.search).toBe("?project=alpha&chat=other");
  });

  it("removes only the failing chat parameter from the query", async () => {
    server.use(
      http.get("*/v1/trajectories/:id", () =>
        HttpResponse.json({ detail: "trajectory not found" }, { status: 404 }),
      ),
    );
    window.history.replaceState(
      null,
      "",
      "/?project=alpha&chat=abcdef0123456789&view=wide",
    );
    const { result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    await waitFor(() => expect(result.current.error).not.toBeNull());
    expect(window.location.search).toBe("?project=alpha&view=wide");
    expect(window.location.href).not.toContain("abcdef0123456789");
  });

  it("opens a first-load file link once the files capability arrives", async () => {
    window.history.replaceState(null, "", "/#/file/%2Fworkspace%2Fa.ts");
    const { result, store } = setup(true, true, "web", false);
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBe(
      "File a.ts could not be opened: files cannot be opened in this workspace.",
    );
    act(() => {
      store.dispatch(updateConfig({ capabilities: { filesPanel: true } }));
    });
    await waitFor(() => expect(result.current.error).toBeNull());
    await waitFor(() =>
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "file:/workspace/a.ts",
      ),
    );
    expect(window.location.hash).toBe("#/file/%2Fworkspace%2Fa.ts");
  });

  it("does not retry a file link that failed for another reason", async () => {
    window.history.replaceState(null, "", "/#/file/relative.ts");
    const { result, store } = setup(true, true, "web", false);
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toContain("not a valid absolute path");
    act(() => result.current.dismissError());
    act(() => {
      store.dispatch(updateConfig({ capabilities: { filesPanel: true } }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
    expect(store.getState().workspace.tabs).toHaveLength(0);
  });

  it("shows no card when the user navigates while a chat link is loading", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let started = false;
    let requests = 0;
    server.use(
      http.get("*/v1/trajectories/slow", async () => {
        started = true;
        requests += 1;
        await held;
        return HttpResponse.json({ id: "slow", title: "Slow" });
      }),
    );
    window.history.replaceState(null, "", "/#/chat/slow");
    const { result, store } = setup();
    await waitFor(() => expect(started).toBe(true));
    act(() => {
      store.dispatch(change({ name: "chat" }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => release());
    expect(result.current.error).toBeNull();
    expect(store.getState().pages.at(-1)?.name).toBe("chat");
    expect(requests).toBe(1);
  });

  it("records a superseded chat link as handled and never re-runs it", async () => {
    const { result, store } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    forced.outcome = "superseded";
    act(() => visit("#/chat/abcdef0123456789"));
    await waitFor(() => expect(forced.calls).toBe(1));
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => {
      store.dispatch(updateConfig({ capabilities: { filesPanel: false } }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    expect(forced.calls).toBe(1);
    expect(result.current.error).toBeNull();
  });

  it("shows no card when another navigation is already in flight", async () => {
    forced.outcome = "busy";
    window.history.replaceState(null, "", "/#/chat/abcdef0123456789");
    const { result } = setup();
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(result.current.error).toBeNull();
  });

  it.each([
    [
      "navigates inside the app",
      (env: ReturnType<typeof setup>) =>
        env.store.dispatch(change({ name: "chat" })),
    ],
    [
      "dismisses the card",
      (env: ReturnType<typeof setup>) => env.result.current.dismissError(),
    ],
    [
      "waits past the time limit",
      () => {
        vi.advanceTimersByTime(10_000);
      },
    ],
  ])(
    "stops waiting for the files capability when the user %s",
    async (_case, interrupt) => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      window.history.replaceState(null, "", "/#/file/%2Fworkspace%2Fa.ts");
      const env = setup(true, true, "web", false);
      await waitFor(() => expect(env.result.current.pending).toBe(false));
      expect(env.result.current.error).toContain("files cannot be opened");
      act(() => interrupt(env));
      act(() => {
        env.store.dispatch(
          updateConfig({ capabilities: { filesPanel: true } }),
        );
      });
      await waitFor(() => expect(env.result.current.pending).toBe(false));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(50);
      });
      expect(env.store.getState().workspace.tabs).toHaveLength(0);
      expect(window.location.hash).not.toContain("workspace");
    },
  );

  it("stops waiting for the files capability when a newer address is applied", async () => {
    window.history.replaceState(null, "", "/#/file/%2Fworkspace%2Fa.ts");
    const { result, store } = setup(true, true, "web", false);
    await waitFor(() => expect(result.current.pending).toBe(false));
    act(() => visit("#/settings/privacy"));
    await waitFor(() =>
      expect(store.getState().pages.at(-1)?.name).toBe("privacy settings"),
    );
    act(() => {
      store.dispatch(updateConfig({ capabilities: { filesPanel: true } }));
    });
    await waitFor(() => expect(result.current.pending).toBe(false));
    expect(store.getState().workspace.tabs).toHaveLength(0);
    expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
  });

  it("keeps the query string byte for byte when a hash link fails", async () => {
    window.history.replaceState(
      null,
      "",
      "/?q=a%20b&flag&chat=keep#/file/relative.ts",
    );
    const { result } = setup();
    await waitFor(() => expect(result.current.error).not.toBeNull());
    expect(window.location.search).toBe("?q=a%20b&flag&chat=keep");
  });

  it("keeps the spelling of other parameters when removing a failing chat", async () => {
    server.use(
      http.get("*/v1/trajectories/:id", () =>
        HttpResponse.json({ detail: "trajectory not found" }, { status: 404 }),
      ),
    );
    window.history.replaceState(
      null,
      "",
      "/?q=a%20b&&flag&chat=abcdef0123456789&x=1+2&",
    );
    const { result } = setup();
    await waitFor(() => expect(result.current.error).not.toBeNull());
    expect(window.location.search).toBe("?q=a%20b&&flag&x=1+2&");
  });

  it("never reads or writes web routes in IDE hosts", async () => {
    window.history.replaceState(null, "", "/#/settings/privacy");
    const { store, result } = setup(true, true, "vscode");
    await act(async () => {
      await Promise.resolve();
    });
    expect(result.current.hasInitialTarget).toBe(false);
    expect(store.getState().pages.at(-1)?.name).toBe("history");
  });
});
