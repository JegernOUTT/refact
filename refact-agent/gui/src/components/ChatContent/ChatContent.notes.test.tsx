import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

const report = {
  role: "plain_text" as const,
  message_id: "report-1",
  content: "**Fixed the crash**\n\n- Regression test passed",
  _ui_only: true,
  goal_completion: true,
};

function renderChat() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const { store } = render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  return { chatId, store };
}

describe("ChatContent Notes and completion reports", () => {
  it("keeps a Note open and does not remount its body while another reply streams", async () => {
    const { chatId, store } = renderChat();
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "1",
          type: "message_added",
          index: 0,
          message: {
            role: "plain_text",
            message_id: "note-1",
            content:
              "## Diagnostics\n\n- Read **the log**\n\n```text\nstable note code\n```\n\n![Remote image](https://example.com/pixel.png)",
          },
        }),
      );
    });
    const note = within(await screen.findByTestId("plain-text"));
    const toggle = note.getByTestId("transcript-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(toggle);
    const heading = note.getByRole("heading", { name: "Diagnostics" });
    expect(note.getByRole("listitem")).toHaveTextContent("Read the log");
    expect(note.getByText("the log", { selector: "strong" })).toBeVisible();
    const code = note.getByText("stable note code", { selector: "code" });
    expect(
      note.getByText("Remote image (https://example.com/pixel.png)"),
    ).toBeVisible();
    expect(note.queryByRole("img")).not.toBeInTheDocument();

    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "stream_started",
          message_id: "reply-1",
        }),
      );
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "stream_delta",
          message_id: "reply-1",
          ops: [{ op: "append_content", text: "A later streamed reply" }],
        }),
      );
    });

    expect(await screen.findByText("A later streamed reply")).toBeVisible();
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(note.getByRole("heading", { name: "Diagnostics" })).toBe(heading);
    expect(note.getByText("stable note code", { selector: "code" })).toBe(code);
  });

  it("shows an engine completion report as visible Markdown, not a collapsed Note", async () => {
    const { chatId, store } = renderChat();
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "1",
          type: "message_added",
          index: 0,
          message: report,
        }),
      );
    });

    expect(
      await screen.findByText("Fixed the crash", { selector: "strong" }),
    ).toBeVisible();
    expect(screen.getByRole("listitem")).toHaveTextContent(
      "Regression test passed",
    );
    expect(screen.queryByTestId("plain-text")).not.toBeInTheDocument();
  });
});
