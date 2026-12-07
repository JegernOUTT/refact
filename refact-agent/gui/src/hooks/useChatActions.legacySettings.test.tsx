import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { applyChatEvent, createChatWithId } from "../features/Chat/Thread";
import { chatReducer } from "../features/Chat/Thread/reducer";
import { useChatActions } from "./useChatActions";
import { server } from "../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../utils/test-utils";

function LegacyChatComposer() {
  const { submit } = useChatActions();
  return (
    <button type="button" onClick={() => void submit("Hello")}>
      Send
    </button>
  );
}

const version = "00000000000040008000000000000001.0000000000000000";

describe("legacy chat submission", () => {
  it("queues a user message without rewriting legacy Code Mode settings", async () => {
    const chatId = "legacy-linked-chat";
    const requests: unknown[] = [];
    server.use(
      http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
        const command = (await request.json()) as {
          type: string;
          client_request_id: string;
        };
        requests.push(command);
        const incarnation = "00000000000040008000000000000001";
        const settings_revision = version;
        if (command.type === "open_chat") {
          return HttpResponse.json({
            status: "existing",
            client_request_id: command.client_request_id,
            incarnation,
            settings_revision,
          });
        }
        return HttpResponse.json(
          {
            status: "queued",
            client_request_id: command.client_request_id,
            settings_revision,
          },
          { status: 202 },
        );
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
            code_mode_enabled: false,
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
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(requests).toEqual([
        expect.objectContaining({
          type: "user_message",
          content: "Hello",
        }),
      ]),
    );
    expect(requests[0]).not.toHaveProperty("settings");
  });
});
