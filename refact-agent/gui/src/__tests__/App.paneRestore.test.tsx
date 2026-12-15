import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";

import { setUpStore } from "../app/store";
import { InnerApp } from "../features/App";
import { setBackendStatus } from "../features/Connection";
import type { PaneNode } from "../features/ChatPanes";
import type { TaskMeta } from "../services/refact/tasks";
import { selectFocusedWorkspaceChatId } from "../features/Workspace";
import { makeSurfaceKey } from "../features/Workspace/surfaceKey";
import {
  getProjectStorageNamespace,
  savePersistedActiveTab,
  savePersistedChatTabs,
  savePersistedTasksUIState,
  savePersistedWorkspace,
  setProjectStorageNamespace,
  setProjectStorageNamespaceFromProjectInfo,
} from "../utils/chatUiPersistence";
import { render, screen, waitFor } from "../utils/test-utils";
import {
  chatLinks,
  chatSessionAbort,
  chatSessionCommand,
  emptyTasks,
  goodTools,
  noCommandPreview,
  noCompletions,
  server,
} from "../utils/mockServer";
import { appBus, taskMeta } from "./appBusFixture";

vi.hoisted(() => {
  vi.resetModules();
});

vi.mock("../features/Chat/Chat", () => ({
  Chat: ({ chatId }: { chatId?: string }) => <section data-chat-id={chatId} />,
}));

vi.mock("../features/Tasks/TaskWorkspace", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    TaskWorkspace: ({ taskId }: { taskId: string }) =>
      React.createElement(
        "section",
        { "data-testid": "task-workspace" },
        taskId,
      ),
  };
});

vi.mock("../features/Buddy/BuddyHome", async () => {
  const React = await vi.importActual<typeof import("react")>("react");

  return {
    BuddyHome: () =>
      React.createElement("section", { "data-testid": "buddy-home" }, "Buddy"),
  };
});

const appHandlers = [
  goodTools,
  chatLinks,
  chatSessionCommand,
  chatSessionAbort,
  emptyTasks,
  noCommandPreview,
  noCompletions,
  http.get("*/v1/setup/status", () =>
    HttpResponse.json({
      configured: true,
      reasons: [],
      detail: {
        project_root: "/tmp/refact-test",
        has_agents_md: true,
        has_knowledge: true,
        has_trajectories: true,
      },
    }),
  ),
  http.get("*/v1/worktrees", () =>
    HttpResponse.json({
      project_hash: "test",
      source_workspace_root: "/tmp/refact-test",
      worktrees: [],
    }),
  ),
];

const baseConfig = {
  host: "vscode" as const,
  lspPort: 8001,
  apiKey: "test",
  themeProps: {},
};

const renderApp = (tasks: TaskMeta[] = []) => {
  const store = setUpStore({
    config: baseConfig,
    pages: [{ name: "history" }],
  });
  store.dispatch(setBackendStatus({ status: "online" }));
  appBus({ tasks }).start(store);

  const view = render(<InnerApp />, { store });

  return { ...view, store };
};

function twoPaneRoot(): PaneNode {
  const chatA = makeSurfaceKey("chat", "chat-a");
  const chatB = makeSurfaceKey("chat", "chat-b");

  return {
    kind: "split",
    id: "root:split:row",
    dir: "row",
    sizes: [0.35, 0.65],
    children: [
      {
        kind: "leaf",
        id: "left",
        tabIds: [chatA],
        activeTabId: chatA,
      },
      {
        kind: "leaf",
        id: "right",
        tabIds: [chatB],
        activeTabId: chatB,
      },
    ],
  };
}

afterEach(() => {
  vi.unstubAllGlobals();
  localStorage.clear();
  sessionStorage.clear();
  setProjectStorageNamespace(undefined);
});

