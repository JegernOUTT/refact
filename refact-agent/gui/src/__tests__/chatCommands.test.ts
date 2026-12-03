import React from "react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { QueueRow } from "../components/ChatContent/QueueRow";
import { ChatThreadProvider } from "../features/Chat/Thread";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../utils/test-utils";
import {
  sendChatCommand,
  sendPythonApprovalDecision,
  sendPythonRunControl,
  sendUserMessage,
  updateChatParams,
  abortGeneration,
  adoptGoalWork,
  goalControl,
  resumeGoalWork,
  respondToToolConfirmation,
  respondToToolConfirmations,
  answerQuestions,
  submitQuestionResponse,
  updateMessage,
  removeMessage,
  cancelQueuedItem,
  updateQueuedItemPriority,
  normalizeConnection,
  resetChatParamsSyncState,
  invalidateChatParamsSyncState,
} from "../services/refact/chatCommands";
import type { EngineApiConfig } from "../services/refact/apiUrl";

type MockRequestInit = {
  method?: string;
  body?: string;
  headers?: Record<string, string>;
};
type MockCall = [string, MockRequestInit];

const mockFetch =
  vi.fn<(url: string, init: MockRequestInit) => Promise<Response>>();

function getRequestBody(call: MockCall): Record<string, unknown> {
  return JSON.parse(call[1].body ?? "{}") as Record<string, unknown>;
}

function getRequestUrl(): string {
  return (mockFetch.mock.calls[0] as MockCall)[0];
}

