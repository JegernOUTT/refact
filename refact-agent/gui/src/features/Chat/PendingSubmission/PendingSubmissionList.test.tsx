import {
  act as rtlAct,
  cleanup,
  fireEvent,
  render,
  screen,
} from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, test, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { useChatActions } from "../../../hooks/useChatActions";
import { provideSessionPermissions } from "../../Auth/AuthGate/authPermissions";
import type { WhoamiSession } from "../../../services/refact/authApi";
import { resetChatParamsSyncState } from "../../../services/refact/chatCommands";
import type { ChatEventEnvelope } from "../../../services/refact/chatSubscription";
import { createDefaultChatState } from "../../../utils/test-utils";
import { setApiKey, updateConfig } from "../../Config/configSlice";
import {
  addThreadImage,
  applyChatEvent,
  createChatWithId,
  observeSubmissionReceipt,
  observeSubmissionSnapshot,
  observeChatSettingsHeader,
  setManualPreviewItems,
  setTemperature,
} from "../Thread/actions";
import {
  selectManualPreviewItemsById,
  selectMessagesById,
  selectThreadImagesById,
} from "../Thread/selectors";
import { PendingSubmissionList } from "./index";
import { CONFIRMATION_WAIT_MS, pendingSubmissionScope } from "./state";

const act = rtlAct as unknown as {
  (callback: () => Promise<void>): Promise<void>;
  (callback: () => void): void;
};

const INCARNATION = "12345678123442348223123456789abc";
const R0 = `${INCARNATION}.0000000000000000`;
const TEXT = "My submitted prompt";

function deferredResponse() {
  let resolve!: (response: Response) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<Response>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function setup(
  options: {
    image?: boolean;
    noHeader?: boolean;
    session?: WhoamiSession;
  } = {},
) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  const image = "data:image/png;base64,YQ==";
  if (options.image) {
    runtime.attached_images = [
      { name: "a.png", content: image, type: "image/png" },
    ];
  }
  const store = setUpStore({ chat });
  const params = deferredResponse();
  const post = deferredResponse();
  const open = deferredResponse();
  const commands: Record<string, unknown>[] = [];
  const fetch = vi.fn((url: string, init?: RequestInit) => {
    if (
      !url.endsWith(`/v1/chats/${chatId}/commands`) ||
      typeof init?.body !== "string"
    ) {
      throw new Error(`Unexpected request: ${url}`);
    }
    const body = JSON.parse(init.body) as Record<string, unknown>;
    commands.push(body);
    if (body.type === "set_params_versioned" || body.type === "set_params")
      return params.promise;
    if (body.type === "user_message") return post.promise;
    if (body.type === "open_chat") return open.promise;
    throw new Error("Unexpected command");
  });
  vi.stubGlobal("fetch", fetch);
  store.dispatch(
    updateConfig({
      lspUrl: null,
      host: options.session ? "web" : "vscode",
      lspPort: 8001,
    }),
  );
  if (!options.noHeader)
    store.dispatch(
      observeChatSettingsHeader({
        chatId,
        revision: R0,
        supported: true,
        thread: {
          id: chatId,
          model: "",
          mode: "agent",
          tool_use: "agent",
          title: "",
          boost_reasoning: false,
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
      }),
    );
  let submission: Promise<void> | undefined;

  function Composer() {
    const { submitWithPending } = useChatActions(chatId);
    return (
      <button
        onClick={() => {
          submission = submitWithPending(TEXT).catch(() => undefined);
        }}
      >
        Send test message
      </button>
    );
  }

  const view = (
    <Provider store={store}>
      <Composer />
      <PendingSubmissionList chatId={chatId} />
      <PendingSubmissionList chatId="different-chat" />
    </Provider>
  );
  render(
    options.session ? provideSessionPermissions(options.session, view) : view,
  );
  const send = () =>
    fireEvent.click(screen.getByRole("button", { name: "Send test message" }));
  const accept = () =>
    act(async () => {
      post.resolve(
        Response.json(
          {
            status: "queued",
            client_request_id: requestId(),
          },
          { status: 202 },
        ),
      );
      await submission;
    });
  const event = (value: ChatEventEnvelope) =>
    act(() => {
      store.dispatch(applyChatEvent(value));
    });
  const userCommand = () =>
    commands.find((command) => command.type === "user_message");
  const id = () => {
    const value = userCommand()?.client_message_id;
    if (typeof value !== "string")
      throw new Error("Expected a submitted client_message_id");
    return value;
  };
  const requestId = () => {
    const value = userCommand()?.client_request_id;
    if (typeof value !== "string")
      throw new Error("Expected submitted client_request_id");
    return value;
  };
  const addUserMessage = (
    seq: string,
    clientMessageId: string,
    text = TEXT,
  ) => {
    const message = {
      role: "user" as const,
      message_id: `server-message-${seq}`,
      client_message_id: clientMessageId,
      content: text,
    };
    event({ chat_id: chatId, seq, type: "message_added", index: 0, message });
    act(() =>
      store.dispatch(
        observeSubmissionReceipt({
          chatId,
          incarnation: INCARNATION,
          sequence: Number(seq),
          receipt: {
            requestId:
              clientMessageId === userCommand()?.client_message_id
                ? requestId()
                : clientMessageId,
            messageId: message.message_id,
            state: "saved",
          },
        }),
      ),
    );
  };

  return {
    store,
    chatId,
    commands,
    fetch,
    params,
    post,
    open,
    image,
    send,
    accept,
    event,
    userCommand,
    id,
    requestId,
    addUserMessage,
  };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  resetChatParamsSyncState();
});

