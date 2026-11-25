import { describe, it, expect } from "vitest";
import {
  applyDeltaOps,
  decodeChatThreadEvent,
  type DeltaOp,
} from "../services/refact/chatSubscription";
import type { AssistantMessage } from "../services/refact/types";
import { chatSnapshot } from "./chatBusFixture";
import { pythonApproval, pythonCall } from "./pythonFixtures";

type TestMessage = AssistantMessage & {
  reasoning_content?: string;
  thinking_blocks?: unknown[];
  citations?: unknown[];
  usage?: unknown;
};

describe("chatSubscription", () => {
  describe("applyDeltaOps", () => {
    it("should append content to string content", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "Hello",
      };

      const ops: DeltaOp[] = [{ op: "append_content", text: " world" }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.content).toBe("Hello world");
    });

    it("should initialize content if not a string", () => {
      const message: TestMessage = {
        role: "assistant",
        content: undefined as unknown as string,
      };

      const ops: DeltaOp[] = [{ op: "append_content", text: "Hello" }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.content).toBe("Hello");
    });

    it("should append reasoning content", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
        reasoning_content: "Step 1: ",
      };

      const ops: DeltaOp[] = [{ op: "append_reasoning", text: "analyze" }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.reasoning_content).toBe("Step 1: analyze");
    });

    it("should initialize reasoning content if empty", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const ops: DeltaOp[] = [{ op: "append_reasoning", text: "thinking" }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.reasoning_content).toBe("thinking");
    });

    it("should replace partial reasoning with the completed summary", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
        reasoning_content: "**Checking parser**",
      };

      const ops: DeltaOp[] = [
        {
          op: "set_reasoning",
          text: "**Checking parser**\n\nThe completed reasoning body.",
        },
      ];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.reasoning_content).toBe(
        "**Checking parser**\n\nThe completed reasoning body.",
      );
    });

    it("should discard earlier reasoning appends when a replacement follows", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
        reasoning_content: "Existing partial",
      };

      const ops: DeltaOp[] = [
        { op: "append_reasoning", text: " streamed header" },
        { op: "set_reasoning", text: "Completed summary" },
        { op: "append_reasoning", text: " tail" },
      ];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.reasoning_content).toBe("Completed summary tail");
    });

    it("should set tool calls", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const toolCalls = [
        { id: "call_1", function: { name: "test", arguments: "{}" } },
      ];
      const ops: DeltaOp[] = [{ op: "set_tool_calls", tool_calls: toolCalls }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.tool_calls).toEqual(toolCalls);
    });

    it("should set thinking blocks", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const blocks = [{ thinking: "reasoning here" }];
      const ops: DeltaOp[] = [{ op: "set_thinking_blocks", blocks }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.thinking_blocks).toEqual(blocks);
    });

    it("should add citations", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const citation1 = { url: "http://example.com/1" };
      const citation2 = { url: "http://example.com/2" };
      const ops: DeltaOp[] = [
        { op: "add_citation", citation: citation1 },
        { op: "add_citation", citation: citation2 },
      ];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.citations).toEqual([citation1, citation2]);
    });

    it("should set usage", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const usage = { prompt_tokens: 100, completion_tokens: 50 };
      const ops: DeltaOp[] = [{ op: "set_usage", usage }];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.usage).toEqual(usage);
    });

    it("should apply multiple ops in sequence", () => {
      const message: TestMessage = {
        role: "assistant",
        content: "",
      };

      const ops: DeltaOp[] = [
        { op: "append_content", text: "Hello" },
        { op: "append_content", text: " " },
        { op: "append_content", text: "world" },
        { op: "append_reasoning", text: "thinking..." },
        {
          op: "set_tool_calls",
          tool_calls: [
            { id: "1", function: { name: "test", arguments: "{}" } },
          ],
        },
      ];

      const result = applyDeltaOps(message, ops) as TestMessage;
      expect(result.content).toBe("Hello world");
      expect(result.reasoning_content).toBe("thinking...");
      expect(result.tool_calls).toHaveLength(1);
    });
  });

  describe("internal event decoding", () => {
    it("preserves process completion fields", () => {
      const event = {
        chat_id: "test",
        seq: "2",
        type: "process_completed",
        process_id: "exec_done",
        status: "exited",
        exit_code: 0,
        short_description: "test process",
        mode: "background",
      };
      expect(decodeChatThreadEvent(event, "test", "delta")?.envelope).toEqual(
        event,
      );
    });

    it.each([
      { processId: "exec", commandPreview: "npm run test", startedAt: 123 },
      { process_id: "exec", command_preview: "npm run test", started_at: 123 },
    ])("normalizes exec process spawn fields %j", (process) => {
      const decoded = decodeChatThreadEvent(
        {
          chat_id: "test",
          seq: "3",
          type: "exec_process_spawned",
          process: {
            ...process,
            mode: "foreground",
            tty: false,
            status: "running",
          },
        },
        "test",
        "delta",
      );
      expect(decoded?.envelope).toMatchObject({
        process: {
          process_id: "exec",
          command_preview: "npm run test",
          started_at: 123,
        },
      });
    });

    it("rejects malformed exec process spawns", () => {
      expect(
        decodeChatThreadEvent(
          {
            chat_id: "test",
            seq: "3",
            type: "exec_process_spawned",
            process: { processId: "bad", tty: "yes" },
          },
          "test",
          "delta",
        ),
      ).toBeNull();
    });

    it("keeps only valid old inner snapshot engine identity", () => {
      const complete = {
        ...chatSnapshot("test"),
        engine_instance_id: "12345678-1234-4234-8234-123456789abc",
      };
      expect(
        decodeChatThreadEvent(complete, "test", "snapshot")?.envelope,
      ).toMatchObject(complete);
      expect(
        decodeChatThreadEvent(
          { ...complete, engine_instance_id: "not-an-instance" },
          "test",
          "snapshot",
        )?.envelope,
      ).not.toHaveProperty("engine_instance_id");
    });
  });
});

describe("Python events", () => {
  it("parses Python events and rejects malformed payloads", () => {
    const valid = [
      {
        type: "python_run_update",
        tool_call_id: "t",
        run_id: "r",
        update: { kind: "started", background: false },
      },
      {
        type: "python_run_update",
        tool_call_id: "t",
        run_id: "r",
        update: { kind: "call_finished", record: pythonCall },
      },
      { type: "python_approval_requested", request: pythonApproval },
      {
        type: "python_approval_resolved",
        request_id: "q",
        decision: "allow_for_chat",
      },
    ];
    const invalid = [
      { ...valid[0], update: { kind: "started", background: "false" } },
      { ...valid[0], update: { kind: "unknown" } },
      {
        ...valid[1],
        update: {
          kind: "call_finished",
          record: { ...pythonCall, status: 123 },
        },
      },
      { ...valid[2], request: { ...pythonApproval, created_at_ms: "1" } },
      { ...valid[3], decision: "yes" },
    ];
    const events = [...valid, ...invalid].map((event, index) => ({
      ...event,
      chat_id: "test",
      seq: String(index + 1),
    }));
    const decoded = events.map(
      (event) =>
        decodeChatThreadEvent(event, "test", "delta")?.envelope ?? null,
    );
    expect(decoded.slice(0, valid.length)).toEqual(
      events.slice(0, valid.length),
    );
    expect(decoded.slice(valid.length)).toEqual(invalid.map(() => null));
  });
});
