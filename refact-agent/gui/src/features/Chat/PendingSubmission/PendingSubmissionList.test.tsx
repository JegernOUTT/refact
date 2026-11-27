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
import { resetChatParamsSyncState } from "../../../services/refact/chatCommands";
import type { ChatEventEnvelope } from "../../../services/refact/chatSubscription";
import { createDefaultChatState } from "../../../utils/test-utils";
import { setApiKey, updateConfig } from "../../Config/configSlice";
import {
  addThreadImage,
  applyChatEvent,
  observeSubmissionReceipt,
  observeChatSettingsHeader,
  setManualPreviewItems,
  createChatWithId,
  setTemperature,
  setChatModel,
} from "../Thread/actions";
import {
  selectManualPreviewItemsById,
  selectMessagesById,
  selectThreadImagesById,
} from "../Thread/selectors";
import { PendingSubmissionList } from "./index";
import { CONFIRMATION_WAIT_MS } from "./state";

const act = rtlAct as unknown as {
  (callback: () => Promise<void>): Promise<void>;
  (callback: () => void): void;
};

const INCARNATION = "12345678123442348223123456789abc";
const R0 = `${INCARNATION}.0000000000000000`;
const R1 = `${INCARNATION}.0000000000000001`;
const R2 = `${INCARNATION}.0000000000000002`;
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

