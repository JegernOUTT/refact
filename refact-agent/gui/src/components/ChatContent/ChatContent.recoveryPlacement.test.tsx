import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import type { ChatMessages, ErrorMessage } from "../../services/refact";
import type { RecoveryRecord } from "../../services/refact/chatSubscription";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

const failure =
  "Assistant message at index 1 has a tool call id 'call-1' that is unresponded before the next conversation turn (no contiguous tool message with that id)";

const needsAction: RecoveryRecord = {
  operation_id: "operation",
  run_id: "run",
  revision: 1,
  state: "needs_action",
  policy: {
    mode: "transient",
    max_retries: 2,
    delay_ms: 10000,
    total_timeout_ms: 600000,
  },
  policy_source: "global",
  manual: false,
  retries_used: 0,
  latest_error: {
    category: "Unknown",
    title: "Unknown error",
    explanation: "The error did not match a known pattern.",
    suggested_action: "none",
    is_retryable: false,
    raw_error: failure,
  },
  next_retry_at_ms: null,
  terminal_reason: null,
  attempts: [{ at_ms: 1, retry_number: 0, error: null, outcome: "failed" }],
};

const recovery = {
  _ui_only: true,
  recovery_operation_id: needsAction.operation_id,
  recovery_run_id: needsAction.run_id,
  recovery_record: needsAction,
};

const failed: ErrorMessage = {
  role: "error",
  message_id: "failed",
  content: failure,
  extra: recovery,
};

function renderChat(
  messages: ChatMessages,
  history?: { start: number; revision: string },
) {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.messages = messages;
  runtime.recovery = needsAction;
  if (history) runtime.history = history;
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  return render(<ChatContent onStopStreaming={() => undefined} />, { store });
}

function expectBefore(first: HTMLElement, second: HTMLElement) {
  expect(
    first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
  ).toBeTruthy();
}

describe("ChatContent recovery placement", () => {
  it("keeps a failure from older history in place instead of drawing it at the end", async () => {
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        expect(query.get("before")).toBe("3");
        expect(query.get("revision")).toBe("history-revision");
        return HttpResponse.json({
          start: 0,
          revision: "history-revision",
          messages: [
            { role: "user", message_id: "u1", content: "Fix the plugin" },
            { role: "assistant", message_id: "a1", content: "Editing it now" },
            {
              role: "error",
              message_id: "failed",
              content: failure,
              ...recovery,
            },
          ],
        });
      }),
    );
    renderChat(
      [
        {
          role: "assistant",
          message_id: "a2",
          content: "Kept working after the failure",
        },
        { role: "assistant", message_id: "a3", content: "Latest answer" },
      ],
      { start: 3, revision: "history-revision" },
    );

    await screen.findByText("Editing it now");
    expect(screen.queryByTestId("error-message-card")).toBeNull();
    expect(screen.getByTestId("tool-run-failed")).toHaveTextContent("1 failed");
    fireEvent.click(screen.getByTestId("tool-run-toggle"));
    const card = await screen.findByTestId("error-message-card");
    expect(card).toHaveTextContent(failure);
    expect(
      screen.queryByRole("region", { name: "Recovery status" }),
    ).toBeNull();
    expectBefore(card, screen.getByText("Kept working after the failure"));
    expectBefore(screen.getByText("Editing it now"), card);
    expect(document.body.textContent?.split(failure)).toHaveLength(2);
  });

  it("shows a failure the conversation moved past as a static error where it happened", async () => {
    renderChat([
      { role: "user", message_id: "u1", content: "Fix the plugin" },
      { role: "assistant", message_id: "a1", content: "Editing it now" },
      failed,
      {
        role: "assistant",
        message_id: "a2",
        content: "Kept working after the failure",
      },
    ]);

    const toggle = await screen.findByTestId("tool-run-toggle");
    expect(screen.queryByTestId("error-message-card")).toBeNull();
    fireEvent.click(toggle);
    const card = await screen.findByTestId("error-message-card");
    expect(card).toHaveTextContent(failure);
    expect(
      screen.queryByRole("region", { name: "Recovery status" }),
    ).toBeNull();
    expectBefore(card, screen.getByText("Kept working after the failure"));
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("still offers the live card for the latest failure of a paged chat", async () => {
    server.use(
      http.get("*/v1/chats/:chatId/history", () =>
        HttpResponse.json({
          start: 299,
          revision: "history-revision",
          messages: [{ role: "user", message_id: "u1", content: "Older" }],
        }),
      ),
    );
    renderChat(
      [
        { role: "assistant", message_id: "a2", content: "Editing it now" },
        failed,
      ],
      { start: 300, revision: "history-revision" },
    );

    await screen.findByText("Older");
    const panel = screen.getByRole("region", { name: "Recovery status" });
    expect(panel).toHaveTextContent(failure);
    expect(panel).toHaveTextContent("Needs action");
    expect(panel.closest("[data-testid='chat-virtuoso-item']")).toHaveAttribute(
      "data-chat-scroll-anchor-key",
      "failed",
    );
  });
});
