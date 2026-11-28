import { Provider } from "react-redux";
import { act as testingAct, renderHook } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { setUpStore, type AppStore, type RootState } from "../app/store";
import { createDefaultChatState } from "../utils/test-utils";
import { useChatActions, useHistoryEdit } from "./useChatActions";
import { pendingSubmissionScope } from "../features/Chat/PendingSubmission/state";
import type { ChatThreadRuntime } from "../features/Chat/Thread/types";
import { ChatThreadProvider } from "../features/Chat/Thread/ChatThreadContext";
import {
  applyChatEvent,
  replaceChatSettingsIntent,
} from "../features/Chat/Thread/actions";

const act = testingAct as typeof domAct;

const commandMocks = vi.hoisted(() => {
  vi.resetModules();
  return {
    sendChatCommand: vi.fn<
      typeof import("../services/refact/chatCommands").sendChatCommand
    >(() => Promise.resolve(undefined)),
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
    };
    return Promise.resolve(
      Response.json(
        {
          status: "queued",
          client_request_id: body.client_request_id,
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
  runtime.settings_baseline = "complete";
  runtime.settings_revision = "r0";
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
  threadB.thread.messages = [
    { role: "user", content: "Earlier", message_id: "earlier" },
    { role: "user", content: "Original", message_id: "original" },
  ];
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

function renderHistoryEdit() {
  const store = makeStore();
  const hook = renderHook(() => useHistoryEdit("thread-B"), {
    wrapper: ({ children }) => (
      <Provider store={store}>
        <ChatThreadProvider chatId="thread-B">{children}</ChatThreadProvider>
      </Provider>
    ),
  });
  const start = async () => {
    let outcome!: Promise<boolean>;
    await act(async () => {
      outcome = hook.result.current.retryFromIndex("original", "Edited");
      await Promise.resolve();
    });
    const sent = commandMocks.sendChatCommand.mock.calls.at(0);
    if (!sent?.[5]) throw new Error("Expected a history edit command");
    return { outcome, requestId: sent[5] };
  };
  return { ...hook, store, start };
}

describe("history editing", () => {
  test.each(["generating", "executing_tools", "paused"])(
    "does not queue an edit while the chat is %s",
    async (state) => {
      const { result, store } = renderHistoryEdit();
      act(() => {
        store.dispatch(
          applyChatEvent({
            type: "runtime_updated",
            chat_id: "thread-B",
            seq: "1",
            state,
          }),
        );
      });
      await expect(
        result.current.retryFromIndex("original", "Edited"),
      ).rejects.toThrow("Wait for the current turn to finish");
      expect(commandMocks.sendChatCommand).not.toHaveBeenCalled();
    },
  );

  test("waits for settings and requires the correlated replacement, even without an applied ack", async () => {
    const { store, result, start } = renderHistoryEdit();
    act(() => {
      store.dispatch(
        replaceChatSettingsIntent({
          chatId: "thread-B",
          intent: { ordinary: { model: "model-b", reasoning_effort: "high" } },
        }),
      );
    });
    await expect(
      result.current.retryFromIndex("original", "Edited"),
    ).rejects.toThrow("Waiting for the engine to confirm chat settings");
    expect(commandMocks.sendChatCommand).not.toHaveBeenCalled();
    act(() => {
      store.dispatch(
        replaceChatSettingsIntent({ chatId: "thread-B", intent: undefined }),
      );
      store.dispatch(
        applyChatEvent({
          type: "thread_updated",
          chat_id: "thread-B",
          seq: "1",
          model: "model-b",
          reasoning_effort: "high",
          settings_revision: "r1",
        }),
      );
    });

    const { outcome, requestId } = await start();
    expect(commandMocks.sendChatCommand.mock.calls[0]?.[3]).toEqual({
      type: "retry_from_index",
      index: 1,
      content: "Edited",
      expected_message_id: "original",
      expected_settings_revision: "r1",
    });
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "messages_truncated",
          chat_id: "thread-B",
          seq: "2",
          from_index: 1,
        }),
      );
      store.dispatch(
        applyChatEvent({
          type: "ack",
          chat_id: "thread-B",
          seq: "3",
          client_request_id: requestId,
          accepted: true,
          result: { queued: true },
        }),
      );
    });
    expect(result.current.pending).toBe(true);
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: "thread-B",
          seq: "4",
          index: 1,
          message: {
            role: "user",
            message_id: "replacement",
            content: "Edited",
            history_edit_request_id: requestId,
          } as import("../services/refact").UserMessage,
        }),
      );
    });
    await expect(outcome).resolves.toBe(true);
    expect(result.current.pending).toBe(false);
  });

  test("retains a rejected edit and does not send against a missing target", async () => {
    const { result, store, start } = renderHistoryEdit();
    await expect(
      result.current.retryFromIndex("missing", "Edited"),
    ).rejects.toThrow("This message is no longer in the chat");
    expect(commandMocks.sendChatCommand).not.toHaveBeenCalled();

    const { outcome, requestId } = await start();
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "ack",
          chat_id: "thread-B",
          seq: "1",
          client_request_id: requestId,
          accepted: false,
          result: { error: "Chat settings changed" },
        }),
      );
    });
    await expect(outcome).resolves.toBe(false);
    expect(result.current.error).toBe("Chat settings changed");
  });
});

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
      type: "user_message",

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
    await result.current.regenerate();
    await result.current.cancelQueued("queued-1");

    expect(commandMocks.abortGeneration).toHaveBeenCalledWith(
      "thread-B",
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
