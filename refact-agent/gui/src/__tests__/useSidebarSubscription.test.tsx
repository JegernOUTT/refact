import { renderHook, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../app/store";
import {
  startEventBus,
  stopEventBus,
  subscribeToBus,
} from "../services/refact/eventBus/store";
import { useSidebarSubscription } from "../hooks/useSidebarSubscription";
import { useLoadMoreHistory } from "../hooks/useLoadMoreHistory";
import { server } from "../utils/mockServer";
import { updateConfig } from "../features/Config/configSlice";
import {
  selectTaskBoard,
  selectTaskDetail,
  taskBoardInterest,
  taskDetailInterest,
} from "../services/refact/tasks";
import { coreBusFixture } from "./coreBusFixture";
import { inactiveBuddyStateFrame } from "../features/Buddy/__tests__/inactiveBuddyStateFrame";

const date = "2026-06-13T00:00:00Z";
const chat = {
  id: "chat-a",
  title: "First",
  updated_at: date,
  created_at: date,
  model: "model",
  mode: "AGENT",
};
const task = {
  id: "task-a",
  name: "Task A",
  status: "active",
  updated_at: date,
  created_at: date,
  cards_total: 1,
  cards_done: 0,
  cards_failed: 0,
  agents_active: 0,
};
const otherTask = { ...task, id: "task-b", name: "Task B" };
const list = (tasks = [task]) => ({ type: "snapshot", seq: 0, tasks });
const page = (trajectories = [chat], next_cursor: string | null = null) => ({
  trajectories,
  pagination: { next_cursor, total_count: 2, has_more: next_cursor !== null },
});
const roots = (root = "/workspace/project") => ({
  project_root: root,
  workspace_roots: [root],
});
let store: AppStore | undefined;
function sidebarBus(
  frames: NonNullable<Parameters<typeof coreBusFixture>[0]> = [],
) {
  return coreBusFixture([...frames, inactiveBuddyStateFrame]);
}

function mount(bus: ReturnType<typeof coreBusFixture>) {
  localStorage.setItem("refact-trajectories-migrated", "true");
  server.use(...bus.handlers);
  const testStore = setUpStore({
    config: {
      host: "web",
      lspPort: 8001,
      engineServed: true,
      apiKey: "key-a",
      themeProps: {},
    },
  });
  store = testStore;
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={testStore}>{children}</Provider>
  );
  const view = renderHook(
    () => {
      useSidebarSubscription();
      return useLoadMoreHistory();
    },
    { wrapper },
  );
  act(() => {
    testStore.dispatch(startEventBus());
  });
  return { ...view, store: testStore };
}

async function mountWithHistoryHead(
  bus: ReturnType<typeof coreBusFixture>,
  cursor: string,
) {
  const view = mount(bus);
  await waitFor(() =>
    expect(view.store.getState().eventBus.status).toBe("connected"),
  );
  bus.push({ topic: "history.list", payload: page([chat], cursor) });
  await waitFor(() => expect(view.result.current.hasMore).toBe(true));
  return view;
}

afterEach(() => {
  if (store)
    act(() => {
      store?.dispatch(stopEventBus());
    });
  store = undefined;
  localStorage.removeItem("refact-trajectories-migrated");
  vi.restoreAllMocks();
});

