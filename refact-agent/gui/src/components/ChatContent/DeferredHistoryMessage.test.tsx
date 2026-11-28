import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import { DeferredHistoryMessage } from "./DeferredHistoryMessage";

it("loads a visible positional history row without a button", async () => {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].history = { start: 50, revision: "history-revision" };
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  const fetchRow = vi.fn((request: Request) => {
    const query = new URL(request.url).searchParams;
    expect(query.get("index")).toBe("52");
    expect(query.get("revision")).toBe("history-revision");
    return HttpResponse.json({
      role: "user",
      message_id: "original",
      content: "Restored transcript message",
    });
  });
  server.use(
    http.get("*/v1/chats/:chatId/history/message", ({ request }) =>
      fetchRow(request),
    ),
  );
  render(
    <DeferredHistoryMessage
      chatId={chatId}
      message={{ role: "user", content: "", deferred_history_row: true }}
      messageIndex={2}
      render={() => "Restored transcript message"}
    />,
    { store },
  );
  expect(await screen.findByText("Restored transcript message")).toBeVisible();
  expect(fetchRow).toHaveBeenCalledTimes(1);
  expect(screen.queryByRole("button")).not.toBeInTheDocument();
});
