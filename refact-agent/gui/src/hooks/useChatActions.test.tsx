import { Provider } from "react-redux";
import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { setUpStore, type AppStore, type RootState } from "../app/store";
import { createDefaultChatState } from "../utils/test-utils";
import { useChatActions } from "./useChatActions";
import { pendingSubmissionScope } from "../features/Chat/PendingSubmission/state";
import type { ChatThreadRuntime } from "../features/Chat/Thread/types";

const WINDOW =
  "12345678123442348223123456789abc.12345678123442348223123456789abc";

const commandMocks = vi.hoisted(() => {
  vi.resetModules();
  return {
    sendChatCommand: vi.fn(() => Promise.resolve()),
    retryFromIndex: vi.fn(() => Promise.resolve()),
    regenerate: vi.fn(() => Promise.resolve()),
    updateChatParams: vi.fn(() => Promise.resolve()),
    abortGeneration: vi.fn(() => Promise.resolve()),
    respondToToolConfirmation: vi.fn(() => Promise.resolve()),
    respondToToolConfirmations: vi.fn(() => Promise.resolve()),
    updateMessage: vi.fn(() => Promise.resolve()),
    removeMessage: vi.fn(() => Promise.resolve()),
    cancelQueuedItem: vi.fn(() => Promise.resolve(true)),
    updateQueuedItemPriority: vi.fn(() => Promise.resolve(true)),
    updatePendingDelivery: vi.fn(() => Promise.resolve()),
  };
});

vi.mock("../services/refact/chatCommands", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../services/refact/chatCommands")>()),
  ...commandMocks,
}));

const fetchMock = vi.fn<typeof fetch>();
afterEach(() => {
  vi.unstubAllGlobals();
});

beforeEach(() => {
  Object.values(commandMocks).forEach((mock) => mock.mockClear());
  fetchMock.mockReset();
  fetchMock.mockImplementation((_input, init) => {
    const body = JSON.parse(String(init?.body)) as {
      client_request_id: string;
      settings: { revision: string };
    };
    return Promise.resolve(
      Response.json(
        {
          status: "queued",
          client_request_id: body.client_request_id,
          settings_revision: body.settings.revision,
        },
        { status: 202 },
      ),
    );
  });
  vi.stubGlobal("fetch", fetchMock);
});

function makeRuntime(id: string): ChatThreadRuntime {
  const chat = createDefaultChatState();
  const runtime = Object.values(chat.threads)[0];
  runtime.thread.id = id;
  runtime.settings_revision = "r0";
  runtime.admission_window = WINDOW;
  runtime.thread.model = "model-a";
  runtime.thread.mode = "agent";
  return runtime;
}

function makeStore(): AppStore {
  const threadA = makeRuntime("thread-A");
  const threadB = makeRuntime("thread-B");
  threadA.send_immediately = true;
  threadA.attached_images = [
    { name: "a.png", type: "image/png", content: "a" },
  ];
  threadB.send_immediately = true;
  threadB.attached_images = [
    { name: "b.png", type: "image/png", content: "b" },
  ];
  threadB.manual_preview_items = [
    {
      kind: "file",
      label: "preview",
      context_file: {
        file_name: "file.ts",
        file_content: "content",
        line1: 1,
        line2: 1,
        usefulness: 1,
      },
    },
  ];
  threadB.manual_preview_ran = true;

  return setUpStore({
    chat: {
      ...createDefaultChatState(),
      current_thread_id: "thread-A",
      open_thread_ids: ["thread-A", "thread-B"],
      threads: {
        "thread-A": threadA,
        "thread-B": threadB,
      },
    },
  } as unknown as Partial<RootState>);
}

function renderUseChatActions(store: AppStore) {
  return renderHook<ReturnType<typeof useChatActions>, unknown>(
    () => useChatActions("thread-B"),
    {
      wrapper: ({ children }) => <Provider store={store}>{children}</Provider>,
    },
  );
}

