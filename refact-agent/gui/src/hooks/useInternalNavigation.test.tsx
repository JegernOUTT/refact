import React from "react";
import { renderHook, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../app/store";
import {
  agentDisclosureDenied,
  agentRecoveryRequested,
  agentRosterSnapshotReceived,
  selectAgentRosterSource,
} from "../features/AgentsPanel/agentsPanelSlice";
import { updateConfig } from "../features/Config/configSlice";
import { server } from "../utils/mockServer";
import { setEventBusAccount } from "../services/refact/eventBus/account";
import { trajectoriesApi } from "../services/refact/trajectories";
import type { BackgroundAgentSummary } from "../services/refact";
import { type TaskMeta, type TaskBoard } from "../services/refact/tasks";
import {
  busProjectionReceived,
  eventBusSlice,
  startEventBus,
  stopEventBus,
} from "../services/refact/eventBus/store";
import { topicKeyId } from "../services/refact/eventBus/protocol";
import { taskBusFixture } from "../features/Tasks/taskBusFixture";
import { push } from "../features/Pages/pagesSlice";
import { setProjectStorageNamespace } from "../utils/chatUiPersistence";
import {
  INTERNAL_NAVIGATION_TIMEOUT_MS,
  useInternalNavigation,
} from "./useInternalNavigation";

const metadata = {
  id: "child",
  title: "Linked child",
  model: "test",
  mode: "AGENT",
  parent_id: "pane-parent",
  root_chat_id: "pane-root",
  link_type: "subagent",
};

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

type LocalTaskContext = {
  task: TaskMeta;
  board: TaskBoard;
  plannerChats: { id: string }[];
  pendingPlannerIds?: ReadonlySet<string>;
  deletedPlannerIds?: ReadonlySet<string>;
};
const taskStores: ReturnType<typeof setUpStore>[] = [];
function setup(
  localTaskChatContext?: LocalTaskContext,
  bus?: ReturnType<typeof taskBusFixture>,
) {
  const store = bus
    ? setUpStore({
        config: {
          host: "web",
          lspPort: 8001,
          engineServed: true,
          apiKey: null,
          themeProps: {},
        },
      })
    : setUpStore();
  if (bus) {
    server.use(...bus.handlers);
    taskStores.push(store);
    store.dispatch(startEventBus());
  }
  if (localTaskChatContext) {
    store.dispatch(
      eventBusSlice.actions.helloReceived({
        kind: "worker",
        instance_id: "worker-test",
        project_id: "project-test",
      }),
    );
    publishTaskProjection(
      store,
      "task.detail",
      detail(localTaskChatContext.task, localTaskChatContext.plannerChats),
    );
    publishTaskProjection(store, "task.board", localTaskChatContext.board);
  }
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  return {
    store,
    ...renderHook(
      ({ scope, context }) =>
        useInternalNavigation({ scope, localTaskChatContext: context }),
      {
        wrapper,
        initialProps: { scope: "source", context: localTaskChatContext },
      },
    ),
  };
}

afterEach(() => {
  for (const store of taskStores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
  setEventBusAccount(null);
  setProjectStorageNamespace(undefined);
});

function localContext() {
  const task: TaskMeta = {
    id: "task-1",
    name: "Task",
    status: "active",
    created_at: "",
    updated_at: "",
    cards_total: 0,
    cards_done: 0,
    cards_failed: 0,
    agents_active: 0,
  };
  const board: TaskBoard = {
    schema_version: 1,
    rev: 1,
    columns: [],
    cards: [],
    owner_chat_id: "child",
  };
  return { task, board, plannerChats: [{ id: "child" }] };
}

function detail(
  meta = localContext().task,
  planners = localContext().plannerChats,
) {
  return {
    meta,
    board_summary: {},
    planner_trajectories: planners,
    agent_trajectories: [],
  };
}

function publishTaskProjection(
  store: ReturnType<typeof setUpStore>,
  topic: "task.detail" | "task.board",
  payload: unknown,
) {
  const key = {
    topic,
    scope: {
      kind: "project" as const,
      project_id: "project-test",
      resource_id: "task-1",
    },
  };
  store.dispatch(
    busProjectionReceived({
      id: topicKeyId(key),
      projection: {
        ready: true,
        frame: {
          ...key,
          v: 1,
          epoch: "test",
          seq: "1",
          subscription_revision: 1,
          type: "snapshot",
          payload,
        },
      },
    }),
  );
}

function taskNavigationBus({
  board = localContext().board,
  planners = localContext().plannerChats,
  beforeBoard,
}: {
  board?: TaskBoard;
  planners?: { id: string }[];
  beforeBoard?: () => Promise<void>;
} = {}) {
  return taskBusFixture(({ topic, scope }) => {
    if (scope.kind !== "project" || scope.resource_id !== "task-1") return;
    if (topic === "task.detail")
      return {
        topic,
        resource_id: "task-1",
        payload: detail(localContext().task, planners),
      };
    if (topic === "task.board") {
      const frame = { topic, resource_id: "task-1", payload: board };
      return beforeBoard ? beforeBoard().then(() => frame) : frame;
    }
  });
}

describe("useInternalNavigation local task chats", () => {
  it.each(["pending", "deleted"])(
    "preserves the %s planner policy with a newer empty saved list",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const pendingPlannerIds = new Set(["child"]);
      const deletedPlannerIds = new Set<string>();
      const { store, result } = setup({
        ...localContext(),
        pendingPlannerIds,
        deletedPlannerIds,
      });
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigateLocalTaskChat("child", "task-1");
      });
      await started.promise;
      await act(async () => {
        publishTaskProjection(
          store,
          "task.detail",
          detail(localContext().task, []),
        );
        if (change === "deleted") deletedPlannerIds.add("child");
        response.resolve();
        expect(await navigation).toBe(change === "pending");
      });
      expect(Boolean(store.getState().chat.threads.child)).toBe(
        change === "pending",
      );
    },
  );

  it.each(["planner", "owner"])(
    "rejects stale %s membership from bus projection without a context render",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const context = localContext();
      const { store, result } = setup(context);
      const source = store.getState().chat.current_thread_id;
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigateLocalTaskChat(
          "child",
          "task-1",
          undefined,
          change === "owner",
        );
      });
      await started.promise;
      await act(async () => {
        if (change === "planner") {
          publishTaskProjection(
            store,
            "task.detail",
            detail(localContext().task, []),
          );
        } else {
          publishTaskProjection(store, "task.board", {
            ...context.board,
            owner_chat_id: "other",
          });
        }
        response.resolve();
        expect(await navigation).toBe(false);
      });
      expect(result.current.error).toContain("not a current planner or agent");
      expect(store.getState().chat.current_thread_id).toBe(source);
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it.each(["incomplete", "unknown", "generic"])(
    "keeps generic validation and feedback for %s context",
    async (kind) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const bus = taskNavigationBus();
      const context = localContext();
      if (kind === "unknown") context.plannerChats = [];
      const { result } = setup(
        kind === "incomplete" ? undefined : context,
        bus,
      );
      let navigation!: Promise<boolean>;
      act(() => {
        navigation =
          kind === "generic"
            ? result.current.navigate("refact://chat/child", {
                taskId: "task-1",
              })
            : result.current.navigateLocalTaskChat("child", "task-1");
      });
      await started.promise;
      expect(result.current.showProgress).toBe(true);
      await act(async () => {
        response.resolve();
        expect(await navigation).toBe(true);
      });
      expect(
        bus.controls
          .flatMap((control) => control.replace ?? [])
          .map(({ topic }) => topic),
      ).toContain("task.board");
    },
  );

  it("rejects an agent moved to a different card while metadata is held", async () => {
    const started = deferred();
    const response = deferred();
    server.use(
      http.get("*/v1/trajectories/child", async () => {
        started.resolve();
        await response.promise;
        return HttpResponse.json(metadata);
      }),
    );
    const context = localContext();
    context.plannerChats = [];
    const card: TaskBoard["cards"][number] = {
      id: "T-1",
      title: "Agent",
      column: "doing",
      priority: "P1",
      depends_on: [],
      instructions: "",
      assignee: null,
      agent_chat_id: "child",
      status_updates: [],
      final_report: null,
      created_at: "",
      started_at: null,
      completed_at: null,
      target_files: [],
    };
    context.board.cards = [card];
    const { result, store } = setup(context);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigateLocalTaskChat(
        "child",
        "task-1",
        "T-1",
      );
    });
    await started.promise;
    expect(result.current.showProgress).toBe(false);
    act(() => {
      vi.advanceTimersByTime(400);
    });
    expect(result.current.showProgress).toBe(true);
    publishTaskProjection(store, "task.board", {
      ...context.board,
      cards: [{ ...card, id: "T-2" }],
    });
    await act(async () => {
      response.resolve();
      expect(await navigation).toBe(false);
    });
    expect(result.current.showProgress).toBe(false);
    expect(result.current.error).toContain("not a current planner or agent");
    expect(store.getState().chat.threads.child).toBeUndefined();
  });

  it.each(["planner removed", "owner changed", "context lost"])(
    "rechecks latest loaded membership after metadata: %s",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const context = localContext();
      const { store, result, rerender } = setup(context);
      const source = store.getState().chat.current_thread_id;
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigateLocalTaskChat(
          "child",
          "task-1",
          undefined,
          true,
        );
      });
      await started.promise;
      expect(result.current.pending).toBe(true);
      expect(result.current.showProgress).toBe(false);
      if (change === "context lost")
        rerender({ scope: "source", context: undefined });
      else if (change === "planner removed")
        publishTaskProjection(store, "task.detail", detail(context.task, []));
      else
        publishTaskProjection(store, "task.board", {
          ...context.board,
          owner_chat_id: "other",
        });
      await act(async () => {
        response.resolve();
        expect(await navigation).toBe(false);
      });
      expect(result.current.error).toContain("not a current planner or agent");
      expect(store.getState().chat.current_thread_id).toBe(source);
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it.each(["missing", "denied", "id", "task", "role", "card"])(
    "retains source on %s metadata",
    async (failure) => {
      const context = localContext();
      if (failure === "card") {
        context.plannerChats = [];
        context.board.cards = [
          {
            id: "T-1",
            agent_chat_id: "child",
            title: "Agent",
            column: "doing",
            priority: "P1",
            depends_on: [],
            instructions: "",
            assignee: null,
            status_updates: [],
            final_report: null,
            created_at: "",
            started_at: null,
            completed_at: null,
            target_files: [],
          },
        ];
      }
      server.use(
        http.get("*/v1/trajectories/child", () => {
          if (failure === "missing" || failure === "denied")
            return HttpResponse.json(
              { detail: "Unavailable" },
              { status: failure === "missing" ? 404 : 403 },
            );
          return HttpResponse.json({
            ...metadata,
            id: failure === "id" ? "wrong" : "child",
            task_meta: {
              task_id: failure === "task" ? "other-task" : "task-1",
              role:
                failure === "role" || failure === "card" ? "agents" : "planner",
              card_id: "wrong-card",
            },
          });
        }),
      );
      const { store, result } = setup(context);
      const source = store.getState().chat.current_thread_id;
      await act(async () => {
        expect(
          await result.current.navigateLocalTaskChat("child", "task-1"),
        ).toBe(false);
      });
      expect(result.current.error).toMatch(/Could not open link/);
      expect(result.current.pending).toBe(false);
      expect(store.getState().chat.current_thread_id).toBe(source);
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it.each(["endpoint", "scope", "source", "project", "timeout"])(
    "cancels held local metadata on %s",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const context = localContext();
      const { store, result, rerender } = setup(context);
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigateLocalTaskChat("child", "task-1");
      });
      await started.promise;
      act(() => {
        vi.advanceTimersByTime(350);
      });
      expect(result.current.showProgress).toBe(true);
      if (change === "scope") rerender({ scope: "other", context });
      await act(async () => {
        if (change === "endpoint")
          store.dispatch(updateConfig({ lspUrl: "http://other:9000" }));
        if (change === "source") store.dispatch(push({ name: "history" }));
        if (change === "project") {
          setProjectStorageNamespace("other-project");
          store.dispatch(updateConfig({ dev: true }));
        }
        if (change === "timeout")
          await vi.advanceTimersByTimeAsync(
            INTERNAL_NAVIGATION_TIMEOUT_MS - 350,
          );
        expect(await navigation).toBe(false);
      });
      expect(result.current.pending).toBe(false);
      expect(result.current.showProgress).toBe(false);
      if (change === "timeout")
        expect(result.current.error).toMatch(/timed out/);
      await act(async () => {
        response.resolve();
        await response.promise;
      });
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );
});

