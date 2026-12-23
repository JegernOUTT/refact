import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { ChatContent } from "./ChatContent";
import { setUpStore } from "../../app/store";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import {
  applyChatEvent,
  markThreadSseError,
} from "../../features/Chat/Thread/actions";
import { selectSubscriptionFailureById } from "../../features/Chat/Thread/selectors";

function renderChat(busy = false, waiting = false) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  runtime.snapshot_received = false;
  runtime.thread.messages = [];
  if (busy) runtime.streaming = true;
  if (waiting) runtime.waiting_for_response = true;
  const store = setUpStore({ chat });
  store.dispatch(
    markThreadSseError({
      id: chatId,
      error: "Chat no longer exists",
      final: true,
    }),
  );
  const view = render(
    <ChatContent
      onStopStreaming={() => undefined}
      onRetryGeneration={() => undefined}
    />,
    { store },
  );
  return { ...view, store, chatId };
}

async function renderLoadedChat() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const view = render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  act(() => {
    view.store.dispatch(
      applyChatEvent({
        ...chatSnapshot(chatId),
        messages: [
          { role: "user", message_id: "ask", content: "Where was I?" },
          {
            role: "assistant",
            message_id: "reply",
            content: "Right here.",
            finish_reason: "stop",
          },
        ],
      }),
    );
  });
  const lose = (recoverable?: boolean) =>
    act(() => {
      view.store.dispatch(
        markThreadSseError({
          id: chatId,
          error: "The stream ended",
          final: true,
          recoverable,
        }),
      );
    });
  return {
    ...view,
    chatId,
    lose,
    reply: await screen.findByText("Right here."),
  };
}

describe("ChatContent subscription failure", () => {
  it("keeps a loaded transcript in place while its chat can come back", async () => {
    const { store, chatId, lose, reply, user } = await renderLoadedChat();
    lose(true);
    expect(screen.getByText("Right here.")).toBe(reply);
    expect(
      screen.queryByTestId("chat-subscription-failure"),
    ).not.toBeInTheDocument();
    const notice = screen.getByRole("alert");
    expect(notice).toHaveTextContent("Live updates stopped. The stream ended");
    // Above the transcript, the notice would push the text being read.
    expect(
      reply.compareDocumentPosition(notice) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();

    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(store.getState().chat.sse_refresh_requested).toBe(chatId);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByText("Right here.")).toBe(reply);
  });

  it("replaces a loaded transcript when the chat itself is lost", async () => {
    const { lose } = await renderLoadedChat();
    lose();
    expect(screen.queryByText("Right here.")).not.toBeInTheDocument();
    expect(screen.getByTestId("chat-subscription-failure")).toHaveTextContent(
      "The stream ended",
    );
  });

  it("shows the close reason with Retry instead of an endless loader", async () => {
    const { store, chatId, user } = renderChat();
    expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    const card = screen.getByTestId("chat-subscription-failure");
    expect(card).toHaveTextContent("This chat could not be opened");
    expect(card).toHaveTextContent("Chat no longer exists");
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(store.getState().chat.sse_refresh_requested).toBe(chatId);
    expect(selectSubscriptionFailureById(store.getState(), chatId)).toBeNull();
    expect(screen.getByTestId("chat-loading")).toBeInTheDocument();
  });

  it("keeps the busy-chat state and still shows the failure without a snapshot", () => {
    const { store, chatId } = renderChat(true);
    expect(selectSubscriptionFailureById(store.getState(), chatId)).toBe(
      "Chat no longer exists",
    );
    expect(screen.getByTestId("chat-subscription-failure")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    const runtime = store.getState().chat.threads[chatId];
    expect(runtime?.error).toBe("Chat no longer exists");
    expect(runtime?.streaming).toBe(false);
    expect(runtime?.session_state).toBe("error");
  });

  it("shows the failure for a chat created already waiting for a response", () => {
    const { store, chatId } = renderChat(false, true);
    expect(selectSubscriptionFailureById(store.getState(), chatId)).toBe(
      "Chat no longer exists",
    );
    expect(screen.getByTestId("chat-subscription-failure")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    expect(store.getState().chat.threads[chatId]?.waiting_for_response).toBe(
      false,
    );
  });
});
