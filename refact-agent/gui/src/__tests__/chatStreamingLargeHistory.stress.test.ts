import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { chatReducer } from "../features/Chat/Thread/reducer";
import { newChatAction, applyChatEvent } from "../features/Chat/Thread/actions";
import type { Chat } from "../features/Chat/Thread/types";
import {
  decodeChatThreadEvent,
  type ChatEventEnvelope,
  type EventEnvelope,
} from "../services/refact/chatSubscription";
import { EventBusClient } from "../services/refact/eventBus/client";
import { readBusSse } from "../services/refact/eventBus/transport";
import type { BusFrame } from "../services/refact/eventBus/protocol";
import { busKey, chunkSnapshot, PROJECT, sseWire } from "./chatBusFixture";
import type { ChatMessage } from "../services/refact/types";

function createSnapshotEvent(
  chatId: string,
  messages: ChatMessage[],
  seq = "1",
): ChatEventEnvelope {
  return {
    chat_id: chatId,
    seq,
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Stress Test",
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
      queued_items: [],
    },
    background_agents: [],
    messages,
  };
}

function percentile(samples: number[], ratio: number): number {
  const ordered = [...samples].sort((a, b) => a - b);
  return ordered[Math.max(0, Math.ceil(ordered.length * ratio) - 1)];
}

