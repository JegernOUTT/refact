import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import {
  applyChatEvent,
  createChatWithId,
  setCodeModeEnabled,
} from "../../features/Chat/Thread";
import { chatReducer } from "../../features/Chat/Thread/reducer";
import type { Chat } from "../../features/Chat/Thread/types";
import { getErrorMessage } from "../../features/Errors/errorsSlice";
import { useChatActions } from "../../hooks/useChatActions";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { CodeModeToggleButton } from "./CodeModeToggleButton";

function LegacyChatComposer() {
  const { submit } = useChatActions();
  return (
    <>
      <CodeModeToggleButton />
      <button type="button" onClick={() => void submit("Hello")}>
        Send
      </button>
    </>
  );
}

describe("CodeModeToggleButton", () => {
  it("opens a legacy chat OFF and never writes Code mode when submitting", async () => {
    const chatId = "legacy-linked-chat";
    const requests: unknown[] = [];
    server.use(
      http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({ accepted: true });
      }),
    );
    const { store } = render(<LegacyChatComposer />, {
      preloadedState: {
        chat: chatReducer(
          createDefaultChatState(),
          createChatWithId({ id: chatId, parentId: "parent-chat" }),
        ),
      },
    });
    expect(
      screen.getByRole("button", { name: /^Code mode OFF/ }),
    ).not.toBeDisabled();
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "1",
          type: "snapshot",
          thread: {
            id: chatId,
            title: "Legacy chat",
            model: "gpt-4",
            mode: "agent",
            tool_use: "agent",
            boost_reasoning: false,
            context_tokens_cap: null,
            include_project_info: true,
            checkpoints_enabled: true,
            is_title_generated: false,
          },
          runtime: {
            state: "idle",
            paused: false,
            error: null,
            queue_size: 0,
            pause_reasons: [],
            queued_items: [],
          },
          background_agents: [],
          messages: [],
        }),
      );
    });
    expect(
      screen.getByRole("button", { name: /^Code mode OFF/ }),
    ).not.toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(requests).toEqual([
        expect.objectContaining({ type: "set_params" }),
        expect.objectContaining({ type: "user_message", content: "Hello" }),
      ]),
    );
    expect(requests[0]).not.toHaveProperty("patch.code_mode_enabled");
  });

  it("rolls back an optimistic change when the engine rejects set_params", async () => {
    const initial = createDefaultChatState();
    const chatId = initial.current_thread_id;
    const chat = chatReducer(
      initial,
      setCodeModeEnabled({ chatId, value: true }),
    );
    server.use(
      http.post(`*/v1/chats/${chatId}/commands`, () =>
        HttpResponse.json({ accepted: false }, { status: 400 }),
      ),
    );
    const { store } = render(<CodeModeToggleButton />, {
      preloadedState: { chat },
    });
    fireEvent.click(screen.getByRole("button", { name: /^Code mode ON/ }));
    expect(
      screen.getByRole("button", { name: /^Code mode OFF/ }),
    ).toHaveAttribute("aria-pressed", "false");
    await waitFor(() => {
      const button = screen.getByRole("button", { name: /^Code mode ON/ });
      expect(button).toHaveAttribute("aria-pressed", "true");
      expect(button).not.toBeDisabled();
      expect(getErrorMessage(store.getState())).toBe(
        "Couldn't update Code mode. Try again.",
      );
    });
  });

  it("does not disable an OFF preference when the runtime status is inactive", () => {
    const initial = createDefaultChatState();
    const chatId = initial.current_thread_id;
    const chat = chatReducer(
      chatReducer(initial, setCodeModeEnabled({ chatId, value: false })),
      applyChatEvent({
        chat_id: chatId,
        seq: "1",
        type: "runtime_updated",
        state: "idle",
        code_mode: { active: false, reason: "Python tool missing" },
      }),
    );
    render(<CodeModeToggleButton />, { preloadedState: { chat } });
    const button = screen.getByRole("button", { name: /^Code mode OFF/ });
    expect(button).toHaveAttribute("aria-pressed", "false");
    expect(button).not.toBeDisabled();
  });

  it("sends each OFF click even after another client turns Code mode back on", async () => {
    const chat = createDefaultChatState();
    const requests: unknown[] = [];
    server.use(
      http.post(
        `*/v1/chats/${chat.current_thread_id}/commands`,
        async ({ request }) => {
          requests.push(await request.json());
          return HttpResponse.json({ accepted: true });
        },
      ),
    );
    const { store } = render(<CodeModeToggleButton />, {
      preloadedState: {
        chat: chatReducer(
          chat,
          setCodeModeEnabled({ chatId: chat.current_thread_id, value: true }),
        ),
      },
    });
    const button = screen.getByRole("button", { name: /^Code mode ON/ });
    expect(button).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(button);
    expect(
      screen.getByRole("button", { name: /^Code mode OFF/ }),
    ).toHaveAttribute("aria-pressed", "false");
    await waitFor(() =>
      expect(requests).toEqual([
        expect.objectContaining({
          type: "set_params",
          patch: { code_mode_enabled: false },
        }),
      ]),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: /^Code mode OFF/ }),
      ).toBeEnabled(),
    );
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chat.current_thread_id,
          seq: "1",
          type: "thread_updated",
          code_mode_enabled: true,
        }),
      );
    });
    fireEvent.click(screen.getByRole("button", { name: /^Code mode ON/ }));
    await waitFor(() => expect(requests).toHaveLength(2));
    expect(requests[1]).toMatchObject({
      type: "set_params",
      patch: { code_mode_enabled: false },
    });
  });

  it("disables an enabled preference and exposes the runtime reason in its tooltip", async () => {
    let chat: Chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat = chatReducer(chat, setCodeModeEnabled({ chatId, value: true }));
    const reason = "This mode doesn't include the python tool.";
    chat = chatReducer(
      chat,
      applyChatEvent({
        chat_id: chatId,
        seq: "1",
        type: "runtime_updated",
        state: "idle",
        code_mode: { active: false, reason },
      }),
    );
    render(<CodeModeToggleButton />, { preloadedState: { chat } });
    const button = screen.getByRole("button", { name: /^Code mode ON/ });
    expect(button).toBeDisabled();
    expect(button).toHaveAttribute("aria-pressed", "true");
    fireEvent.focus(button.parentElement ?? button);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      `Code mode unavailable: ${reason}`,
    );
  });
});