describe("App workspace restore", () => {
  it("restores persisted workspace structure and reconciles current thread to the focused pane", async () => {
    server.use(...appHandlers);
    const chatA = makeSurfaceKey("chat", "chat-a");
    setProjectStorageNamespaceFromProjectInfo({
      workspaceRoots: ["/tmp/refact-test"],
      projectName: "refact-test",
    });
    const namespace = getProjectStorageNamespace();
    savePersistedChatTabs({
      openThreadIds: ["chat-a", "chat-b"],
      currentThreadId: "chat-a",
      tabs: [
        { id: "chat-a", title: "Chat A", mode: "agent" },
        { id: "chat-b", title: "Chat B", mode: "agent" },
      ],
    });
    savePersistedWorkspace({
      tabs: [chatA],
      activeTabId: chatA,
      groups: {
        [chatA]: { root: twoPaneRoot(), focusedLeafId: "right" },
      },
    });
    savePersistedActiveTab({ type: "chat", id: "chat-a" });
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(
      "refact:chat-ui:project-storage-namespace:v1",
      namespace ?? "",
    );

    const { store } = renderApp();

    await waitFor(() => {
      expect(selectFocusedWorkspaceChatId(store.getState())).toBe("chat-b");
      expect(store.getState().workspace.groups[chatA]?.focusedLeafId).toBe(
        "right",
      );
      expect(store.getState().workspace.groups[chatA]?.root).toEqual(
        twoPaneRoot(),
      );
      expect(store.getState().chat.current_thread_id).toBe("chat-b");
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
    });

    expect(store.getState().workspace.tabs).toEqual([chatA]);
  });

  it("prunes dangling workspace chats and degrades missing layouts to a single tab fallback", async () => {
    server.use(...appHandlers);
    const chatA = makeSurfaceKey("chat", "chat-a");
    const missingLeft = makeSurfaceKey("chat", "missing-left");
    const missingRight = makeSurfaceKey("chat", "missing-right");
    setProjectStorageNamespaceFromProjectInfo({
      workspaceRoots: ["/tmp/refact-test"],
      projectName: "refact-test",
    });
    const namespace = getProjectStorageNamespace();
    savePersistedChatTabs({
      openThreadIds: ["chat-a"],
      currentThreadId: "chat-a",
      tabs: [{ id: "chat-a", title: "Chat A", mode: "agent" }],
    });
    savePersistedWorkspace({
      tabs: [chatA, missingLeft],
      activeTabId: missingLeft,
      groups: {
        [chatA]: {
          root: {
            kind: "split",
            id: "root:split:row",
            dir: "row",
            sizes: [0.5, 0.5],
            children: [
              {
                kind: "leaf",
                id: "left",
                tabIds: [missingLeft],
                activeTabId: missingLeft,
              },
              {
                kind: "leaf",
                id: "right",
                tabIds: [missingRight],
                activeTabId: missingRight,
              },
            ],
          },
          focusedLeafId: "right",
        },
      },
    });
    savePersistedActiveTab({ type: "chat", id: "chat-a" });
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(
      "refact:chat-ui:project-storage-namespace:v1",
      namespace ?? "",
    );

    const { store } = renderApp();

    await waitFor(() => {
      expect(store.getState().chat.open_thread_ids).toEqual(["chat-a"]);
      expect(store.getState().workspace).toEqual({
        tabs: [chatA],
        activeTabId: chatA,
        groups: {
          [chatA]: {
            root: {
              kind: "leaf",
              id: "root",
              tabIds: [chatA],
              activeTabId: chatA,
            },
            focusedLeafId: "root",
          },
        },
        panelsForced: undefined,
        liveEditsByChat: undefined,
        liveEditsDefault: undefined,
        dock: { open: false, width: 280, section: "files" },
        drawer: { open: false, height: 220 },
      });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
    });
  });

  it("restores task navigation as an actual canonical pane surface", async () => {
    server.use(...appHandlers);
    const chatA = makeSurfaceKey("chat", "chat-a");
    setProjectStorageNamespaceFromProjectInfo({
      workspaceRoots: ["/tmp/refact-test"],
      projectName: "refact-test",
    });
    const namespace = getProjectStorageNamespace();
    savePersistedChatTabs({
      openThreadIds: ["chat-a"],
      currentThreadId: "chat-a",
      tabs: [{ id: "chat-a", title: "Chat A", mode: "agent" }],
    });
    savePersistedWorkspace({
      tabs: [chatA],
      activeTabId: chatA,
      groups: {},
    });
    savePersistedTasksUIState({
      openTasks: [
        {
          id: "task-a",
          name: "Task Alpha",
          plannerChats: [],
          activeChat: null,
        },
      ],
    });
    savePersistedActiveTab({ type: "task", taskId: "task-a" });
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(
      "refact:chat-ui:project-storage-namespace:v1",
      namespace ?? "",
    );

    const { store, user } = renderApp([taskMeta("task-a", "Task Alpha")]);

    await waitFor(() => {
      expect(store.getState().workspace).toEqual({
        tabs: [chatA],
        activeTabId: chatA,
        groups: {
          [chatA]: {
            root: {
              kind: "leaf",
              id: "root",
              tabIds: [chatA, "task:task-a"],
              activeTabId: "task:task-a",
            },
            focusedLeafId: "root",
          },
        },
        panelsForced: undefined,
        liveEditsByChat: undefined,
        liveEditsDefault: undefined,
        dock: { open: false, width: 280, section: "files" },
        drawer: { open: false, height: 220 },
      });
      expect(store.getState().tasksUI.openTasks).toEqual([
        {
          id: "task-a",
          name: "Task Alpha",
          plannerChats: [],
          activeChat: null,
        },
      ]);
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
    });
    expect(await screen.findByTestId("task-workspace")).toHaveTextContent(
      "task-a",
    );
    expect(
      screen.getByRole("tablist", { name: "Workspace tabs" }),
    ).toBeInTheDocument();
    expect(screen.getAllByRole("tablist")).toHaveLength(1);
    expect(screen.getByRole("tab", { name: /Task Alpha/ })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(screen.getByRole("tab", { name: /Task Alpha/ })).toBeInTheDocument();
    await user.click(screen.getByRole("tab", { name: /Chat A/ }));
    expect(
      await screen.findByRole("tablist", { name: "Workspace tabs" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /Chat A/ })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(store.getState().workspace.tabs).toEqual([chatA]);
    expect(store.getState().workspace.groups[chatA]?.root).toMatchObject({
      kind: "leaf",
      tabIds: [chatA, "task:task-a"],
      activeTabId: chatA,
    });
  });

  it("falls back when the persisted active chat or task no longer resolves", async () => {
    server.use(...appHandlers);
    const chatA = makeSurfaceKey("chat", "chat-a");
    setProjectStorageNamespaceFromProjectInfo({
      workspaceRoots: ["/tmp/refact-test"],
      projectName: "refact-test",
    });
    const namespace = getProjectStorageNamespace();
    savePersistedChatTabs({
      openThreadIds: ["chat-a"],
      currentThreadId: "chat-a",
      tabs: [{ id: "chat-a", title: "Chat A", mode: "agent" }],
    });
    savePersistedWorkspace({
      tabs: [chatA],
      activeTabId: chatA,
      groups: {},
    });
    savePersistedActiveTab({ type: "chat", id: "missing-chat" });
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(
      "refact:chat-ui:project-storage-namespace:v1",
      namespace ?? "",
    );

    const { store, unmount } = renderApp();

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
      expect(store.getState().workspace.tabs).toEqual([chatA]);
    });

    unmount();
    localStorage.clear();
    sessionStorage.clear();
    setProjectStorageNamespaceFromProjectInfo({
      workspaceRoots: ["/tmp/refact-test"],
      projectName: "refact-test",
    });
    const nextNamespace = getProjectStorageNamespace();
    savePersistedChatTabs({
      openThreadIds: ["chat-a"],
      currentThreadId: "chat-a",
      tabs: [{ id: "chat-a", title: "Chat A", mode: "agent" }],
    });
    savePersistedWorkspace({
      tabs: [chatA],
      activeTabId: chatA,
      groups: {},
    });
    savePersistedActiveTab({ type: "task", taskId: "missing-task" });
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(
      "refact:chat-ui:project-storage-namespace:v1",
      nextNamespace ?? "",
    );

    const { store: nextStore } = renderApp();

    await waitFor(() => {
      expect(nextStore.getState().pages.at(-1)).toEqual({ name: "history" });
      expect(nextStore.getState().workspace).toEqual({
        tabs: [chatA],
        activeTabId: chatA,
        groups: {
          [chatA]: {
            root: {
              kind: "leaf",
              id: "root",
              tabIds: [chatA],
              activeTabId: chatA,
            },
            focusedLeafId: "root",
          },
        },
        panelsForced: undefined,
        liveEditsByChat: undefined,
        liveEditsDefault: undefined,
        dock: { open: false, width: 280, section: "files" },
        drawer: { open: false, height: 220 },
      });
    });
  });
});
