import { describe, expect, it } from "vitest";
import {
  decodeChatThreadEvent,
  type EventEnvelope,
  type TurnProgress,
} from "../../../services/refact/chatSubscription";

const chat_id = "turn-progress-chat";
const progress: TurnProgress = { version: 1, turn_id: 7, stage: "privacy" };

function snapshot(seq: string) {
  return {
    type: "snapshot",
    chat_id,
    seq,
    thread: {
      id: chat_id,
      title: "Test Chat",
      model: "test-model",
      mode: "agent",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "generating",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages: [],
    background_agents: [],
  } satisfies EventEnvelope;
}

function update(seq: string, turn_progress: unknown = progress) {
  return { type: "turn_progress_updated", chat_id, seq, turn_progress };
}

function receive(
  frames: (Record<string, unknown> & { type: string })[],
): EventEnvelope[] {
  return frames.flatMap((frame) => {
    const decoded = decodeChatThreadEvent(
      frame,
      chat_id,
      frame.type === "snapshot" ? "snapshot" : "delta",
    );
    return decoded ? [decoded.envelope] : [];
  });
}

describe("ordered turn progress over chat.thread", () => {
  it("accepts the first-reply model setup wait in deltas and snapshots", () => {
    const waiting: TurnProgress = {
      ...progress,
      stage: "waiting_for_startup_model",
    };
    const frames = [
      update("1", waiting),
      { ...snapshot("2"), turn_progress: waiting },
    ];
    expect(receive(frames)).toMatchObject([
      { type: "turn_progress_updated", seq: "1", turn_progress: waiting },
      { type: "snapshot", seq: "2", turn_progress: waiting },
    ]);
  });

  it("rejects malformed frames without dropping the next valid update", () => {
    const events = receive([
      { ...update("1"), turn_progress: undefined },
      update("2", null),
      update("3", { ...progress, version: 2 }),
      update("4", { ...progress, stage: "future_stage" }),
      update("5", { ...progress, turn_id: "7" }),
      update("6", { ...progress, turn_id: 0 }),
      update("7", { ...progress, turn_id: 1.25 }),
      update("8", { ...progress, turn_id: 0x1_0000_0000 }),
      update("9", { ...progress, detail: "private/file.txt" }),
      { ...update("10"), detail: "private/file.txt" },
      update("not a sequence"),
      { ...update("11"), seq: Number.MAX_SAFE_INTEGER + 1 },
      update("9007199254740993"),
    ]);

    expect(events).toEqual([update("9007199254740993")]);
  });

  it("restores the current stage from a complete reconnect snapshot before later updates", () => {
    const earlier = receive([
      snapshot("1"),
      update("2", { ...progress, stage: "explicit_context" }),
    ]);
    expect(earlier.map((event) => event.seq)).toEqual(["1", "2"]);

    const seq = "9007199254740994";
    const bootstrap = {
      ...snapshot(seq),
      turn_progress: progress,
    };
    const messages = [{ role: "user", content: "hello" }];
    const later = update("9007199254740995", {
      ...progress,
      stage: "provider",
    });
    const reconnected = receive([{ ...bootstrap, messages }, later]);

    expect(reconnected).toMatchObject([{ ...bootstrap, messages }, later]);
  });

  it("keeps reconnect snapshots usable when progress is missing or unsupported", () => {
    for (const turn_progress of [
      undefined,
      { ...progress, detail: "private/file.txt" },
      { ...progress, version: 2 },
    ]) {
      const events = receive([{ ...snapshot("3"), turn_progress }]);
      expect(events).toHaveLength(1);
      expect(events[0]).toMatchObject(snapshot("3"));
      expect(events[0]).not.toHaveProperty("turn_progress");
    }
  });
});
