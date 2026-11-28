import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import {
  selectChatHistoryById,
  selectMessagesById,
} from "../../features/Chat/Thread/selectors";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { LoadChatHistory } from "./LoadChatHistory";

const message = (id: string) => ({
  role: "user" as const,
  message_id: id,
  content: id,
});

function setup() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].history = { start: 2, revision: "chat-rev" };
  chat.threads[chatId].thread.messages = [message("recent")];
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  return {
    chatId,
    ...render(<LoadChatHistory chatId={chatId} />, { store }),
  };
}

describe("chat history pagination", () => {
  it("requests the contiguous older page and merges it underneath a live append", async () => {
    const { chatId, store, user } = setup();
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request, params }) => {
        expect(params.chatId).toBe(chatId);
        const query = new URL(request.url).searchParams;
        expect(query.get("before")).toBe("2");
        expect(query.get("revision")).toBe("chat-rev");
        store.dispatch(
          applyChatEvent({
            chat_id: chatId,
            seq: "3",
            type: "message_added",
            index: 3,
            message: message("live"),
          }),
        );
        return HttpResponse.json({
          start: 0,
          revision: "chat-rev",
          messages: [message("first"), message("second")],
        });
      }),
    );
    await user.click(
      screen.getByRole("button", { name: "Load older messages" }),
    );
    await waitFor(() =>
      expect(
        selectMessagesById(store.getState(), chatId).map(
          (row) => row.message_id,
        ),
      ).toEqual(["first", "second", "recent", "live"]),
    );
    expect(
      screen.queryByRole("button", { name: "Load older messages" }),
    ).not.toBeInTheDocument();
  });

  it("shows a retryable error and does not inject a stale page", async () => {
    const { chatId, store, user } = setup();
    server.use(
      http.get(
        "*/v1/chats/:chatId/history",
        () => new HttpResponse(null, { status: 409 }),
      ),
    );
    await user.click(
      screen.getByRole("button", { name: "Load older messages" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The chat history changed",
    );
    expect(selectChatHistoryById(store.getState(), chatId)?.start).toBe(2);
    expect(selectMessagesById(store.getState(), chatId)).toEqual([
      message("recent"),
    ]);
  });
});
