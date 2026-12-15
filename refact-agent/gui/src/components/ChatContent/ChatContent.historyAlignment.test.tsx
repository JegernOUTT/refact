import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

type VirtuosoCall = { alignToBottom?: boolean };

function lastVirtuosoCall() {
  return (
    (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ as
      | VirtuosoCall[]
      | undefined
  )?.at(-1);
}

describe("ChatContent history alignment", () => {
  beforeEach(() => {
    (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ = [];
  });

  it("stops bottom-aligning a windowed chat once its archive reaches the first message", async () => {
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.get("*/v1/chats/:chatId/history", async () => {
        await gate;
        return HttpResponse.json({
          start: 0,
          revision: "history-revision",
          messages: [
            { role: "user", message_id: "u1", content: "Older question" },
            { role: "assistant", message_id: "a1", content: "Older answer" },
          ],
        });
      }),
    );
    const chat = createDefaultChatState();
    const runtime = chat.threads[chat.current_thread_id];
    runtime.thread.messages = [
      { role: "user", message_id: "u2", content: "Latest question" },
      { role: "assistant", message_id: "a2", content: "Latest answer" },
    ];
    runtime.history = { start: 2, revision: "history-revision" };
    const store = setUpStore({
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    });
    render(<ChatContent onStopStreaming={() => undefined} />, { store });

    await screen.findByText("Latest answer");
    expect(lastVirtuosoCall()?.alignToBottom).toBe(true);

    release();
    await screen.findByText("Older question");
    await waitFor(() => expect(lastVirtuosoCall()?.alignToBottom).toBe(false));
  });
});