function setup(options: { image?: boolean; noHeader?: boolean } = {}) {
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
    if (body.type === "user_message_versioned") return post.promise;
    if (body.type === "open_chat") return open.promise;
    throw new Error("Unexpected command");
  });
  vi.stubGlobal("fetch", fetch);
  store.dispatch(updateConfig({ lspUrl: null, host: "vscode", lspPort: 8001 }));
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

  render(
    <Provider store={store}>
      <Composer />
      <PendingSubmissionList chatId={chatId} />
      <PendingSubmissionList chatId="different-chat" />
    </Provider>,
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
            settings_revision: R0,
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
    commands.find((command) => command.type === "user_message_versioned");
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
  test("shows immediately, preserves attachments, and hands off on HTTP acceptance", async () => {
    const chat = setup({ image: true });
    chat.send();
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(screen.getByText("1 image attachment")).toBeVisible();
    expect(screen.getByText("Sending message…")).toBeVisible();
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
      screen.queryByRole("list", { name: "Pending message submissions" }),
    ).not.toBeInTheDocument();
    expect(selectThreadImagesById(chat.store.getState(), chat.chatId)).toEqual(
      [],
    );
    expect(selectMessagesById(chat.store.getState(), chat.chatId)).toEqual([]);

    chat.addUserMessage("1", "different-client-id");
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    chat.addUserMessage("2", id, "Canonical enriched text");
    expect(
      screen.queryByRole("list", { name: "Pending message submissions" }),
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

  test("sends one guarded command with the same pending mutation without waiting for settings HTTP or SSE, even after switching chats", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.8 }));
      chat.store.dispatch(createChatWithId({ id: "another-chat" }));
    });
    const patch = chat.commands[0];
    expect(patch).toMatchObject({
      type: "set_params_versioned",
      mutation: { expected_revision: R0, patch: { temperature: 0.8 } },
    });
    chat.send();
    expect(chat.commands).toHaveLength(2);
    expect(chat.userCommand()).toMatchObject({
      settings: { pending_patch: patch.mutation },
    });
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_revision,
    ).toBe(R0);
    expect(
      chat.store.getState().chat.threads["another-chat"]?.settings_intent,
    ).toBeUndefined();
    expect(screen.getByText("Sending message…")).toBeVisible();
    const id = (patch.mutation as { mutation_id: string }).mutation_id;
    const receipt = {
      status: "applied",
      mutation_id: id,
      result_revision: R1,
      current_revision: R1,
    };
    await act(async () => {
      await Promise.resolve();
      chat.params.resolve(
        Response.json({ status: "applied", settings: receipt }),
      );
    });
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_revision,
    ).toBe(R0);
    await act(async () => {
      await Promise.resolve();
      chat.post.resolve(
        Response.json(
          {
            status: "queued",
            client_request_id: chat.requestId(),
            settings_revision: R1,
            settings: { ...receipt, status: "replayed" },
          },
          { status: 202 },
        ),
      );
    });
    expect(
      screen.queryByRole("list", { name: "Pending message submissions" }),
    ).not.toBeInTheDocument();
    chat.event({
      type: "thread_updated",
      chat_id: chat.chatId,
      seq: "1",
      settings_revision: R1,
      temperature: 0.8,
    });
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_revision,
    ).toBe(R1);
    expect(chat.commands).toHaveLength(2);
  });

  test("the inline Send receipt resolves a pending patch even if standalone HTTP is lost", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.7 }));
    });
    chat.send();
    const id = (chat.commands[0].mutation as { mutation_id: string })
      .mutation_id;
    await act(async () => {
      chat.post.resolve(
        Response.json(
          {
            status: "queued",
            client_request_id: chat.requestId(),
            settings_revision: R1,
            settings: {
              status: "applied",
              mutation_id: id,
              result_revision: R1,
              current_revision: R1,
            },
          },
          { status: 202 },
        ),
      );
      await Promise.resolve();
    });
    await act(async () => {
      chat.params.reject(new Error("Standalone response lost"));
      await Promise.resolve();
    });
    const runtime = chat.store.getState().chat.threads[chat.chatId];
    expect(runtime?.settings_intent?.failure).toBeUndefined();
    expect(runtime?.settings_revision).toBe(R0);
    expect(runtime?.settings_intent?.receipt?.revision).toBe(R1);
    expect(chat.commands).toHaveLength(2);
    expect(
      screen.queryByRole("list", { name: "Pending message submissions" }),
    ).not.toBeInTheDocument();
  });

  test("a valid inline Send receipt reconciles after the standalone response was already lost", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.7 }));
    });
    chat.send();
    const mutation = chat.commands[0].mutation as { mutation_id: string };
    await act(async () => {
      chat.params.reject(new Error("Standalone response lost first"));
      await Promise.resolve();
    });
    const runtime = () => chat.store.getState().chat.threads[chat.chatId];
    expect(runtime()?.settings_intent?.failure?.detail).toContain(
      "Could not confirm",
    );
    expect(runtime()?.settings_intent?.unresolved?.mutation).toEqual(mutation);
    await act(async () => {
      chat.post.resolve(
        Response.json(
          {
            status: "queued",
            client_request_id: chat.requestId(),
            settings_revision: R1,
            settings: {
              status: "applied",
              mutation_id: mutation.mutation_id,
              result_revision: R1,
              current_revision: R1,
            },
          },
          { status: 202 },
        ),
      );
      await Promise.resolve();
    });
    expect(runtime()?.settings_intent?.failure).toBeUndefined();
    expect(runtime()?.settings_intent?.unresolved).toBeUndefined();
    expect(runtime()?.settings_revision).toBe(R0);
    expect(runtime()?.settings_intent?.receipt?.revision).toBe(R1);
    expect(chat.commands).toHaveLength(2);
    expect(
      screen.queryByRole("list", { name: "Pending message submissions" }),
    ).not.toBeInTheDocument();
  });

  test("settling an ambiguous sampling mutation never drops a newer buffered model", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.7 }));
    });
    chat.send();
    const mutation = chat.commands[0].mutation as { mutation_id: string };
    act(() => {
      chat.store.dispatch(
        setChatModel({ chatId: chat.chatId, model: "model-B" }),
      );
    });
    await act(async () => {
      chat.params.reject(new Error("Standalone lost"));
      await Promise.resolve();
    });
    await act(async () => {
      chat.post.resolve(
        Response.json(
          {
            status: "queued",
            client_request_id: chat.requestId(),
            settings_revision: R1,
            settings: {
              status: "applied",
              mutation_id: mutation.mutation_id,
              result_revision: R1,
              current_revision: R1,
            },
          },
          { status: 202 },
        ),
      );
      await Promise.resolve();
    });
    const rt = () => chat.store.getState().chat.threads[chat.chatId];
    expect(rt()?.thread.model).toBe("model-B");
    expect(rt()?.settings_intent?.ordinary).toEqual({ model: "model-B" });
    chat.send();
    expect(chat.commands).toHaveLength(3);
    expect(chat.commands[2]).toMatchObject({
      type: "user_message_versioned",
      settings: {
        pending_patch: { expected_revision: R1, patch: { model: "model-B" } },
      },
    });
    chat.event({
      type: "thread_updated",
      chat_id: chat.chatId,
      seq: "1",
      settings_revision: R1,
      temperature: 0.7,
    });
    expect(chat.commands).toHaveLength(3);
  });

  test.each(["sampling", "model"] as const)(
    "a superseded %s HTTP receipt cannot override newer SSE or pin a Send",
    async (kind) => {
      const chat = setup();
      act(() => {
        if (kind === "sampling")
          chat.store.dispatch(
            setTemperature({ chatId: chat.chatId, value: 0.7 }),
          );
        else
          chat.store.dispatch(
            setChatModel({ chatId: chat.chatId, model: "superseded" }),
          );
      });
      chat.event({
        type: "thread_updated",
        chat_id: chat.chatId,
        seq: "1",
        settings_revision: R1,
        temperature: 0.7,
        model: "superseded",
      });
      chat.event({
        type: "thread_updated",
        chat_id: chat.chatId,
        seq: "2",
        settings_revision: R2,
        temperature: 0.95,
        model: "authoritative",
      });
      await act(async () => {
        const command = chat.commands[0];
        const mutation = command.mutation as
          | { mutation_id: string }
          | undefined;
        chat.params.resolve(
          Response.json({
            status: "applied",
            settings: {
              status: "applied",
              mutation_id: mutation?.mutation_id,
              result_revision: R1,
              current_revision: R1,
            },
          }),
        );
        await Promise.resolve();
      });
      const runtime = chat.store.getState().chat.threads[chat.chatId];
      expect(runtime).toMatchObject({
        settings_revision: R2,
        thread: { temperature: 0.95, model: "authoritative" },
      });
      expect(runtime?.settings_intent?.receipt).toBeUndefined();
      expect(runtime?.settings_intent?.failure?.detail).toContain(
        "Chat settings changed",
      );
      chat.send();
      expect(chat.userCommand()?.settings).toEqual({ revision: R2 });
      expect(chat.commands).toHaveLength(2);
    },
  );

  test("a model change can ride the same revision-bound Send before standalone CAS resolves", () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(
        setChatModel({ chatId: chat.chatId, model: "selected-model" }),
      );
    });
    expect(chat.commands).toEqual([
      expect.objectContaining({
        type: "set_params_versioned",
        mutation: {
          expected_revision: R0,
          mutation_id: expect.any(String) as unknown,
          patch: { model: "selected-model" },
        },
      }),
    ]);
    chat.send();
    expect(chat.userCommand()).toMatchObject({
      settings: { pending_patch: chat.commands[0].mutation },
    });
    expect(chat.commands).toHaveLength(2);
  });

  test("rapid edits submit without the earlier pending patch", () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.5 }));
      chat.store.dispatch(setTemperature({ chatId: chat.chatId, value: 0.9 }));
    });
    chat.send();
    expect(chat.userCommand()?.settings).toEqual({ revision: R0 });
    expect(chat.commands).toHaveLength(2);
  });

  test("a mismatched or malformed negotiated header cannot authorize Send using cached settings", () => {
    const chat = setup({ noHeader: true });
    const thread = {
      id: "not-this-chat",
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
    };
    act(() => {
      chat.store.dispatch(
        observeChatSettingsHeader({
          chatId: chat.chatId,
          revision: "malformed",
          supported: true,
          thread,
        }),
      );
    });
    chat.send();
    expect(chat.userCommand()).toBeUndefined();
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_revision,
    ).toBeUndefined();
    act(() => {
      chat.store.dispatch(
        observeChatSettingsHeader({
          chatId: chat.chatId,
          revision: "malformed",
          supported: true,
          thread: {
            ...thread,
            id: chat.chatId,
            auto_approve_editing_tools: undefined,
          },
        }),
      );
    });
    chat.send();
    expect(chat.userCommand()).toBeUndefined();
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_revision,
    ).toBeUndefined();
  });

  test("a cold chat paints pending before open and sends one atomic initial patch", async () => {
    const chat = setup({ noHeader: true });
    act(() => {
      chat.store.dispatch(
        setChatModel({ chatId: chat.chatId, model: "first-model" }),
      );
    });
    chat.send();
    expect(chat.commands.map((command) => command.type)).toEqual(["open_chat"]);
    expect(screen.getByText("Preparing message…")).toBeVisible();
    expect(screen.getByText(TEXT)).toBeVisible();
    await act(async () => {
      chat.open.resolve(
        Response.json({
          status: "created",
          client_request_id: chat.commands[0].client_request_id,
          settings_revision: R0,
          incarnation: INCARNATION,
        }),
      );
      await Promise.resolve();
    });
    expect(chat.commands.map((command) => command.type)).toEqual([
      "open_chat",
      "user_message_versioned",
    ]);
    expect(chat.userCommand()).toMatchObject({
      settings: {
        pending_patch: {
          expected_revision: R0,
          patch: { model: "first-model" },
        },
      },
    });
  });

  test("a header with inherited reasoning makes Send pin its revision without a settings mutation", async () => {
    const chat = setup({ noHeader: true });
    act(() => {
      chat.store.dispatch(
        observeChatSettingsHeader({
          chatId: chat.chatId,
          revision: R0,

          supported: true,
          thread: {
            id: chat.chatId,
            model: "",
            mode: "agent",
            tool_use: "agent",
            title: "",
            context_tokens_cap: null,
            include_project_info: true,
            is_title_generated: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
          },
        }),
      );
    });
    const runtime = chat.store.getState().chat.threads[chat.chatId];
    expect(runtime?.thread.boost_reasoning).toBeUndefined();
    expect(runtime?.settings_revision).toBe(R0);
    expect(chat.commands).toHaveLength(0);

    chat.send();
    await chat.accept();
    expect(chat.userCommand()?.settings).toEqual({ revision: R0 });
    expect(chat.commands).toHaveLength(1);
  });

  test("a same-endpoint readiness bounce refreshes authority without downgrading Send", async () => {
    const chat = setup();
    act(() => {
      chat.store.dispatch(updateConfig({ backendReady: false }));
      chat.store.dispatch(updateConfig({ backendReady: true }));
      chat.store.dispatch(observeChatSettingsHeader({ chatId: chat.chatId }));
    });
    expect(
      chat.store.getState().chat.threads[chat.chatId]?.settings_profile,
    ).toBe("versioned");
    chat.send();
    expect(chat.commands.map(({ type }) => type)).toEqual(["open_chat"]);
    expect(chat.userCommand()).toBeUndefined();
    await act(async () => {
      chat.open.resolve(
        Response.json({
          status: "existing",
          client_request_id: chat.commands[0].client_request_id,
          settings_revision: R1,
          incarnation: INCARNATION,
        }),
      );
    });
    expect(chat.commands.map(({ type }) => type)).toEqual([
      "open_chat",
      "user_message_versioned",
    ]);
    expect(chat.userCommand()?.settings).toEqual({ revision: R1 });
    await chat.accept();
  });

  test("a typed settings conflict is a definite rejection and never triggers legacy fallback", async () => {
    const chat = setup();
    chat.send();
    await act(async () => {
      await Promise.resolve();
      chat.post.resolve(
        Response.json(
          { code: "settings_conflict", current_revision: "other" },
          { status: 409 },
        ),
      );
    });
    expect(screen.getByText("Message not sent")).toBeVisible();
    expect(screen.getByText(/Chat settings changed/)).toBeVisible();
    expect(chat.commands).toHaveLength(1);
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

        versioned_send_supported: true,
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
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(chat.userCommand()).toBeDefined();
    expect(chat.fetch).toHaveBeenCalledTimes(1);

    snapshot(worker);
    expect(screen.getByText(TEXT)).toBeVisible();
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
    expect(screen.getByText(TEXT)).toBeVisible();
    expect(chat.userCommand()?.settings).toEqual({ revision: R0 });
    expect(
      selectThreadImagesById(chat.store.getState(), chat.chatId),
    ).toHaveLength(1);
    await chat.accept();
    expect(
      screen.queryByRole("list", { name: "Pending message submissions" }),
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
      chat.commands.filter(
        (command) => command.type === "user_message_versioned",
      ),
    ).toHaveLength(1);
    chat.addUserMessage("1", chat.id());
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  test("shows an authoritative rejection even after HTTP admission", async () => {
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    await chat.accept();
    chat.event({
      type: "ack",
      chat_id: chat.chatId,
      seq: "1",
      accepted: false,
      client_request_id: chat.requestId(),
      result: {
        code: "settings_conflict",
        phase: "before_append",
        reason: "scope_changed",
      },
    });
    expect(screen.getByText("scope_changed")).toBeVisible();
    act(() =>
      chat.store.dispatch(
        observeSubmissionReceipt({
          chatId: chat.chatId,
          incarnation: INCARNATION,
          sequence: 1,
          receipt: {
            requestId: chat.requestId(),
            state: "rejected",
            reason: "scope_changed",
          },
        }),
      ),
    );
    expect(
      screen.getByText("The engine rejected this submission."),
    ).toBeVisible();
    expect(screen.getByText("scope_changed")).toBeVisible();
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  test("hands off to the authoritative queue and never restarts the pending timer", async () => {
    vi.useFakeTimers();
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    chat.addUserMessage("1", "older-client-id", "Older prompt");
    expect(screen.getByText(TEXT)).toBeVisible();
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
      screen.queryByRole("list", { name: "Pending message submissions" }),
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
      chat.commands.filter(
        (command) => command.type === "user_message_versioned",
      ),
    ).toHaveLength(1);
  });

  test("does not resurrect pending text after changing credential or engine endpoint", async () => {
    const chat = setup();
    await act(async () => {
      await Promise.resolve();
      chat.send();
    });
    expect(screen.getAllByText(TEXT)).toHaveLength(1);
    act(() => {
      chat.store.dispatch(setApiKey("other-credential"));
    });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    act(() => {
      chat.store.dispatch(setApiKey(null));
    });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    act(() => {
      chat.store.dispatch(updateConfig({ lspPort: 8123 }));
    });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    await chat.accept();
    act(() => {
      chat.store.dispatch(updateConfig({ lspPort: 8001 }));
    });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    chat.addUserMessage("1", chat.id());
  });
});
