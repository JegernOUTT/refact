import { createElement, type ReactElement, type ReactNode } from "react";
import { Provider } from "react-redux";
import { renderHook, act as rtlAct } from "@testing-library/react";
import { afterEach, describe, it, expect, vi } from "vitest";
import {
  pickDesiredChatSubscriptions,
  useAllChatsSubscription,
} from "../hooks/useAllChatsSubscription";
import {
  connectionSlice,
  registerVisibleChatMount,
  unregisterVisibleChatMount,
  selectVisibleChatMountIds,
} from "../features/Connection";
import { setUpStore, type AppStore, type RootState } from "../app/store";
import { selectAgentRosterSource } from "../features/AgentsPanel/agentsPanelSlice";
import {
  createChatWithId,
  newChatAction,
  newOrdinaryChat,
  setChatModel,
  openChatForSubscription,
  requestSseRefresh,
  restoreChat,
  retryFreshSend,
  submitChatMessage,
} from "../features/Chat/Thread/actions";
import { pendingSubmissionScope } from "../features/Chat/PendingSubmission/state";
import { setCurrentProjectInfo } from "../features/Chat/currentProject";
import { sharedWorkspacesReceived } from "../features/Workspace/sharedWorkspaceStatus";
import { setEventBusAccount } from "../services/refact/eventBus/account";
import type { Topic } from "../services/refact/eventBus/protocol";
import { useSubmissionReceiptSubscriptions } from "../features/Chat/PendingSubmission/usePendingSubmissions";
import {
  selectKeepsTranscriptById,
  selectOpenThreadIds,
  selectRuntimeById,
  selectSubscriptionFailureById,
  selectThreadConfirmationById,
} from "../features/Chat/Thread/selectors";
import {
  requestBusTopicReset,
  selectBusProjection,
  startEventBus,
  stopEventBus,
  subscribeToBus,
} from "../services/refact/eventBus/store";
import {
  receiveAgentRosterEvent,
  receiveAgentRosterProjection,
} from "../services/refact/backgroundAgents";
import { normalizeBackgroundAgentSummary } from "../services/refact/chatSubscription";
import {
  busKey,
  chatSnapshot,
  chunkSnapshot,
  mockChatBus,
  PROJECT,
} from "./chatBusFixture";
import { pythonApproval } from "./pythonFixtures";
import {
  getChatById,
  hydrateHistoryFromMeta,
  updateChatMetaById,
} from "../features/History/historySlice";

const ReduxProvider = Provider as unknown as (props: {
  store: AppStore;
  children?: ReactNode;
}) => ReactElement | null;

const syncAct = rtlAct as unknown as (callback: () => void) => void;
const asyncAct = rtlAct as unknown as (
  callback: () => Promise<void>,
) => Promise<void>;

function deferred() {
  let resolve: () => void = () => undefined;
  const promise = new Promise<void>((complete) => {
    resolve = complete;
  });
  return { promise, resolve };
}

function renderAllChatsSubscription(store: AppStore) {
  const wrapper = ({ children }: { children: ReactNode }) =>
    createElement(ReduxProvider, { store }, children);

  return renderHook(() => useAllChatsSubscription(), { wrapper });
}

function createSubscriptionStore() {
  return setUpStore({
    config: {
      apiKey: "test",
      host: "web",
      lspPort: 0,
      lspUrl: "http://fixture.test",
      themeProps: {},
    },
  });
}

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  // tinyspy restores an accessor it found deeper than one prototype level as a self-referential own getter.
  Reflect.deleteProperty(document, "visibilityState");
  vi.clearAllMocks();
  vi.unstubAllGlobals();
});

describe("pickDesiredChatSubscriptions", () => {
  it("subscribes only chats visible on screen", () => {
    const result = pickDesiredChatSubscriptions({
      visibleThreadIds: ["chat-2", "chat-5", "chat-7"],
    });

    expect(result).toEqual(["chat-2", "chat-5", "chat-7"]);
  });

  it("deduplicates visible chats while preserving order", () => {
    const result = pickDesiredChatSubscriptions({
      visibleThreadIds: ["chat-2", "chat-5", "chat-2", "chat-7"],
    });

    expect(result).toEqual(["chat-2", "chat-5", "chat-7"]);
  });

  it("excludes stale local draft mounts even after the runtime is rekeyed", () => {
    expect(
      pickDesiredChatSubscriptions({
        visibleThreadIds: ["draft:old", "canonical"],
      }),
    ).toEqual(["canonical"]);
  });

  it("does not keep chat subscriptions while the page is hidden", () => {
    const result = pickDesiredChatSubscriptions({
      visibleThreadIds: ["chat-1", "chat-2"],
      documentVisible: false,
    });

    expect(result).toEqual([]);
  });

  it("derives desired subscriptions from registered visible chat mounts", () => {
    let connection = connectionSlice.reducer(
      undefined,
      registerVisibleChatMount({ chatId: "chat-a" }),
    );
    connection = connectionSlice.reducer(
      connection,
      registerVisibleChatMount({ chatId: "chat-b" }),
    );
    connection = connectionSlice.reducer(
      connection,
      registerVisibleChatMount({ chatId: "chat-b" }),
    );
    connection = connectionSlice.reducer(
      connection,
      unregisterVisibleChatMount({ chatId: "chat-a" }),
    );

    const visibleThreadIds = selectVisibleChatMountIds({
      connection,
    } as unknown as RootState);
    const result = pickDesiredChatSubscriptions({ visibleThreadIds });

    expect(result).toEqual(["chat-b"]);
  });
});