describe("ordinary composer Send", () => {
  test("previews the verified sender locally without posting author fields", async () => {
    const chat = setup({
      session: {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: "a", username: "Alice", role: "user" },
        },
      },
    });
    chat.send();
    const preview = screen.getByRole("list", { name: "Message delivery" });
    expect(preview).toHaveTextContent("Alice");
    expect(preview).toHaveTextContent(TEXT);
    expect(preview.querySelector("time")).toHaveAttribute("datetime");
    expect(chat.userCommand()).toMatchObject({ content: TEXT });
    expect(chat.userCommand()).not.toHaveProperty("author");
    expect(chat.userCommand()).not.toHaveProperty("previewAuthor");
    expect(selectMessagesById(chat.store.getState(), chat.chatId)).toEqual([]);
    chat.event({
      type: "queue_updated",
      chat_id: chat.chatId,
      seq: "1",
      queue_size: 1,
      queued_items: [
        {
          client_request_id: chat.requestId(),
          priority: false,
          command_type: "user_message",
          preview: TEXT,
          author: { id: "a", name: "Alice", at_ms: 1754300000000 },
        },
      ],
    });
    expect(preview).not.toBeInTheDocument();
    await chat.accept();
  });

  test("sends attachments and hands off on HTTP acceptance without a warning", async () => {
    const chat = setup({ image: true });
    chat.send();
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    expect(chat.commands).toHaveLength(1);
    const id = chat.id();
    expect(id).toMatch(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i);
    expect(chat.requestId()).toMatch(
      /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/,
    );
    expect(chat.userCommand()).toMatchObject({
      client_request_id: chat.requestId(),
      client_message_id: id,
      content: [
        { type: "text", text: TEXT },
        { type: "image_url", image_url: { url: chat.image } },
      ],
    });
    await chat.accept();
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    expect(selectThreadImagesById(chat.store.getState(), chat.chatId)).toEqual(
      [],
    );
    expect(selectMessagesById(chat.store.getState(), chat.chatId)).toEqual([]);

    chat.addUserMessage("1", "different-client-id");
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    chat.addUserMessage("2", id, "Canonical enriched text");
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    expect(
      selectMessagesById(chat.store.getState(), chat.chatId),
    ).toContainEqual(
      expect.objectContaining({
        message_id: "server-message-2",
        client_message_id: id,
      }),
    );
  });

  test("posts independently of an in-flight settings edit even after switching chats", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.8 }));
      chat.store.dispatch(createChatWithId({ id: "another-chat" }));
    });
    expect(chat.commands[0]).toMatchObject({
      type: "set_params_versioned",
      mutation: { expected_revision: R0, patch: { temperature: 0.8 } },
    });
    chat.send();
    expect(chat.commands).toHaveLength(2);
    expect(chat.userCommand()).not.toHaveProperty("settings");
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    await chat.accept();
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_intent?.active,
    ).toBeDefined();
    expect(
      chat.store.getState().chat.threads["another-chat"]?.settings_intent,
    ).toBeUndefined();
  });

  test("a delayed Send receipt does not clear new images or manual preview files", async () => {
    const chat = setup({ image: true });
    chat.send();
    const image = {
      name: "next.png",
      type: "image/png",
      content: "data:image/png;base64,Yg==",
    };
    const files = [
      {
        kind: "file" as const,
        label: "new-preview",
        context_file: {
          file_name: "next.ts",
          file_content: "next",
          line1: 1,
          line2: 1,
          usefulness: 1,
        },
      },
    ];
    act(() => {
      chat.store.dispatch(addThreadImage({ id: chat.chatId, image }));
      chat.store.dispatch(
        setManualPreviewItems({ chatId: chat.chatId, items: files }),
      );
    });
    await chat.accept();
    expect(
      selectThreadImagesById(chat.store.getState(), chat.chatId),
    ).toContainEqual(image);
    expect(
      selectManualPreviewItemsById(chat.store.getState(), chat.chatId),
    ).toEqual(files);
  });

  test("a same-route worker replacement fences a late Send receipt without another fetch", async () => {
    const chat = setup();
    const worker = "12345678-1234-4234-8234-123456789abc";
    const snapshot = (engineInstanceId: string) =>
      chat.event({
        type: "snapshot",
        chat_id: chat.chatId,
        seq: "0",
        engine_instance_id: engineInstanceId,
        settings_revision: R0,

        thread: {
          id: chat.chatId,
          model: "",
          mode: "agent",
          tool_use: "agent",
          title: "",
          boost_reasoning: false,
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
        runtime: {
          state: "idle",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        messages: [],
        background_agents: [],
      });
    snapshot(worker);
    const image = { name: "draft.png", type: "image/png", content: chat.image };
    const files = [
      {
        kind: "file" as const,
        label: "draft-preview",
        context_file: {
          file_name: "draft.ts",
          file_content: "draft",
          line1: 1,
          line2: 1,
          usefulness: 1,
        },
      },
    ];
    act(() => {
      chat.store.dispatch(addThreadImage({ id: chat.chatId, image }));
      chat.store.dispatch(
        setManualPreviewItems({ chatId: chat.chatId, items: files }),
      );
    });
    const images = selectThreadImagesById(chat.store.getState(), chat.chatId);
    chat.send();
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    expect(chat.userCommand()).toBeDefined();
    expect(chat.fetch).toHaveBeenCalledTimes(1);

    snapshot(worker);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    snapshot("87654321-4321-4321-8321-cba987654321");
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(selectThreadImagesById(chat.store.getState(), chat.chatId)).toBe(
      images,
    );
    expect(
      selectManualPreviewItemsById(chat.store.getState(), chat.chatId),
    ).toBe(files);

    expect(screen.getByText(/engine restarted/i)).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Copy message text" }),
    ).toBeVisible();
    await chat.accept();
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(selectThreadImagesById(chat.store.getState(), chat.chatId)).toEqual([
      image,
    ]);
    expect(
      selectManualPreviewItemsById(chat.store.getState(), chat.chatId),
    ).toEqual(files);
    expect(chat.fetch).toHaveBeenCalledTimes(1);
  });

  test("an SSE message arriving before the HTTP result cannot be resurrected by a late result", async () => {
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    chat.addUserMessage("1", chat.id());
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    await chat.accept();
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  test("sends text and attachments after a rejected settings edit without replaying it", async () => {
    const chat = setup({ image: true });
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.5 }));
    });
    await act(async () => {
      await Promise.resolve();
      chat.params.resolve(new Response("Invalid settings", { status: 400 }));
    });
    chat.send();
    expect(chat.userCommand()).toMatchObject({
      content: [
        { type: "text", text: TEXT },
        { type: "image_url", image_url: { url: chat.image } },
      ],
    });
    expect(chat.userCommand()).not.toHaveProperty("settings");
    expect(
      selectThreadImagesById(chat.store.getState(), chat.chatId),
    ).toHaveLength(1);
    await chat.accept();
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    expect(chat.commands).toHaveLength(2);
  });

  test("treats a dropped POST response as unknown and still reconciles a later message", async () => {
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    await act(async () => {
      await Promise.resolve();
      chat.post.reject(new Error("Connection interrupted"));
    });
    expect(screen.getByText(/Delivery not confirmed/)).toBeVisible();
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Copy message text" }),
    ).toBeVisible();
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeVisible();
    expect(
      chat.commands.filter((command) => command.type === "user_message"),
    ).toHaveLength(1);
    chat.addUserMessage("1", chat.id());
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  test.each(["delta", "snapshot"] as const)(
    "shows a queued-message rejection after admission from a %s",
    async (source) => {
      const chat = setup();
      chat.send();
      await chat.accept();
      const receipt = {
        requestId: chat.requestId(),
        state: "rejected" as const,
        reason: "scope_changed",
      };
      act(() =>
        chat.store.dispatch(
          source === "delta"
            ? observeSubmissionReceipt({
                chatId: chat.chatId,
                incarnation: INCARNATION,
                sequence: 1,
                receipt,
              })
            : observeSubmissionSnapshot({
                chatId: chat.chatId,
                receipts: [receipt],
              }),
        ),
      );
      expect(
        screen.getByText("The engine rejected this queued message."),
      ).toBeVisible();
      expect(screen.getByText("scope_changed")).toBeVisible();
      expect(screen.queryByText("Message not sent")).not.toBeInTheDocument();
      expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    },
  );

  test("remembers dismissed rejections by chat and request across remounts and replay", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    const receipt = {
      requestId: "first",
      state: "rejected" as const,
      reason: "Send was interrupted",
    };
    const view = (id: string) => (
      <Provider store={store}>
        <PendingSubmissionList key={id} chatId={id} />
      </Provider>
    );
    store.dispatch(createChatWithId({ id: "other" }));
    for (const id of [chatId, "other"]) {
      store.dispatch(
        observeSubmissionReceipt({
          chatId: id,
          incarnation: INCARNATION,
          sequence: 1,
          receipt,
        }),
      );
    }
    const { rerender } = render(view(chatId));
    expect(screen.getByText(receipt.reason)).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByText(receipt.reason)).not.toBeInTheDocument();

    rerender(view("other"));
    expect(screen.getByText(receipt.reason)).toBeVisible();
    store.dispatch(observeSubmissionSnapshot({ chatId, receipts: [receipt] }));
    rerender(view(chatId));
    expect(screen.queryByText(receipt.reason)).not.toBeInTheDocument();

    act(() => {
      store.dispatch(
        observeSubmissionSnapshot({
          chatId,
          receipts: [receipt, { ...receipt, requestId: "second" }],
        }),
      );
    });
    expect(screen.getByText(receipt.reason)).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByText(receipt.reason)).not.toBeInTheDocument();
  });

  test("dismissing a local failure does not bring back a dismissed engine rejection", () => {
    const { store, chatId } = setup();
    const rejected = (requestId: string) =>
      observeSubmissionSnapshot({
        chatId,
        receipts: [
          { requestId, state: "rejected", reason: "Send was interrupted" },
        ],
      });
    act(() => {
      store.dispatch(rejected("first"));
    });
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    act(() => {
      const pending = pendingSubmissionScope(store, chatId).begin({
        text: TEXT,
        attachmentCount: 0,
      });
      pending.sending("second");
      pending.fail("Not accepted", false);
      pending.release();
    });
    expect(screen.getByText("Message not sent")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    act(() => {
      store.dispatch(rejected("second"));
    });
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  test("hands off to the authoritative queue and never restarts the pending timer", async () => {
    vi.useFakeTimers();
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    chat.addUserMessage("1", "older-client-id", "Older prompt");
    expect(chat.userCommand()).toBeDefined();
    chat.event({
      type: "queue_updated",
      chat_id: chat.chatId,
      seq: "2",
      queue_size: 1,
      queued_items: [
        {
          client_request_id: chat.requestId(),
          priority: false,
          command_type: "user_message",
          preview: TEXT,
        },
      ],
    });
    act(() => {
      vi.advanceTimersByTime(CONFIRMATION_WAIT_MS);
    });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    chat.event({
      type: "queue_updated",
      chat_id: chat.chatId,
      seq: "3",
      queue_size: 0,
      queued_items: [],
    });
    expect(
      screen.queryByRole("list", { name: "Message delivery warnings" }),
    ).not.toBeInTheDocument();
    const merged = {
      message_id: "server-message-1",
      client_message_id: "older-client-id",
      role: "user" as const,
      content: `Older prompt\n${TEXT}`,
    };
    chat.event({
      type: "message_updated",
      chat_id: chat.chatId,
      seq: "4",
      message_id: merged.message_id,
      message: merged,
    });
    act(() => {
      vi.advanceTimersByTime(CONFIRMATION_WAIT_MS);
    });
    expect(
      screen.queryByText(/Delivery not confirmed/),
    ).not.toBeInTheDocument();
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    expect(
      chat.commands.filter((command) => command.type === "user_message"),
    ).toHaveLength(1);
  });

  test("does not resurrect pending text after changing credential or engine endpoint", async () => {
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    const tracked = () =>
      pendingSubmissionScope(chat.store, chat.chatId).getSnapshot();
    expect(tracked()).toMatchObject([{ text: TEXT, phase: "sending" }]);
    act(() => {
      chat.store.dispatch(setApiKey("other-credential"));
    });
    expect(tracked()).toEqual([]);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    act(() => {
      chat.store.dispatch(setApiKey(null));
    });
    expect(tracked()).toEqual([]);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    act(() => {
      chat.store.dispatch(updateConfig({ lspPort: 8123 }));
    });
    expect(tracked()).toEqual([]);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    await chat.accept();
    act(() => {
      chat.store.dispatch(updateConfig({ lspPort: 8001 }));
    });
    expect(tracked()).toEqual([]);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    chat.addUserMessage("1", chat.id());
  });
});
