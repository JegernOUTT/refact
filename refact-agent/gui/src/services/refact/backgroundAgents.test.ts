import { configureStore, type Middleware } from "@reduxjs/toolkit";
import { afterEach, describe, expect, test, vi } from "vitest";

import type { EngineApiConfig } from "./apiUrl";
import {
  backgroundAgentsApi,
  receiveAgentRosterProjection,
} from "./backgroundAgents";
import type { ProjectionFrame } from "./eventBus/protocol";
import { decodeChatThreadEvent } from "./chatSubscription";
import type { RootState } from "../../app/store";
import {
  agentsPanelSlice,
  agentDisclosureDenied,
  agentRecoveryRequested,
  selectAgentRoster,
  agentSourceChanged,
  selectAgentRosterSource,
} from "../../features/AgentsPanel/agentsPanelSlice";
import { errorSlice } from "../../features/Errors/errorsSlice";

type FetchLike = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

type TestConfigState = EngineApiConfig & { apiKey: string | null };

function createTestStore(config: TestConfigState, actions: string[] = []) {
  const recordActions: Middleware = () => (next) => (action) => {
    const serialized = JSON.stringify(action);
    if (serialized) actions.push(serialized);
    return next(action);
  };
  return configureStore({
    reducer: {
      config: (state: TestConfigState = config) => state,
      current_project: (state = { name: "" }) => state,
      agentsPanel: agentsPanelSlice.reducer,
      error: errorSlice.reducer,
      [backgroundAgentsApi.reducerPath]: backgroundAgentsApi.reducer,
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware().concat(
        backgroundAgentsApi.middleware,
        recordActions,
      ),
  });
}

function rosterQuery(
  store: ReturnType<typeof createTestStore>,
  chatId: string,
) {
  return {
    chatId,
    source: selectAgentRosterSource(store.getState() as RootState),
  };
}

function projectRoster(
  store: ReturnType<typeof createTestStore>,
  payload: unknown = [],
  request = rosterQuery(store, "chat-1"),
  scopeChatId = request.chatId,
  type: ProjectionFrame["type"] = "snapshot",
) {
  return receiveAgentRosterProjection(request.source, request.chatId, {
    v: 1,
    topic: "agents.status",
    scope: { kind: "project", project_id: "test", chat_id: scopeChatId },
    type,
    epoch: "test",
    seq: "0",
    subscription_revision: 1,
    payload,
  })(store.dispatch, () => store.getState() as RootState);
}

function roster(store: ReturnType<typeof createTestStore>, chatId = "chat-1") {
  return selectAgentRoster(store.getState() as RootState, chatId);
}

function jsonResponse(data: unknown): Response {
  return new Response(JSON.stringify(data), {
    headers: { "Content-Type": "application/json" },
  });
}

function requestAt(
  fetchMock: ReturnType<typeof vi.fn<FetchLike>>,
  index: number,
): Request {
  const [input, init] = fetchMock.mock.calls[index];
  return input instanceof Request ? input : new Request(input, init);
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("backgroundAgentsApi", () => {
  test("rejects malformed roster disclosure without rejecting the next envelope", () => {
    const decoded = decodeChatThreadEvent(
      {
        type: "background_agent_updated",
        chat_id: "chat-1",
        seq: "1",
        agent: { agent_id: "invalid" },
      },
      "chat-1",
      "delta",
    );
    expect(decoded?.rosterValid).toBe(false);
    expect(decoded?.envelope.seq).toBe("1");
    expect(
      decodeChatThreadEvent(
        {
          type: "queue_updated",
          chat_id: "chat-1",
          seq: "2",
          queue_size: 0,
          queued_items: [],
        },
        "chat-1",
        "delta",
      )?.rosterValid,
    ).toBe(true);
  });

  test("uses the specified command URLs, credentials and request bodies", async () => {
    const fetchMock = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetchMock);
    fetchMock
      .mockResolvedValueOnce(jsonResponse({ success: true }))
      .mockResolvedValueOnce(jsonResponse({ success: true }));
    const store = createTestStore({
      host: "ide",
      lspPort: 8123,
      apiKey: "token",
    });

    projectRoster(store, [], rosterQuery(store, "chat one"));

    const cancel = store.dispatch(
      backgroundAgentsApi.endpoints.cancelBackgroundAgent.initiate({
        agentId: "agent/1",
        chatId: "chat one",
        source: rosterQuery(store, "chat one").source,
      }),
    );
    await cancel;
    const cancelRequest = requestAt(fetchMock, 0);
    expect(cancelRequest.method).toBe("POST");
    expect(cancelRequest.headers.get("authorization")).toBe("Bearer token");
    expect(new URL(cancelRequest.url).pathname).toBe(
      "/v1/background-agents/agent%2F1/cancel",
    );
    await expect(cancelRequest.clone().json()).resolves.toEqual({
      chat_id: "chat one",
      subtree: true,
    });

    const message = store.dispatch(
      backgroundAgentsApi.endpoints.messageBackgroundAgent.initiate({
        agentId: "agent-1",
        chatId: "chat one",
        source: rosterQuery(store, "chat one").source,
        text: "Please prioritize the tests.",
      }),
    );
    await message;
    const messageRequest = requestAt(fetchMock, 1);
    expect(messageRequest.method).toBe("POST");
    expect(messageRequest.headers.get("authorization")).toBe("Bearer token");
    expect(new URL(messageRequest.url).pathname).toBe(
      "/v1/background-agents/agent-1/message",
    );
    await expect(messageRequest.clone().json()).resolves.toEqual({
      chat_id: "chat one",
      text: "Please prioritize the tests.",
    });
  });

  test("normalizes camelCase bus agents", () => {
    const store = createTestStore({ host: "ide", lspPort: 8123, apiKey: null });
    projectRoster(store, [
      {
        agentId: "agent-1",
        parentChatId: "chat-1",
        childChatId: null,
        kind: "subagent",
        status: "running",
        model: "openai/gpt-5.6-terra",
        questions: [
          {
            id: "question-1",
            text: "Continue?",
            askedAt: "2026-01-01T00:00:00Z",
          },
        ],
      },
    ]);
    expect(roster(store)).toEqual([
      expect.objectContaining({
        agent_id: "agent-1",
        parent_chat_id: "chat-1",
        model: "openai/gpt-5.6-terra",
        plan_present: false,
        questions: [
          {
            id: "question-1",
            text: "Continue?",
            asked_at: "2026-01-01T00:00:00Z",
          },
        ],
      }),
    ]);
  });

  test.each([
    { agents: [] },
    [
      {
        agentId: "valid",
        parentChatId: "chat-1",
        kind: "subagent",
        status: "running",
      },
      { agentId: "missing-parent", kind: "subagent", status: "running" },
    ],
  ])("rejects malformed %j without authorizing a partial roster", (payload) => {
    const store = createTestStore({ host: "ide", lspPort: 8123, apiKey: null });
    projectRoster(store, payload);
    expect(roster(store)).toBeUndefined();
    expect(store.getState().agentsPanel.denied).toBe(true);
    expect(store.getState().agentsPanel.failure).toMatchObject({
      status: "CUSTOM_ERROR",
    });
  });

  test("requires a fresh exact-chat snapshot after denial and fences in-flight commands", async () => {
    let release: (response: Response) => void = () => {
      throw new Error("Request not started");
    };
    const fetchMock = vi.fn<FetchLike>().mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const store = createTestStore({
      host: "ide",
      lspPort: 8123,
      apiKey: "private-token",
    });
    const old = rosterQuery(store, "chat-1");
    const cancel = (request = rosterQuery(store, "chat-1")) =>
      store
        .dispatch(
          backgroundAgentsApi.endpoints.cancelBackgroundAgent.initiate({
            ...request,
            agentId: "old",
          }),
        )
        .unwrap();
    projectRoster(store, [], old);
    const pending = cancel();
    const rejected = expect(pending).rejects.toMatchObject({
      status: "CUSTOM_ERROR",
    });
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    store.dispatch(
      agentDisclosureDenied({
        source: old.source,
        error: { status: 403, data: null },
      }),
    );
    release(jsonResponse({ success: true }));
    await rejected;
    expect(roster(store)).toBeUndefined();
    await expect(cancel(old)).rejects.toMatchObject({ status: "CUSTOM_ERROR" });
    store.dispatch(agentRecoveryRequested());
    projectRoster(store, [], old);
    const current = rosterQuery(store, "chat-1");
    projectRoster(store, [], current, "other-chat");
    projectRoster(store, [], current, "chat-1", "delta");
    expect(roster(store)).toBeUndefined();
    await expect(cancel(current)).rejects.toMatchObject({
      status: "CUSTOM_ERROR",
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    projectRoster(store, [], current);
    expect(roster(store)).toEqual([]);
    await expect(
      cancel(rosterQuery(store, "other-chat")),
    ).rejects.toMatchObject({ status: "CUSTOM_ERROR" });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(store.getState().backgroundAgentsApi)).not.toContain(
      "private-token",
    );
  });

  test("sanitizes credential echoes before bus denial and mutation errors enter RTK state or dispatched receipts", async () => {
    const token = "a2-fixture-credential";
    const opaque = "Q7bR9nVm4kXa2cDf8pLs6tHy3wUz5eGj";
    const detail = `Ownership changed: ${token}; opaque ${opaque}`;
    expect(token.length).toBeGreaterThan(0);
    expect(detail).toContain(token);
    expect(detail).toContain(opaque);
    const fetchMock = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetchMock);
    const actions: string[] = [];
    const store = createTestStore(
      { host: "ide", lspPort: 8123, apiKey: token },
      actions,
    );
    projectRoster(
      store,
      { code: "revoked", detail, nested: { credential: token } },
      rosterQuery(store, "chat-1"),
      "chat-1",
      "unavailable",
    );
    expect(store.getState().agentsPanel.failure).toEqual({
      status: "CUSTOM_ERROR",
      error: "Agent access must be revalidated.",
    });
    store.dispatch(agentRecoveryRequested());
    projectRoster(store);
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ detail, nested: { credential: token } }), {
        status: 409,
      }),
    );
    const message = store.dispatch(
      backgroundAgentsApi.endpoints.messageBackgroundAgent.initiate({
        ...rosterQuery(store, "chat-1"),
        agentId: "agent-1",
        text: "Please continue",
      }),
    );
    await expect(message.unwrap()).rejects.toEqual({
      status: 409,
      data: { detail: "Ownership changed: [REDACTED]; opaque [REDACTED]" },
    });
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: detail }), { status: 403 }),
    );
    const cancel = store.dispatch(
      backgroundAgentsApi.endpoints.cancelBackgroundAgent.initiate({
        ...rosterQuery(store, "chat-1"),
        agentId: "agent-1",
      }),
    );
    await expect(cancel.unwrap()).rejects.toMatchObject({ status: 403 });
    expect(store.getState().error.message).toBe(
      "Ownership changed: [REDACTED]; opaque [REDACTED]",
    );
    const serialized = JSON.stringify({
      api: store.getState().backgroundAgentsApi,
      agents: store.getState().agentsPanel,
      error: store.getState().error,
      actions,
    });
    expect(serialized).toContain("Ownership changed");
    expect(serialized).not.toContain(token);
    expect(serialized).not.toContain(opaque);
    message.reset();
    cancel.reset();
  });

  test("sanitizes transport and parse failures and discards malformed response bodies", async () => {
    const token = "a2-transport-credential";
    const fetchMock = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetchMock);
    const actions: string[] = [];
    const store = createTestStore(
      { host: "ide", lspPort: 8123, apiKey: token },
      actions,
    );
    projectRoster(store);
    fetchMock.mockRejectedValueOnce(new Error(`Connection failed: ${token}`));
    const transport = store.dispatch(
      backgroundAgentsApi.endpoints.messageBackgroundAgent.initiate({
        ...rosterQuery(store, "chat-1"),
        agentId: "agent-1",
        text: "Continue",
      }),
    );
    await expect(transport.unwrap()).rejects.toMatchObject({
      status: "FETCH_ERROR",
      error: expect.stringContaining("[REDACTED]") as unknown,
    });
    fetchMock.mockResolvedValueOnce(
      new Response(`Invalid JSON: ${token}`, { status: 409 }),
    );
    const parse = store.dispatch(
      backgroundAgentsApi.endpoints.cancelBackgroundAgent.initiate({
        ...rosterQuery(store, "chat-1"),
        agentId: "agent-1",
      }),
    );
    await expect(parse.unwrap()).rejects.toMatchObject({
      status: "PARSING_ERROR",
      originalStatus: 409,
    });
    store.dispatch(agentRecoveryRequested());
    projectRoster(store, { detail: token });
    expect(store.getState().agentsPanel.failure).toMatchObject({
      status: "CUSTOM_ERROR",
    });
    expect(
      JSON.stringify({
        api: store.getState().backgroundAgentsApi,
        error: store.getState().error,
        actions,
      }),
    ).not.toContain(token);
    transport.reset();
    parse.reset();
  });

  test("does not dispatch stale mutation error details after the source changes", async () => {
    let release: (response: Response) => void = () => {
      throw new Error("Request not started");
    };
    const fetchMock = vi.fn<FetchLike>().mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const actions: string[] = [];
    const store = createTestStore(
      { host: "ide", lspPort: 8123, apiKey: "a2-old-principal" },
      actions,
    );
    const query = rosterQuery(store, "chat-1");
    projectRoster(store, [], query);
    const pending = store.dispatch(
      backgroundAgentsApi.endpoints.cancelBackgroundAgent.initiate({
        ...query,
        agentId: "agent-1",
      }),
    );
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    store.dispatch(agentSourceChanged());
    release(
      new Response(
        JSON.stringify({ detail: "Stale secret receipt a2-old-principal" }),
        { status: 401 },
      ),
    );
    await expect(pending.unwrap()).rejects.toMatchObject({
      status: "CUSTOM_ERROR",
    });
    expect(store.getState().error.message).toBeNull();
    expect(store.getState().agentsPanel.denied).toBe(false);
    expect(JSON.stringify(actions)).not.toContain("Stale secret receipt");
    pending.reset();
  });
});