function setup(...ids: string[]) {
  const bus = mockChatBus();
  const store = createSubscriptionStore();
  for (const chatId of ids) {
    store.dispatch(
      createChatWithId({
        id: chatId,
        openTab: false,
        activate: false,
      }),
    );
    store.dispatch(
      hydrateHistoryFromMeta([
        {
          id: chatId,
          title: "Existing chat",
          model: "fixture-model",
          mode: "agent",
          session_state: "idle",
          created_at: "2026-01-01",
          updated_at: "2026-01-01",
          message_count: 0,
          total_lines_added: 0,
          total_lines_removed: 0,
          tasks_total: 0,
          tasks_done: 0,
          tasks_failed: 0,
        },
      ]),
    );
    store.dispatch(registerVisibleChatMount({ chatId }));
  }
  store.dispatch(startEventBus());
  const view = renderAllChatsSubscription(store);
  const settle = () =>
    asyncAct(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
  const send = async <T extends { chat_id: string; type: string }>(
    event: T,
    seq: string,
    epoch?: string,
  ) => {
    bus.chat(event, seq, epoch);
    await settle();
  };
  const close = () => {
    view.unmount();
    store.dispatch(stopEventBus());
  };
  const runtime = (id: string) => selectRuntimeById(store.getState(), id);
  return { bus, store, settle, send, close, runtime };
}

const queue = (chat_id: string, seq: string, queue_size = 1) => ({
  type: "queue_updated",
  chat_id,
  seq,
  queue_size,
  queued_items: [],
});

const restartRoots = {
  topic: "workspace.roots",
  scope: { kind: "project", project_id: PROJECT },
} as const;

async function restartFixture(...ids: string[]) {
  vi.useFakeTimers();
  const f = setup(...ids);
  const root = "/work/project";
  const incarnation = "12345678123442348223123456789abc";
  const revision = `${incarnation}.0000000000000000`;
  const calls: {
    id: string;
    command: {
      type: string;
      client_request_id: string;
      resume_worker?: string;
    };
    reply: (
      result?: number | "created" | "existing" | "wrong request" | "queued",
    ) => void;
    signal?: AbortSignal | null;
  }[] = [];
  const original = f.bus.fetchMock.getMockImplementation();
  if (!original) throw new Error("Missing mock fetch");
  f.bus.fetchMock.mockImplementation((input, init) => {
    const id = /\/chats\/([^/]+)\/commands$/.exec(String(input))?.[1];
    if (!id) return original(input, init);
    const command = JSON.parse(
      String(init?.body),
    ) as (typeof calls)[number]["command"];
    return new Promise<Response>((resolve) => {
      calls.push({
        id,
        command,
        signal: init?.signal,
        reply: (result = "existing") =>
          resolve(
            typeof result === "number"
              ? new Response(null, { status: result })
              : Response.json(
                  {
                    status: result === "wrong request" ? "existing" : result,
                    client_request_id:
                      result === "wrong request"
                        ? "other"
                        : command.client_request_id,
                    settings_revision: revision,
                    incarnation,
                  },
                  { status: result === "queued" ? 202 : 200 },
                ),
          ),
      });
    });
  });
  const roots = async (folders = [root], seq = "0") => {
    f.bus.emit({
      v: 1,
      ...f.bus.meta("a", seq, "roots"),
      ...restartRoots,
      type: "snapshot",
      payload: { project_root: folders[0], workspace_roots: folders },
    });
    await f.settle();
  };
  syncAct(() => {
    f.store.dispatch(
      setCurrentProjectInfo({
        name: "project",
        projectRoot: root,
        workspaceRoots: [root],
      }),
    );
    f.store.dispatch(subscribeToBus({ topic: "workspace.roots" }, vi.fn()));
    f.store.dispatch(subscribeToBus({ topic: "history.list" }, vi.fn()));
  });
  await f.settle();
  await roots();
  for (const chat_id of ids) {
    await f.send(
      {
        ...chatSnapshot(chat_id, "21"),
        settings_revision: revision,
        engine_instance_id: "not-the-bus-id",
      },
      "0",
    );
  }
  expect(calls).toHaveLength(0);
  const restart = async (worker = "worker-new") => {
    const from = f.bus.controls.length;
    f.bus.end(worker);
    await asyncAct(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(f.store.getState().eventBus.identity?.instance_id).toBe(worker);
    return () =>
      f.bus.controls
        .slice(from)
        .flatMap(({ replace, reset }) => [...(replace ?? []), ...(reset ?? [])])
        .filter(({ scope }) => scope.kind === "project" && scope.chat_id);
  };
  return { ...f, calls, roots, root, revision, restart };
}

describe("direct worker replacement", () => {
  it("reports settings Open failure across a transport reconnect to the same worker", async () => {
    const f = await restartFixture();
    const chatId = "same-worker";
    try {
      syncAct(() => {
        f.store.dispatch(
          createChatWithId({ id: chatId, locallyCreated: true }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId }));
        f.store.dispatch(setChatModel({ chatId, model: "pending/model" }));
      });
      await f.settle();
      expect(f.calls[0].command.type).toBe("open_chat");
      f.bus.end();
      await f.settle();
      expect(f.store.getState().eventBus.status).toBe("reconnecting");
      f.calls[0].reply(503);
      await f.settle();
      expect(f.runtime(chatId)?.settings_intent?.failure?.detail).toMatch(
        /503/,
      );
      await asyncAct(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(f.store.getState().eventBus.status).toBe("connected");
      expect(f.runtime(chatId)?.settings_intent?.failure?.detail).toMatch(
        /503/,
      );
      expect(f.calls).toHaveLength(1);
      expect(f.bus.controls.at(-1)?.replace).not.toContainEqual(busKey(chatId));
    } finally {
      f.close();
    }
  });

  it("does not replay a retained resource across a roots gap before chat readmission", async () => {
    const f = await restartFixture("a");
    const job = {
      topic: "jobs.status",
      chat_id: "a",
      resource_id: "job",
    } as const;
    const status = { job_id: "job", status: "running" };
    const cached = () => selectBusProjection(f.store.getState(), job);
    try {
      const first = vi.fn();
      f.store.dispatch(subscribeToBus(job, first));
      await f.settle();
      await f.restart();
      await f.roots();
      f.calls[0].reply();
      await f.settle();
      const emit = (seq: string) =>
        f.bus.emit({
          v: 1,
          ...f.bus.meta("a", seq, "job"),
          topic: job.topic,
          scope: { ...busKey("a").scope, resource_id: job.resource_id },
          type: "snapshot",
          payload: status,
        });
      emit("0");
      await f.settle();
      expect(first).toHaveBeenCalledOnce();
      expect(cached()).toEqual(status);
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "1", "roots"),
        ...restartRoots,
        type: "gap",
        payload: { reason: "source_lag" },
      });
      await f.settle();
      const remount = vi.fn();
      f.store.dispatch(subscribeToBus(job, remount));
      await f.settle();
      expect(remount).not.toHaveBeenCalled();
      expect(cached()).toBeUndefined();
      await f.roots([f.root], "2");
      expect(f.bus.controls.at(-1)?.replace).toContainEqual({
        topic: job.topic,
        scope: { ...busKey("a").scope, resource_id: job.resource_id },
      });
      emit("0");
      await f.settle();
      expect(remount).toHaveBeenCalledOnce();
      expect(cached()).toEqual(status);
    } finally {
      f.close();
    }
  });

  it("reacquires a first snapshot interrupted by a roots gap after admission", async () => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([busKey("a")]);
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "1", "roots"),
        ...restartRoots,
        type: "gap",
        payload: { reason: "source_lag" },
      });
      await f.settle();
      await f.send(chatSnapshot("a", "8"), "0", "lost");
      expect(f.runtime("a")?.sse_status_authoritative).toBe(false);
      await f.roots([f.root], "2");
      expect(keys()).toEqual([busKey("a"), busKey("a")]);
      expect(f.calls).toHaveLength(1);
      await f.send(chatSnapshot("a", "9"), "0", "recovered");
      expect(f.runtime("a")?.last_applied_seq).toBe("9");
      expect(f.runtime("a")?.sse_status_authoritative).toBe(true);
    } finally {
      f.close();
    }
  });

  it("does not submit into the old chat ID before a replacement worker restores the thread", async () => {
    const f = await restartFixture("a");
    const attempt = async () => {
      const sent = submitChatMessage(f.store, {
        chatId: "a",
        content: "not yet",
      });
      await f.settle();
      expect(
        f.calls.some(({ command }) => command.type === "user_message"),
      ).toBe(false);
      await expect(sent).resolves.toBe(false);
    };
    try {
      await f.restart();
      await attempt();
      await f.roots();
      await attempt();
      f.calls[0].reply();
      await f.settle();
      await attempt();
      await f.send(chatSnapshot("a"), "0", "restored");
      const sent = submitChatMessage(f.store, {
        chatId: "a",
        content: "intentional",
      });
      await f.settle();
      expect(f.calls[1].command).toMatchObject({
        type: "user_message",
        content: "intentional",
      });
      f.calls[1].reply("queued");
      await expect(sent).resolves.toBe(true);
    } finally {
      f.close();
    }
  });

  it.each(["gap", "secondary root", "reconnect"])(
    "checks root authority again when a delayed replace can be sent after %s",
    async (loss) => {
      const f = await restartFixture("a", "b");
      try {
        const keys = await f.restart();
        await f.roots();
        const blocked = deferred();
        f.bus.rejectAdmission("b", "not_found", blocked.promise);
        f.calls.find(({ id }) => id === "b")?.reply();
        await f.settle();
        f.calls.find(({ id }) => id === "a")?.reply();
        await f.settle();
        expect(keys()).toEqual([busKey("b")]);
        if (loss === "gap") {
          f.bus.emit({
            v: 1,
            ...f.bus.meta("a", "1", "roots"),
            ...restartRoots,
            type: "gap",
            payload: { reason: "source_lag" },
          });
        } else if (loss === "secondary root") {
          await f.roots([f.root, "/foreign"], "1");
        } else await f.restart();
        await f.settle();
        if (loss !== "reconnect") blocked.resolve();
        await f.settle();
        expect(keys()).not.toContainEqual(busKey("a"));
        if (loss === "secondary root") {
          expect(
            selectSubscriptionFailureById(f.store.getState(), "a"),
          ).toBeTruthy();
          return;
        }
        await f.roots([f.root], "2");
        expect(keys()).toContainEqual(busKey("a"));
        expect(f.calls.filter(({ id }) => id === "a")).toHaveLength(1);
        await f.send(chatSnapshot("a"), "0", "after-roots");
        expect(f.runtime("a")?.sse_status_authoritative).toBe(true);
      } finally {
        f.close();
      }
    },
  );

  it("handles initial root rejection before any control ACK and resumes only on explicit Retry", async () => {
    const f = await restartFixture("a");
    try {
      f.bus.rejectAdmission("", "not_found");
      const keys = await f.restart();
      expect(f.bus.streams.at(-1)?.revision).toBe(1);
      expect(
        selectSubscriptionFailureById(f.store.getState(), "a"),
      ).toBeTruthy();
      expect(keys()).toEqual([]);
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(restartRoots);
      expect(f.calls).toHaveLength(0);
      await f.roots();
      expect(f.calls[0].command.resume_worker).toBe("worker-new");
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([busKey("a")]);
    } finally {
      f.close();
    }
  });

  it("retains the new worker's queued settings when an old settings Open fails", async () => {
    const f = await restartFixture();
    const chatId = "setting";
    try {
      syncAct(() => {
        f.store.dispatch(
          createChatWithId({ id: chatId, locallyCreated: true }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId }));
        f.store.dispatch(setChatModel({ chatId, model: "old/edit" }));
      });
      await f.settle();
      expect(f.calls[0].command.type).toBe("open_chat");
      const keys = await f.restart();
      syncAct(() =>
        f.store.dispatch(setChatModel({ chatId, model: "new/edit" })),
      );
      f.calls[0].reply(503);
      await f.settle();
      expect(f.runtime(chatId)?.settings_intent?.ordinary).toMatchObject({
        model: "new/edit",
      });
      expect(f.calls).toHaveLength(1);
      await f.roots();
      expect(f.calls[1].command.resume_worker).toBe("worker-new");
      f.calls[1].reply();
      await f.settle();
      expect(keys()).toEqual([busKey(chatId)]);
      await f.send(
        { ...chatSnapshot(chatId), settings_revision: f.revision },
        "0",
        "worker-current",
      );
      expect(f.calls[2].command).toMatchObject({
        type: "set_params_versioned",
        mutation: {
          expected_revision: f.revision,
          patch: { model: "new/edit" },
        },
      });
    } finally {
      f.close();
    }
  });

  it("retires a lost first Send without replay or blocking a separate explicit message after recovery", async () => {
    const f = await restartFixture();
    const chatId = "b72af69a-5064-4864-b75e-aead53b18ce8";
    try {
      syncAct(() => f.store.dispatch(newOrdinaryChat()));
      const draftId = f.store.getState().chat.current_thread_id;
      f.bus.fetchMock.mockImplementationOnce((input, init) => {
        expect(String(input)).toMatch(/\/v1\/chats$/);
        const { client_request_id } = JSON.parse(String(init?.body)) as {
          client_request_id: string;
        };
        return Promise.resolve(
          Response.json({
            status: "created",
            chat_id: chatId,
            client_request_id,
            settings_revision: f.revision,
          }),
        );
      });
      const first = submitChatMessage(f.store, {
        chatId: draftId,
        content: "first",
      });
      await f.settle();
      expect(f.calls[0].command.type).toBe("user_message");
      f.calls[0].reply(503);
      await expect(first).rejects.toMatchObject({ status: 503 });
      syncAct(() => f.store.dispatch(registerVisibleChatMount({ chatId })));
      await f.settle();
      expect(f.runtime(chatId)?.fresh_send_unknown).toBe(true);
      const keys = await f.restart();
      await f.roots();
      expect(f.calls[1].command.resume_worker).toBe("worker-new");
      f.calls[1].reply();
      await f.settle();
      expect(keys()).toEqual([busKey(chatId)]);
      await f.send(
        {
          ...chatSnapshot(chatId),
          settings_revision:
            "78945678123442348223123456789abc.0000000000000000",
        },
        "0",
        "worker-current",
      );
      await expect(retryFreshSend(f.store, chatId)).resolves.toBe(false);
      expect(f.calls).toHaveLength(2);
      expect(f.runtime(chatId)?.fresh_send_unknown).toBeFalsy();
      expect(
        pendingSubmissionScope(f.store, chatId).getSnapshot(),
      ).toMatchObject([{ text: "first", phase: "unknown" }]);
      const second = submitChatMessage(f.store, {
        chatId,
        content: "separate",
      });
      await f.settle();
      expect(f.calls[2].command).toMatchObject({
        type: "user_message",
        content: "separate",
      });
      f.calls[2].reply("queued");
      await expect(second).resolves.toBe(true);
    } finally {
      f.close();
    }
  });

  it("waits for a fresh workspace cut on explicit Retry after a roots failure", async () => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "0", "roots"),
        ...restartRoots,
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      await f.settle();
      expect(
        selectSubscriptionFailureById(f.store.getState(), "a"),
      ).toBeTruthy();
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
      await f.settle();
      expect(f.bus.controls.at(-1)?.reset).toEqual([restartRoots]);
      expect(f.calls).toHaveLength(0);
      await f.roots([f.root], "1");
      expect(f.calls.map(({ command }) => command.resume_worker)).toEqual([
        "worker-new",
      ]);
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([busKey("a")]);
    } finally {
      f.close();
    }
  });

  it("reconnects on Retry when the replacement worker fails before its first snapshot", async () => {
    const f = await restartFixture("a");
    try {
      await f.restart();
      await f.roots();
      f.calls[0].reply();
      await f.settle();
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "0", "worker-current"),
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      await f.settle();
      expect(
        selectSubscriptionFailureById(f.store.getState(), "a"),
      ).toBeTruthy();
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
      await f.settle();
      expect(f.bus.controls.at(-1)?.reset).toEqual([busKey("a")]);
    } finally {
      f.close();
    }
  });

  it("does not reuse root authority while the replacement stream is disconnected", async () => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      f.bus.end();
      await f.settle();
      expect(f.calls[0].signal?.aborted).toBe(true);
      syncAct(() =>
        f.store.dispatch(subscribeToBus({ topic: "workspace.git" }, vi.fn())),
      );
      await f.settle();
      expect(f.calls).toHaveLength(1);
      await asyncAct(async () => {
        await vi.advanceTimersByTimeAsync(1000);
      });
      expect(keys()).toEqual([]);
      expect(f.calls).toHaveLength(1);
      await f.roots();
      expect(f.calls[1].command.resume_worker).toBe("worker-new");
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([]);
      f.calls[1].reply();
      await f.settle();
      expect(keys()).toEqual([busKey("a")]);
    } finally {
      f.close();
    }
  });

  it.each([
    [503, true],
    [401, false],
    [403, false],
    [404, false],
    [410, false],
  ])(
    "on %i for a loaded chat after a restart, keeps its transcript: %s",
    async (status, kept) => {
      const f = await restartFixture("a");
      try {
        await f.send(
          {
            ...chatSnapshot("a", "22"),
            messages: [{ role: "user" as const, content: "Private" }],
          },
          "1",
        );
        await f.restart();
        await f.roots();
        f.calls[0].reply(status);
        await f.settle();
        expect(
          selectSubscriptionFailureById(f.store.getState(), "a"),
        ).toBeTruthy();
        expect(selectKeepsTranscriptById(f.store.getState(), "a")).toBe(kept);
      } finally {
        f.close();
      }
    },
  );

  it("keeps a member locked after a refused worker resume", async () => {
    setEventBusAccount({ id: "member", role: "user" });
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      f.calls[0].reply(403);
      await f.settle();
      expect(f.runtime("a")?.thread.title).toBe("Private chat");
      expect(getChatById(f.store.getState(), "a")).toBeNull();
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
      await f.settle();
      expect(keys()).toEqual([]);
      expect(f.calls).toHaveLength(1);
    } finally {
      f.close();
      setEventBusAccount(null);
    }
  });

  it("does not expose a chat whose first subscription was still awaiting an ACK", async () => {
    const f = await restartFixture();
    try {
      const wait = deferred();
      f.bus.rejectAdmission("unconfirmed", "not_found", wait.promise);
      syncAct(() => {
        f.store.dispatch(createChatWithId({ id: "unconfirmed" }));
        f.store.dispatch(
          updateChatMetaById({ id: "unconfirmed", session_state: "idle" }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId: "unconfirmed" }));
      });
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(
        busKey("unconfirmed"),
      );
      expect(f.calls).toHaveLength(0);
      const keys = await f.restart();
      expect(keys()).toEqual([]);
      await f.roots(["/elsewhere"]);
      expect(keys()).toEqual([]);
      expect(f.calls).toHaveLength(0);
    } finally {
      f.close();
    }
  });

  it("does not release chat IDs with a stale receipt after a root gap", async () => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      expect(f.calls).toHaveLength(1);
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "1", "roots"),
        ...restartRoots,
        type: "gap",
        payload: { reason: "source_lag" },
      });
      await f.settle();
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([]);
      await f.roots(["/elsewhere"], "2");
      expect(keys()).toEqual([]);
      expect(f.calls).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it("retires an unconfirmed settings mutation so a new snapshot can authorize the next edit", async () => {
    const f = await restartFixture("a");
    try {
      syncAct(() =>
        f.store.dispatch(setChatModel({ chatId: "a", model: "old/edit" })),
      );
      await f.settle();
      expect(f.calls[0].command.type).toBe("set_params_versioned");
      await f.restart();
      await f.roots();
      f.calls[1].reply();
      await f.settle();
      const revision = "78945678123442348223123456789abc.0000000000000000";
      await f.send(
        { ...chatSnapshot("a"), settings_revision: revision },
        "0",
        "fresh",
      );
      expect(f.calls).toHaveLength(2);
      syncAct(() =>
        f.store.dispatch(setChatModel({ chatId: "a", model: "new/edit" })),
      );
      await f.settle();
      expect(f.calls[2]?.command).toMatchObject({
        type: "set_params_versioned",
        mutation: { expected_revision: revision, patch: { model: "new/edit" } },
      });
      const active = f.runtime("a")?.settings_intent?.active;
      f.calls[0].reply(409);
      await f.settle();
      expect(f.runtime("a")?.settings_intent?.active).toEqual(active);
    } finally {
      f.close();
    }
  });

  it("keeps Retry existing-only when admission loses the restored session", async () => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      f.bus.rejectAdmission("a");
      f.calls[0].reply();
      await f.settle();
      expect(
        selectSubscriptionFailureById(f.store.getState(), "a"),
      ).toBeTruthy();
      expect(keys()).toEqual([busKey("a")]);
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
      await f.settle();
      expect(f.calls.map(({ command }) => command.resume_worker)).toEqual([
        "worker-new",
        "worker-new",
      ]);
      f.calls[1].reply();
      await f.settle();
      expect(keys()).toEqual([busKey("a"), busKey("a")]);
      await f.send(chatSnapshot("a"), "0", "after-retry");
      expect(f.runtime("a")?.sse_status_authoritative).toBe(true);
    } finally {
      f.close();
    }
  });

  it("does not carry a receipt to a third worker if the second worker never acknowledged the replace", async () => {
    const f = await restartFixture("a");
    try {
      const secondKeys = await f.restart();
      await f.roots();
      const blocked = deferred();
      f.bus.rejectAdmission("a", "not_found", blocked.promise);
      f.calls[0].reply();
      await f.settle();
      expect(secondKeys()).toEqual([busKey("a")]);
      expect(f.bus.streams.at(-1)?.revision).toBe(1);
      const thirdKeys = await f.restart("worker-third");
      expect(thirdKeys()).toEqual([]);
      await f.roots();
      expect(f.calls[1].command.resume_worker).toBe("worker-third");
      f.calls[1].reply();
      await f.settle();
      expect(thirdKeys()).toEqual([busKey("a")]);
    } finally {
      f.close();
    }
  });

  it("does not turn a missing tool job into a chat denial before the thread snapshot", async () => {
    const f = await restartFixture("a");
    const job = {
      topic: "jobs.status",
      chat_id: "a",
      resource_id: "old-job",
    } as const;
    const observer = vi.fn();
    try {
      f.store.dispatch(subscribeToBus(job, observer));
      await f.settle();
      await f.restart();
      await f.roots();
      f.calls[0].reply();
      await f.settle();
      const key = {
        topic: job.topic,
        scope: { ...busKey("a").scope, resource_id: job.resource_id },
      };
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(key);
      f.bus.emit({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...key, code: "not_found" },
      });
      await f.settle();
      expect(observer).toHaveBeenCalledWith(
        expect.objectContaining({ type: "unavailable" }),
      );
      expect(
        selectSubscriptionFailureById(f.store.getState(), "a"),
      ).toBeFalsy();
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(busKey("a"));
      await f.send(chatSnapshot("a"), "0", "after-job");
      expect(f.runtime("a")?.sse_status_authoritative).toBe(true);
      expect(f.calls).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it("queues edits for an admitted local chat replaced before its first snapshot", async () => {
    const f = await restartFixture();
    const chatId = "local";
    try {
      syncAct(() => {
        f.store.dispatch(
          createChatWithId({ id: chatId, locallyCreated: true }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId }));
      });
      const opened = openChatForSubscription(f.store, chatId);
      f.calls[0].reply("created");
      await opened;
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(busKey(chatId));
      const keys = await f.restart();
      syncAct(() =>
        f.store.dispatch(setChatModel({ chatId, model: "new/model" })),
      );
      await f.settle();
      expect(f.calls).toHaveLength(1);
      await f.roots();
      expect(f.calls[1].command.resume_worker).toBe("worker-new");
      expect(keys()).toEqual([]);
      f.calls[1].reply();
      await f.settle();
      expect(keys()).toEqual([busKey(chatId)]);
      expect(f.calls).toHaveLength(2);
      await f.send(
        { ...chatSnapshot(chatId), settings_revision: f.revision },
        "0",
        "after-open",
      );
      expect(f.calls[2].command).toMatchObject({
        type: "set_params_versioned",
        mutation: {
          expected_revision: f.revision,
          patch: { model: "new/model" },
        },
      });
    } finally {
      f.close();
    }
  });

  it("keeps an interrupted user message unconfirmed without sending it again", async () => {
    const f = await restartFixture("a");
    try {
      const send = submitChatMessage(f.store, { chatId: "a", content: "once" });
      await f.settle();
      expect(f.calls[0].command.type).toBe("user_message");
      await f.restart();
      await f.roots();
      f.calls[1].reply();
      await f.settle();
      await f.send(
        { ...chatSnapshot("a"), settings_revision: f.revision },
        "0",
        "resumed",
      );
      f.calls[0].reply("queued");
      await expect(send).resolves.toBe(false);
      expect(f.calls.map(({ command }) => command.type)).toEqual([
        "user_message",
        "open_chat",
      ]);
      expect(pendingSubmissionScope(f.store, "a").getSnapshot()).toMatchObject([
        {
          text: "once",
          phase: "unknown",
          detail: expect.stringMatching(/restarted/) as unknown,
        },
      ]);
    } finally {
      f.close();
    }
  });

  it("holds all chat keys before hello sync and admits only each confirmed existing chat", async () => {
    const f = await restartFixture("a", "b");
    const topics = [
      "chat.settings",
      "chat.submission",
      "chat.persistence",
      "chat.skills",
      "exec.list",
      "python.workspace",
    ] as const;
    try {
      syncAct(() => {
        for (const topic of topics)
          f.store.dispatch(subscribeToBus({ topic, chat_id: "a" }, vi.fn()));
        f.store.dispatch(
          createChatWithId({ id: "unsent", locallyCreated: true }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId: "unsent" }));
      });
      await f.settle();
      const keys = [
        busKey("a"),
        ...topics.map((topic) => ({ ...busKey("a"), topic })),
      ];
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining(keys),
      );
      const chatKeys = await f.restart();
      expect(chatKeys()).toEqual([]);
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining([
          restartRoots,
          { ...restartRoots, topic: "history.list" },
        ]),
      );
      expect(f.calls).toHaveLength(0);
      expect(f.runtime("a")?.sse_status_authoritative).toBe(false);
      await f.roots();
      expect(f.calls.map(({ id }) => id).sort()).toEqual(["a", "b"]);
      for (const { command } of f.calls)
        expect(command).toEqual({
          type: "open_chat",
          client_request_id: expect.any(String) as unknown,
          resume_worker: "worker-new",
        });
      expect(chatKeys()).toEqual([]);
      f.calls.find(({ id }) => id === "b")?.reply();
      await f.settle();
      expect(chatKeys()).toEqual([busKey("b")]);
      await f.send(chatSnapshot("b", "1"), "0", "new-b");
      expect(f.runtime("b")?.last_applied_seq).toBe("1");
      f.calls.find(({ id }) => id === "a")?.reply();
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining(keys),
      );
      expect(chatKeys()).not.toContainEqual(busKey("unsent"));
      await f.send(chatSnapshot("a", "2"), "0", "new-a");
      expect(f.runtime("a")?.sse_status_authoritative).toBe(true);
      await f.restart();
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining(keys),
      );
      expect(f.calls).toHaveLength(2);
    } finally {
      f.close();
    }
  });

  it.each([404, 409, "created", "wrong request"] as const)(
    "never falls back to creation on %s; Retry remains existing-only",
    async (failure) => {
      const f = await restartFixture("a");
      try {
        const keys = await f.restart();
        await f.roots();
        expect(f.calls).toHaveLength(1);
        f.calls[0].reply(failure);
        await f.settle();
        expect(
          selectSubscriptionFailureById(f.store.getState(), "a"),
        ).toBeTruthy();
        expect(keys()).toEqual([]);
        syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "a" })));
        await f.settle();
        expect(f.calls.map(({ command }) => command.resume_worker)).toEqual([
          "worker-new",
          "worker-new",
        ]);
        f.calls[1].reply();
        await f.settle();
        expect(keys()).toEqual([busKey("a")]);
        await f.send(chatSnapshot("a"), "0", "fresh");
        expect(
          selectSubscriptionFailureById(f.store.getState(), "a"),
        ).toBeFalsy();
      } finally {
        f.close();
      }
    },
  );

  it.each(["different root", "different secondary root", "unavailable"])(
    "keeps old chat identifiers off a worker with %s",
    async (scope) => {
      const f = await restartFixture("a");
      try {
        const keys = await f.restart();
        if (scope === "unavailable") {
          f.bus.emit({
            v: 1,
            ...f.bus.meta("a", "0"),
            ...restartRoots,
            type: "unavailable",
            payload: { code: "unavailable" },
          });
          await f.settle();
        } else
          await f.roots(
            scope === "different root" ? ["/foreign"] : [f.root, "/foreign"],
          );
        expect(f.calls).toHaveLength(0);
        expect(keys()).toEqual([]);
        expect(
          selectSubscriptionFailureById(f.store.getState(), "a"),
        ).toBeTruthy();
      } finally {
        f.close();
      }
    },
  );

  it.each([
    "unmount",
    "stop",
    "new hello",
    "revoked",
    "root change",
    "account change",
  ])("rejects a late receipt after %s", async (event) => {
    const f = await restartFixture("a");
    try {
      const keys = await f.restart();
      await f.roots();
      expect(f.calls).toHaveLength(1);
      if (event === "new hello") await f.restart("newer");
      else if (event === "revoked")
        f.bus.emit({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...busKey("a"), code: "revoked" },
        });
      else
        syncAct(() => {
          if (event === "unmount")
            f.store.dispatch(unregisterVisibleChatMount({ chatId: "a" }));
          if (event === "stop") f.store.dispatch(stopEventBus());
          if (event === "root change")
            f.store.dispatch(
              setCurrentProjectInfo({
                name: "other",
                workspaceRoots: ["/other"],
              }),
            );
          if (event === "account change")
            setEventBusAccount({ id: "other", role: "user" });
        });
      await f.settle();
      f.calls[0].reply();
      await f.settle();
      expect(keys()).toEqual([]);
      expect(f.calls).toHaveLength(1);
      if (event === "new hello") {
        await f.roots();
        expect(f.calls[1].command.resume_worker).toBe("newer");
        f.calls[1].reply();
        await f.settle();
        expect(keys()).toEqual([busKey("a")]);
      }
    } finally {
      f.close();
      setEventBusAccount(null);
    }
  });
});