describe("Core sidebar bus projections", () => {
  it("retains authors on partial events and clears them on authoritative replacements", async () => {
    const alice = { id: "a", name: "Alice" };
    const bob = { id: "b", name: "Bob" };
    const first = { ...chat, authors: [alice] };
    const bus = sidebarBus([{ topic: "history.list", payload: page([first]) }]);
    const { store } = mount(bus);
    const current = () => store.getState().history.chats[chat.id];
    const update = (payload: Record<string, unknown>) =>
      bus.push({
        topic: "history.list",
        type: "delta",
        payload: { type: "updated", id: chat.id, ...payload },
      });
    await waitFor(() => expect(current().authors).toEqual([alice]));
    update({ title: "Renamed" });
    await waitFor(() => expect(current().title).toBe("Renamed"));
    expect(current().authors).toEqual([alice]);
    update({ authors: [alice, bob] });
    await waitFor(() => expect(current().authors).toEqual([alice, bob]));
    update({ authors: [] });
    await waitFor(() => expect(current().authors).toEqual([]));
    bus.push({ topic: "history.list", payload: page([first]) });
    await waitFor(() => expect(current().authors).toEqual([alice]));
    bus.push({ topic: "history.list", payload: page() });
    await waitFor(() => expect(current().authors).toBeUndefined());
  });

  it("re-requests cached projections when a config update resets the sidebar", async () => {
    const bus = sidebarBus([
      { topic: "tasks.list", payload: list() },
      { topic: "history.list", payload: page() },
      { topic: "workspace.roots", payload: roots() },
    ]);
    const { store } = mount(bus);
    const sections = () => store.getState().sidebar.sections;
    const settled = () =>
      waitFor(() => {
        expect(sections().workspace.status).toBe("ready");
        expect(sections().chats.status).toBe("ready");
        expect(sections().tasks.status).toBe("ready");
        expect(store.getState().history.isLoading).toBe(false);
        expect(store.getState().history.chats[chat.id].title).toBe("First");
      });
    await settled();

    act(() => {
      store.dispatch(updateConfig({ lspUrl: "http://127.0.0.1:8001/" }));
    });
    expect(sections().chats.status).toBe("loading");
    await settled();

    act(() => {
      store.dispatch(updateConfig({ lspPort: 8002 }));
    });
    expect(store.getState().history.isLoading).toBe(true);
    await settled();
  });

  it("independently folds history, workspace and tasks; replayed duplicates do not replace siblings", async () => {
    const bus = sidebarBus([
      { topic: "tasks.list", payload: list([task, otherTask]) },
      { topic: "history.list", payload: page() },
      { topic: "workspace.roots", payload: roots() },
    ]);
    const { store } = mount(bus);
    await waitFor(() =>
      expect(store.getState().sidebar.sections.workspace.status).toBe("ready"),
    );
    expect(store.getState().current_project.workspaceRoots).toEqual([
      "/workspace/project",
    ]);
    expect(store.getState().sidebar.sections.tasks.status).toBe("ready");
    expect(store.getState().history.chats[chat.id].title).toBe("First");
    bus.push({
      topic: "tasks.list",
      type: "delta",
      payload: { type: "task_created", task_id: task.id, meta: task, seq: 1 },
    });
    bus.push({
      topic: "tasks.list",
      type: "delta",
      payload: {
        type: "task_updated",
        task_id: otherTask.id,
        meta: { ...otherTask, name: "Updated" },
        seq: 2,
      },
    });
    bus.push({
      topic: "history.list",
      type: "delta",
      payload: { type: "updated", id: chat.id, title: "Renamed" },
    });
    await waitFor(() => {
      expect(store.getState().tasksUI.list?.map((t) => t.name)).toEqual([
        "Updated",
        "Task A",
      ]);
      expect(store.getState().history.chats[chat.id].title).toBe("Renamed");
    });
    bus.push({
      topic: "history.list",
      type: "delta",
      payload: { type: "deleted", id: chat.id },
    });
    bus.push({
      topic: "tasks.list",
      type: "delta",
      payload: { type: "task_deleted", task_id: task.id, seq: 3 },
    });
    await waitFor(() => {
      expect(store.getState().history.chats[chat.id]).toBeUndefined();
      expect(store.getState().tasksUI.list?.map((t) => t.id)).toEqual([
        otherTask.id,
      ]);
    });
    expect(bus.requests).toHaveLength(1);
  });

  it("subscribes to the literal cursor only on demand and appends without a legacy read", async () => {
    const historyGet = vi.fn(() => HttpResponse.json({}));
    server.use(http.get("*/v1/trajectories", historyGet));
    const cursor = "opaque-7-a_B";
    const older = { ...chat, id: "chat-older", title: "Older" };
    const bus = sidebarBus([
      { topic: "workspace.roots", payload: roots() },
      { topic: "history.list", variant: cursor, payload: page([older]) },
    ]);
    const { result, store } = await mountWithHistoryHead(bus, cursor);
    expect(
      bus.controls
        .flatMap((request) => request.replace ?? [])
        .some(
          ({ scope }) => scope.kind === "project" && scope.variant === cursor,
        ),
    ).toBe(false);
    act(() => {
      result.current.loadMore();
      result.current.loadMore();
    });
    await waitFor(() =>
      expect(store.getState().history.chats[older.id].title).toBe("Older"),
    );
    expect(Object.keys(store.getState().history.chats)).toEqual([
      chat.id,
      older.id,
    ]);
    expect(result.current.hasMore).toBe(false);
    expect(historyGet).not.toHaveBeenCalled();
    expect(bus.requests).toHaveLength(1);
  });

  it("does not append an older page after the history head was re-anchored", async () => {
    const cursor = "old-cursor";
    const bus = sidebarBus([
      { topic: "history.list", payload: page([chat], cursor) },
    ]);
    const { result, store } = mount(bus);
    await waitFor(() => expect(result.current.hasMore).toBe(true));
    act(() => result.current.loadMore());
    await waitFor(() =>
      expect(
        bus.controls
          .flatMap((request) => request.replace ?? [])
          .some(
            ({ scope }) => scope.kind === "project" && scope.variant === cursor,
          ),
      ).toBe(true),
    );
    const replacement = { ...chat, id: "replacement" };
    bus.push({ topic: "history.list", payload: page([replacement]) });
    bus.push({
      topic: "history.list",
      variant: cursor,
      payload: page([{ ...chat, id: "stale-old" }]),
    });
    await waitFor(() => expect(result.current.isLoading).toBe(false));
    expect(Object.keys(store.getState().history.chats)).toEqual([
      replacement.id,
    ]);
  });

  it("retries an unavailable cursor in place on the same stream", async () => {
    const cursor = "retry-cursor";
    const bus = sidebarBus();
    const { result, store } = await mountWithHistoryHead(bus, cursor);
    act(() => result.current.loadMore());
    await waitFor(() =>
      expect(
        bus.controls.some(
          (control) =>
            control.replace?.some(
              ({ scope }) =>
                scope.kind === "project" && scope.variant === cursor,
            ),
        ),
      ).toBe(true),
    );
    bus.push({
      topic: "history.list",
      variant: cursor,
      type: "unavailable",
      payload: { code: "unavailable" },
    });
    await waitFor(() =>
      expect(result.current.error).toBe("Failed to load more chats"),
    );
    act(() => result.current.retry());
    await waitFor(() =>
      expect(
        bus.controls.some(
          (control) =>
            control.reset?.some(
              ({ scope }) =>
                scope.kind === "project" && scope.variant === cursor,
            ),
        ),
      ).toBe(true),
    );
    const older = { ...chat, id: "after-retry" };
    bus.push({
      topic: "history.list",
      variant: cursor,
      payload: page([older]),
    });
    await waitFor(() =>
      expect(store.getState().history.chats[older.id]).toBeDefined(),
    );
    expect(bus.requests).toHaveLength(1);
  });

  it("fences stale cached state on auth changes", async () => {
    const bus = sidebarBus();
    const { store } = mount(bus);
    await waitFor(() => expect(bus.controls.length).toBeGreaterThan(0));
    bus.push({ topic: "history.list", payload: page() });
    bus.push({ topic: "tasks.list", payload: list() });
    await waitFor(() => expect(store.getState().tasksUI.list).toHaveLength(1));
    act(() => {
      store.dispatch(updateConfig({ apiKey: "key-b" }));
    });
    expect(store.getState().history.chats).toEqual({});
    expect(store.getState().tasksUI.list).toBeUndefined();
    await waitFor(() => expect(bus.requests).toHaveLength(2));
    expect(bus.requests[1].headers.get("authorization")).toBe("Bearer key-b");
  });

  it("keeps task board state scoped independently of tasks.list updates", async () => {
    let reads = 0;
    const board = { schema_version: 1, rev: 1, columns: [], cards: [] };
    server.use(
      http.get("*/v1/tasks/task-a/board", () => {
        reads++;
        return new HttpResponse(null, { status: 404 });
      }),
    );
    const bus = sidebarBus([
      { topic: "workspace.roots", payload: roots() },
      { topic: "tasks.list", payload: list() },
      { topic: "task.board", resource_id: task.id, payload: board },
    ]);
    const { store } = mount(bus);
    const unsubscribe = store.dispatch(
      subscribeToBus(taskBoardInterest(task.id), () => undefined),
    );
    try {
      await waitFor(() =>
        expect(selectTaskBoard(store.getState(), task.id)?.rev).toBe(1),
      );
      bus.push({
        topic: "tasks.list",
        payload: list([{ ...task, name: "New name" }]),
      });
      await waitFor(() =>
        expect(store.getState().tasksUI.list?.[0].name).toBe("New name"),
      );
      expect(selectTaskBoard(store.getState(), task.id)?.rev).toBe(1);
      bus.push({
        topic: "task.board",
        resource_id: task.id,
        type: "delta",
        payload: { ...board, rev: 2 },
      });
      await waitFor(() =>
        expect(selectTaskBoard(store.getState(), task.id)?.rev).toBe(2),
      );
      expect(reads).toBe(0);
    } finally {
      unsubscribe();
    }
  });

  it("keeps scoped task detail independent when tasks.list deltas and snapshots arrive", async () => {
    const detail = {
      meta: task,
      board_summary: {},
      planner_trajectories: [],
      agent_trajectories: [],
    };
    const detailGet = vi.fn(() => new HttpResponse(null, { status: 404 }));
    server.use(http.get("*/v1/tasks/task-a", detailGet));
    const bus = sidebarBus([
      { topic: "workspace.roots", payload: roots() },
      { topic: "tasks.list", payload: list() },
      { topic: "task.detail", resource_id: task.id, payload: detail },
    ]);
    const { store } = mount(bus);
    const unsubscribe = store.dispatch(
      subscribeToBus(taskDetailInterest(task.id), () => undefined),
    );
    try {
      await waitFor(() => {
        expect(store.getState().sidebar.sections.tasks.status).toBe("ready");
        expect(selectTaskDetail(store.getState(), task.id)).toEqual(detail);
      });
      const updated = { ...task, name: "Renamed task" };
      bus.push({
        topic: "tasks.list",
        type: "delta",
        payload: {
          seq: 1,
          type: "task_updated",
          task_id: task.id,
          meta: updated,
        },
      });
      await waitFor(() =>
        expect(store.getState().tasksUI.list).toEqual([updated]),
      );
      expect(selectTaskDetail(store.getState(), task.id)).toEqual(detail);
      bus.push({ topic: "tasks.list", payload: list([otherTask]) });
      await waitFor(() =>
        expect(store.getState().tasksUI.list).toEqual([otherTask]),
      );
      expect(selectTaskDetail(store.getState(), task.id)).toEqual(detail);
      bus.push({
        topic: "task.detail",
        resource_id: task.id,
        type: "delta",
        payload: { ...detail, meta: updated },
      });
      await waitFor(() =>
        expect(selectTaskDetail(store.getState(), task.id)?.meta).toEqual(
          updated,
        ),
      );
      expect(detailGet).not.toHaveBeenCalled();
      expect(bus.requests).toHaveLength(1);
    } finally {
      unsubscribe();
    }
  });

  it("forwards recoverable notifications after scope is known and deduplicates completion replays", async () => {
    const postMessage = vi.spyOn(window, "postMessage");
    const notice = {
      type: "task_done",
      chat_id: "chat",
      tool_call_id: "tool",
      summary: "Done",
    };
    const bus = sidebarBus([
      { topic: "notifications", payload: { notifications: [notice] } },
      { topic: "workspace.roots", payload: roots() },
    ]);
    mount(bus);
    const delivered = () =>
      postMessage.mock.calls.filter(
        ([message]) =>
          (message as { payload?: { summary?: string } }).payload?.summary ===
          "Done",
      ).length;
    await waitFor(() => expect(delivered()).toBe(1));
    bus.push({ topic: "notifications", type: "delta", payload: notice });
    bus.push({ topic: "history.list", payload: page() });
    await waitFor(() =>
      expect(store?.getState().history.chats[chat.id]).toBeDefined(),
    );
    expect(delivered()).toBe(1);
  });
});
