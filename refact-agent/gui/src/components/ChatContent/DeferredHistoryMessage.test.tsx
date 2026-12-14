import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { updateConfig } from "../../features/Config/configSlice";
import { useDeferredToolOutput } from "./useDeferredChatMessages";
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
  const row = (
    <DeferredHistoryMessage
      chatId={chatId}
      message={{ role: "user", content: "", deferred_history_row: true }}
      messageIndex={2}
      render={() => "Restored transcript message"}
    />
  );
  const first = render(row, { store });
  expect(await screen.findByText("Restored transcript message")).toBeVisible();
  first.unmount();
  render(row, { store });
  expect(screen.getByText("Restored transcript message")).toBeVisible();
  expect(fetchRow).toHaveBeenCalledTimes(1);
  expect(screen.queryByRole("button")).not.toBeInTheDocument();
});

function Output({
  chatId,
  call,
  id = "result",
}: {
  chatId: string;
  call: string;
  id?: string;
}) {
  const { result, error, retry } = useDeferredToolOutput(
    chatId,
    { tool_call_id: call, message_id: id, content: "", deferred_output: true },
    true,
  );
  if (error) return <button onClick={retry}>{error}</button>;
  return (
    <span>
      {typeof result?.content === "string" ? result.content : "pending"}
    </span>
  );
}

function fixture() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].history = { start: 1, revision: "first" };
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  return { store, chatId };
}

it("rejects wrong tool results and isolates successful details by call, revision and connection", async () => {
  const { store, chatId } = fixture();
  let count = 0;
  server.use(
    http.get("*/v1/chats/:chatId/messages/:messageId", () => {
      count++;
      return HttpResponse.json({
        role: "tool",
        message_id: "result",
        tool_call_id: count === 1 ? "wrong" : count === 2 ? "a" : "b",
        content: `detail ${count}`,
      });
    }),
  );
  const view = render(<Output chatId={chatId} call="a" />, { store });
  await view.user.click(
    await screen.findByRole("button", { name: /wrong tool output/ }),
  );
  expect(await screen.findByText("detail 2")).toBeVisible();
  view.unmount();
  const cached = render(<Output chatId={chatId} call="a" />, { store });
  expect(screen.getByText("detail 2")).toBeVisible();
  cached.unmount();
  const second = render(<Output chatId={chatId} call="b" />, { store });
  expect(screen.queryByText("detail 2")).toBeNull();
  expect(await screen.findByText("detail 3")).toBeVisible();
  second.unmount();
  store.dispatch(
    applyChatEvent({
      type: "message_updated",
      chat_id: chatId,
      seq: "4",
      history_revision: "next",
      message_id: "tail",
      message: { role: "assistant", message_id: "tail", content: "Next" },
    }),
  );
  const revised = render(<Output chatId={chatId} call="b" />, { store });
  expect(screen.queryByText("detail 3")).toBeNull();
  expect(await screen.findByText("detail 4")).toBeVisible();
  revised.unmount();
  store.dispatch(updateConfig({ currentWorkspaceName: "different" }));
  render(<Output chatId={chatId} call="b" />, { store });
  expect(screen.queryByText("detail 4")).toBeNull();
  expect(await screen.findByText("detail 5")).toBeVisible();
  expect(count).toBe(5);
});

it("bounds the cache without tearing down visible details", async () => {
  const { store, chatId } = fixture();
  let count = 0;
  server.use(
    http.get("*/v1/chats/:chatId/messages/:messageId", ({ params }) => {
      count++;
      return HttpResponse.json({
        role: "tool",
        message_id: params.messageId,
        tool_call_id: "a",
        content: `cached ${String(params.messageId)}`,
      });
    }),
  );
  const row = <Output chatId={chatId} call="a" id="first" />;
  const first = render(row, { store });
  await screen.findByText("cached first");
  const rest = render(
    <>
      {Array.from({ length: 64 }, (_, i) => (
        <Output key={i} chatId={chatId} call="a" id={`other-${i}`} />
      ))}
    </>,
    { store },
  );
  await screen.findAllByText(/^cached other-/);
  await screen.findByText("cached other-63");
  rest.unmount();
  expect(screen.getByText("cached first")).toBeVisible();
  first.unmount();
  render(row, { store });
  expect(screen.getByText("pending")).toBeVisible();
  expect(await screen.findByText("cached first")).toBeVisible();
  expect(count).toBe(66);
});