describe("chat.thread adapter", () => {
  it("does not reopen an evicted member chat when a snapshot beats unmount", async () => {
    vi.useFakeTimers();
    setEventBusAccount({ id: "member", role: "user" });
    const f = setup("withdrawn", "sibling");
    try {
      await f.settle();
      await f.send(chatSnapshot("withdrawn"), "0");
      expect(f.runtime("withdrawn")?.snapshot_received).toBe(true);
      syncAct(() => {
        f.store.dispatch(
          sharedWorkspacesReceived({
            workspace: f.store.getState().workspace,
            chats: [],
            removed: ["withdrawn"],
            clearRemovedChats: true,
            closedResource: { kind: "chat", id: "withdrawn", denied: false },
          }),
        );
      });
      expect(f.runtime("withdrawn")).toBeNull();
      expect(selectVisibleChatMountIds(f.store.getState())).toContain(
        "withdrawn",
      );
      await f.send(chatSnapshot("withdrawn", "1"), "1");
      await f.send(chatSnapshot("sibling"), "0");
      expect(f.runtime("sibling")?.snapshot_received).toBe(true);
      expect(f.runtime("withdrawn")).toBeNull();
      expect(selectOpenThreadIds(f.store.getState())).not.toContain(
        "withdrawn",
      );
    } finally {
      f.close();
      setEventBusAccount(null);
    }
  });

  it("reopens a loaded chat on Retry after the engine unloads it", async () => {
    vi.useFakeTimers();
    const f = setup("idle");
    const incarnation = "12345678123442348223123456789abc";
    const opens: string[] = [];
    const original = f.bus.fetchMock.getMockImplementation();
    if (!original) throw new Error("Missing mock fetch");
    f.bus.fetchMock.mockImplementation((input, init) => {
      if (!String(input).endsWith("/v1/chats/idle/commands"))
        return original(input, init);
      const { type, client_request_id } = JSON.parse(String(init?.body)) as {
        type: string;
        client_request_id: string;
      };
      opens.push(type);
      return Promise.resolve(
        opens.length === 1
          ? new Response(null, { status: 503 })
          : Response.json({
              status: "existing",
              client_request_id,
              settings_revision: `${incarnation}.0000000000000000`,
              incarnation,
            }),
      );
    });
    const loaded = {
      ...chatSnapshot("idle"),
      messages: [
        { role: "user" as const, message_id: "kept", content: "Still here" },
      ],
    };
    const failure = () =>
      selectSubscriptionFailureById(f.store.getState(), "idle");
    const kept = () => selectKeepsTranscriptById(f.store.getState(), "idle");
    const retry = async () => {
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "idle" })));
      await f.settle();
    };
    try {
      await f.settle();
      await f.send(loaded, "0");
      f.bus.emit({
        v: 1,
        ...f.bus.meta("idle", "1"),
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      await f.settle();
      expect(failure()).toBeTruthy();
      expect(kept()).toBe(true);
      expect(opens).toEqual([]);

      await retry();
      expect(opens).toEqual(["open_chat"]);
      expect(failure()).toMatch(/503/);
      expect(kept()).toBe(true);

      await retry();
      expect(opens).toHaveLength(2);
      expect(failure()).toBeNull();
      await f.send(loaded, "0", "epoch-b");
      expect(failure()).toBeNull();
      expect(f.store.getState().connection.sseConnections.idle?.status).toBe(
        "connected",
      );
    } finally {
      f.close();
    }
  });

  it.each(["revoked", 403, 404])(
    "takes a loaded transcript away after %s",
    async (loss) => {
      vi.useFakeTimers();
      const f = setup("lost");
      const original = f.bus.fetchMock.getMockImplementation();
      if (!original) throw new Error("Missing mock fetch");
      let status = Number(loss);
      f.bus.fetchMock.mockImplementation((input, init) =>
        String(input).endsWith("/v1/chats/lost/commands")
          ? Promise.resolve(new Response(null, { status }))
          : original(input, init),
      );
      const expectLost = (reason: RegExp) => {
        const state = f.store.getState();
        expect(selectSubscriptionFailureById(state, "lost")).toMatch(reason);
        expect(selectKeepsTranscriptById(state, "lost")).toBe(false);
      };
      const retry = async () => {
        syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "lost" })));
        await f.settle();
      };
      try {
        await f.settle();
        await f.send(
          {
            ...chatSnapshot("lost"),
            messages: [{ role: "user" as const, content: "Private" }],
          },
          "0",
        );
        f.bus.emit({
          v: 1,
          ...f.bus.meta("lost", "1"),
          type: "unavailable",
          payload: { code: loss === "revoked" ? "revoked" : "unavailable" },
        });
        await f.settle();
        if (loss !== "revoked") await retry();
        expectLost(new RegExp(String(loss)));
        if (loss === "revoked") return;
        // A later failure that says nothing about access does not restore it.
        status = 503;
        await retry();
        expectLost(/503/);
      } finally {
        f.close();
      }
    },
  );

  it("opens a cold chat stub before admitting its first interests without probing for a 404", async () => {
    vi.useFakeTimers();
    const f = setup("live");
    const chatId = "unlisted";
    const reply = deferred();
    const original = f.bus.fetchMock.getMockImplementation();
    if (!original) throw new Error("Missing mock fetch");
    const open = vi.fn(async (init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as {
        type: string;
        client_request_id: string;
      };
      expect(body.type).toBe("open_chat");
      await reply.promise;
      const incarnation = "12345678123442348223123456789abc";
      return Response.json({
        status: "existing",
        client_request_id: body.client_request_id,
        settings_revision: `${incarnation}.0000000000000000`,
        incarnation,
      });
    });
    f.bus.fetchMock.mockImplementation((input, init) =>
      String(input).endsWith(`/v1/chats/${chatId}/commands`)
        ? open(init)
        : original(input, init),
    );
    try {
      await f.settle();
      const topics = ["exec.list", "chat.persistence"] as const;
      syncAct(() => {
        f.store.dispatch(createChatWithId({ id: "live", activate: false }));
        f.store.dispatch(createChatWithId({ id: chatId }));
        for (const topic of topics)
          f.store.dispatch(subscribeToBus({ topic, chat_id: chatId }, vi.fn()));
        f.store.dispatch(registerVisibleChatMount({ chatId }));
      });
      await f.settle();
      expect(f.bus.controls.map(({ replace }) => replace)).toEqual([
        [busKey("live")],
      ]);
      expect(open).toHaveBeenCalledOnce();
      expect(getChatById(f.store.getState(), chatId)).toMatchObject({
        id: chatId,
        session_state: undefined,
      });
      expect(getChatById(f.store.getState(), "live")?.session_state).toBe(
        "idle",
      );
      reply.resolve();
      await f.settle();
      expect(f.bus.controls).toHaveLength(2);
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining([
          busKey("live"),
          busKey(chatId),
          ...topics.map((topic) => ({ ...busKey(chatId), topic })),
        ]),
      );
      await f.send(chatSnapshot(chatId), "0");
      expect(f.runtime(chatId)?.snapshot_received).toBe(true);
      expect(open).toHaveBeenCalledOnce();
    } finally {
      f.close();
    }
  });

  it("does not request receipt topics for a restored chat before session admission", async () => {
    vi.useFakeTimers();
    const f = setup("existing");
    const receipts = renderHook(() => useSubmissionReceiptSubscriptions(), {
      wrapper: ({ children }: { children: ReactNode }) =>
        createElement(ReduxProvider, { store: f.store }, children),
    });
    const id = "restored";
    const topics = ["chat.settings", "chat.submission"].map((topic) => ({
      ...busKey(id),
      topic,
    }));
    const incarnation = "12345678123442348223123456789abc";
    const revision = `${incarnation}.0000000000000000`;
    const reply = deferred();
    const original = f.bus.fetchMock.getMockImplementation();
    if (!original) throw new Error("Missing mock fetch");
    const open = vi.fn(async (init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as {
        type: string;
        client_request_id: string;
      };
      expect(body.type).toBe("open_chat");
      await reply.promise;
      return Response.json({
        status: "existing",
        client_request_id: body.client_request_id,
        settings_revision: revision,
        incarnation,
      });
    });
    f.bus.fetchMock.mockImplementation((input, init) =>
      String(input).endsWith(`/v1/chats/${id}/commands`)
        ? open(init)
        : original(input, init),
    );
    try {
      await f.settle();
      syncAct(() => {
        f.store.dispatch(createChatWithId({ id }));
        f.store.dispatch(updateChatMetaById({ id, session_state: "idle" }));
      });
      await f.settle();
      expect(f.store.getState().chat.current_thread_id).toBe(id);
      f.bus.rejectAdmission(id);
      syncAct(() => f.store.dispatch(registerVisibleChatMount({ chatId: id })));
      await f.settle();
      expect(open).toHaveBeenCalledOnce();
      for (const key of topics) {
        expect(
          f.bus.controls.flatMap(({ replace = [], reset = [] }) => [
            ...replace,
            ...reset,
          ]),
        ).not.toContainEqual(key);
      }
      reply.resolve();
      await f.settle();
      await f.send({ ...chatSnapshot(id), settings_revision: revision }, "0");
      expect(open).toHaveBeenCalledOnce();
      expect(f.runtime(id)?.snapshot_received).toBe(true);
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining(topics),
      );
      expect(f.bus.streams).toHaveLength(1);
    } finally {
      receipts.unmount();
      f.close();
    }
  });

  it("confirms a pre-snapshot settings edit on chat.thread when the POST stalls", async () => {
    vi.useFakeTimers();
    const f = setup();
    const receipts = renderHook(() => useSubmissionReceiptSubscriptions(), {
      wrapper: ({ children }: { children: ReactNode }) =>
        createElement(ReduxProvider, { store: f.store }, children),
    });
    const chatId = "restored-live";
    const incarnation = "12345678123442348223123456789abc";
    const base = `${incarnation}.0000000000000000`;
    const revision = `${incarnation}.0000000000000001`;
    const settings = { ...busKey(chatId), topic: "chat.settings" } as const;
    const original = f.bus.fetchMock.getMockImplementation();
    if (!original) throw new Error("Missing mock fetch");
    const posts: unknown[] = [];
    f.bus.fetchMock.mockImplementation((input, init) => {
      if (String(input).endsWith(`/v1/chats/${chatId}/commands`)) {
        posts.push(JSON.parse(String(init?.body)));
        return new Promise<Response>(() => undefined);
      }
      return original(input, init);
    });
    const setModel = (model: string) =>
      syncAct(() => f.store.dispatch(setChatModel({ chatId, model })));
    try {
      syncAct(() => {
        f.store.dispatch(createChatWithId({ id: chatId }));
        f.store.dispatch(
          updateChatMetaById({ id: chatId, session_state: "idle" }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId }));
      });
      await f.settle();
      setModel("chosen/model");
      expect(posts).toHaveLength(0);
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(busKey(chatId));
      expect(f.bus.controls.at(-1)?.replace).not.toContainEqual(settings);
      const snapshot = chatSnapshot(chatId);
      await f.send({ ...snapshot, settings_revision: base }, "0");
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(settings);
      const active = f.runtime(chatId)?.settings_intent?.active;
      if (active?.kind !== "ordinary") throw new Error("Missing settings edit");
      expect(posts).toMatchObject([
        {
          type: "set_params_versioned",
          mutation: {
            mutation_id: active.id,
            expected_revision: base,
            patch: { model: "chosen/model" },
          },
        },
      ]);
      setModel("next/model");
      await f.send(
        {
          type: "thread_updated",
          chat_id: chatId,
          seq: "1",
          model: "chosen/model",
          settings_revision: revision,
        },
        "1",
      );
      // The settings lane's initial checkpoint includes the revision, not the mutation.
      f.bus.emit({
        ...f.bus.meta(chatId, "0"),
        ...settings,
        v: 1,
        type: "snapshot",
        payload: {
          type: "snapshot",
          chat_id: chatId,
          seq: "2",
          thread: { ...snapshot.thread, model: "chosen/model" },
          settings_revision: revision,
        },
      });
      await f.settle();
      expect(posts).toHaveLength(1);
      const receipt = {
        type: "send_event",
        topic: "chat.settings",
        chat_id: chatId,
        seq: "2",
        incarnation,
        send_seq: 1,
        event: {
          kind: "settings_applied",
          status: "applied",
          mutation_id: active.id,
          result_revision: revision,
          current_revision: revision,
          changed: true,
        },
      };
      // A new outer cursor cannot make a duplicate inner sequence authoritative.
      await f.send({ ...receipt, seq: "1" }, "2");
      expect(posts).toHaveLength(1);
      await f.send(receipt, "3");
      expect(posts).toHaveLength(2);
      expect(posts[1]).toMatchObject({
        type: "set_params_versioned",
        mutation: {
          expected_revision: revision,
          patch: { model: "next/model" },
        },
      });
      const next = f.runtime(chatId)?.settings_intent?.active;
      expect(next).toBeDefined();
      expect(next?.id).not.toBe(active.id);
      f.bus.emit({
        ...f.bus.meta(chatId, "1"),
        ...settings,
        v: 1,
        type: "delta",
        payload: receipt,
      });
      await f.settle();
      expect(f.runtime(chatId)?.settings_intent?.active).toEqual(next);
      expect(posts).toHaveLength(2);
    } finally {
      receipts.unmount();
      f.close();
    }
  });

  it("admits all six desired chat-scoped topics only after Open on the same stream", async () => {
    vi.useFakeTimers();
    const f = setup("existing");
    const incarnation = "12345678123442348223123456789abc";
    const revision = `${incarnation}.0000000000000000`;
    const openReply = deferred();
    const original = f.bus.fetchMock.getMockImplementation();
    f.bus.fetchMock.mockImplementation(async (input, init) => {
      if (String(input).endsWith("/v1/chats/fresh/commands")) {
        const { type, client_request_id } = JSON.parse(String(init?.body)) as {
          type: string;
          client_request_id: string;
        };
        expect(type).toBe("open_chat");
        await openReply.promise;
        return Response.json({
          status: "created",
          client_request_id,
          settings_revision: revision,
          incarnation,
        });
      }
      if (!original) throw new Error("Missing mock fetch");
      return original(input, init);
    });
    const topics = [
      "chat.thread",
      "chat.settings",
      "chat.submission",
      "chat.persistence",
      "chat.skills",
      "exec.list",
    ] as const satisfies readonly Topic[];
    const projections = vi.fn();
    const global = {
      topic: "exec.list",
      scope: { kind: "project", project_id: PROJECT },
    };
    try {
      syncAct(() => {
        f.store.dispatch(
          createChatWithId({ id: "fresh", locallyCreated: true }),
        );
        for (const topic of topics)
          f.store.dispatch(
            subscribeToBus({ topic, chat_id: "fresh" }, projections),
          );
        f.store.dispatch(
          subscribeToBus({ topic: "exec.list" }, () => undefined),
        );
      });
      await f.settle();
      const opening = openChatForSubscription(f.store, "fresh");
      await f.settle();
      expect(f.bus.controls).toHaveLength(1);
      expect(f.bus.controls[0].replace).toEqual(
        expect.arrayContaining([global, busKey("existing")]),
      );
      expect(f.bus.controls[0].replace).toHaveLength(2);
      expect(projections).not.toHaveBeenCalled();
      openReply.resolve();
      await opening;
      await f.settle();
      const keys = topics.map((topic) => ({ ...busKey("fresh"), topic }));
      expect(f.bus.controls).toHaveLength(2);
      expect(f.bus.controls[1].replace).toEqual(
        expect.arrayContaining([...keys, global, busKey("existing")]),
      );
      for (const key of keys)
        f.bus.emit({
          ...f.bus.meta("fresh", "0"),
          ...key,
          v: 1,
          type: "snapshot",
          payload:
            key.topic === "chat.persistence"
              ? {
                  incarnation,
                  live_version: 1,
                  saved_version: 1,
                  pending_since: null,
                  status: "saved",
                }
              : {},
        });
      await f.settle();
      expect(
        projections.mock.calls.map(
          ([frame]) => (frame as { topic: Topic }).topic,
        ),
      ).toEqual(topics);
      expect(f.bus.streams).toHaveLength(1);
    } finally {
      f.close();
    }
  });
  it("admits fresh chat agent events when the roster closes during reconnect", async () => {
    vi.useFakeTimers();
    const f = setup("a");
    const rootsKey = {
      topic: "workspace.roots" as const,
      scope: { kind: "project" as const, project_id: PROJECT },
    };
    const rosterKey = { ...busKey("a"), topic: "agents.status" as const };
    const agent = normalizeBackgroundAgentSummary({
      agent_id: "fresh-chat-agent",
      parent_chat_id: "a",
      child_chat_id: null,
      kind: "subagent",
      status: "running",
      title: "Fresh chat agent",
      progress: null,
      last_activity: null,
      diff_summary: null,
      conflict_summary: null,
      result_summary: null,
      error: null,
      started_at: null,
      finished_at: null,
      change_seq: 1,
    });
    const previous = { ...agent, agent_id: "previous-roster-agent" };
    const oldSource = selectAgentRosterSource(f.store.getState());
    const closeRoster = f.store.dispatch(
      subscribeToBus({ topic: "agents.status", chat_id: "a" }, (frame) => {
        f.store.dispatch(receiveAgentRosterProjection(oldSource, "a", frame));
      }),
    );
    try {
      await f.settle();
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "0"),
        ...rootsKey,
        type: "snapshot",
        payload: { workspace_roots: [], project_root: null },
      });
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toContainEqual(rosterKey);
      f.bus.emit({
        v: 1,
        ...f.bus.meta("a", "0"),
        ...rosterKey,
        type: "snapshot",
        payload: [previous],
      });
      await f.send(chatSnapshot("a"), "0");
      expect(Object.values(f.store.getState().agentsPanel.rosters)).toEqual([
        [previous],
      ]);

      const from = f.bus.controls.length;
      f.bus.end();
      await asyncAct(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(f.bus.streams).toHaveLength(2);
      expect(f.bus.controls[from]?.replace).toEqual([rootsKey, busKey("a")]);
      expect(f.store.getState().agentsPanel.rosters).toEqual({});
      expect(
        selectAgentRosterSource(f.store.getState()).generation,
      ).toBeGreaterThan(oldSource.generation);
      closeRoster();
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toEqual([busKey("a")]);

      await f.send(chatSnapshot("a", "10"), "0");
      await f.send(
        { type: "background_agent_updated", chat_id: "a", seq: "11", agent },
        "1",
      );
      await f.send(queue("a", "12"), "2");
      expect(f.runtime("a")?.background_agents[agent.agent_id]).toMatchObject(
        agent,
      );
      expect(f.store.getState().agentsPanel.liveAgents).toEqual({
        [agent.agent_id]: agent,
      });
      expect(f.store.getState().agentsPanel.rosters).toEqual({});
      expect(
        f.store.dispatch(
          receiveAgentRosterProjection(oldSource, "a", {
            v: 1,
            ...f.bus.meta("a", "0"),
            ...rosterKey,
            type: "snapshot",
            payload: [previous],
          }),
        ),
      ).toBeUndefined();
      expect(
        f.store.dispatch(
          receiveAgentRosterEvent(oldSource, {
            type: "background_agent_updated",
            chat_id: "a",
            seq: "13",
            agent: { ...agent, title: "Old receipt", change_seq: 200 },
          }),
        ),
      ).toBe(false);
      expect(f.store.getState().agentsPanel.liveAgents).toEqual({
        [agent.agent_id]: agent,
      });
      expect(f.store.getState().agentsPanel.rosters).toEqual({});
      expect(
        f.bus.controls.slice(from).map(({ replace, reset }) => ({
          replace,
          reset,
        })),
      ).toEqual([
        { replace: [rootsKey, busKey("a")] },
        { replace: [busKey("a")] },
      ]);
      expect(f.bus.streams).toHaveLength(2);
    } finally {
      f.close();
    }
  });

  it("shares one physical stream, deduplicates mounts and requests a fresh cut on remount", async () => {
    vi.useFakeTimers();
    const f = setup("a", "b");
    try {
      await f.settle();
      expect(f.bus.controls[0].replace).toEqual([busKey("a"), busKey("b")]);
      await f.send(chatSnapshot("a", "9"), "0");
      syncAct(() => {
        f.store.dispatch(registerVisibleChatMount({ chatId: "a" }));
      });
      await f.settle();
      expect(f.store.getState().connection.sseConnections.a?.status).toBe(
        "connected",
      );
      expect(f.runtime("a")?.last_applied_seq).toBe("9");
      expect(f.bus.controls).toHaveLength(1);
      syncAct(() => {
        f.store.dispatch(unregisterVisibleChatMount({ chatId: "a" }));
      });
      syncAct(() => {
        f.store.dispatch(unregisterVisibleChatMount({ chatId: "a" }));
      });
      await f.settle();
      expect(f.bus.controls).toHaveLength(2);
      expect(f.bus.controls[1]).toMatchObject({ replace: [busKey("b")] });
      expect(f.bus.controls[1].reset).toBeUndefined();
      syncAct(() => {
        f.store.dispatch(registerVisibleChatMount({ chatId: "a" }));
      });
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toEqual([
        busKey("b"),
        busKey("a"),
      ]);
      expect(f.bus.streams).toHaveLength(1);
      await f.send(chatSnapshot("a", "17"), "2");
      expect(f.runtime("a")?.last_applied_seq).toBe("17");
    } finally {
      f.close();
    }
  });

  it("isolates an inner sequence gap, suppresses duplicate deltas, and resumes both topics", async () => {
    vi.useFakeTimers();
    const f = setup("a", "b");
    try {
      await f.settle();
      await f.send(chatSnapshot("a", "100"), "0");
      await f.send(chatSnapshot("b", "10"), "0");
      await f.send(queue("a", "101"), "1");
      await f.send(queue("a", "101", 3), "2");
      expect(f.runtime("a")?.last_applied_seq).toBe("101");
      await f.send(queue("a", "103"), "3");
      expect(f.bus.controls.at(-1)).toMatchObject({ reset: [busKey("a")] });
      expect(f.runtime("a")?.last_applied_seq).toBe("101");
      const ignored = {
        type: "send_event",
        chat_id: "b",
        seq: "11",
        event: {},
      };
      await f.send(ignored, "1");
      await f.send(queue("b", "12"), "2");
      expect(f.runtime("b")?.last_applied_seq).toBe("12");
      await f.send(chatSnapshot("a", "103"), "3");
      await f.send(queue("a", "104"), "4");
      expect(f.runtime("a")?.last_applied_seq).toBe("104");
      expect(f.bus.streams).toHaveLength(1);
      expect(f.bus.controls).toHaveLength(2);
    } finally {
      f.close();
    }
  });

  it("consumes invalid roster events without triggering resets, and isolates auth failure", async () => {
    vi.useFakeTimers();
    const f = setup("a", "b");
    try {
      await f.settle();
      await f.send(chatSnapshot("a"), "0");
      await f.send(
        {
          type: "background_agent_updated",
          chat_id: "a",
          seq: "1",
          agent: null,
        } as { type: string; chat_id: string },
        "1",
      );
      await f.send(queue("a", "2"), "2");
      expect(f.runtime("a")?.last_applied_seq).toBe("2");
      f.bus.emit({
        v: 1,
        ...f.bus.meta("b", "0"),
        type: "unavailable",
        payload: { code: "unauthorized" },
      });
      await f.settle();
      expect(selectSubscriptionFailureById(f.store.getState(), "b")).toMatch(
        /unauthorized/,
      );
      expect(f.store.getState().connection.sseConnections.a?.status).toBe(
        "connected",
      );
      expect(f.bus.controls).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it("keeps an unopened draft available and opens a missing restored chat again on Retry", async () => {
    vi.useFakeTimers();
    const f = setup();
    const incarnation = "12345678123442348223123456789abc";
    const revision = `${incarnation}.0000000000000000`;
    const opens: string[] = [];
    const original = f.bus.fetchMock.getMockImplementation();
    f.bus.fetchMock.mockImplementation((input, init) => {
      if (String(input).endsWith("/commands")) {
        const body = JSON.parse(String(init?.body)) as {
          type: string;
          client_request_id: string;
        };
        expect(body.type).toBe("open_chat");
        opens.push(String(input));
        return Promise.resolve(
          opens.length === 1
            ? new Response(null, { status: 404 })
            : Response.json({
                status: "existing",
                client_request_id: body.client_request_id,
                settings_revision: revision,
                incarnation,
              }),
        );
      }
      if (!original) throw new Error("Missing mock fetch");
      return original(input, init);
    });
    try {
      await f.settle();
      f.bus.rejectAdmission("missing");
      syncAct(() => {
        f.store.dispatch(
          createChatWithId({ id: "missing", openTab: false, activate: false }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId: "missing" }));
      });
      await f.settle();
      expect(opens).toHaveLength(1);
      expect(
        selectSubscriptionFailureById(f.store.getState(), "missing"),
      ).toMatch(/404/);
      syncAct(() => f.store.dispatch(requestSseRefresh({ chatId: "missing" })));
      await f.settle();
      expect(opens).toHaveLength(2);
      await f.send(chatSnapshot("missing"), "0");
      expect(f.runtime("missing")?.snapshot_received).toBe(true);

      syncAct(() => {
        f.store.dispatch(newChatAction());
      });
      const draft = f.store.getState().chat.current_thread_id;
      syncAct(() => {
        f.store.dispatch(registerVisibleChatMount({ chatId: draft }));
      });
      await f.settle();
      expect(
        selectSubscriptionFailureById(f.store.getState(), draft),
      ).toBeFalsy();
      expect(opens).toHaveLength(2);
      syncAct(() => {
        f.store.dispatch(
          requestBusTopicReset({ topic: "chat.thread", chat_id: draft }),
        );
      });
      await f.settle();
      expect(
        f.bus.controls.flatMap(({ replace }) => replace ?? []),
      ).not.toContainEqual(busKey(draft));
      expect(f.runtime(draft)?.snapshot_received).toBe(false);
    } finally {
      f.close();
    }
  });

  it("keeps all draft topics and commands off the wire until first Send adopts the canonical id", async () => {
    vi.useFakeTimers();
    const f = setup();
    const wrapper = ({ children }: { children: ReactNode }) =>
      createElement(ReduxProvider, { store: f.store }, children);
    const receipts = renderHook(() => useSubmissionReceiptSubscriptions(), {
      wrapper,
    });
    const canonicalId = "b72af69a-5064-4864-b75e-aead53b18ce8";
    const revision = "12345678123442348223123456789abc.0000000000000001";
    const postUrls: string[] = [];
    const original = f.bus.fetchMock.getMockImplementation();
    f.bus.fetchMock.mockImplementation((input, init) => {
      const url = String(input);
      if (url.endsWith("/v1/chats") || url.endsWith("/commands")) {
        postUrls.push(url);
        const body = JSON.parse(String(init?.body)) as {
          client_request_id: string;
          type?: string;
        };
        return Promise.resolve(
          url.endsWith("/v1/chats")
            ? Response.json({
                status: "created",
                chat_id: canonicalId,
                settings_revision: revision,
                client_request_id: body.client_request_id,
              })
            : Response.json(
                { status: "queued", client_request_id: body.client_request_id },
                { status: 202 },
              ),
        );
      }
      if (!original) throw new Error("Missing mock fetch");
      return original(input, init);
    });
    try {
      await f.settle();
      syncAct(() => f.store.dispatch(newOrdinaryChat()));
      const draftId = f.store.getState().chat.current_thread_id;
      syncAct(() => {
        f.store.dispatch(registerVisibleChatMount({ chatId: draftId }));
        f.store.dispatch(
          setChatModel({ chatId: draftId, model: "chosen/model" }),
        );
        f.store.dispatch(
          requestBusTopicReset({ topic: "chat.skills", chat_id: draftId }),
        );
      });
      await f.settle();
      expect(postUrls).toEqual([]);
      expect(JSON.stringify(f.bus.controls)).not.toContain(draftId);
      await asyncAct(async () => {
        await expect(
          submitChatMessage(f.store, { chatId: draftId, content: "hello" }),
        ).resolves.toBe(true);
      });
      syncAct(() => {
        f.store.dispatch(unregisterVisibleChatMount({ chatId: draftId }));
        f.store.dispatch(registerVisibleChatMount({ chatId: canonicalId }));
      });
      await f.settle();
      expect(postUrls.map((url) => new URL(url).pathname)).toEqual([
        "/v1/chats",
        `/v1/chats/${canonicalId}/commands`,
      ]);
      expect(JSON.stringify(f.bus.controls)).not.toContain(draftId);
      expect(f.runtime(canonicalId)?.snapshot_received).toBe(false);
      expect(f.bus.controls.at(-1)?.replace).toEqual(
        expect.arrayContaining([
          busKey(canonicalId),
          { ...busKey(canonicalId), topic: "chat.settings" },
          { ...busKey(canonicalId), topic: "chat.submission" },
        ]),
      );
    } finally {
      receipts.unmount();
      f.close();
    }
  });

  it("recovers a known history chat from an admission 404 without reconnecting other chats", async () => {
    vi.useFakeTimers();
    const f = setup("other");
    const incarnation = "12345678123442348223123456789abc";
    const original = f.bus.fetchMock.getMockImplementation();
    const open = vi.fn((init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as {
        type: string;
        client_request_id: string;
      };
      expect(body.type).toBe("open_chat");
      return Response.json({
        status: "existing",
        client_request_id: body.client_request_id,
        settings_revision: `${incarnation}.0000000000000000`,
        incarnation,
      });
    });
    f.bus.fetchMock.mockImplementation((input, init) => {
      if (String(input).endsWith("/commands"))
        return Promise.resolve(open(init));
      if (!original) throw new Error("Missing mock fetch");
      return original(input, init);
    });
    try {
      await f.settle();
      await f.send(chatSnapshot("other"), "0");
      f.bus.rejectAdmission("historic");
      syncAct(() => {
        f.store.dispatch(
          hydrateHistoryFromMeta([
            {
              id: "historic",
              title: "History",
              created_at: "2026-01-01",
              updated_at: "2026-01-01",
              model: "m",
              mode: "agent",
              message_count: 1,
              session_state: "idle",
              total_lines_added: 0,
              total_lines_removed: 0,
              tasks_total: 0,
              tasks_done: 0,
              tasks_failed: 0,
            },
          ]),
        );
        f.store.dispatch(
          createChatWithId({ id: "historic", openTab: false, activate: false }),
        );
        f.store.dispatch(registerVisibleChatMount({ chatId: "historic" }));
      });
      await f.settle();
      expect(open).toHaveBeenCalledTimes(1);
      await f.send(chatSnapshot("historic"), "0");
      expect(f.runtime("historic")?.snapshot_received).toBe(true);
      f.bus.emit({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...busKey("historic"), code: "revoked" },
      });
      await f.settle();
      await f.send(queue("other", "1"), "1");
      expect(f.runtime("other")?.last_applied_seq).toBe("1");
      expect(f.bus.streams).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it.each([
    "not_found",
    "unauthorized",
    "revoked",
    "reconnect",
    "late failure",
    "replacement not_found",
    "replacement revoked",
  ] as const)("fences restored history recovery after %s", async (outcome) => {
    vi.useFakeTimers();
    const f = setup();
    const chatId = "history-deep-link";
    const incarnation = "12345678123442348223123456789abc";
    const revision = `${incarnation}.0000000000000000`;
    const initialReply = deferred();
    const openReply = deferred();
    const original = f.bus.fetchMock.getMockImplementation();
    const open = vi.fn(async (init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as {
        type: string;
        client_request_id: string;
      };
      expect(body.type).toBe("open_chat");
      await openReply.promise;
      if (outcome === "late failure") throw new Error("Old open reply lost");
      return Response.json({
        status: "existing",
        client_request_id: body.client_request_id,
        settings_revision: revision,
        incarnation,
      });
    });
    f.bus.fetchMock.mockImplementation(async (input, init) => {
      if (String(input).endsWith(`/v1/chats/${chatId}/commands`))
        return open(init);
      if (!original) throw new Error("Missing mock fetch");
      return original(input, init);
    });

    try {
      await f.settle();
      f.bus.rejectAdmission(
        chatId,
        outcome === "unauthorized" ? "unauthorized" : "not_found",
        initialReply.promise,
      );
      const stopEarlyInterest = f.store.dispatch(
        subscribeToBus(
          { topic: "chat.thread", chat_id: chatId },
          () => undefined,
        ),
      );
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toEqual([busKey(chatId)]);
      expect(open).not.toHaveBeenCalled();
      syncAct(() => {
        f.store.dispatch(
          hydrateHistoryFromMeta([
            {
              id: chatId,
              title: "Saved history",
              model: "m",
              mode: "agent",
              created_at: "2026-01-01",
              updated_at: "2026-01-02",
              message_count: 1,
              total_lines_added: 0,
              total_lines_removed: 0,
              tasks_total: 0,
              tasks_done: 0,
              tasks_failed: 0,
            },
          ]),
        );
        const history = getChatById(f.store.getState(), chatId);
        if (!history) throw new Error("No saved history");
        f.store.dispatch(restoreChat(history));
        f.store.dispatch(registerVisibleChatMount({ chatId }));
      });
      await f.settle();
      stopEarlyInterest();
      const attempts = () =>
        f.bus.controls.filter(
          ({ replace }) =>
            replace?.some(
              (key) =>
                key.scope.kind === "project" && key.scope.chat_id === chatId,
            ),
        );
      expect(attempts()).toHaveLength(1);
      expect(open).toHaveBeenCalledOnce();

      if (outcome === "not_found") {
        openReply.resolve();
        await f.settle();
        expect(f.bus.controls.at(-1)).toBe(attempts()[0]);
        initialReply.resolve();
        await f.settle();
      } else {
        if (outcome === "revoked") {
          f.bus.emit({
            v: 1,
            topic: "_bus",
            type: "topic_error",
            payload: { ...busKey(chatId), code: "revoked" },
          });
        }
        initialReply.resolve();
        await f.settle();
        if (
          outcome === "reconnect" ||
          outcome === "late failure" ||
          outcome === "replacement not_found" ||
          outcome === "replacement revoked"
        ) {
          const replacementBlocked =
            outcome === "replacement not_found" ||
            outcome === "replacement revoked";
          if (replacementBlocked) f.bus.rejectAdmission(chatId);
          f.bus.end();
          await asyncAct(async () => {
            await vi.advanceTimersByTimeAsync(500);
          });
          expect(f.bus.streams).toHaveLength(2);
          expect(open).toHaveBeenCalledOnce();
          if (outcome === "late failure") {
            await f.send(
              {
                ...chatSnapshot(chatId),
                settings_revision: revision,
              },
              "0",
            );
            expect(f.runtime(chatId)?.settings_revision).toBe(revision);
          }
          if (outcome === "replacement revoked") {
            f.bus.emit({
              v: 1,
              topic: "_bus",
              type: "topic_error",
              payload: { ...busKey(chatId), code: "revoked" },
            });
            await f.settle();
            expect(
              selectSubscriptionFailureById(f.store.getState(), chatId),
            ).toMatch(/revoked/);
          }
        } else {
          expect(
            selectSubscriptionFailureById(f.store.getState(), chatId),
          ).toMatch(outcome);
          syncAct(() => f.store.dispatch(requestSseRefresh({ chatId })));
          await f.settle();
          expect(attempts()).toHaveLength(1);
        }
        const controls = f.bus.controls.length;
        openReply.resolve();
        await f.settle();
        if (outcome === "replacement not_found") {
          expect(open).toHaveBeenCalledTimes(2);
          expect(f.bus.controls).toHaveLength(controls + 1);
          expect(f.bus.controls.at(-1)?.replace).toEqual([busKey(chatId)]);
          await f.send(
            {
              ...chatSnapshot(chatId),
              settings_revision: revision,
            },
            "0",
          );
          expect(f.runtime(chatId)?.settings_revision).toBe(revision);
          return;
        }
        expect(f.bus.controls).toHaveLength(controls);
        expect(open).toHaveBeenCalledOnce();
        if (outcome === "late failure") {
          expect(
            selectSubscriptionFailureById(f.store.getState(), chatId),
          ).toBeFalsy();
          expect(f.runtime(chatId)?.settings_revision).toBe(revision);
        }
        return;
      }
      expect(attempts()).toHaveLength(2);
      expect(f.bus.controls.at(-1)?.replace).toEqual([busKey(chatId)]);
      expect(f.bus.controls.at(-1)?.reset).toBeUndefined();

      const snapshot = {
        ...chatSnapshot(chatId),
        settings_revision: revision,
        messages: [{ role: "user", content: "Saved prompt" }],
      };
      await f.send(snapshot, "0");
      expect(f.runtime(chatId)?.thread.messages).toMatchObject(
        snapshot.messages,
      );
      expect(f.runtime(chatId)?.settings_revision).toBe(revision);
      expect(open).toHaveBeenCalledOnce();
      expect(f.bus.streams).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it("removes both approval controls on key revocation and restores them only after fresh snapshots", async () => {
    vi.useFakeTimers();
    const f = setup("a", "b");
    const pauseReason = {
      type: "confirmation",
      tool_name: "shell",
      command: "ls",
      rule: "confirm",
      tool_call_id: "paused-tool",
      integr_config_path: null,
    };
    const snapshot = (id: string) => {
      const base = chatSnapshot(id);
      return {
        ...base,
        runtime: {
          ...base.runtime,
          paused: true,
          pause_reasons: [pauseReason],
          python_approvals: [pythonApproval],
        },
      };
    };
    const approvals = (id: string) => ({
      ordinary: selectThreadConfirmationById(f.store.getState(), id),
      python: f.runtime(id)?.pythonApprovals,
    });
    const live = {
      ordinary: { pause: true, pause_reasons: [pauseReason] },
      python: { [pythonApproval.request_id]: pythonApproval },
    };
    const cleared = {
      ordinary: { pause: false, pause_reasons: [] },
      python: {},
    };
    try {
      await f.settle();
      await f.send(snapshot("a"), "0");
      await f.send(snapshot("b"), "0");
      expect(approvals("a")).toMatchObject(live);
      expect(approvals("b")).toMatchObject(live);
      f.bus.emit({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...busKey("a"), code: "revoked" },
      });
      await f.settle();
      expect(approvals("a")).toMatchObject(cleared);
      expect(approvals("b")).toMatchObject(live);
      f.bus.end();
      await asyncAct(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(f.bus.streams).toHaveLength(2);
      expect(approvals("a")).toMatchObject(cleared);
      expect(approvals("b")).toMatchObject(cleared);
      await f.send(snapshot("a"), "0", "restored-epoch");
      expect(approvals("a")).toMatchObject(live);
      expect(approvals("b")).toMatchObject(cleared);
    } finally {
      f.close();
    }
  });

  it.each(["revoked", "unauthorized"] as const)(
    "keeps pending text when a receipt topic is %s without interrupting a sibling Send",
    async (code) => {
      vi.useFakeTimers();
      const f = setup("a", "b");
      const receipts = renderHook(() => useSubmissionReceiptSubscriptions(), {
        wrapper: ({ children }: { children: ReactNode }) =>
          createElement(ReduxProvider, { store: f.store }, children),
      });
      const original = f.bus.fetchMock.getMockImplementation();
      const release = deferred();
      const revision = "12345678123442348223123456789abc.0000000000000000";
      const commands = vi.fn(async (input: string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body)) as {
          type: string;
          client_request_id: string;
        };
        expect(body.type).toBe("user_message");
        if (input.endsWith("/a/commands")) await release.promise;
        return Response.json(
          {
            status: "queued",
            client_request_id: body.client_request_id,
          },
          { status: 202 },
        );
      });
      f.bus.fetchMock.mockImplementation(async (input, init) => {
        if (String(input).endsWith("/commands"))
          return commands(String(input), init);
        if (!original) throw new Error("Missing mock fetch");
        return original(input, init);
      });
      try {
        await f.settle();
        const a = {
          ...chatSnapshot("a"),
          settings_revision: revision,
        };
        const b = {
          ...chatSnapshot("b"),
          settings_revision: revision,
        };
        await f.send(a, "0");
        await f.send(b, "0");
        let sending: Promise<boolean> | undefined;
        syncAct(() => {
          sending = submitChatMessage(f.store, {
            chatId: "a",
            content: "keep the pending text",
          });
        });
        await asyncAct(async () => {
          await expect(
            submitChatMessage(f.store, {
              chatId: "b",
              content: "sibling text",
            }),
          ).resolves.toBe(true);
        });
        await f.settle();
        const key = {
          ...busKey("a"),
          topic: code === "revoked" ? "chat.submission" : "chat.settings",
        } as const;
        expect(f.bus.controls.at(-1)?.replace).toContainEqual(key);
        f.bus.emit({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...key, code },
        });
        await f.settle();
        const pending = () =>
          pendingSubmissionScope(f.store, "a").getSnapshot();
        const unknown = [
          {
            phase: "unknown",
            text: "keep the pending text",
            detail: expect.stringMatching(/chat access was lost/i) as unknown,
          },
        ];
        expect(pending()).toMatchObject(unknown);
        expect(pendingSubmissionScope(f.store, "b").getSnapshot()).toEqual([]);
        release.resolve();
        await asyncAct(async () => {
          if (!sending) throw new Error("Send was not started");
          await expect(sending).resolves.toBe(false);
        });
        expect(pending()).toMatchObject(unknown);
        expect(commands).toHaveBeenCalledTimes(2);
        expect(f.bus.streams).toHaveLength(1);
      } finally {
        receipts.unmount();
        f.close();
      }
    },
  );

  it.each(["error", "disconnect", "manual disconnect", "reconnect", "gap"])(
    "clears live approvals on %s and only restores them from a fresh snapshot",
    async (loss) => {
      vi.useFakeTimers();
      const f = setup("a");
      try {
        await f.settle();
        const snapshot = chatSnapshot("a");
        const approval = {
          type: "python_approval_requested",
          chat_id: "a",
          seq: "1",
          request: pythonApproval,
        };
        await f.send(snapshot, "0");
        await f.send(approval, "1");
        expect(f.runtime("a")?.pythonApprovals).toEqual({
          [pythonApproval.request_id]: pythonApproval,
        });
        if (loss === "error") {
          f.bus.emit({
            v: 1,
            topic: "_bus",
            type: "topic_error",
            payload: { ...busKey("a"), code: "unavailable" },
          });
        } else if (loss === "disconnect") {
          f.bus.end();
        } else if (loss === "manual disconnect") {
          syncAct(() => {
            f.store.dispatch(stopEventBus());
          });
        } else if (loss === "reconnect") {
          syncAct(() => {
            f.store.dispatch(requestSseRefresh({ chatId: "a" }));
          });
        } else {
          await f.send(queue("a", "4"), "2");
        }
        await f.settle();
        expect(f.runtime("a")?.pythonApprovals).toEqual({});
        if (loss === "disconnect" || loss === "manual disconnect") {
          if (loss === "manual disconnect")
            syncAct(() => {
              f.store.dispatch(startEventBus());
            });
          await asyncAct(async () => {
            await vi.advanceTimersByTimeAsync(401);
          });
        } else if (loss === "error") {
          syncAct(() => {
            f.store.dispatch(requestSseRefresh({ chatId: "a" }));
          });
          await f.settle();
        }
        await f.send({ ...approval, seq: "6" } as typeof approval, "3");
        expect(f.runtime("a")?.pythonApprovals).toEqual({});
        await f.send(
          {
            ...snapshot,
            seq: "7",
            runtime: {
              ...snapshot.runtime,
              python_approvals: [pythonApproval],
            },
          } as typeof snapshot,
          "4",
        );
        expect(f.runtime("a")?.pythonApprovals).toEqual({
          [pythonApproval.request_id]: pythonApproval,
        });
      } finally {
        f.close();
      }
    },
  );

  it("hydrates settings, engine identity and history only at the completed snapshot", async () => {
    vi.useFakeTimers();
    const f = setup("a");
    try {
      await f.settle();
      const snapshot = {
        ...chatSnapshot("a", "7"),
        settings_revision: "a-revision-7",
        engine_instance_id: "00000000-0000-4000-8000-0000000000aa",
        messages: [
          { role: "user", content: "Previous message", message_id: "m" },
        ],
      };
      const frames = chunkSnapshot(snapshot, f.bus.meta("a", "0"), 128);
      for (const frame of frames.slice(0, -1)) f.bus.emit(frame);
      await f.settle();
      expect(f.runtime("a")?.snapshot_received).toBe(false);
      expect(f.runtime("a")?.settings_revision).toBeUndefined();
      f.bus.emit(frames[frames.length - 1]);
      await f.settle();
      expect(f.runtime("a")).toMatchObject({
        settings_revision: "a-revision-7",
        settings_profile: "versioned",
        engine_instance_id: snapshot.engine_instance_id,
        snapshot_received: true,
        last_applied_seq: "7",
        thread: { messages: snapshot.messages },
      });
      const changed = {
        type: "thread_updated",
        chat_id: "a",
        seq: "8",
        settings_revision: "a-revision-8",
      };
      await f.send(changed, "1");
      expect(f.runtime("a")?.settings_revision).toBe("a-revision-8");
      syncAct(() => {
        f.store.dispatch(requestSseRefresh({ chatId: "a" }));
      });
      await f.settle();
      expect(f.bus.controls.at(-1)?.reset).toEqual([busKey("a")]);
      expect(f.runtime("a")?.settings_revision).toBeUndefined();
      expect(f.bus.streams).toHaveLength(1);
    } finally {
      f.close();
    }
  });

  it("publishes the first visible delta immediately, then batches until stream_finished", async () => {
    vi.useFakeTimers();
    const f = setup("a");
    try {
      await f.settle();
      await f.send(
        {
          ...chatSnapshot("a", "4"),
          messages: [{ role: "assistant", content: "", message_id: "m" }],
        } as ReturnType<typeof chatSnapshot>,
        "0",
      );
      await f.send(
        {
          type: "stream_delta",
          chat_id: "a",
          seq: "5",
          message_id: "m",
          ops: [{ op: "append_content", text: " " }],
        },
        "1",
      );
      expect(f.runtime("a")?.thread.messages[0].content).toBe("");
      for (let n = 1; n <= 10; n++) {
        const delta = {
          type: "stream_delta",
          chat_id: "a",
          seq: String(5 + n),
          message_id: "m",
          ops: [{ op: "append_content", text: String(n % 10) }],
        };
        f.bus.chat(delta, String(n + 1));
      }
      await f.settle();
      expect(f.runtime("a")?.thread.messages[0].content).toBe(" 1");
      const finish = {
        type: "stream_finished",
        chat_id: "a",
        seq: "16",
        message_id: "m",
        finish_reason: "stop",
      };
      await f.send(finish, "12");
      expect(f.runtime("a")?.thread.messages[0].content).toBe(" 1234567890");
      expect(f.runtime("a")?.last_applied_seq).toBe("16");
    } finally {
      f.close();
    }
  });

  it.each([
    { op: "append_reasoning", text: "thinking" },
    {
      op: "set_thinking_blocks",
      blocks: [{ type: "thinking", signature: "sig" }],
    },
    {
      op: "set_tool_calls",
      tool_calls: [
        {
          id: "skill",
          type: "function",
          function: { name: "activate_skill", arguments: "{}" },
        },
      ],
    },
  ])("does not batch first answer text after $op", async (first) => {
    vi.useFakeTimers();
    const f = setup("a");
    try {
      await f.settle();
      await f.send(
        {
          ...chatSnapshot("a", "4"),
          messages: [{ role: "assistant", content: "", message_id: "m" }],
        } as ReturnType<typeof chatSnapshot>,
        "0",
      );
      const delta = { type: "stream_delta", chat_id: "a", message_id: "m" };
      await f.send({ ...delta, seq: "5", ops: [first] }, "1");
      await f.send(
        { ...delta, seq: "6", ops: [{ op: "append_content", text: "answer" }] },
        "2",
      );
      expect(f.runtime("a")?.thread.messages[0].content).toBe("answer");
    } finally {
      f.close();
    }
  });

  it("requests a fresh baseline across an idle reconnect and releases hidden-page interests", async () => {
    vi.useFakeTimers();
    const f = setup("a");
    try {
      await f.settle();
      await f.send(chatSnapshot("a", "50"), "0");
      f.bus.end();
      await asyncAct(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(f.bus.streams).toHaveLength(2);
      expect(f.bus.controls.at(-1)?.replace).toEqual([busKey("a")]);
      await f.send(chatSnapshot("a", "50"), "0");
      await f.send(queue("a", "51"), "1");
      expect(f.runtime("a")?.last_applied_seq).toBe("51");
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value: "hidden",
      });
      syncAct(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await f.settle();
      expect(f.bus.controls.at(-1)?.replace).toEqual([]);
      expect(f.store.getState().connection.sseConnections.a).toBeUndefined();
    } finally {
      f.close();
    }
  });
});
