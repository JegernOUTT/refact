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
  submitChatMessage,
} from "../features/Chat/Thread/actions";
import { pendingSubmissionScope } from "../features/Chat/PendingSubmission/state";
import type { Topic } from "../services/refact/eventBus/protocol";
import { useSubmissionReceiptSubscriptions } from "../features/Chat/PendingSubmission/usePendingSubmissions";
import {
  selectRuntimeById,
  selectSubscriptionFailureById,
  selectThreadConfirmationById,
} from "../features/Chat/Thread/selectors";
import {
  requestBusTopicReset,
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

describe("chat.thread adapter", () => {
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
    try {
      await f.settle();
      syncAct(() => f.store.dispatch(createChatWithId({ id })));
      await f.settle();
      expect(f.store.getState().chat.current_thread_id).toBe(id);
      for (const key of topics) {
        expect(
          f.bus.controls.flatMap(({ replace }) => replace ?? []),
        ).not.toContainEqual(key);
      }
      syncAct(() => f.store.dispatch(registerVisibleChatMount({ chatId: id })));
      await f.settle();
      await f.send(chatSnapshot(id), "0");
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
