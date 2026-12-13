import { http, HttpResponse } from "msw";
import { act as testingAct } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { describe, expect, it, onTestFinished, vi } from "vitest";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { setUpStore } from "../../app/store";
import {
  applyChatEvent,
  observeChatSettingsHeader,
  restoreChat,
} from "../../features/Chat/Thread/actions";
import { Chat } from "../Chat";
import { ChatContent } from "./ChatContent";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";

const act = testingAct as typeof domAct;

function restoreLegacyChat() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  const legacyCheckpoints = [
    { workspace_folder: "/workspace", commit_hash: "abc123" },
  ];
  store.dispatch(
    restoreChat({
      ...chat.threads[chatId].thread,
      title: "Saved chat",
      createdAt: "2025-01-01T00:00:00Z",
      updatedAt: "2025-01-01T00:01:00Z",
      messages: [
        {
          role: "user",
          content: "",
          message_id: "legacy-metadata-only",
          checkpoints: legacyCheckpoints,
        },
        {
          role: "user",
          content: "Saved request",
          message_id: "legacy-request",
          checkpoints: legacyCheckpoints,
        },
      ],
    }),
  );
  store.dispatch(
    observeChatSettingsHeader({
      chatId,
      supported: true,
      revision: "legacy-revision",
      thread: {
        id: chatId,
        title: "Saved chat",
        model: "openai/gpt-4o",
        mode: "agent",
        tool_use: "explore",
        is_title_generated: false,
        context_tokens_cap: null,
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
    }),
  );
  return { chatId, store };
}

describe("historical chat messages with workspace checkpoint metadata", () => {
  it("edits the restored message in the bottom composer without losing its draft", async () => {
    const receivedCommand =
      vi.fn<(command: { type: string; client_request_id: string }) => void>();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        const command = (await request.json()) as {
          type: string;
          client_request_id: string;
        };
        receivedCommand(command);
        return HttpResponse.json(
          { status: "queued", client_request_id: command.client_request_id },
          { status: 202 },
        );
      }),
    );
    const { chatId, store } = restoreLegacyChat();
    const { user, container } = render(
      <Chat
        host="vscode"
        tabbed={false}
        unCalledTools={false}
        backFromChat={() => undefined}
        maybeSendToSidebar={undefined}
      />,
      { store },
    );

    const input = screen.getByTestId("chat-form-textarea");
    await user.type(input, "Separate draft");
    await user.click(await screen.findByText("Saved request"));
    expect(input).toHaveValue("Saved request");
    expect(input).toHaveFocus();
    const composer = container.querySelector<HTMLElement>(
      "[data-composer-surface]",
    );
    if (!composer) throw new Error("Chat composer was not rendered");
    expect(
      within(composer).getByText("Editing a previous message"),
    ).toBeVisible();
    expect(
      screen.queryByText(
        /add skills to this chat|automatic (skill )?context:? off|no active skill/i,
      ),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /^Skills/ }),
    ).not.toBeInTheDocument();
    await user.clear(input);
    await user.type(input, "Abandoned edit");
    await user.keyboard("{Escape}");
    expect(input).toHaveValue("Separate draft");
    expect(receivedCommand).not.toHaveBeenCalled();

    await user.click(screen.getByText("Saved request"));
    await user.clear(input);
    await user.type(input, "Edited request");
    const submit = screen.getByRole("button", { name: "Submit" });
    expect(submit).toBeEnabled();
    await user.click(submit);
    const retry = await waitFor(() => {
      const retry = receivedCommand.mock.calls.find(
        ([command]) => command.type === "retry_from_index",
      )?.[0];
      expect(retry).toMatchObject({
        index: 1,
        expected_message_id: "legacy-request",
        expected_settings_revision: "legacy-revision",
        content: "Edited request",
      });
      if (!retry) throw new Error("Retry command was not sent");
      return retry;
    });
    expect(
      receivedCommand.mock.calls.map(([command]) => command.type),
    ).not.toContain("user_message");
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          type: "messages_truncated",
          seq: "2",
          from_index: 1,
        }),
      );
    });
    expect(input).toHaveValue("Edited request");
    expect(screen.getByRole("button", { name: "Submitting…" })).toBeDisabled();
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          type: "message_added",
          seq: "3",
          index: 1,
          message: {
            role: "user",
            message_id: "replacement",
            content: "Edited request",
            extra: { history_edit_request_id: retry.client_request_id },
          },
        }),
      );
    });
    await waitFor(() => expect(input).toHaveValue("Separate draft"));
    expect(
      screen.queryByText("Editing a previous message"),
    ).not.toBeInTheDocument();
  });

  it("reserves a member branch on the server before subscribing or issuing commands", async () => {
    setEventBusAccount({ id: "member", role: "user" });
    onTestFinished(() => setEventBusAccount(null));
    const target = "12345678-1234-4abc-aaaa-123456789abc";
    const { chatId, store } = restoreLegacyChat();
    const actions: unknown[] = [];
    server.use(
      http.post("*/v1/chats", async ({ request }) => {
        const { client_request_id } = (await request.json()) as {
          client_request_id: string;
        };
        actions.push("create");
        return HttpResponse.json({
          client_request_id,
          chat_id: target,
          status: "created",
          settings_revision: "revision",
        });
      }),
      http.post("*/v1/chats/:id/commands", async ({ request, params }) => {
        actions.push([
          params.id,
          store.getState().chat.current_thread_id,
          await request.json(),
        ]);
        return HttpResponse.json({ status: "queued" });
      }),
    );
    const { user } = render(<ChatContent onStopStreaming={() => undefined} />, {
      store,
    });
    await user.click(screen.getByRole("button", { name: "Message actions" }));
    await user.click(screen.getByRole("button", { name: "Branch from here" }));
    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe(target),
    );
    expect(actions).toEqual([
      "create",
      [
        target,
        chatId,
        expect.objectContaining({
          type: "branch_from_chat",
          source_chat_id: chatId,
          up_to_message_id: "legacy-request",
        }),
      ],
    ]);
  });

  it("preserves branching without exposing legacy workspace undo", async () => {
    const receivedCommand = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        const command: unknown = await request.json();
        receivedCommand(command);
        return HttpResponse.json({ status: "queued" });
      }),
    );
    const { chatId, store } = restoreLegacyChat();
    const { user } = render(<ChatContent onStopStreaming={() => undefined} />, {
      store,
    });
    expect(
      screen.queryByRole("button", { name: "Revert agent changes" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Message actions" }));
    await user.click(screen.getByRole("button", { name: "Branch from here" }));
    await vi.waitFor(() =>
      expect(receivedCommand).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "branch_from_chat",
          source_chat_id: chatId,
          up_to_message_id: "legacy-request",
        }),
      ),
    );
  });
});
