import { composerRenderer } from "../ChatForm/composerBusFixture";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import {
  cleanup,
  createDefaultChatState,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { getInformationMessage } from "../../features/Errors/informationSlice";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { updateConfig } from "../../features/Config/configSlice";
import {
  server,
  goodCaps,
  goodChatModes,
  goodPing,
  goodUser,
} from "../../utils/mockServer";
import { TrajectoryButton } from "./TrajectoryButton";
import { kit } from "../ComposerKit";

vi.mock("../Portal/Portal", () => ({
  Portal: ({ children }: { children: JSX.Element }) => children,
}));

const renderWithCatalog = composerRenderer({ modes: [] });

const CHAT_ID = "chat-llm-preview";

const engineConfigState = {
  config: { host: "vscode" as const, themeProps: {}, lspPort: 8001 },
};

function usePreviewResponse(body: Record<string, unknown>) {
  const requests: unknown[] = [];
  server.use(
    http.post(
      "*/v1/chats/:id/trajectory/llm-compress/preview",
      async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json(body);
      },
    ),
  );
  return requests;
}

async function openAndPreview() {
  const { user } = renderWithCatalog(
    <TrajectoryButton chatId={CHAT_ID} initialTab="llm-compress" />,
    { preloadedState: engineConfigState },
  );
  await user.click(screen.getByTestId("trajectory-button"));
  const popover = screen.getByRole("dialog");
  const previewButton = within(popover).getByRole("button", {
    name: "Preview",
  });
  await waitFor(() => expect(previewButton).toBeEnabled());
  await user.click(previewButton);
  return { popover, user };
}

describe("TrajectoryPopover LLM compression preview", () => {
  beforeEach(() => {
    server.use(goodCaps, goodChatModes, goodPing, goodUser);
  });

  it("shows ineligible reasons and eligible preview details", async () => {
    const reason =
      "No eligible summary model is configured. Choose a model that can receive this conversation under your privacy policy.";
    const requests = usePreviewResponse({
      eligible: false,
      trajectory_version: null,
      resolved_model: null,
      context_window: null,
      source_messages: 0,
      approximate_source_tokens: 0,
      reason,
    });
    const { popover: ineligible } = await openAndPreview();
    expect(await within(ineligible).findByText(reason)).toHaveClass(kit.note);
    expect(requests).toEqual([{ options: {} }]);
    expect(within(ineligible).queryByText("Model")).not.toBeInTheDocument();
    expect(
      within(ineligible).getByRole("button", { name: "Rebuild context" }),
    ).toBeDisabled();
    cleanup();

    usePreviewResponse({
      eligible: true,
      trajectory_version: 3,
      resolved_model: "openai/gpt-4o",
      context_window: 128000,
      source_messages: 4,
      approximate_source_tokens: 1200,
      reason: null,
    });
    const { popover: eligible } = await openAndPreview();
    expect(
      await within(eligible).findByText(
        /4 messages \(~1,200 tokens\) eligible/,
      ),
    ).toBeInTheDocument();
    expect(within(eligible).getByText("openai/gpt-4o")).toBeInTheDocument();
    expect(within(eligible).getByText("128K")).toBeInTheDocument();
    expect(
      within(eligible).getByRole("button", { name: "Rebuild context" }),
    ).toBeEnabled();
  });

  it("shows the full rebuild failure reason in a wrapping note", async () => {
    const reason =
      "The rebuilt context would not fit in the selected model's context window. Select a model with a larger window and preview again.";
    usePreviewResponse({
      eligible: true,
      trajectory_version: 3,
      source_messages: 4,
      approximate_source_tokens: 1200,
    });
    server.use(
      http.post("*/v1/chats/:id/trajectory/llm-compress/apply", () =>
        HttpResponse.json({ applied: false, reason }),
      ),
    );

    const { popover, user } = await openAndPreview();
    const rebuildButton = within(popover).getByRole("button", {
      name: "Rebuild context",
    });
    await waitFor(() => expect(rebuildButton).toBeEnabled());
    await user.click(rebuildButton);

    const alert = await within(popover).findByRole("alert");
    expect(within(alert).getByText(reason)).toHaveClass(kit.note);
  });
});

