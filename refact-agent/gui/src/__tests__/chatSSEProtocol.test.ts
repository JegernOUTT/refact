import { describe, expect, it } from "vitest";
import {
  applyDeltaOps,
  decodeChatThreadEvent,
  type DeltaOp,
} from "../services/refact/chatSubscription";
import type { ChatMessage } from "../services/refact/types";
import { chatSnapshot } from "./chatBusFixture";

const chat_id = "test-123";

describe("chat.thread inner envelope", () => {
  it("preserves the full snapshot and inner sequence", () => {
    const snapshot = chatSnapshot(chat_id, "123");
    expect(
      decodeChatThreadEvent(snapshot, chat_id, "snapshot")?.envelope,
    ).toMatchObject(snapshot);
  });

  it.each(["42", 42, "18446744073709551615"])(
    "normalizes the sequence %s losslessly",
    (seq) => {
      expect(
        decodeChatThreadEvent(
          { chat_id, seq, type: "pause_cleared" },
          chat_id,
          "delta",
        )?.envelope.seq,
      ).toBe(String(seq));
    },
  );

  it.each([
    "[DONE]",
    null,
    false,
    [],
    { chat_id, seq: -1, type: "pause_cleared" },
    { chat_id, seq: Number.MAX_SAFE_INTEGER + 1, type: "pause_cleared" },
  ])("rejects a non-envelope %j", (value) => {
    expect(decodeChatThreadEvent(value, chat_id, "delta")).toBeNull();
  });

  it("rejects wrong chat IDs, mixed frame kinds and old inner snapshot chunks", () => {
    expect(
      decodeChatThreadEvent(chatSnapshot("other"), chat_id, "snapshot"),
    ).toBeNull();
    expect(
      decodeChatThreadEvent(chatSnapshot(chat_id), chat_id, "delta"),
    ).toBeNull();
    expect(
      decodeChatThreadEvent(
        { ...chatSnapshot(chat_id), snapshot_chunked: true },
        chat_id,
        "snapshot",
      ),
    ).toBeNull();
    expect(
      decodeChatThreadEvent(
        { chat_id, seq: "0", type: "snapshot_end" },
        chat_id,
        "delta",
      ),
    ).toBeNull();
  });
});

describe("history usage before the loaded window", () => {
  const usage = { prompt_tokens: 7, completion_tokens: 3, total_tokens: 10 };

  it("keeps valid usage and drops malformed usage without rejecting the event", () => {
    const valid = decodeChatThreadEvent(
      {
        ...chatSnapshot(chat_id),
        history: { start: 4, revision: "r1", usage_before: usage },
      },
      chat_id,
      "snapshot",
    )?.envelope;
    expect(valid?.type === "snapshot" && valid.history).toEqual({
      start: 4,
      revision: "r1",
      usage_before: usage,
    });

    const malformed = decodeChatThreadEvent(
      {
        ...chatSnapshot(chat_id),
        history: {
          start: 4,
          revision: "r1",
          usage_before: { prompt_tokens: "7" },
        },
      },
      chat_id,
      "snapshot",
    )?.envelope;
    expect(malformed?.type === "snapshot" && malformed.history).toEqual({
      start: 4,
      revision: "r1",
    });

    const badCost = decodeChatThreadEvent(
      {
        ...chatSnapshot(chat_id),
        history: {
          start: 4,
          revision: "r1",
          usage_before: { ...usage, metering_usd: { total_usd: "1" } },
        },
      },
      chat_id,
      "snapshot",
    )?.envelope;
    expect(badCost?.type === "snapshot" && badCost.history).toEqual({
      start: 4,
      revision: "r1",
    });

    const truncated = decodeChatThreadEvent(
      {
        chat_id,
        seq: "2",
        type: "messages_truncated",
        from_index: 1,
        usage_before: "unknown",
      },
      chat_id,
      "delta",
    )?.envelope;
    expect(truncated).toEqual({
      chat_id,
      seq: "2",
      type: "messages_truncated",
      from_index: 1,
    });
  });
});

describe("DeltaOp Application - merge_extra", () => {
  it("should merge extra fields into message.extra", () => {
    const message: ChatMessage = {
      role: "assistant",
      content: "test",
      message_id: "msg-1",
    };

    const ops: DeltaOp[] = [{ op: "merge_extra", extra: { metering_a: 100 } }];

    const result = applyDeltaOps(message, ops);
    expect(result.extra).toEqual({ metering_a: 100 });
  });

  it("should merge multiple extra fields incrementally", () => {
    const message: ChatMessage = {
      role: "assistant",
      content: "test",
      message_id: "msg-1",
    };

    const ops: DeltaOp[] = [
      { op: "merge_extra", extra: { metering_a: 100 } },
      { op: "merge_extra", extra: { metering_b: 200 } },
      { op: "merge_extra", extra: { metering_a: 150 } },
    ];

    const result = applyDeltaOps(message, ops);
    expect(result.extra).toEqual({ metering_a: 150, metering_b: 200 });
  });
});
