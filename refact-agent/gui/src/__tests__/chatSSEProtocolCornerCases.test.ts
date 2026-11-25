import { describe, expect, it } from "vitest";
import { decodeChatThreadEvent } from "../services/refact/chatSubscription";
import { readBusSse } from "../services/refact/eventBus/transport";
import type { BusFrame } from "../services/refact/eventBus/protocol";
import { busKey, sseWire } from "./chatBusFixture";

function body(chunks: Uint8Array[]) {
  return new ReadableStream<Uint8Array>({
    start(sink) {
      for (const part of chunks) sink.enqueue(part);
      sink.close();
    },
  });
}
const event: BusFrame = {
  v: 1,
  ...busKey("test"),
  type: "delta",
  epoch: "a",
  seq: "1",
  subscription_revision: 1,
  payload: {
    chat_id: "test",
    type: "stream_delta",
    seq: "7",
    message_id: "m",
    ops: [{ op: "append_content", text: "字🦉" }],
  },
};
const encoder = new TextEncoder();

describe("Event Bus SSE framing", () => {
  it.each(["\n", "\r\n", "\r"])(
    "decodes fragmented UTF-8, JSON and %j delimiters",
    async (eol) => {
      const bytes = encoder.encode(sseWire(event).replace(/\n/g, eol));
      const frames: BusFrame[] = [];
      await readBusSse(
        body(Array.from(bytes, (byte) => Uint8Array.of(byte))),
        (frame) => frames.push(frame),
      );
      expect(frames).toEqual([event]);
    },
  );
  it("handles multiple records with comments, extra blank lines and multi-line JSON", async () => {
    const wire = `: keep-alive\n\n${sseWire(event)}\n${JSON.stringify(
      event,
      null,
      2,
    )
      .split("\n")
      .map((line) => `data: ${line}`)
      .join("\n")}\n\n`;
    const frames: BusFrame[] = [];
    await readBusSse(body([encoder.encode(wire)]), (frame) =>
      frames.push(frame),
    );
    expect(frames).toEqual([event, event]);
  });
  it.each(["[DONE]", "{invalid JSON"])(
    "rejects invalid JSON rather than silently losing a record: %s",
    async (wire) => {
      await expect(
        readBusSse(
          body([encoder.encode(`data: ${wire}\n\n`)]),
          () => undefined,
        ),
      ).rejects.toThrow("Invalid bus JSON");
    },
  );
  it("does not deliver a partial record at EOF", async () => {
    const frames: BusFrame[] = [];
    await readBusSse(
      body([encoder.encode(sseWire(event).trimEnd())]),
      (frame) => frames.push(frame),
    );
    expect(frames).toEqual([]);
  });
});

describe("chat.thread snapshot message variants", () => {
  it("should handle context_file message in snapshot", () => {
    const snapshot = {
      chat_id: "test",
      seq: "0",
      type: "snapshot",
      thread: {
        id: "test",
        title: "Test",
        model: "gpt-4",
        mode: "AGENT",
        tool_use: "agent",
        boost_reasoning: false,
        context_tokens_cap: null,
        include_project_info: true,
        is_title_generated: false,
      },
      runtime: {
        state: "idle",
        paused: false,
        error: null,
        queue_size: 0,
        pause_reasons: [],
      },
      background_agents: [],
      messages: [
        {
          role: "context_file",
          content: [
            {
              file_name: "test.ts",
              file_content: "console.log('test');",
              line1: 1,
              line2: 1,
            },
          ],
        },
      ],
    };

    const event = decodeChatThreadEvent(snapshot, "test", "snapshot")?.envelope;
    if (event?.type !== "snapshot") throw new Error("Expected snapshot");

    expect(event.messages).toHaveLength(1);
    expect(event.messages[0].role).toBe("context_file");
    expect(Array.isArray(event.messages[0].content)).toBe(true);
  });

  it("should handle assistant message with all optional fields", () => {
    const snapshot = {
      chat_id: "test",
      seq: "0",
      type: "snapshot",
      thread: {
        id: "test",
        title: "Test",
        model: "gpt-4",
        mode: "AGENT",
        tool_use: "agent",
        boost_reasoning: false,
        context_tokens_cap: null,
        include_project_info: true,
        is_title_generated: false,
      },
      runtime: {
        state: "idle",
        paused: false,
        error: null,
        queue_size: 0,
        pause_reasons: [],
      },
      background_agents: [],
      messages: [
        {
          role: "assistant",
          content: "Test response",
          message_id: "msg-1",
          reasoning_content: "Let me think...",
          thinking_blocks: [{ thinking: "Step 1", signature: "sig1" }],
          citations: [{ url: "http://example.com", title: "Example" }],
          usage: {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
          },
          extra: { custom_field: "value" },
          finish_reason: "stop",
        },
      ],
    };

    const event = decodeChatThreadEvent(snapshot, "test", "snapshot")?.envelope;
    if (event?.type !== "snapshot") throw new Error("Expected snapshot");

    expect(event.messages[0]).toMatchObject({
      reasoning_content: "Let me think...",
      thinking_blocks: [expect.anything()],
      citations: [expect.anything()],
      usage: { total_tokens: 150 },
      extra: { custom_field: "value" },
    });
  });

  it("should handle tool message with tool_failed variations", () => {
    for (const toolFailed of [true, false, null, undefined]) {
      const snapshot = {
        chat_id: "test",
        seq: "0",
        type: "snapshot",
        thread: {
          id: "test",
          title: "Test",
          model: "gpt-4",
          mode: "AGENT",
          tool_use: "agent",
          boost_reasoning: false,
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
        },
        runtime: {
          state: "idle",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
        },
        background_agents: [],
        messages: [
          {
            role: "tool",
            content: "Result",
            message_id: "msg-1",
            tool_call_id: "call_1",
            tool_failed: toolFailed,
          },
        ],
      };

      const event = decodeChatThreadEvent(snapshot, "test", "snapshot")
        ?.envelope;
      if (event?.type !== "snapshot") throw new Error("Expected snapshot");

      expect(event.messages[0]).toMatchObject({ tool_failed: toolFailed });
    }
  });

  it("should handle multimodal tool message content", () => {
    const snapshot = {
      chat_id: "test",
      seq: "0",
      type: "snapshot",
      thread: {
        id: "test",
        title: "Test",
        model: "gpt-4",
        mode: "AGENT",
        tool_use: "agent",
        boost_reasoning: false,
        context_tokens_cap: null,
        include_project_info: true,
        is_title_generated: false,
      },
      runtime: {
        state: "idle",
        paused: false,
        error: null,
        queue_size: 0,
        pause_reasons: [],
      },
      background_agents: [],
      messages: [
        {
          role: "tool",
          content: [
            { m_type: "text", m_content: "Result text" },
            { m_type: "image/png", m_content: "base64data..." },
          ],
          message_id: "msg-1",
          tool_call_id: "call_1",
        },
      ],
    };

    const event = decodeChatThreadEvent(snapshot, "test", "snapshot")?.envelope;
    if (event?.type !== "snapshot") throw new Error("Expected snapshot");

    expect(event.messages[0].content).toMatchObject([
      { m_type: "text" },
      { m_type: "image/png" },
    ]);
  });
});
