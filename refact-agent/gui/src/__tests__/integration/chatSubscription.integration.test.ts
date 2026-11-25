/**
 * Required, offline frontend HTTP/SSE integration lane. The owned wire peer tests
 * production command serialization and subscription parsing, not Rust engine or
 * provider correctness. Real-engine compatibility remains in the opt-in sibling
 * chatSubscription.live.integration.test.ts.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  abortGeneration,
  ChatCommandHttpError,
  resetChatParamsSyncState,
  sendChatCommand,
  sendVersionedUserMessage,
  updateChatParams,
} from "../../services/refact/chatCommands";
import {
  decodeChatThreadEvent,
  type EventEnvelope,
} from "../../services/refact/chatSubscription";
import { busKey } from "../chatBusFixture";
import { startChatSubscriptionFixture } from "./chatSubscriptionFixture";
import {
  startEventBus,
  stopEventBus,
  subscribeToBus,
} from "../../services/refact/eventBus/store";
import { setUpStore, type AppStore } from "../../app/store";
import { v4 as uuidv4 } from "uuid";

describe(
  "Chat subscription frontend transport (owned HTTP fixture)",
  { retry: 0 },
  () => {
    let fixture: Awaited<ReturnType<typeof startChatSubscriptionFixture>>;
    const stops: (() => void)[] = [];
    let store: AppStore;
    beforeEach(async () => {
      resetChatParamsSyncState();
      fixture = await startChatSubscriptionFixture();
      store = setUpStore({
        config: {
          host: "web",
          lspPort: 0,
          lspUrl: `http://127.0.0.1:${fixture.port}`,
          themeProps: {},
        },
      });
      store.dispatch(startEventBus());
    });
    afterEach(async () => {
      try {
        for (const stop of stops.splice(0)) stop();
        store.dispatch(stopEventBus());
        await fixture.close();
        expect(fixture.failures).toEqual([]);
      } finally {
        resetChatParamsSyncState();
      }
    });

    async function connect(chatId: string) {
      const events: EventEnvelope[] = [];
      const errors: unknown[] = [];
      const stop = store.dispatch(
        subscribeToBus({ topic: "chat.thread", chat_id: chatId }, (frame) => {
          if (frame.type === "unavailable") {
            errors.push(frame.payload);
            return;
          }
          const decoded = decodeChatThreadEvent(
            frame.payload,
            chatId,
            frame.type,
          );
          if (decoded) events.push(decoded.envelope);
        }),
      );
      stops.push(stop);
      await vi.waitFor(() => expect(events[0]?.type).toBe("snapshot"));
      return { events, errors, stop };
    }

    const send = (id: string, text: string) =>
      sendVersionedUserMessage(
        id,
        text,
        fixture.port,
        { revision: fixture.revision },
        {
          clientMessageId: uuidv4(),
          requestId: `00000000000000000000000000000001.00000000000000000000000000000001.${uuidv4()}`,
        },
      );

    it("sends abort through the command API and returns its request ID", async () => {
      const id = await sendChatCommand("abort", fixture.port, undefined, {
        type: "abort",
      });
      expect(id).toEqual(expect.any(String));
      expect(fixture.requests).toEqual([
        { chatId: "abort", command: { type: "abort", client_request_id: id } },
      ]);
    });

    it("serializes set_params and suppresses already-applied patches", async () => {
      const patch = { model: "fixture-model", mode: "explore" };
      await expect(
        updateChatParams("params", patch, fixture.port),
      ).resolves.toBeUndefined();
      await updateChatParams("params", patch, fixture.port);
      expect(fixture.requests).toHaveLength(1);
      expect(fixture.requests[0].command).toMatchObject({
        type: "set_params",
        patch,
      });
    });

    it("serializes client user-message content and URL-encodes chat IDs", async () => {
      await send("chat /?é", "Hello 🌍");
      expect(fixture.requests[0]).toMatchObject({
        chatId: "chat /?é",
        command: {
          type: "user_message_versioned",
          content: "Hello 🌍",
          client_request_id: expect.any(String) as unknown,
        },
      });
    });

    it("reuses explicit client request IDs and accepts fixture applied responses", async () => {
      const chat = await connect("retry");
      const command = {
        type: "set_params" as const,
        patch: { model: "fixture-model" },
      };
      for (let i = 0; i < 2; i++) {
        await expect(
          sendChatCommand(
            "retry",
            fixture.port,
            undefined,
            command,
            false,
            "same-request",
          ),
        ).resolves.toBe("same-request");
      }
      await vi.waitFor(() =>
        expect(
          chat.events.filter((event) => event.type === "ack"),
        ).toHaveLength(2),
      );
      expect(
        fixture.requests.map(({ command: value }) => value.client_request_id),
      ).toEqual(["same-request", "same-request"]);
      expect(chat.events.filter((event) => event.type === "ack")).toEqual(
        expect.arrayContaining([
          expect.objectContaining({
            client_request_id: "same-request",
            accepted: true,
            result: { applied: true },
          }),
        ]),
      );
    });

    it("receives a snapshot through the production subscriber", async () => {
      const chat = await connect("snapshot");
      expect(chat.events[0]).toMatchObject({
        chat_id: "snapshot",
        seq: "1",
        thread: { id: "snapshot" },
        runtime: { state: "idle" },
        messages: [],
      });
      expect(fixture.subscriptions.at(-1)?.replace?.[0]).toMatchObject({
        topic: "chat.thread",
        scope: { chat_id: "snapshot" },
      });
      expect(chat.errors).toEqual([]);
    });

    it("receives late command acknowledgments on an established subscription", async () => {
      const chat = await connect("events");
      await updateChatParams(
        "events",
        { model: "fixture-model" },
        fixture.port,
      );
      await send("events", "Say hi");
      await vi.waitFor(() =>
        expect(chat.events.map((event) => event.type)).toEqual([
          "snapshot",
          "thread_updated",
          "ack",
          "ack",
          "message_added",
          "stream_started",
        ]),
      );
      expect(
        chat.events.find((event) => event.type === "message_added"),
      ).toMatchObject({ message: { content: "Say hi", role: "user" } });
    });

    it("parses fragmented UTF-8/CRLF stream deltas and completion", async () => {
      const chat = await connect("stream");
      await send("stream", "Say hello");
      await vi.waitFor(() =>
        expect(chat.events.at(-1)?.type).toBe("stream_started"),
      );
      await fixture.fragmented("stream", {
        type: "stream_delta",
        message_id: "assistant-1",
        ops: [{ op: "append_content", text: "hé🌍" }],
      });
      await vi.waitFor(() =>
        expect(chat.events.at(-1)?.type).toBe("stream_delta"),
      );
      fixture.emit("stream", {
        type: "stream_finished",
        message_id: "assistant-1",
        finish_reason: "stop",
      });
      await vi.waitFor(() =>
        expect(chat.events.at(-1)?.type).toBe("stream_finished"),
      );
      expect(
        chat.events.filter((event) => event.type === "stream_delta"),
      ).toEqual([
        {
          type: "stream_delta",
          chat_id: "stream",
          seq: "5",
          message_id: "assistant-1",
          ops: [{ op: "append_content", text: "hé🌍" }],
        },
      ]);
      expect(chat.errors).toEqual([]);
    });

    it("sends client abort and delivers the fixture removal event", async () => {
      const chat = await connect("abort-stream");
      await send("abort-stream", "Long response");
      await vi.waitFor(() =>
        expect(chat.events.at(-1)?.type).toBe("stream_started"),
      );
      await abortGeneration("abort-stream", fixture.port);
      await vi.waitFor(() =>
        expect(chat.events.at(-1)).toMatchObject({
          type: "message_removed",
          message_id: "assistant-1",
        }),
      );
      expect(
        chat.events.some((event) => event.type === "stream_finished"),
      ).toBe(false);
      expect(fixture.requests.at(-1)?.command.type).toBe("abort");
    });

    it("isolates independent chats and filters misrouted envelopes", async () => {
      const first = await connect("one");
      const second = await connect("two");
      await send("one", "first");
      await send("two", "second");
      await fixture.fragmented("one", {
        type: "stream_started",
        chat_id: "two",
        seq: "999",
        message_id: "wrong",
      });
      fixture.emit("one", {
        type: "stream_finished",
        message_id: "assistant-1",
        finish_reason: "stop",
      });
      await vi.waitFor(() => {
        expect(first.events.at(-1)?.type).toBe("stream_finished");
        expect(second.events.at(-1)?.type).toBe("stream_started");
      });
      expect(first.events.every((event) => event.chat_id === "one")).toBe(true);
      expect(second.events.every((event) => event.chat_id === "two")).toBe(
        true,
      );
    });

    it("reattaches existing interests with a fresh snapshot after the shared stream disconnects", async () => {
      const chatId = "reconnect";
      const chat = await connect(chatId);
      const snapshots = ["1", "2"].map((seq) => ({
        ...fixture.snapshot(chatId),
        seq,
      }));
      expect(fixture.connections).toHaveLength(1);
      fixture.end(chatId);
      await vi.waitFor(() => expect(chat.events[1]?.type).toBe("snapshot"), {
        timeout: 2000,
      });
      expect(fixture.connections).toHaveLength(2);
      expect(fixture.active(chatId)).toBe(1);
      const reattachment = fixture.subscriptions.at(-1);
      expect(reattachment?.connection_id).toBe(fixture.connections[1]);
      expect(reattachment?.replace).toStrictEqual([busKey(chatId)]);
      expect(chat.events).toMatchObject(snapshots);

      const delta = fixture.emit(chatId, {
        type: "stream_started",
        message_id: "new",
      });
      await vi.waitFor(() => expect(chat.events.at(-1)).toEqual(delta));
      expect(chat.events).toMatchObject([...snapshots, delta]);
      chat.stop();
      await vi.waitFor(() => expect(fixture.active(chatId)).toBe(0));
      expect(fixture.connections).toHaveLength(2);
      expect(chat.errors).toEqual([]);
    });

    it("cancels subscriptions without delivering late events or abort errors", async () => {
      const chat = await connect("cancel");
      chat.stop();
      fixture.emit("cancel", { type: "stream_started", message_id: "late" });
      await vi.waitFor(() => expect(fixture.active("cancel")).toBe(0));
      expect(chat.events).toHaveLength(1);
      expect(chat.errors).toEqual([]);
    });

    it("assembles chunked snapshots before exposing messages to consumers", async () => {
      const chat = await connect("chunks");
      const projection = {
        ...fixture.snapshot("chunks"),
        seq: "100",
        messages: [
          { role: "user", content: "first" },
          { role: "assistant", content: "second" },
        ],
      };
      expect(chat.events).toHaveLength(1);
      fixture.emitChunked("chunks", projection);
      await vi.waitFor(() => expect(chat.events).toHaveLength(2));
      expect(chat.events[1]).toMatchObject({
        type: "snapshot",
        seq: "100",
        messages: [{ content: "first" }, { content: "second" }],
      });
      expect(chat.errors).toEqual([]);
    });

    it("recovers from truncated chunked-snapshot EOF without exposing partial messages", async () => {
      const chatId = "truncated";
      const chat = await connect(chatId);
      const fullSnapshot = fixture.snapshot(chatId);
      expect(fixture.connections).toHaveLength(1);
      fixture.emitChunked(
        chatId,
        {
          ...fullSnapshot,
          seq: "100",
          messages: [{ role: "user", content: "partial" }],
        },
        false,
      );
      fixture.end(chatId);
      await vi.waitFor(() =>
        expect(store.getState().eventBus.status).toBe("reconnecting"),
      );
      expect(chat.events).toHaveLength(1);
      await vi.waitFor(() => expect(chat.events[1]?.type).toBe("snapshot"), {
        timeout: 2000,
      });
      const snapshots = ["1", "2"].map((seq) => ({ ...fullSnapshot, seq }));
      expect(chat.events).toMatchObject(snapshots);
      expect(store.getState().eventBus.status).toBe("connected");

      const delta = fixture.emit(chatId, {
        type: "stream_started",
        message_id: "recovered",
      });
      await vi.waitFor(() => expect(chat.events.at(-1)).toEqual(delta));
      expect(chat.events).toMatchObject([...snapshots, delta]);
      expect(fixture.connections).toHaveLength(2);
      expect(chat.errors).toEqual([]);
    });

    it("propagates HTTP command rejection instead of silently accepting it", async () => {
      await expect(send("reject", "no")).rejects.toBeInstanceOf(
        ChatCommandHttpError,
      );
      await expect(send("reject", "no")).rejects.toMatchObject({
        status: 409,
        message: expect.stringContaining("fixture rejection") as unknown,
      });
    });
  },
);