describe("useChatActions", () => {
  test("submit targets the explicit thread and cleans only that thread", async () => {
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await result.current.submit("hello");

    expect(commandMocks.updateChatParams).not.toHaveBeenCalled();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(String(fetchMock.mock.calls[0]?.[0])).toMatch(
      /\/v1\/chats\/thread-B\/commands$/,
    );
    expect(
      JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body)),
    ).toMatchObject({
      type: "user_message_versioned",
      settings: { revision: "r0" },
      priority: true,
      suppress_auto_enrichment: true,
      client_request_id: expect.any(String) as unknown,
      context_files: [
        {
          file_name: "file.ts",
          file_content: "content",
          line1: 1,
          line2: 1,
          usefulness: 1,
        },
      ],
    });

    const state = store.getState();
    expect(state.chat.threads["thread-A"]?.send_immediately).toBe(true);
    expect(state.chat.threads["thread-A"]?.attached_images).toHaveLength(1);
    expect(state.chat.threads["thread-B"]?.send_immediately).toBe(false);
    expect(state.chat.threads["thread-B"]?.attached_images).toHaveLength(0);
    expect(state.chat.threads["thread-B"]?.manual_preview_items).toHaveLength(
      0,
    );
  });

  test.each([
    [
      202,
      { status: "queued", client_request_id: "wrong", settings_revision: "r0" },
      "unknown",
    ],
    [503, { code: "engine_stopping" }, "failed"],
  ])(
    "keeps the submitted text when the engine answers %s without a valid receipt",
    async (status, payload, phase) => {
      fetchMock.mockResolvedValueOnce(Response.json(payload, { status }));
      const store = makeStore();
      const { result } = renderUseChatActions(store);
      await expect(result.current.submit("keep this")).rejects.toThrow();
      expect(
        pendingSubmissionScope(store, "thread-B").getSnapshot(),
      ).toMatchObject([{ text: "keep this", phase }]);
    },
  );

  test("commands target the explicit thread", async () => {
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await result.current.abort();
    await result.current.retryFromIndex(1, "retry");
    await result.current.regenerate();
    await result.current.cancelQueued("queued-1");

    expect(commandMocks.abortGeneration).toHaveBeenCalledWith(
      "thread-B",
      expect.any(Object),
      undefined,
    );
    expect(commandMocks.retryFromIndex).toHaveBeenCalledWith(
      "thread-B",
      1,
      "retry",
      expect.any(Object),
      undefined,
    );
    expect(commandMocks.regenerate).toHaveBeenCalledWith(
      "thread-B",
      expect.any(Object),
      undefined,
    );
    expect(commandMocks.cancelQueuedItem).toHaveBeenCalledWith(
      "thread-B",
      "queued-1",
      expect.any(Object),
      undefined,
    );
  });

  test("successful queue cancel records the request id only for the target thread", async () => {
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await expect(result.current.cancelQueued("queued-1")).resolves.toBe(true);

    const state = store.getState();
    expect(state.chat.threads["thread-B"]?.cancelled_command_ids).toEqual([
      "queued-1",
    ]);
    expect(
      state.chat.threads["thread-A"]?.cancelled_command_ids,
    ).toBeUndefined();
    expect(state.chat.sse_refresh_requested).toBeNull();
  });

  test("rejected queue cancel records no cancellation and requests a refresh", async () => {
    commandMocks.cancelQueuedItem.mockResolvedValueOnce(false);
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await expect(result.current.cancelQueued("queued-1")).resolves.toBe(false);

    const state = store.getState();
    expect(
      state.chat.threads["thread-B"]?.cancelled_command_ids,
    ).toBeUndefined();
    expect(state.chat.sse_refresh_requested).toBe("thread-B");
  });

  test("network failure during queue cancel records no cancellation", async () => {
    commandMocks.cancelQueuedItem.mockRejectedValueOnce(new Error("offline"));
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await expect(result.current.cancelQueued("queued-1")).rejects.toThrow(
      "offline",
    );

    expect(
      store.getState().chat.threads["thread-B"]?.cancelled_command_ids,
    ).toBeUndefined();
  });

  test("rejected priority change requests a refresh and returns false", async () => {
    commandMocks.updateQueuedItemPriority.mockResolvedValueOnce(false);
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await expect(
      result.current.setQueuedPriority("queued-1", true),
    ).resolves.toBe(false);

    expect(store.getState().chat.sse_refresh_requested).toBe("thread-B");
    expect(
      store.getState().chat.threads["thread-B"]?.cancelled_command_ids,
    ).toBeUndefined();
  });

  test("rejected pending delivery update refreshes and rethrows", async () => {
    commandMocks.updatePendingDelivery.mockRejectedValueOnce(
      new Error("unknown delivery"),
    );
    const store = makeStore();
    const { result } = renderUseChatActions(store);

    await expect(
      result.current.updatePendingDelivery("delivery-1", { cancel: true }),
    ).rejects.toThrow("unknown delivery");

    expect(store.getState().chat.sse_refresh_requested).toBe("thread-B");
  });
});
