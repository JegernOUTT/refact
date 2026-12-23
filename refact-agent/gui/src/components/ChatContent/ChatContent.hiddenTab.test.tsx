import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import {
  applyChatEvent,
  markThreadSseError,
  updateChatRuntimeFromSessionState,
} from "../../features/Chat/Thread/actions";
import { removeSseConnection } from "../../features/Connection";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

const PARTIAL =
  'Intro\n\n```svg\n<svg viewBox="0 0 10 10"><title>Plan</title></svg>\n```\n\nStill wri';

function hideDuringReply() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const { store } = render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  act(() => {
    store.dispatch(applyChatEvent(chatSnapshot(chatId)));
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "1",
        type: "stream_started",
        message_id: "reply",
      }),
    );
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "2",
        type: "stream_delta",
        message_id: "reply",
        ops: [{ op: "append_content", text: PARTIAL }],
      }),
    );
  });
  // A hidden tab drops its subscription; only the sidebar still reports state.
  act(() => {
    store.dispatch(removeSseConnection({ chatId }));
    store.dispatch(
      updateChatRuntimeFromSessionState({
        id: chatId,
        session_state: "executing_tools",
        source: "sidebar",
      }),
    );
  });
  return { chatId, store };
}

describe("ChatContent in a hidden tab", () => {
  it("draws a cut-off reply as finished only once its chat resyncs", async () => {
    const { chatId, store } = hideDuringReply();
    expect(await screen.findByText(/<title>Plan/)).toBeInTheDocument();
    expect(screen.queryByTestId("svg-render")).toBeNull();
    expect(store.getState().chat.threads[chatId]?.streaming).toBe(false);

    act(() => {
      store.dispatch(
        applyChatEvent({
          ...chatSnapshot(chatId, "3"),
          messages: [
            {
              role: "assistant",
              message_id: "reply",
              content: PARTIAL + "ting done.",
              finish_reason: "stop",
            },
          ],
        }),
      );
    });
    expect(await screen.findByTestId("svg-render")).toBeInTheDocument();
    expect(screen.getByText("Still writing done.")).toBeInTheDocument();
  });

  it("still draws a cut-off reply as partial while its chat can come back", async () => {
    const { chatId, store } = hideDuringReply();
    act(() => {
      store.dispatch(
        markThreadSseError({
          id: chatId,
          error: "busy",
          final: true,
          recoverable: true,
        }),
      );
    });
    expect(await screen.findByText(/Live updates stopped/)).toBeInTheDocument();
    expect(screen.queryByTestId("svg-render")).toBeNull();
  });

  it("stops waiting for the rest of a reply when its chat fails to resync", async () => {
    const { chatId, store } = hideDuringReply();
    expect(screen.queryByTestId("svg-render")).toBeNull();
    act(() => {
      store.dispatch(markThreadSseError({ id: chatId, error: "busy" }));
    });
    expect(await screen.findByTestId("svg-render")).toBeInTheDocument();
  });
});
