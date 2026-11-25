import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import { appBus, taskMeta } from "../__tests__/appBusFixture";
import { setUpStore } from "../app/store";
import type { TaskMeta } from "../services/refact/tasks";
import { setBackendStatus } from "./Connection";
import { InnerApp } from "./App";
import { selectFocusedWorkspaceSurfaceKey } from "./Workspace/workspaceSlice";
import { makeSurfaceKey } from "./Workspace/surfaceKey";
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
  goodTools,
  noCommandPreview,
  noCompletions,
  server,
} from "../utils/mockServer";

vi.mock("./Tasks/TaskWorkspace", async () => {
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

vi.mock("./Buddy/BuddyHome", async () => {
  const React = await vi.importActual<typeof import("react")>("react");

  return {
    BuddyHome: () =>
      React.createElement("section", { "data-testid": "buddy-home" }, "Buddy"),
  };
});

const PROJECT_STORAGE_NAMESPACE_SESSION_KEY =
  "refact:chat-ui:project-storage-namespace:v1";

function activeTabStorageKey(namespace: string) {
  return `refact:project:${namespace}:refact:chat-ui:active-tab:v1`;
}

function writePersistedActiveTab(
  namespace: string,
  activeTab: Parameters<typeof savePersistedActiveTab>[0],
) {
  localStorage.setItem(
    activeTabStorageKey(namespace),
    JSON.stringify({ version: 1, activeTab, updatedAt: Date.now() }),
  );
}

const baseConfig = {
  host: "vscode" as const,
  lspPort: 8001,
  apiKey: "test",
  themeProps: {},
};

const appHandlers = [
  goodTools,
  chatLinks,
  chatSessionCommand,
  chatSessionAbort,

  noCommandPreview,
  noCompletions,
  http.get("*/v1/setup/status", () =>
    HttpResponse.json({
      configured: true,
      reasons: [],
      detail: {
        project_root: "/tmp/project-a",
        has_agents_md: true,
        has_knowledge: true,
        has_trajectories: true,
      },
    }),
  ),
  http.get("*/v1/worktrees", () =>
    HttpResponse.json({
      project_hash: "test",
      source_workspace_root: "/tmp/project-a",
      worktrees: [],
    }),
  ),
];

function namespaceFor(projectName: string, workspaceRoot: string) {
  setProjectStorageNamespaceFromProjectInfo({
    workspaceRoots: [workspaceRoot],
    projectName,
  });
  const namespace = getProjectStorageNamespace();
  if (!namespace) throw new Error(`missing namespace for ${projectName}`);
  return namespace;
}

function saveProjectAState() {
  const chatA = makeSurfaceKey("chat", "chat-a");
  const namespace = namespaceFor("project-a", "/tmp/project-a");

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
  savePersistedActiveTab({ type: "chat", id: "chat-a" });

  return namespace;
}

function saveProjectBState() {
  const chatB = makeSurfaceKey("chat", "chat-b");
  const namespace = namespaceFor("project-b", "/tmp/project-b");

  savePersistedChatTabs({
    openThreadIds: ["chat-b"],
    currentThreadId: "chat-b",
    tabs: [{ id: "chat-b", title: "Chat B", mode: "agent" }],
  });
  savePersistedWorkspace({
    tabs: [chatB],
    activeTabId: chatB,
    groups: {},
  });
  savePersistedTasksUIState({
    openTasks: [
      {
        id: "task-b",
        name: "Task B",
        plannerChats: [],
        activeChat: null,
      },
    ],
  });
  savePersistedActiveTab({ type: "task", taskId: "task-b" });

  return namespace;
}

function renderApp() {
  const store = setUpStore({
    config: baseConfig,
    pages: [{ name: "history" }],
  });
  store.dispatch(setBackendStatus({ status: "online" }));
  const roots = ["/tmp/project-a"];
  const tasks: TaskMeta[] = [];
  const bus = appBus({ roots, tasks });
  bus.start(store);

  const view = render(<InnerApp />, { store });

  async function switchProject(
    workspaceRoots: string[],
    taskList: TaskMeta[] = [],
  ) {
    await waitFor(() => {
      expect(store.getState().sidebar.sections.workspace.status).toBe("ready");
      expect(store.getState().sidebar.sections.tasks.status).toBe("ready");
    });

    act(() => {
      roots.splice(0, roots.length, ...workspaceRoots);
      tasks.splice(0, tasks.length, ...taskList);
      bus.push({
        topic: "workspace.roots",
        payload: { workspace_roots: roots, project_root: null },
      });
    });

    await waitFor(() => {
      expect(store.getState().current_project.workspaceRoots).toEqual(
        workspaceRoots,
      );
      expect(store.getState().tasksUI.list).toEqual(taskList);
    });
  }

  return { ...view, store, switchProject };
}

afterEach(() => {
  vi.unstubAllGlobals();
  localStorage.clear();
  sessionStorage.clear();
  setProjectStorageNamespace(undefined);
});

describe("App active tab restore", () => {
  it("resets active-tab restore refs when the project namespace changes", async () => {
    server.use(...appHandlers);
    const namespaceA = saveProjectAState();
    saveProjectBState();
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(PROJECT_STORAGE_NAMESPACE_SESSION_KEY, namespaceA);

    const { store, switchProject } = renderApp();

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
    });

    await switchProject(["/tmp/project-b"], [taskMeta("task-b", "Task B")]);

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "task:task-b",
      );
    });
    expect(await screen.findByTestId("task-workspace")).toHaveTextContent(
      "task-b",
    );
    expect(getProjectStorageNamespace()).not.toBe(namespaceA);
  });

  it("resets active-tab restore refs after untrusted transition to a different project", async () => {
    server.use(...appHandlers);
    const namespaceA = saveProjectAState();
    const namespaceB = saveProjectBState();
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(PROJECT_STORAGE_NAMESPACE_SESSION_KEY, namespaceA);

    const { store, switchProject } = renderApp();

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
    });

    await switchProject([]);

    await waitFor(() => {
      expect(store.getState().chat.open_thread_ids).toEqual([]);
    });

    await switchProject(["/tmp/project-b"], [taskMeta("task-b", "Task B")]);

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "task:task-b",
      );
    });
    expect(await screen.findByTestId("task-workspace")).toHaveTextContent(
      "task-b",
    );
    expect(getProjectStorageNamespace()).toBe(namespaceB);
  });

  it("preserves active-tab restore refs after untrusted transition to the same project", async () => {
    server.use(...appHandlers);
    const namespaceA = saveProjectAState();
    setProjectStorageNamespace(undefined);
    sessionStorage.setItem(PROJECT_STORAGE_NAMESPACE_SESSION_KEY, namespaceA);

    const { store, switchProject } = renderApp();

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
    });

    writePersistedActiveTab(namespaceA, { type: "buddy" });

    await switchProject([]);

    await waitFor(() => {
      expect(store.getState().chat.open_thread_ids).toEqual([]);
    });

    await switchProject(["/tmp/project-a"]);

    await waitFor(() => {
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
      expect(store.getState().chat.current_thread_id).toBe("chat-a");
    });
    expect(screen.queryByTestId("buddy-home")).toBeNull();
    expect(getProjectStorageNamespace()).toBe(namespaceA);
  });
});