describe("chatCommands", () => {
  beforeEach(() => {
    global.fetch = mockFetch as unknown as typeof fetch;
    mockFetch.mockReset();
    resetChatParamsSyncState();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe("normalizeConnection", () => {
    it("maps numeric legacy input to local IDE mode", () => {
      expect(normalizeConnection(8123)).toEqual({ host: "ide", lspPort: 8123 });
    });
  });

  describe("adoptGoalWork", () => {
    const input = {
      work_id: "goal:original:goal-message",
      custody_revision: 1,
      state_revision: 2,
    };

    it("sends the exact work reference and returns the receiver's receipt", async () => {
      const receipt = {
        status: "adopted",
        custody: { controller_chat_id: "receiver" },
      };
      mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(receipt)));

      await expect(adoptGoalWork("receiver", input, 8123)).resolves.toEqual(
        receipt,
      );
      expect(getRequestUrl()).toContain("/v1/chats/receiver/commands");
      expect(getRequestBody(mockFetch.mock.calls[0])).toMatchObject({
        type: "adopt_goal_work",
        ...input,
      });
    });

    it("distinguishes a saved adoption with withheld readback from a wrong receiver", async () => {
      const blocked = {
        status: "committed_readback_blocked",
        detail: "Recheck privacy",
      };
      mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(blocked)));
      mockFetch.mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            status: "adopted",
            custody: { controller_chat_id: "another-chat" },
          }),
        ),
      );

      await expect(adoptGoalWork("receiver", input, 8123)).resolves.toEqual(
        blocked,
      );
      await expect(adoptGoalWork("receiver", input, 8123)).rejects.toThrow(
        "did not confirm the goal adoption outcome",
      );
    });
  });

  it("uses goal_control for revision-checked stops and requires a receipt", async () => {
    const work = {
      work_id: "goal:original:goal-message",
      custody_revision: 2,
      state_revision: 3,
    };
    const stopped = {
      status: "stopped",
      custody: { controller_chat_id: "receiver" },
    };
    mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(stopped)));
    mockFetch.mockResolvedValueOnce(new Response('{"status":"accepted"}'));

    await expect(
      goalControl("receiver", "stop", 8123, undefined, work),
    ).resolves.toEqual(stopped);
    expect(getRequestBody(mockFetch.mock.calls[0])).toMatchObject({
      type: "goal_control",
      action: "stop",
      work,
    });
    await expect(
      goalControl("receiver", "stop", 8123, undefined, work),
    ).rejects.toThrow("did not confirm the goal stop outcome");
  });

  it("resumes adopted work at pinned revisions and requires the attempt receipt", async () => {
    const work = {
      work_id: "goal:original:goal-message",
      custody_revision: 2,
      state_revision: 3,
    };
    const resumed = {
      status: "resumed",
      attempt: 2,
      interrupted_attempt: 1,
      work_key: "original:goal-message",
    };
    mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(resumed)));
    mockFetch.mockResolvedValueOnce(new Response('{"status":"accepted"}'));

    await expect(resumeGoalWork("receiver", work, 8123)).resolves.toEqual(
      resumed,
    );
    expect(getRequestBody(mockFetch.mock.calls[0])).toMatchObject({
      type: "goal_control",
      action: "resume",
      work,
    });
    await expect(resumeGoalWork("receiver", work, 8123)).rejects.toThrow(
      "did not confirm the goal resume outcome",
    );
  });

  describe("sendChatCommand", () => {
    it("uses Vite relative command URL in relative mode", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await sendChatCommand(
        "chat/with spaces",
        { host: "web", dev: true, lspPort: 8001 },
        undefined,
        { type: "abort" },
      );

      expect(mockFetch).toHaveBeenCalledWith(
        "/v1/chats/chat%2Fwith%20spaces/commands",
        expect.objectContaining({
          method: "POST",
          headers: { "Content-Type": "application/json" },
        }),
      );
    });

    it("uses engine-served relative command URL", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await sendChatCommand(
        "engine-chat",
        { host: "web", engineServed: true, lspUrl: "https://ignored.test" },
        undefined,
        { type: "abort" },
      );

      expect(getRequestUrl()).toBe("/v1/chats/engine-chat/commands");
    });

    it("uses configured remote origin in remote web mode", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await sendChatCommand(
        "remote-chat",
        {
          host: "web",
          lspUrl: "https://engine.example.com/proxy/v1/ping/Refact?stale=1",
          lspPort: 0,
        },
        undefined,
        { type: "abort" },
      );

      expect(getRequestUrl()).toBe(
        "https://engine.example.com/proxy/v1/chats/remote-chat/commands",
      );
    });

    it("keeps numeric legacy local fallback for compatibility", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      const chatId = "test-chat-123";
      const port = 8001;
      const command = { type: "abort" as const };

      await sendChatCommand(chatId, port, undefined, command);

      expect(mockFetch).toHaveBeenCalledWith(
        `http://127.0.0.1:${port}/v1/chats/${chatId}/commands`,
        expect.objectContaining({
          method: "POST",
          headers: { "Content-Type": "application/json" },
        }),
      );
    });

    it("includes client_request_id in request body", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await sendChatCommand("test", 8001, undefined, { type: "abort" });

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody).toHaveProperty("client_request_id");
      expect(typeof calledBody.client_request_id).toBe("string");
      expect(calledBody.type).toBe("abort");
    });

    it("includes authorization header when apiKey provided", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await sendChatCommand("test", 8001, "test-key", {
        type: "abort",
      });

      const call = mockFetch.mock.calls[0] as MockCall;
      expect(call[1].headers).toHaveProperty(
        "Authorization",
        "Bearer test-key",
      );
    });

    it("throws on HTTP error", async () => {
      mockFetch.mockResolvedValueOnce({
        ok: false,
        status: 500,
        statusText: "Internal Server Error",
        text: () => Promise.resolve("Error details"),
      } as Response);

      await expect(
        sendChatCommand("test", 8001, undefined, { type: "abort" }),
      ).rejects.toThrow("Failed to send command");
    });
  });

  describe("cancelQueuedItem", () => {
    it("uses configured base and encodes queue cancellation IDs", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      const result = await cancelQueuedItem(
        "chat/id",
        "request/id with spaces",
        { host: "web", dev: true },
        "test-key",
      );

      expect(result).toBe(true);
      expect(mockFetch).toHaveBeenCalledWith(
        "/v1/chats/chat%2Fid/queue/request%2Fid%20with%20spaces",
        {
          method: "DELETE",
          headers: { Authorization: "Bearer test-key" },
        },
      );
    });

    it("uses remote URL for queue cancellation", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await cancelQueuedItem("chat", "request", {
        host: "web",
        lspUrl: "https://remote.example.com/base",
      });

      expect(getRequestUrl()).toBe(
        "https://remote.example.com/base/v1/chats/chat/queue/request",
      );
    });
  });

  describe("updateQueuedItemPriority", () => {
    it("PATCHes the existing encoded queue item with priority and auth", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      const result = await updateQueuedItemPriority(
        "chat/id",
        "request/id with spaces",
        true,
        { host: "web", dev: true },
        "test-key",
      );

      expect(result).toBe(true);
      expect(mockFetch).toHaveBeenCalledTimes(1);
      expect(mockFetch).toHaveBeenCalledWith(
        "/v1/chats/chat%2Fid/queue/request%2Fid%20with%20spaces",
        {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: "Bearer test-key",
          },
          body: JSON.stringify({ priority: true }),
        },
      );
      expect(getRequestBody(mockFetch.mock.calls[0] as MockCall)).toEqual({
        priority: true,
      });
    });

    it("reprioritizes an image-only queued message in place", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);
      const chat = createDefaultChatState();
      const chatId = chat.current_thread_id;
      const ThreadProvider = ChatThreadProvider as React.ComponentType<{
        chatId: string;
        children?: React.ReactNode;
      }>;

      const { user } = render(
        React.createElement(
          ThreadProvider,
          { chatId },
          React.createElement(QueueRow, {
            position: 1,
            queuedItem: {
              client_request_id: "image/request",
              priority: false,
              command_type: "user_message",
              preview: "Queued image",
            },
          }),
        ),
        {
          preloadedState: {
            chat,
            config: {
              host: "web",
              dev: true,
              lspPort: 8001,
              apiKey: "image-key",
              themeProps: {},
            },
          },
        },
      );

      await user.click(screen.getByRole("button", { name: /1 Your message/ }));

      await user.click(screen.getByRole("radio", { name: "Send next" }));

      await waitFor(() => expect(mockFetch).toHaveBeenCalledTimes(1));
      expect(mockFetch).toHaveBeenCalledWith(
        `/v1/chats/${encodeURIComponent(chatId)}/queue/image%2Frequest`,
        {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: "Bearer image-key",
          },
          body: JSON.stringify({ priority: true }),
        },
      );
      expect(
        mockFetch.mock.calls.some(([, init]) => init.method === "DELETE"),
      ).toBe(false);
      expect(
        mockFetch.mock.calls.some(
          ([url, init]) =>
            init.method === "POST" &&
            url.endsWith("/commands") &&
            getRequestBody([url, init]).type === "user_message",
        ),
      ).toBe(false);
    });
  });

  describe("strict Send", () => {
    const options = { clientMessageId: "request-1", requestId: "request-1" };
    it("encodes one plain command with correlated message and request IDs", async () => {
      const queued = {
        status: "queued",
        client_request_id: "request-1",
      };
      mockFetch.mockResolvedValueOnce(
        new Response(JSON.stringify(queued), { status: 202 }),
      );
      const content = [
        { type: "text" as const, text: "What is this?" },
        {
          type: "image_url" as const,
          image_url: { url: "data:image/png;base64,..." },
        },
      ];
      await expect(
        sendUserMessage("test-chat", content, 8001, options),
      ).resolves.toEqual(queued);
      expect(mockFetch).toHaveBeenCalledTimes(1);
      expect(getRequestBody(mockFetch.mock.calls[0] as MockCall)).toEqual({
        type: "user_message",
        content,
        priority: false,
        client_request_id: "request-1",
        client_message_id: "request-1",
      });
    });
    it("accepts a correlated duplicate but refuses a mismatched request ID or status", async () => {
      const duplicate = {
        status: "duplicate",
        client_request_id: "request-1",
      };
      mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(duplicate)));
      await expect(
        sendUserMessage("test-chat", "Hello", 8001, options),
      ).resolves.toEqual(duplicate);
      for (const receipt of [
        { ...duplicate, client_request_id: "wrong" },
        { ...duplicate, status: "queued" },
      ]) {
        mockFetch.mockResolvedValueOnce(new Response(JSON.stringify(receipt)));
        await expect(
          sendUserMessage("test-chat", "Hello", 8001, options),
        ).rejects.toThrow(/did not confirm/);
      }
    });
  });

  describe("updateChatParams", () => {
    it("sends set_params command", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await updateChatParams(
        "test-chat",
        { model: "gpt-4", mode: "AGENT" },
        8001,
      );

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("set_params");
      expect(calledBody.patch).toEqual({ model: "gpt-4", mode: "AGENT" });
    });

    it("accepts full EngineApiConfig for params updates", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);
      const config: EngineApiConfig = { host: "web", dev: true };

      await updateChatParams("test-chat", { boost_reasoning: true }, config);

      expect(getRequestUrl()).toBe("/v1/chats/test-chat/commands");
      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("set_params");
      expect(calledBody.patch).toEqual({ boost_reasoning: true });
    });

    it("sends initial params once and only changed values afterward", async () => {
      mockFetch.mockResolvedValue({ ok: true } as Response);

      await updateChatParams(
        "test-chat",
        { model: "gpt-4", temperature: 0.2 },
        8001,
      );
      await updateChatParams(
        "test-chat",
        { model: "gpt-4", temperature: 0.2 },
        8001,
      );
      await updateChatParams(
        "test-chat",
        { model: "gpt-4", temperature: 0.7 },
        8001,
      );

      expect(mockFetch).toHaveBeenCalledTimes(2);
      expect(getRequestBody(mockFetch.mock.calls[0] as MockCall).patch).toEqual(
        {
          model: "gpt-4",
          temperature: 0.2,
        },
      );
      expect(getRequestBody(mockFetch.mock.calls[1] as MockCall).patch).toEqual(
        {
          temperature: 0.7,
        },
      );
    });

    it("serializes concurrent param syncs and removes duplicate requests", async () => {
      mockFetch.mockResolvedValue({ ok: true } as Response);

      await Promise.all([
        updateChatParams("test-chat", { model: "gpt-4" }, 8001),
        updateChatParams("test-chat", { model: "gpt-4" }, 8001),
      ]);

      expect(mockFetch).toHaveBeenCalledTimes(1);
    });

    it("resends the initial params after connection state is invalidated", async () => {
      mockFetch.mockResolvedValue({ ok: true } as Response);

      await updateChatParams("test-chat", { model: "gpt-4" }, 8001);
      invalidateChatParamsSyncState("test-chat", 8001);
      await updateChatParams("test-chat", { model: "gpt-4" }, 8001);

      expect(mockFetch).toHaveBeenCalledTimes(2);
      expect(getRequestBody(mockFetch.mock.calls[1] as MockCall).patch).toEqual(
        {
          model: "gpt-4",
        },
      );
    });

    it("does not restore a stale baseline when invalidated during a request", async () => {
      let resolveFirst: ((response: Response) => void) | undefined;
      mockFetch
        .mockImplementationOnce(
          () =>
            new Promise<Response>((resolve) => {
              resolveFirst = resolve;
            }),
        )
        .mockResolvedValueOnce({ ok: true } as Response);

      const first = updateChatParams("test-chat", { model: "gpt-4" }, 8001);
      await vi.waitFor(() => expect(mockFetch).toHaveBeenCalledTimes(1));
      invalidateChatParamsSyncState("test-chat", 8001);
      resolveFirst?.({ ok: true } as Response);
      await first;
      await updateChatParams("test-chat", { model: "gpt-4" }, 8001);

      expect(mockFetch).toHaveBeenCalledTimes(2);
    });

    it("reapplies queued params after invalidation during an earlier request", async () => {
      let resolveFirst: ((response: Response) => void) | undefined;
      mockFetch
        .mockImplementationOnce(
          () =>
            new Promise<Response>((resolve) => {
              resolveFirst = resolve;
            }),
        )
        .mockResolvedValueOnce({ ok: true } as Response);

      const first = updateChatParams(
        "test-chat",
        { model: "gpt-4", temperature: 0.2 },
        8001,
      );
      await vi.waitFor(() => expect(mockFetch).toHaveBeenCalledTimes(1));
      const queued = updateChatParams(
        "test-chat",
        { model: "gpt-4", temperature: 0.7 },
        8001,
      );
      invalidateChatParamsSyncState("test-chat", 8001);
      resolveFirst?.({ ok: true } as Response);

      await Promise.all([first, queued]);

      expect(mockFetch).toHaveBeenCalledTimes(2);
      expect(getRequestBody(mockFetch.mock.calls[1] as MockCall).patch).toEqual(
        {
          model: "gpt-4",
          temperature: 0.7,
        },
      );
    });

    it("reattaches the same worktree after an explicit detach", async () => {
      mockFetch.mockResolvedValue({ ok: true } as Response);

      await updateChatParams("test-chat", { worktree_id: "wt-1" }, 8001);
      await updateChatParams("test-chat", { worktree: null }, 8001);
      await updateChatParams("test-chat", { worktree_id: "wt-1" }, 8001);

      expect(mockFetch).toHaveBeenCalledTimes(3);
      expect(getRequestBody(mockFetch.mock.calls[2] as MockCall).patch).toEqual(
        {
          worktree_id: "wt-1",
        },
      );
    });

    it("retries params that failed to apply", async () => {
      mockFetch
        .mockResolvedValueOnce({
          ok: false,
          status: 500,
          statusText: "Internal Server Error",
          text: () => Promise.resolve("failed"),
        } as Response)
        .mockResolvedValueOnce({ ok: true } as Response);

      await expect(
        updateChatParams("test-chat", { model: "gpt-4" }, 8001),
      ).rejects.toThrow("Failed to send command");
      await updateChatParams("test-chat", { model: "gpt-4" }, 8001);

      expect(mockFetch).toHaveBeenCalledTimes(2);
    });
  });

  describe("abortGeneration", () => {
    it("sends abort command", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await abortGeneration("test-chat", 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("abort");
    });
  });

  describe("respondToToolConfirmation", () => {
    it("sends tool_decision command with accepted=true", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await respondToToolConfirmation("test-chat", "call_123", true, 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("tool_decision");
      expect(calledBody.tool_call_id).toBe("call_123");
      expect(calledBody.accepted).toBe(true);
    });

    it("sends tool_decision command with accepted=false", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await respondToToolConfirmation("test-chat", "call_456", false, 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("tool_decision");
      expect(calledBody.tool_call_id).toBe("call_456");
      expect(calledBody.accepted).toBe(false);
    });
  });

  describe("respondToToolConfirmations", () => {
    it("sends tool_decisions command with object array", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      const decisions = [
        { tool_call_id: "call_1", accepted: true },
        { tool_call_id: "call_2", accepted: false },
        { tool_call_id: "call_3", accepted: true },
      ];

      await respondToToolConfirmations("test-chat", decisions, 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("tool_decisions");
      expect(calledBody.decisions).toEqual(decisions);
    });
  });

  describe("answerQuestions", () => {
    it("sends the native answer_questions command", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      const requestId = await answerQuestions(
        "test-chat",
        "call-questions",
        [
          { id: "confirm", answer: true },
          { id: "scope", answer: ["GUI"] },
        ],
        8001,
      );

      expect(getRequestBody(mockFetch.mock.calls[0] as MockCall)).toMatchObject(
        {
          type: "answer_questions",
          priority: true,
          tool_call_id: "call-questions",
          answers: [
            { id: "confirm", answer: true },
            { id: "scope", answer: ["GUI"] },
          ],
        },
      );
      expect(requestId).toBe(
        getRequestBody(mockFetch.mock.calls[0] as MockCall).client_request_id,
      );
    });
  });

  describe("submitQuestionResponse", () => {
    it("forwards the question-specific abort signal to fetch", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);
      const controller = new AbortController();
      await submitQuestionResponse(
        "test-chat",
        "call-questions",
        123,
        { answers: [], overall_comments: "" },
        "request-id",
        8001,
        undefined,
        controller.signal,
      );
      expect(mockFetch).toHaveBeenCalledWith(
        expect.any(String),
        expect.objectContaining({ signal: controller.signal }),
      );
    });

    it("prioritizes native responses while preserving the retry request ID", async () => {
      mockFetch.mockResolvedValue({ ok: true } as Response);
      const response = {
        answers: [
          { id: "scope", disposition: "answered" as const, answer: "GUI" },
        ],
        overall_comments: "Keep this context",
      };

      await submitQuestionResponse(
        "test-chat",
        "call-questions",
        123,
        response,
        "retry-request-id",
        8001,
      );
      await submitQuestionResponse(
        "test-chat",
        "call-questions",
        123,
        response,
        "retry-request-id",
        8001,
      );

      expect(mockFetch).toHaveBeenCalledTimes(2);
      for (const call of mockFetch.mock.calls) {
        expect(getRequestBody(call as MockCall)).toEqual({
          type: "submit_question_response",
          priority: true,
          tool_call_id: "call-questions",
          asked_at_ms: 123,
          response,
          client_request_id: "retry-request-id",
        });
      }
    });
  });

  describe("updateMessage", () => {
    it("sends update_message command", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await updateMessage("test-chat", "msg_5", "Updated text", 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("update_message");
      expect(calledBody.message_id).toBe("msg_5");
      expect(calledBody.content).toBe("Updated text");
    });

    it("sends update_message with regenerate flag", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await updateMessage(
        "test-chat",
        "msg_5",
        "Updated text",
        8001,
        undefined,
        true,
      );

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("update_message");
      expect(calledBody.regenerate).toBe(true);
    });
  });

  describe("removeMessage", () => {
    it("sends remove_message command", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await removeMessage("test-chat", "msg_5", 8001);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("remove_message");
      expect(calledBody.message_id).toBe("msg_5");
    });

    it("sends remove_message with regenerate flag", async () => {
      mockFetch.mockResolvedValueOnce({ ok: true } as Response);

      await removeMessage("test-chat", "msg_5", 8001, undefined, true);

      const calledBody = getRequestBody(mockFetch.mock.calls[0] as MockCall);
      expect(calledBody.type).toBe("remove_message");
      expect(calledBody.regenerate).toBe(true);
    });
  });
});

describe("Python commands", () => {
  afterEach(() => vi.unstubAllGlobals());
  it("sends approval decisions and stop controls", async () => {
    const fetch = vi.fn().mockResolvedValue({ ok: true });
    vi.stubGlobal("fetch", fetch);
    await sendPythonApprovalDecision("chat", "q", "allow_once", 8001, "key");
    await sendPythonRunControl("chat", "t", "stop", 8001, "key");
    const bodies = fetch.mock.calls.map((call: unknown[]) => {
      const init = call[1] as RequestInit;
      return JSON.parse(String(init.body)) as unknown;
    });
    expect(bodies).toEqual([
      expect.objectContaining({
        type: "python_approval_decision",
        request_id: "q",
        decision: "allow_once",
      }),
      expect.objectContaining({
        type: "python_run_control",
        tool_call_id: "t",
        action: "stop",
      }),
    ]);
  });
});