describe("Chat Streaming + Large History Stress", () => {
  let initialState: Chat;
  let chatId: string;

  beforeEach(() => {
    vi.clearAllMocks();
    const emptyState = chatReducer(undefined, { type: "@@INIT" });
    initialState = chatReducer(emptyState, newChatAction(undefined));
    chatId = initialState.current_thread_id;
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("handles large history plus many stream deltas", () => {
    const historySize = 1200;
    const chunkCount = 1500;
    const chunkText = "abcdefghijklmnopqrstuvwxyz";

    const messages: ChatMessage[] = Array.from(
      { length: historySize },
      (_, i) =>
        i % 2 === 0
          ? {
              role: "user",
              content: `user-${i}`,
              message_id: `u-${i}`,
            }
          : {
              role: "assistant",
              content: `assistant-${i}`,
              message_id: `a-${i}`,
            },
    );

    const snapshot = createSnapshotEvent(chatId, messages);
    let state = chatReducer(initialState, applyChatEvent(snapshot));

    state = chatReducer(
      state,
      applyChatEvent({
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "stream-stress",
      }),
    );

    const startedAt = Date.now();
    for (let i = 0; i < chunkCount; i++) {
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: String(i + 3),
          type: "stream_delta",
          message_id: "stream-stress",
          ops: [{ op: "append_content", text: chunkText }],
        }),
      );
    }
    const elapsedMs = Date.now() - startedAt;

    state = chatReducer(
      state,
      applyChatEvent({
        chat_id: chatId,
        seq: String(chunkCount + 3),
        type: "stream_finished",
        message_id: "stream-stress",
        finish_reason: "stop",
      }),
    );

    const runtime = state.threads[chatId];
    if (!runtime) throw new Error(`Runtime not found for chat ${chatId}`);
    const finalMessage =
      runtime.thread.messages[runtime.thread.messages.length - 1];

    expect(runtime.thread.messages).toHaveLength(historySize + 1);
    expect(finalMessage.role).toBe("assistant");
    expect(finalMessage.content).toBe(chunkText.repeat(chunkCount));
    expect(runtime.streaming).toBe(false);
    expect(elapsedMs).toBeLessThan(10_000);
  });

  it("keeps reducer p95 below 16 ms for 50 MiB history and Unicode deltas", () => {
    const historyBytes = 50 * 1024 * 1024;
    const snapshot = createSnapshotEvent(chatId, [
      { role: "user", content: "x".repeat(historyBytes), message_id: "large" },
    ]);
    let state = chatReducer(initialState, applyChatEvent(snapshot));
    state = chatReducer(
      state,
      applyChatEvent({
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "unicode-stream",
      }),
    );

    const timings: number[] = [];
    for (let index = 0; index < 128; index++) {
      const startedAt = performance.now();
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: String(index + 3),
          type: "stream_delta",
          message_id: "unicode-stream",
          ops: [
            { op: "append_content", text: "🐛" },
            { op: "append_reasoning", text: "🧠" },
          ],
        }),
      );
      timings.push(performance.now() - startedAt);
    }

    const runtime = state.threads[chatId];
    if (!runtime) throw new Error(`Runtime not found for chat ${chatId}`);
    const message = runtime.thread.messages.at(-1);
    expect(message?.content).toBe("🐛".repeat(128));
    expect(percentile(timings, 0.95)).toBeLessThan(16);
    expect(percentile(timings, 0.99)).toBeLessThan(50);
  });

  it("keeps reducer stable under many duplicate seq events", () => {
    const snapshot = createSnapshotEvent(chatId, [
      { role: "user", content: "hello", message_id: "u1" },
    ]);
    let state = chatReducer(initialState, applyChatEvent(snapshot));

    state = chatReducer(
      state,
      applyChatEvent({
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "msg-dup",
      }),
    );

    state = chatReducer(
      state,
      applyChatEvent({
        chat_id: chatId,
        seq: "3",
        type: "stream_delta",
        message_id: "msg-dup",
        ops: [{ op: "append_content", text: "base" }],
      }),
    );

    for (let i = 0; i < 1000; i++) {
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "stream_delta",
          message_id: "msg-dup",
          ops: [{ op: "append_content", text: "_duplicate_should_not_apply" }],
        }),
      );
    }

    const runtime = state.threads[chatId];
    if (!runtime) throw new Error(`Runtime not found for chat ${chatId}`);
    const finalMessage =
      runtime.thread.messages[runtime.thread.messages.length - 1];
    expect(finalMessage.content).toBe("base");
    expect(runtime.last_applied_seq).toBe("3");
  });

  it("parses many Event Bus records in a single network payload", async () => {
    const eventCount = 2000;
    const key = busKey("stress-chat");
    const wire = Array.from({ length: eventCount }, (_, i) =>
      sseWire({
        v: 1,
        ...key,
        epoch: "cut",
        seq: String(i + 1),
        subscription_revision: 1,
        type: "delta",
        payload: {
          chat_id: "stress-chat",
          seq: String(i + 1),
          type: "pause_cleared",
        },
      }),
    ).join("");
    const events: EventEnvelope[] = [];
    await readBusSse(
      new ReadableStream({
        start(sink) {
          sink.enqueue(new TextEncoder().encode(wire));
          sink.close();
        },
      }),
      (frame) => {
        if (frame.type !== "delta") return;
        const event = decodeChatThreadEvent(
          frame.payload,
          "stress-chat",
          "delta",
        );
        if (event) events.push(event.envelope);
      },
    );
    expect(events).toHaveLength(eventCount);
    expect(events[0]?.seq).toBe("1");
    expect(events.at(-1)?.seq).toBe(String(eventCount));
  });

  it("assembles a 9 MiB Unicode chat snapshot only at snapshot_end", async () => {
    const largeContent = "x".repeat(9 * 1024 * 1024) + "北🦉";
    const key = busKey("large-snapshot-chat");
    const snapshot = createSnapshotEvent("large-snapshot-chat", [
      { role: "user", content: largeContent, message_id: "huge" },
    ]);
    const feed: { send: (frame: BusFrame) => void } = { send: () => undefined };
    const frame = vi.fn();
    const status = vi.fn();
    const client = new EventBusClient(
      {
        open: (signal, emit) => {
          feed.send = emit;
          return new Promise<void>((resolve) =>
            signal.addEventListener("abort", () => resolve(), { once: true }),
          );
        },
        control: (request) => {
          feed.send({
            v: 1,
            topic: "_bus",
            type: "subscription_ack",
            payload: {
              request_id: request.request_id,
              subscription_revision: 1,
            },
          });
          return Promise.resolve(undefined);
        },
      },
      {
        frame,
        status,
        hello: vi.fn(),
        topicError: vi.fn(),
        invalidate: vi.fn(),
      },
    );
    client.replace([key]);
    client.start();
    try {
      feed.send({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: "00000000-0000-4000-8000-000000000001",
          identity: {
            kind: "worker",
            instance_id: "fixture",
            project_id: PROJECT,
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      });
      await vi.waitFor(() => expect(status).toHaveBeenCalledWith("connected"));
      const parts = chunkSnapshot(
        snapshot,
        { ...key, epoch: "cut", seq: "0", subscription_revision: 1 },
        64 * 1024,
      );
      for (const part of parts.slice(0, -1)) feed.send(part);
      expect(frame).not.toHaveBeenCalled();
      feed.send(parts[parts.length - 1]);
      expect(frame).toHaveBeenCalledTimes(1);
      expect(frame).toHaveBeenCalledWith(
        expect.any(String),
        expect.objectContaining({ type: "snapshot", payload: snapshot }),
      );
    } finally {
      client.stop();
    }
  });
});
