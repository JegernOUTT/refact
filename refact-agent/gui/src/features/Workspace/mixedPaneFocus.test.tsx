import { describe, expect, it, onTestFinished, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import { setUpStore } from "../../app/store";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { createChatWithId, switchToThread } from "../Chat/Thread";
import { useThreadId } from "../Chat/Thread/ChatThreadContext";
import { openTask, setTaskActiveChat } from "../Tasks/tasksSlice";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type {
  TaskBoard,
  TaskDetailProjection,
} from "../../services/refact/tasks";
import {
  saveTaskWorkspaceTab,
  setProjectStorageNamespace,
} from "../../utils/chatUiPersistence";
import { GroupSplitView } from "./GroupSplitView";
import {
  focusPane,
  setPaneActive,
  selectFocusedWorkspaceChatId,
} from "./workspaceSlice";

vi.hoisted(() => {
  vi.resetModules();
});

vi.mock("../Chat/Chat", () => ({
  Chat: function ChatProbe() {
    const chatId = useThreadId();
    return <div data-testid={`chat-probe-${chatId}`}>{chatId}</div>;
  },
}));
vi.mock("../Chat", async () => ({ Chat: (await import("../Chat/Chat")).Chat }));
vi.mock("../Dashboard/hooks/useDashboardLayout", () => ({
  useDashboardLayout: () => "wide",
}));

describe("mixed Task and Chat pane focus convergence", () => {
  it("does not borrow a page Task chat when the focused Task has no open UI", () => {
    const store = setUpStore();
    const state = store.getState();
    expect(
      selectFocusedWorkspaceChatId({
        ...state,
        pages: [{ name: "task workspace", taskId: "page-task" }],
        tasksUI: {
          openTasks: [
            {
              id: "page-task",
              plannerChats: [],
              activeChat: { chatId: "page-chat" },
            },
          ],
        },
        workspace: {
          ...state.workspace,
          tabs: ["task:missing"],
          activeTabId: "task:missing",
          groups: {
            "task:missing": {
              focusedLeafId: "missing",
              root: {
                kind: "leaf",
                id: "missing",
                tabIds: ["task:missing"],
                activeTabId: "task:missing",
              },
            },
          },
        },
      }),
    ).toBeNull();
  });
  it("lets only the focused active Task synchronize and restores its selected chat on remount", async () => {
    localStorage.clear();
    sessionStorage.clear();
    setProjectStorageNamespace(undefined);
    const taskIds = ["a", "b"];
    const date = "2026-01-01T00:00:00Z";
    for (const id of taskIds) saveTaskWorkspaceTab(id, "chat");
    const bus = coreBusFixture([
      ...taskIds.flatMap((id) => [
        {
          topic: "task.detail" as const,
          resource_id: id,
          payload: {
            meta: {
              id,
              name: `Task ${id}`,
              status: "active",
              created_at: date,
              updated_at: date,
              cards_total: 1,
              cards_done: 0,
              cards_failed: 0,
              agents_active: 1,
              base_branch: "main",
            },
            board_summary: {},
            planner_trajectories: [],
            agent_trajectories: [
              {
                id: `agent-${id}`,
                title: "Stored agent",
                mode: "TASK_AGENT",
                created_at: date,
                updated_at: date,
              },
            ],
          } satisfies TaskDetailProjection,
        },
        {
          topic: "task.board" as const,
          resource_id: id,
          payload: {
            schema_version: 1,
            rev: 1,
            columns: [{ id: "doing", title: "Doing" }],
            cards: [
              {
                id: `card-${id}`,
                title: `Card ${id}`,
                column: "doing",
                priority: "P1",
                depends_on: [],
                instructions: "",
                assignee: "agent",
                agent_chat_id: `agent-${id}`,
                status_updates: [],
                final_report: null,
                created_at: date,
                started_at: date,
                completed_at: null,
                target_files: [],
              },
            ],
          } satisfies TaskBoard,
        },
      ]),
      {
        topic: "workspace.worktrees",
        payload: {
          list: {
            project_hash: "project-test",
            source_workspace_root: "/repo",
            source_current_branch: "main",
            worktrees: [],
          },
          summary: {},
        },
      },
      {
        topic: "catalog.modes",
        payload: { schema_version: 1, sections: { modes: { modes: [] } } },
      },
    ]);
    server.use(
      ...bus.handlers,
      http.get("*/v1/trajectories/:id", ({ params }) =>
        HttpResponse.json({
          id: String(params.id),
          title: "Stored agent",
          model: "",
          mode: "TASK_AGENT",
          messages: [],
          created_at: date,
          updated_at: date,
        }),
      ),
    );
    const initialStore = setUpStore({
      config: {
        host: "web",
        lspPort: 8001,
        apiKey: null,
        themeProps: {},
        engineServed: true,
      },
    });
    initialStore.dispatch(
      createChatWithId({ id: "regular", title: "Regular chat" }),
    );
    initialStore.dispatch(
      createChatWithId({ id: "hidden-control", title: "Hidden control" }),
    );
    for (const id of taskIds) {
      initialStore.dispatch(openTask({ id, name: `Task ${id}` }));
      initialStore.dispatch(
        setTaskActiveChat({
          taskId: id,
          activeChat: {
            type: "agent",
            cardId: `card-${id}`,
            chatId: `agent-${id}`,
          },
        }),
      );
    }
    const initial = initialStore.getState();
    const store = setUpStore({
      ...initial,
      workspace: {
        ...initial.workspace,
        tabs: ["task:a"],
        activeTabId: "task:a",
        groups: {
          "task:a": {
            focusedLeafId: "a",
            root: {
              kind: "split",
              id: "split",
              dir: "row",
              sizes: [1 / 3, 1 / 3, 1 / 3],
              children: [
                {
                  kind: "leaf",
                  id: "a",
                  tabIds: ["task:a"],
                  activeTabId: "task:a",
                },
                {
                  kind: "leaf",
                  id: "b",
                  tabIds: ["task:b", "chat:hidden-control"],
                  activeTabId: "task:b",
                },
                {
                  kind: "leaf",
                  id: "chat",
                  tabIds: ["chat:regular"],
                  activeTabId: "chat:regular",
                },
              ],
            },
          },
        },
      },
    });
    const tabId = store.getState().workspace.activeTabId;
    if (!tabId) throw new Error("Missing mixed workspace root");
    store.dispatch(startEventBus());
    onTestFinished(() => {
      store.dispatch(stopEventBus());
      bus.close();
    });
    const dispatch = vi.spyOn(store, "dispatch");
    const switches = () =>
      dispatch.mock.calls.filter(
        ([action]) =>
          typeof action === "object" &&
          "type" in action &&
          action.type === switchToThread.type,
      );
    const { unmount } = render(<GroupSplitView tabId={tabId} />, { store });
    async function settles(id: string) {
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe(id),
      );
      const count = switches().length;
      for (let turn = 0; turn < 3; turn++) {
        await act(async () => {
          await new Promise((resolve) => setTimeout(resolve, 20));
        });
        expect(store.getState().chat.current_thread_id).toBe(id);
        expect(switches()).toHaveLength(count);
      }
      expect(count).toBeLessThanOrEqual(8);
    }
    await waitFor(() => {
      expect(store.getState().chat.threads["agent-a"]).toBeDefined();
      expect(store.getState().chat.threads["agent-b"]).toBeDefined();
    });
    await settles("agent-a");
    const taskA = screen.getByLabelText("Workspace pane a");
    const taskB = screen.getByLabelText("Workspace pane b");
    fireEvent.mouseDown(within(taskA).getByRole("tab", { name: "Chat" }));
    fireEvent.click(within(taskA).getByRole("tab", { name: "Chat" }));
    fireEvent.mouseDown(within(taskB).getByRole("tab", { name: "Chat" }));
    fireEvent.click(within(taskB).getByRole("tab", { name: "Chat" }));
    expect(within(taskA).getByTestId("chat-probe-agent-a")).toBeVisible();
    expect(within(taskB).getByTestId("chat-probe-agent-b")).toBeVisible();
    act(() => {
      store.dispatch(focusPane({ tabId, leafId: "b" }));
    });
    await settles("agent-b");
    act(() => {
      store.dispatch(focusPane({ tabId, leafId: "chat" }));
    });
    await settles("regular");
    expect(within(taskA).getByTestId("chat-probe-agent-a")).toBeVisible();
    expect(within(taskB).getByTestId("chat-probe-agent-b")).toBeVisible();
    act(() => {
      store.dispatch(
        setPaneActive({
          tabId,
          leafId: "b",
          surfaceKey: "chat:hidden-control",
        }),
      );
    });
    await settles("hidden-control");
    expect(within(taskB).getByLabelText("Task b")).not.toBeVisible();
    expect(
      within(taskB).queryByTestId("chat-probe-agent-b"),
    ).not.toBeInTheDocument();
    expect(within(taskA).getByTestId("chat-probe-agent-a")).toBeVisible();
    expect(
      within(taskB).getByTestId("chat-probe-hidden-control"),
    ).toBeVisible();
    act(() => {
      store.dispatch(
        setPaneActive({ tabId, leafId: "b", surfaceKey: "task:b" }),
      );
    });
    await settles("agent-b");
    expect(within(taskB).getByRole("tab", { name: "Chat" })).toHaveAttribute(
      "data-state",
      "active",
    );
    expect(within(taskB).getByTestId("chat-probe-agent-b")).toBeVisible();
    expect(
      within(taskB).queryByTestId("chat-probe-hidden-control"),
    ).not.toBeInTheDocument();
    const before = switches().length;
    act(() => {
      store.dispatch(switchToThread({ id: "regular", openTab: false }));
    });
    await settles("agent-b");
    expect(switches().length - before).toBe(2);
    expect(
      store.getState().tasksUI.openTasks.map((task) => task.activeChat?.chatId),
    ).toEqual(["agent-a", "agent-b"]);
    unmount();
    dispatch.mockRestore();
  });
});