describe("useInternalNavigation direct agents", () => {
  const setRoster = (
    store: ReturnType<typeof setUpStore>,
    chatId: string,
    agents: BackgroundAgentSummary[],
  ) => {
    store.dispatch(updateConfig({ dev: true }));
    store.dispatch(
      agentRosterSnapshotReceived({
        source: selectAgentRosterSource(store.getState()),
        chatId,
        agents,
      }),
    );
  };
  const agent = {
    agent_id: "known-agent",
    child_chat_id: "child",
    parent_chat_id: "pane-parent",
    kind: "subagent",
    status: "running",
    change_seq: 1,
  } as BackgroundAgentSummary;

  it.each(["direct", "fast direct", "generic", "unknown", "descendant"])(
    "delays feedback only for known direct selections: %s",
    async (intent) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async ({ request }) => {
          expect(new URL(request.url).search).toBe("?metadata_only=true");
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const { store, result } = setup();
      const source = store.getState().chat.current_thread_id;
      const root = intent === "descendant" ? "ancestor" : "pane-parent";
      setRoster(store, root, [
        ...(intent === "descendant"
          ? [
              {
                ...agent,
                agent_id: "ancestor-agent",
                parent_chat_id: root,
                child_chat_id: "pane-parent",
              },
            ]
          : []),
        ...(intent === "unknown" ? [] : [agent]),
      ]);
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      let navigation!: Promise<boolean>;
      act(() => {
        navigation =
          intent === "generic"
            ? result.current.navigate("refact://chat/child", { chatId: root })
            : result.current.navigateKnownAgent("child", root);
      });
      await started.promise;
      expect(result.current.pending).toBe(true);
      expect(result.current.showProgress).toBe(
        intent === "generic" || intent === "unknown",
      );
      act(() => {
        vi.advanceTimersByTime(intent === "fast direct" ? 300 : 400);
      });
      expect(result.current.showProgress).toBe(intent !== "fast direct");
      expect(store.getState().chat.current_thread_id).toBe(source);
      await act(async () => {
        response.resolve();
        expect(await navigation).toBe(true);
      });
      act(() => {
        vi.advanceTimersByTime(400);
      });
      expect(result.current.showProgress).toBe(false);
      expect(store.getState().chat.threads.child?.thread).toMatchObject({
        parent_id: "pane-parent",
        link_type: "subagent",
      });
    },
  );

  it.each([
    "removed",
    "parent",
    "child",
    "revoked",
    "metadata parent",
    "404",
    "id",
  ])(
    "retains the source for stale or invalid direct agents: %s",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return change === "404"
            ? HttpResponse.json({ detail: "Missing agent" }, { status: 404 })
            : HttpResponse.json({
                ...metadata,
                ...(change === "id" ? { id: "wrong" } : {}),
                ...(change === "metadata parent" ? { parent_id: "other" } : {}),
              });
        }),
      );
      const { store, result } = setup();
      setRoster(store, "pane-parent", [agent]);
      const source = store.getState().chat.current_thread_id;
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigateKnownAgent("child", "pane-parent");
      });
      await started.promise;
      if (["removed", "parent", "child", "revoked"].includes(change)) {
        act(() => {
          if (change === "revoked") {
            store.dispatch(
              agentDisclosureDenied({
                source: selectAgentRosterSource(store.getState()),
                error: { status: 403, data: null },
              }),
            );
            store.dispatch(agentRecoveryRequested());
          }
          setRoster(
            store,
            "pane-parent",
            change === "removed"
              ? []
              : [
                  {
                    ...agent,
                    parent_chat_id:
                      change === "parent" ? "other" : agent.parent_chat_id,
                    child_chat_id:
                      change === "child" ? "other" : agent.child_chat_id,
                    change_seq: 2,
                  },
                ],
          );
        });
      }
      await act(async () => {
        response.resolve();
        expect(await navigation).toBe(false);
      });
      expect(result.current.error).toMatch(/Could not open link/);
      expect(store.getState().chat.current_thread_id).toBe(source);
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it("does not infer agent metadata from a revoked roster during generic link preflight", async () => {
    const started = deferred();
    const response = deferred();
    server.use(
      http.get("*/v1/trajectories/child", async () => {
        started.resolve();
        await response.promise;
        return HttpResponse.json({
          id: "child",
          title: "Linked child",
          model: "test",
          mode: "AGENT",
        });
      }),
    );
    const { store, result } = setup();
    setRoster(store, "pane-parent", [agent]);
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigate("refact://chat/child", {
        chatId: "pane-parent",
      });
    });
    await started.promise;
    await act(async () => {
      store.dispatch(
        agentDisclosureDenied({
          source: selectAgentRosterSource(store.getState()),
          error: { status: 403, data: null },
        }),
      );
      response.resolve();
      expect(await navigation).toBe(true);
    });
    const opened = store.getState().chat.threads.child?.thread;
    expect(opened).toBeDefined();
    expect(opened?.parent_id).toBeUndefined();
    expect(opened?.link_type).toBeUndefined();
  });

  it("does not bypass task membership verification for a known agent", async () => {
    const bus = taskNavigationBus({ planners: [] });
    server.use(
      http.get("*/v1/trajectories/child", () =>
        HttpResponse.json({
          ...metadata,
          task_meta: { task_id: "task-1", role: "agents", card_id: "T-1" },
        }),
      ),
    );
    const { store, result } = setup(undefined, bus);
    setRoster(store, "pane-parent", [agent]);
    await act(async () => {
      expect(
        await result.current.navigateKnownAgent("child", "pane-parent"),
      ).toBe(false);
    });
    expect(
      bus.controls
        .flatMap((control) => control.replace ?? [])
        .map(({ topic }) => topic),
    ).toContain("task.board");
    expect(result.current.error).toContain("not a current planner or agent");
    expect(store.getState().chat.threads.child).toBeUndefined();
  });
});

