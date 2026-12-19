import { describe, expect, test } from "vitest";
import {
  createDefaultChatState,
  render,
  screen,
} from "../../../utils/test-utils";
import type { PendingQuestionSet } from "../../../services/refact/types";
import { AskQuestionsTool } from "./AskQuestionsTool";

const CHAT = "anchor-chat";

function renderSet(set: PendingQuestionSet) {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.id = CHAT;
  runtime.thread.pending_questions = [set];
  const toolCall = {
    id: set.tool_call_id,
    index: 0,
    function: { name: "ask_questions", arguments: "{}" },
  };
  return render(<AskQuestionsTool toolCall={toolCall} />, {
    preloadedState: {
      chat: {
        ...chat,
        current_thread_id: CHAT,
        open_thread_ids: [CHAT],
        threads: { [CHAT]: runtime },
      },
    },
  });
}

const question = { id: "q", type: "yes_no" as const, text: "Ship it?" };

function anchors(card: HTMLElement) {
  return {
    chat: card.getAttribute("data-pending-question-chat-id"),
    tool: card.getAttribute("data-pending-question-tool-call-id"),
    asked: card.getAttribute("data-pending-question-asked-at"),
  };
}

describe("pending question anchors", () => {
  test("mark a pending response card with its chat, tool call and ask time", () => {
    renderSet({
      tool_call_id: "ask-1",
      asked_at_ms: 1_700_000_000_123,
      status: "pending",
      response_protocol_version: 2,
      questions: [question],
    });
    expect(anchors(screen.getByTestId("ask-questions-tool"))).toEqual({
      chat: CHAT,
      tool: "ask-1",
      asked: "1700000000123",
    });
  });

  test("mark pending agent approvals the same way", () => {
    renderSet({
      tool_call_id: "agent-approval:deploy",
      asked_at_ms: 7,
      status: "pending",
      response_protocol_version: 2,
      questions: [{ ...question, type: "single_select", options: ["Approve"] }],
    });
    expect(anchors(screen.getByTestId("ask-questions-tool"))).toEqual({
      chat: CHAT,
      tool: "agent-approval:deploy",
      asked: "7",
    });
  });

  test("mark pending first-generation native question sets", () => {
    renderSet({
      tool_call_id: "ask-v1",
      asked_at_ms: 9,
      status: "pending",
      questions: [question],
    });
    expect(anchors(screen.getByTestId("ask-questions-tool"))).toEqual({
      chat: CHAT,
      tool: "ask-v1",
      asked: "9",
    });
  });

  test.each(["answered", "cancelled"] as const)(
    "drop the anchors once the set is %s",
    (status) => {
      renderSet({
        tool_call_id: "ask-done",
        asked_at_ms: 3,
        status,
        response_protocol_version: 2,
        questions: [question],
        ...(status === "answered"
          ? {
              response: {
                answers: [
                  { id: "q", disposition: "answered" as const, answer: true },
                ],
                overall_comments: "",
              },
            }
          : {}),
      });
      expect(anchors(screen.getByTestId("ask-questions-tool"))).toEqual({
        chat: null,
        tool: null,
        asked: null,
      });
    },
  );
});