describe("Continue in a new chat", () => {
  async function openChoice() {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].thread.mode = "agent";
    chat.threads[chatId].thread.messages = [
      { role: "user", content: "Preserve the discussion", message_id: "msg-1" },
    ];
    server.use(goodCaps, goodChatModes, goodPing, goodUser);
    const view = renderWithCatalog(<TrajectoryButton chatId={chatId} />, {
      preloadedState: { ...engineConfigState, chat },
    });
    await view.user.click(screen.getByTestId("trajectory-button"));
    const panel = within(screen.getByRole("dialog"));
    expect(
      panel.getByRole("tab", { name: "Compress in place" }),
    ).toHaveAttribute("aria-selected", "true");
    await view.user.click(
      panel.getByRole("tab", { name: "Continue in a new chat" }),
    );
    return {
      ...view,
      chatId,
      panel,
      action: panel.getByRole("button", { name: "Continue in a new chat" }),
    };
  }

  it.each([false, true])(
    "opens and starts the persisted child, with source retention=%s",
    async (keepSource) => {
      const { user, store, action, panel, chatId } = await openChoice();
      let requestText: string | undefined;
      let release!: () => void;
      const ready = new Promise<void>((resolve) => {
        release = resolve;
      });
      const childCommand = vi.fn();
      const sourceCommand = vi.fn();
      server.use(
        http.post(
          `*/v1/chats/${chatId}/trajectory/continue`,
          async ({ request }) => {
            requestText = await request.text();
            await ready;
            return HttpResponse.json({
              new_chat_id: "engine-child",
              messages_count: 1,
              mode: "agent",
              root_chat_id: "original-root",
              keep_source_open: keepSource,
              python_workspace_warning: "Python workspace was not copied",
            });
          },
        ),
        http.post("*/v1/chats/engine-child/commands", async ({ request }) => {
          childCommand(await request.json());
          return HttpResponse.json({ status: "queued" });
        }),
        http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
          sourceCommand(await request.json());
          return HttpResponse.json({ status: "queued" });
        }),
      );
      expect(requestText).toBeUndefined();
      await user.click(action);
      await waitFor(() => expect(requestText).toBeDefined());
      expect(JSON.parse(requestText ?? "{}")).toEqual({
        operation_id: expect.stringMatching(/^[a-f0-9-]{36}$/),
      });
      expect(panel.getByRole("status")).toHaveTextContent(
        "Analyzing conversation",
      );
      await user.click(screen.getByTestId("trajectory-button"));
      expect(panel.getByRole("status")).toHaveTextContent(
        "Analyzing conversation",
      );
      expect(store.getState().chat.current_thread_id).toBe(chatId);
      release();
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe("engine-child"),
      );
      const state = store.getState();
      expect(state.chat.current_thread_id).toBe("engine-child");
      expect(state.chat.open_thread_ids.includes(chatId)).toBe(keepSource);
      expect(state.chat.threads["engine-child"]?.thread).toMatchObject({
        id: "engine-child",
        mode: "agent",
        parent_id: chatId,
        link_type: "mode_transition",
        root_chat_id: "original-root",
      });
      await waitFor(() =>
        expect(getInformationMessage(store.getState())).toBe(
          "Python workspace was not copied",
        ),
      );
      expect(childCommand).not.toHaveBeenCalled();
      expect(sourceCommand).not.toHaveBeenCalled();
    },
  );

  it.each(["lost response", "engine reconnect"])(
    "recovers the same operation after %s without a chat command",
    async (failure) => {
      const { user, store, action, panel, chatId } = await openChoice();
      const requests: unknown[] = [];
      const command = vi.fn();
      server.use(
        http.post(`*/v1/chats/${chatId}/trajectory/continue`, async ({ request }) => {
          requests.push(await request.json());
          if (requests.length === 1) {
            if (failure === "lost response") return HttpResponse.error();
            store.dispatch(updateConfig({ lspPort: 8002 }));
          }
          return HttpResponse.json({
            new_chat_id: "recovered-child",
            messages_count: 1,
            mode: "explore",
            keep_source_open: false,
            recovered: true,
          });
        }),
        http.post("*/v1/chats/:id/commands", () => {
          command();
          return HttpResponse.json({ status: "queued" });
        }),
      );
      await user.click(action);
      const error = await panel.findByRole("alert");
      if (failure === "engine reconnect") {
        expect(error).toHaveTextContent("original engine's history");
        store.dispatch(updateConfig({ lspPort: 8001 }));
      }
      expect(store.getState().chat.current_thread_id).toBe(chatId);
      expect(requests).toHaveLength(1);
      await user.click(action);
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe("recovered-child"),
      );
      expect(requests).toEqual([requests[0], requests[0]]);
      expect(store.getState().chat.threads["recovered-child"]?.thread.mode).toBe("explore");
      expect(command).not.toHaveBeenCalled();
    },
  );

  it("shows a startup refusal on the persisted child, not on the source", async () => {
    const { user, store, action, chatId } = await openChoice();
    const command = vi.fn();
    server.use(
      http.post(`*/v1/chats/${chatId}/trajectory/continue`, () => HttpResponse.json({
        new_chat_id: "saved-child",
        messages_count: 1,
        mode: "agent",
        keep_source_open: true,
        first_reply_error: "The saved continuation changed",
      })),
      http.post("*/v1/chats/:id/commands", () => {
        command();
        return HttpResponse.json({ status: "queued" });
      }),
    );
    await user.click(action);
    await waitFor(() => expect(store.getState().chat.threads["saved-child"]).toMatchObject({
      session_state: "error",
      error: "Failed to start assistant in the new chat: The saved continuation changed",
    }));
    expect(store.getState().chat.open_thread_ids).toContain(chatId);
    expect(store.getState().chat.threads[chatId]?.session_state).not.toBe("error");
    expect(command).not.toHaveBeenCalled();
  });

  it("blocks while streaming and leaves the source intact after reconstruction fails", async () => {
    const { user, store, action, panel, chatId } = await openChoice();
    const requests = vi.fn();
    server.use(
      http.post(`*/v1/chats/${chatId}/trajectory/continue`, () => {
        requests();
        return HttpResponse.json(
          { detail: "No summary model is available" },
          { status: 500 },
        );
      }),
    );
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "1",
        type: "runtime_updated",
        state: "generating",
      }),
    );
    await waitFor(() => expect(action).toBeDisabled());
    await user.click(action);
    expect(requests).not.toHaveBeenCalled();
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "2",
        type: "runtime_updated",
        state: "waiting_user_input",
      }),
    );
    await waitFor(() => expect(action).toBeEnabled());
    await user.click(action);
    expect(await panel.findByRole("alert")).toHaveTextContent(
      "No summary model is available",
    );
    expect(store.getState().chat.open_thread_ids).toEqual([chatId]);
    expect(
      store.getState().chat.threads[chatId]?.thread.messages[0]?.content,
    ).toBe("Preserve the discussion");
  });
});
