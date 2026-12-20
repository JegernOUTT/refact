import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it } from "vitest";
import type { AppStore } from "../../app/store";
import { ChatContent } from "../../components/ChatContent/ChatContent";
import { server } from "../../utils/mockServer";
import { act } from "react-dom/test-utils";
import {
  createDefaultChatState,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import { applyChatEvent } from "../Chat/Thread/actions";
import { resetAutomationStore } from "./automationStore";

let mounted: AppStore | null = null;

afterEach(() => {
  if (mounted) resetAutomationStore(mounted);
  mounted = null;
});

const feed = (id: string, name: string, toolCallId?: string) => ({
  id,
  name,
  state: "running",
  revision: 1,
  chat: "latest",
  model: "off",
  matched: 1,
  emitted: 1,
  dropped: 0,
  last_seq: 1,
  ...(toolCallId ? { caller: { tool_call_id: toolCallId } } : {}),
  items: [
    {
      seq: 1,
      revision: 0,
      kind: "console",
      summary: `${name} matched`,
      source_index: 0,
      data: null,
      state: "complete",
      parts: [],
      repeats: 1,
    },
  ],
});

describe("feed cards in the transcript", () => {
  it("anchors a feed after its registering tool run and keeps unanchored feeds at the tail", async () => {
    let gets = 0;
    server.use(
      http.get("*/v1/chats/:id/automation", () => {
        gets += 1;
        return HttpResponse.json({
          desktop: { enabled: false, available: true },
          feeds: [
            feed("anchored", "checkout-errors", "call-py"),
            feed("loose", "build-watch"),
            feed("hidden", "pull-only"),
          ].map((entry) =>
            entry.id === "hidden" ? { ...entry, chat: "off" } : entry,
          ),
        });
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { store } = render(
      <ChatContent onStopStreaming={() => undefined} />,
      {
        preloadedState: {
          chat,
          config: { host: "vscode", lspPort: 8001, themeProps: {} },
        },
      },
    );
    mounted = store;
    const messages = [
      { role: "user", message_id: "u1", content: "Watch checkout errors" },
      {
        role: "assistant",
        message_id: "a1",
        content: "",
        tool_calls: [
          {
            id: "call-py",
            index: 0,
            type: "function",
            function: { name: "cat", arguments: '{"paths":"a.txt"}' },
          },
        ],
      },
      {
        role: "tool",
        message_id: "t1",
        tool_call_id: "call-py",
        content: "armed",
      },
      {
        role: "assistant",
        message_id: "a2",
        content: "Watching checkout now.",
      },
    ];
    act(() => {
      messages.forEach((message, index) =>
        store.dispatch(
          applyChatEvent({
            chat_id: chatId,
            seq: String(index + 1),
            type: "message_added",
            index,
            message: message as never,
          }),
        ),
      );
    });
    const anchored = await screen.findByTestId("anchored-feeds");
    const tail = screen.getByTestId("chat-feeds");
    expect(
      within(anchored)
        .getAllByTestId("feed-card")
        .map((card) => card.getAttribute("data-feed-id")),
    ).toEqual(["anchored"]);
    expect(
      within(tail)
        .getAllByTestId("feed-card")
        .map((card) => card.getAttribute("data-feed-id")),
    ).toEqual(["loose"]);
    const reply = screen.getByText("Watching checkout now.");
    expect(
      anchored.compareDocumentPosition(reply) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(screen.queryByText("pull-only")).not.toBeInTheDocument();
    expect(gets).toBe(1);
  });
});