describe("useInternalNavigation metadata lifecycle", () => {
  it("waits for metadata only and preserves explicit provenance", async () => {
    const started = deferred();
    const response = deferred();
    const urls: string[] = [];
    server.use(
      http.get("*/v1/trajectories/child", async ({ request }) => {
        urls.push(request.url);
        started.resolve();
        await response.promise;
        return HttpResponse.json(metadata);
      }),
    );
    const { store, result } = setup();
    const source = store.getState().chat.current_thread_id;
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigate("refact://chat/child", {
        chatId: "pane-parent",
      });
    });
    await started.promise;
    expect(result.current.pending).toBe(true);
    expect(store.getState().chat.current_thread_id).toBe(source);
    expect(urls).toHaveLength(1);
    expect(new URL(urls[0]).search).toBe("?metadata_only=true");
    await act(async () => {
      response.resolve();
      expect(await navigation).toBe(true);
    });
    expect(store.getState().chat.threads.child?.thread).toMatchObject({
      ...metadata,
      mode: "agent",
    });
    expect(result.current.pending).toBe(false);
  });

  it("times out a pending request, aborts it, accepts retry and ignores late completion", async () => {
    const started = deferred();
    const response = deferred();
    let count = 0;
    let aborted = false;
    server.use(
      http.get("*/v1/trajectories/child", async ({ request }) => {
        count += 1;
        if (count === 1) {
          request.signal.addEventListener("abort", () => {
            aborted = true;
          });
          started.resolve();
          await response.promise;
          return HttpResponse.json({ ...metadata, title: "Stale response" });
        }
        return HttpResponse.json(metadata);
      }),
    );
    const { store, result } = setup();
    const source = store.getState().chat.current_thread_id;
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigate("refact://chat/child");
    });
    await started.promise;
    expect(result.current.pending).toBe(true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(INTERNAL_NAVIGATION_TIMEOUT_MS);
      expect(await navigation).toBe(false);
    });
    expect(result.current.pending).toBe(false);
    expect(result.current.error).toMatch(/timed out.*try again/i);
    expect(aborted).toBe(true);
    expect(store.getState().chat.current_thread_id).toBe(source);
    vi.useRealTimers();
    await act(async () => {
      expect(await result.current.navigate("refact://chat/child")).toBe(true);
    });
    await act(async () => {
      response.resolve();
      await response.promise;
    });
    expect(count).toBe(2);
    expect(store.getState().chat.threads.child?.thread.title).toBe(
      metadata.title,
    );
  });

  it.each(["endpoint", "scope", "unmount"])(
    "releases a pending request when %s changes without late routing",
    async (change) => {
      const started = deferred();
      const response = deferred();
      server.use(
        http.get("*/v1/trajectories/child", async () => {
          started.resolve();
          await response.promise;
          return HttpResponse.json(metadata);
        }),
      );
      const { store, result, rerender, unmount } = setup();
      const source = store.getState().chat.current_thread_id;
      let navigation!: Promise<boolean>;
      act(() => {
        navigation = result.current.navigate("refact://chat/child");
      });
      await started.promise;
      act(() => {
        if (change === "endpoint")
          store.dispatch(updateConfig({ lspUrl: "http://other-engine:9000" }));
        else if (change === "scope")
          rerender({ scope: "other", context: undefined });
        else unmount();
      });
      await act(async () => {
        expect(await navigation).toBe(false);
      });
      await act(async () => {
        response.resolve();
        await response.promise;
      });
      expect(store.getState().chat.current_thread_id).toBe(source);
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it("does not abort another subscriber's deduplicated metadata request", async () => {
    const started = deferred();
    const response = deferred();
    let aborted = false;
    server.use(
      http.get("*/v1/trajectories/child", async ({ request }) => {
        request.signal.addEventListener("abort", () => {
          aborted = true;
        });
        started.resolve();
        await response.promise;
        return HttpResponse.json(metadata);
      }),
    );
    const { store, result, unmount } = setup();
    const shared = store.dispatch(
      trajectoriesApi.endpoints.getTrajectoryMetadata.initiate("child"),
    );
    await started.promise;
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigate("refact://chat/child");
    });
    unmount();
    expect(await navigation).toBe(false);
    expect(aborted).toBe(false);
    response.resolve();
    expect(await shared.unwrap()).toEqual(metadata);
    shared.unsubscribe();
  });

  it.each(["planner", "agents", "linked"])(
    "resolves %s task context using metadata without messages",
    async (role) => {
      server.use(
        http.get("*/v1/trajectories/child", () =>
          HttpResponse.json({
            ...metadata,
            task_meta: {
              task_id: "task-1",
              role,
              ...(role === "agents" ? { card_id: "T-1" } : {}),
            },
          }),
        ),
      );
      const bus = taskNavigationBus({
        board: {
          ...localContext().board,
          cards:
            role === "agents"
              ? [
                  {
                    id: "T-1",
                    agent_chat_id: "child",
                    title: "Card",
                    column: "doing",
                    priority: "P1",
                    assignee: null,
                    status_updates: [],
                    final_report: null,
                    created_at: "2026-04-30T00:00:00Z",
                    started_at: null,
                    completed_at: null,
                    target_files: [],
                    depends_on: [],
                    instructions: "Work",
                  },
                ]
              : [],
        },
        planners: role !== "agents" ? [{ id: "child" }] : [],
      });
      const { store, result } = setup(undefined, bus);
      await act(async () => {
        expect(await result.current.navigate("refact://chat/child")).toBe(true);
      });
      expect(
        bus.controls
          .flatMap((control) => control.replace ?? [])
          .map(({ topic }) => topic),
      ).toContain("task.board");
      expect(store.getState().pages.at(-1)).toMatchObject({
        name: "task workspace",
        taskId: "task-1",
      });
      expect(
        store.getState().chat.threads.child?.thread.task_meta,
      ).toMatchObject({ task_id: "task-1", role });
    },
  );

  it("applies one total deadline through the later board stage", async () => {
    const metadataStarted = deferred();
    const metadataResponse = deferred();
    const boardStarted = deferred();
    const boardResponse = deferred();
    server.use(
      http.get("*/v1/trajectories/child", async () => {
        metadataStarted.resolve();
        await metadataResponse.promise;
        return HttpResponse.json({
          ...metadata,
          task_meta: { task_id: "task-1", role: "planner" },
        });
      }),
    );
    const bus = taskNavigationBus({
      beforeBoard: () => {
        boardStarted.resolve();
        return boardResponse.promise;
      },
    });
    const { store, result } = setup(undefined, bus);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    let navigation!: Promise<boolean>;
    act(() => {
      navigation = result.current.navigate("refact://chat/child");
    });
    await metadataStarted.promise;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
      metadataResponse.resolve();
    });
    await boardStarted.promise;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(
        INTERNAL_NAVIGATION_TIMEOUT_MS - 10_000,
      );
      expect(await navigation).toBe(false);
    });
    expect(result.current.error).toMatch(/timed out/i);
    expect(result.current.pending).toBe(false);
    await act(async () => {
      boardResponse.resolve();
      await boardResponse.promise;
    });
    expect(store.getState().chat.threads.child).toBeUndefined();
  });

  it("opens a member link via open_chat and scoped chat settings, never raw trajectory metadata", async () => {
    setEventBusAccount({ id: "viewer", role: "user" });
    const bus = taskBusFixture(({ topic }) =>
      topic === "chat.settings"
        ? {
            topic,
            chat_id: "child",
            payload: { type: "snapshot", chat_id: "child", thread: metadata },
          }
        : undefined,
    );
    const raw = vi.fn();
    const commands: unknown[] = [];
    const incarnation = "a".repeat(32);
    server.use(
      http.post("*/v1/chats/child/commands", async ({ request }) => {
        const body = (await request.json()) as { client_request_id: string };
        commands.push(body);
        return HttpResponse.json({
          status: "existing",
          client_request_id: body.client_request_id,
          incarnation,
          settings_revision: `${incarnation}.1`,
        });
      }),
      http.get("*/v1/trajectories/child", () => {
        raw();
        return new HttpResponse(null, { status: 403 });
      }),
    );
    const { store, result } = setup(undefined, bus);
    await act(async () => {
      expect(await result.current.navigate("refact://chat/child")).toBe(true);
    });
    expect(commands).toEqual([expect.objectContaining({ type: "open_chat" })]);
    expect(raw).not.toHaveBeenCalled();
    expect(store.getState().chat.current_thread_id).toBe("child");
    expect(bus.controls.flatMap((ctl) => ctl.replace ?? [])).toContainEqual({
      topic: "chat.settings",
      scope: { kind: "project", project_id: "project-test", chat_id: "child" },
    });
  });

  it.each([
    [403, "This chat is not shared with you"],
    [401, "Sign in"],
    [404, "no longer available"],
    [500, "Could not reach this chat"],
  ] as const)(
    "handles member deep-link HTTP %i without exposing response details",
    async (status, reason) => {
      setEventBusAccount({ id: "viewer", role: "user" });
      server.use(
        http.post("*/v1/chats/child/commands", () =>
          HttpResponse.json({ detail: "Sensitive details" }, { status }),
        ),
      );
      const { store, result } = setup(
        undefined,
        taskBusFixture(() => undefined),
      );
      await act(async () => {
        expect(await result.current.navigate("refact://chat/child")).toBe(
          false,
        );
      });
      expect(result.current.error).toContain(reason);
      expect(result.current.error).not.toContain("Sensitive details");
      expect(store.getState().chat.threads.child).toBeUndefined();
    },
  );

  it("keeps the source on denied or mismatched metadata", async () => {
    server.use(
      http.get("*/v1/trajectories/child", () =>
        HttpResponse.json({ detail: "Access denied" }, { status: 403 }),
      ),
    );
    const { store, result } = setup();
    const source = store.getState().chat.current_thread_id;
    await act(async () => {
      expect(await result.current.navigate("refact://chat/child")).toBe(false);
    });
    expect(result.current.error).toContain("Access denied");
    expect(store.getState().chat.current_thread_id).toBe(source);
    server.use(
      http.get("*/v1/trajectories/child", () =>
        HttpResponse.json({ ...metadata, id: "wrong" }),
      ),
    );
    await act(async () => {
      expect(await result.current.navigate("refact://chat/child")).toBe(false);
    });
    expect(result.current.error).toContain("did not match");
    expect(store.getState().chat.current_thread_id).toBe(source);
    await waitFor(() => expect(result.current.pending).toBe(false));
  });
});
