/* eslint-disable @typescript-eslint/no-non-null-assertion */
import { expect, test, describe, beforeEach } from "vitest";
import { setSseStatus } from "../../Connection";
import { chatReducer } from "./reducer";
import type { Chat } from "./types";
import {
  newChatAction,
  applyChatEvent,
  prependChatHistory,
  beginChatSettingsStream,
  observeChatSettingsHeader,
  restoreChat,
  createChatWithId,
} from "./actions";
import type {
  ChatEventEnvelope,
  DeltaOp,
  TurnProgress,
} from "../../../services/refact/chatSubscription";
import { trajectoryDataToChatThread } from "../../../services/refact/trajectories";

describe("Chat Thread Reducer - Event-based (Stateless Trajectory UI)", () => {
  let initialState: Chat;
  let chatId: string;

  beforeEach(() => {
    const emptyState = chatReducer(undefined, { type: "@@INIT" });
    initialState = chatReducer(emptyState, newChatAction(undefined));
    chatId = initialState.current_thread_id;
  });

  describe("paged transcript", () => {
    function user(id: string) {
      return { role: "user" as const, message_id: id, content: id };
    }

    function snapshot(
      start: number,
      ids: string[],
      seq = "1",
      revision = "r1",
    ): ChatEventEnvelope {
      return {
        type: "snapshot",
        chat_id: chatId,
        seq,
        history: { start, revision },
        thread: {
          id: chatId,
          title: "Long chat",
          model: "some-model",
          mode: "agent",
          tool_use: "agent",
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
        runtime: {
          state: "idle",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        messages: ids.map(user),
        background_agents: [],
      };
    }

    test("prepends older rows without losing or replaying a live append, then keeps them on reconnect", () => {
      let state = chatReducer(
        initialState,
        applyChatEvent(snapshot(2, ["m2", "m3"])),
      );
      state = chatReducer(
        state,
        applyChatEvent({
          type: "message_added",
          chat_id: chatId,
          seq: "2",
          index: 4,
          message: user("m4"),
        }),
      );
      const page = prependChatHistory({
        chatId,
        before: 2,
        start: 0,
        revision: "r1",
        messages: [user("m0"), user("m1")],
      });
      state = chatReducer(state, page);
      state = chatReducer(state, page);
      state = chatReducer(
        state,
        applyChatEvent(snapshot(3, ["m3", "m4"], "3")),
      );
      const runtime = state.threads[chatId];
      expect(runtime?.history).toEqual({ start: 0, revision: "r1" });
      expect(runtime?.thread.messages.map((m) => m.message_id)).toEqual([
        "m0",
        "m1",
        "m2",
        "m3",
        "m4",
      ]);
      expect(runtime?.message_index_by_id?.m4).toBe(4);
    });

    test("structural updates and removals reconcile a positional placeholder only at the given index", () => {
      const initial = snapshot(8, ["old", "neighbor"]);
      if (initial.type !== "snapshot") throw new Error("Expected snapshot");
      initial.messages[0] = {
        role: "plain_text",
        content: "",
        deferred_history_row: true,
      };
      const state = chatReducer(initialState, applyChatEvent(initial));
      const updated = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "message_updated",
          index: 8,
          message_id: "short-id",
          history_revision: "r2",
          message: user("short-id"),
        }),
      );
      expect(
        updated.threads[chatId]?.thread.messages.map((m) => m.message_id),
      ).toEqual(["short-id", "neighbor"]);
      const removed = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "message_removed",
          index: 8,
          message_id: "short-id",
          history_revision: "r2",
        }),
      );
      expect(
        removed.threads[chatId]?.thread.messages.map((m) => m.message_id),
      ).toEqual(["neighbor"]);
      const unrelated = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "message_removed",
          index: 9,
          message_id: "not-neighbor",
          history_revision: "r2",
        }),
      );
      expect(unrelated.threads[chatId]?.thread.messages).toEqual(
        initial.messages,
      );
    });

    test("translates prefix removal and truncation while refusing an older revision", () => {
      let state = chatReducer(
        initialState,
        applyChatEvent(snapshot(3, ["m3", "m4"])),
      );
      state = chatReducer(
        state,
        applyChatEvent({
          type: "message_removed",
          chat_id: chatId,
          seq: "2",
          index: 1,
          message_id: "m1",
          history_revision: "r2",
        }),
      );
      state = chatReducer(
        state,
        prependChatHistory({
          chatId,
          before: 2,
          start: 0,
          revision: "r1",
          messages: [user("m0"), user("m1")],
        }),
      );
      expect(
        state.threads[chatId]?.thread.messages.map((m) => m.message_id),
      ).toEqual(["m3", "m4"]);
      expect(state.threads[chatId]?.history).toEqual({
        start: 2,
        revision: "r2",
      });
      state = chatReducer(
        state,
        applyChatEvent({
          type: "messages_truncated",
          chat_id: chatId,
          seq: "3",
          from_index: 1,
          history_revision: "r3",
        }),
      );
      expect(state.threads[chatId]?.thread.messages).toEqual([]);
      expect(state.threads[chatId]?.history).toEqual({
        start: 1,
        revision: "r3",
      });
    });

    test("requests a checkpoint when an unloaded row is removed from a metered prefix", () => {
      const first = snapshot(4, ["m4", "m5"]);
      if (first.type !== "snapshot") throw new Error("Expected snapshot");
      first.history = {
        start: 4,
        revision: "r1",
        usage_before: {
          prompt_tokens: 40,
          completion_tokens: 1,
          total_tokens: 41,
        },
      };
      let state = chatReducer(initialState, applyChatEvent(first));
      expect(state.sse_refresh_requested).toBeNull();
      state = chatReducer(
        state,
        applyChatEvent({
          type: "message_removed",
          chat_id: chatId,
          seq: "2",
          index: 1,
          message_id: "m1",
          history_revision: "r2",
        }),
      );
      expect(state.threads[chatId]?.history?.start).toBe(3);
      expect(state.sse_refresh_requested).toBe(chatId);

      const refreshed = snapshot(4, ["m5", "m6"], "3", "r2");
      if (refreshed.type !== "snapshot") throw new Error("Expected snapshot");
      refreshed.history = {
        start: 4,
        revision: "r2",
        usage_before: {
          prompt_tokens: 45,
          completion_tokens: 1,
          total_tokens: 46,
        },
      };
      state = chatReducer(state, applyChatEvent(refreshed));
      expect(state.threads[chatId]?.history).toEqual(refreshed.history);
      expect(
        state.threads[chatId]?.thread.messages.map((m) => m.message_id),
      ).toEqual(["m5", "m6"]);
    });

    test("requests a checkpoint when an unloaded assistant row changes", () => {
      const first = snapshot(4, ["m4", "m5"]);
      if (first.type !== "snapshot") throw new Error("Expected snapshot");
      first.history = {
        start: 4,
        revision: "r1",
        usage_before: {
          prompt_tokens: 40,
          completion_tokens: 1,
          total_tokens: 41,
        },
      };
      let state = chatReducer(initialState, applyChatEvent(first));
      state = chatReducer(
        state,
        applyChatEvent({
          type: "message_updated",
          chat_id: chatId,
          seq: "2",
          index: 1,
          message_id: "tool-1",
          message: { role: "tool", tool_call_id: "c1", content: "trimmed" },
          history_revision: "r2",
        }),
      );
      expect(state.sse_refresh_requested).toBeNull();
      state = chatReducer(
        state,
        applyChatEvent({
          type: "message_updated",
          chat_id: chatId,
          seq: "3",
          index: 2,
          message_id: "a2",
          message: {
            role: "assistant",
            message_id: "a2",
            content: "edited",
            usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
          },
          history_revision: "r3",
        }),
      );
      expect(state.sse_refresh_requested).toBe(chatId);
    });

    test("keeps the usage before the loaded window across prepend, reconnect and truncation", () => {
      const usage = (prompt: number) => ({
        prompt_tokens: prompt,
        completion_tokens: 1,
        total_tokens: prompt + 1,
      });
      const first = snapshot(4, ["m4", "m5"]);
      if (first.type !== "snapshot") throw new Error("Expected snapshot");
      first.history = { start: 4, revision: "r1", usage_before: usage(40) };
      let state = chatReducer(initialState, applyChatEvent(first));
      expect(state.threads[chatId]?.history?.usage_before).toEqual(usage(40));

      state = chatReducer(
        state,
        prependChatHistory({
          chatId,
          before: 4,
          start: 2,
          revision: "r1",
          usage_before: usage(20),
          messages: [user("m2"), user("m3")],
        }),
      );
      expect(state.threads[chatId]?.history).toEqual({
        start: 2,
        revision: "r1",
        usage_before: usage(20),
      });

      const reconnect = snapshot(5, ["m5"], "3");
      if (reconnect.type !== "snapshot") throw new Error("Expected snapshot");
      reconnect.history = { start: 5, revision: "r1", usage_before: usage(50) };
      state = chatReducer(state, applyChatEvent(reconnect));
      expect(
        state.threads[chatId]?.thread.messages.map((m) => m.message_id),
      ).toEqual(["m2", "m3", "m4", "m5"]);
      expect(state.threads[chatId]?.history).toEqual({
        start: 2,
        revision: "r1",
        usage_before: usage(20),
      });

      state = chatReducer(
        state,
        applyChatEvent({
          type: "messages_truncated",
          chat_id: chatId,
          seq: "4",
          from_index: 3,
          history_revision: "r2",
          usage_before: usage(99),
        }),
      );
      expect(state.threads[chatId]?.history?.usage_before).toEqual(usage(20));

      state = chatReducer(
        state,
        applyChatEvent({
          type: "messages_truncated",
          chat_id: chatId,
          seq: "5",
          from_index: 1,
          history_revision: "r3",
          usage_before: usage(10),
        }),
      );
      expect(state.threads[chatId]?.history).toEqual({
        start: 1,
        revision: "r3",
        usage_before: usage(10),
      });
    });
  });

  describe("inherited reasoning settings", () => {
    function snapshot(
      reasoning: Partial<
        Pick<
          Extract<ChatEventEnvelope, { type: "snapshot" }>["thread"],
          "boost_reasoning" | "reasoning_effort"
        >
      > = {},
    ): Extract<ChatEventEnvelope, { type: "snapshot" }> {
      return {
        chat_id: chatId,
        type: "snapshot",
        seq: "1",
        settings_revision: "r0",
        thread: {
          id: chatId,
          title: "Reasoning chat",
          model: "some-model",
          mode: "agent",
          tool_use: "agent",
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
          ...reasoning,
        },
        runtime: {
          state: "idle",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        messages: [],
        background_agents: [],
      };
    }

    function delta(seq: string, fields: Record<string, unknown>) {
      return applyChatEvent({
        chat_id: chatId,
        type: "thread_updated",
        seq,
        settings_revision: `r${seq}`,
        ...fields,
      });
    }

    test.each([
      ["omitted", {}, undefined],
      ["undefined", { boost_reasoning: undefined }, undefined],
      ["explicit false", { boost_reasoning: false }, false],
      ["explicit true", { boost_reasoning: true }, true],
    ])(
      "uses %s from the negotiated header and full snapshot",
      (_label, fields, expected) => {
        const event = snapshot(fields);
        const headerState = chatReducer(
          initialState,
          observeChatSettingsHeader({
            chatId,
            supported: true,
            revision: "r0",
            thread: event.thread,
          }),
        );
        const snapshotState = chatReducer(initialState, applyChatEvent(event));
        for (const state of [headerState, snapshotState]) {
          const runtime = state.threads[chatId];
          expect(runtime?.thread.boost_reasoning).toBe(expected);
          expect(runtime?.settings_intent).toBeUndefined();
        }
      },
    );

    test.each(["persistent", "ultra", "max"])(
      "restores explicit %s from the settings header and snapshot",
      (reasoning_effort) => {
        const event = snapshot({ reasoning_effort });
        const header = observeChatSettingsHeader({
          chatId,
          supported: true,
          revision: "r0",
          thread: event.thread,
        });
        for (const action of [header, applyChatEvent(event)]) {
          const state = chatReducer(initialState, action);
          expect(state.threads[chatId]?.settings_revision).toBe("r0");
          expect(state.threads[chatId]?.thread.reasoning_effort).toBe(
            reasoning_effort,
          );
        }
      },
    );

    test.each([null, "false", 0, {}])(
      "rejects invalid full snapshot reasoning %j",
      (invalid) => {
        const event = snapshot({ boost_reasoning: invalid as boolean });
        const headerState = chatReducer(
          initialState,
          observeChatSettingsHeader({
            chatId,
            supported: true,
            revision: "r0",
            thread: event.thread,
          }),
        );
        const snapshotState = chatReducer(initialState, applyChatEvent(event));
        for (const state of [headerState, snapshotState]) {
          const runtime = state.threads[chatId];
          expect(runtime?.thread.boost_reasoning).toBe(false);
          expect(runtime?.settings_revision).toBeUndefined();
        }
      },
    );

    test.each(["header", "snapshot"] as const)(
      "a rejected full %s requires a new valid full baseline before accepting settings updates",
      (source) => {
        const valid = snapshot({ boost_reasoning: true });
        const bad = {
          ...valid,
          thread: {
            ...valid.thread,
            boost_reasoning: null as unknown as boolean,
          },
        };
        const ready = chatReducer(initialState, applyChatEvent(valid));
        let state = chatReducer(
          ready,
          source === "header"
            ? observeChatSettingsHeader({
                chatId,
                supported: true,
                revision: "r2",
                thread: bad.thread,
              })
            : applyChatEvent({ ...bad, seq: "2", settings_revision: "r2" }),
        );

        state = chatReducer(state, delta("3", { temperature: 0.6 }));
        expect(state.threads[chatId]?.last_applied_seq).toBe("3");
        expect(state.threads[chatId]?.thread.temperature).toBe(0.6);
        expect(state.threads[chatId]?.thread.boost_reasoning).toBe(true);

        state = chatReducer(state, delta("4", { boost_reasoning: null }));

        const recovered = snapshot();
        state = chatReducer(
          state,
          source === "header"
            ? observeChatSettingsHeader({
                chatId,
                supported: true,
                revision: "r5",
                thread: recovered.thread,
              })
            : applyChatEvent({
                ...recovered,
                seq: "5",
                settings_revision: "r5",
              }),
        );
        expect(state.threads[chatId]?.thread.boost_reasoning).toBeUndefined();
        expect(state.threads[chatId]?.settings_intent).toBeUndefined();
      },
    );

    test("applies booleans and clears in ordered deltas, not omission or stale events", () => {
      let state = chatReducer(
        initialState,
        applyChatEvent(snapshot({ boost_reasoning: true })),
      );
      function update(seq: string, fields: Record<string, unknown>) {
        state = chatReducer(state, delta(seq, fields));
        return state.threads[chatId];
      }

      expect(update("2", {})?.thread.boost_reasoning).toBe(true);
      expect(
        update("3", { boost_reasoning: false })?.thread.boost_reasoning,
      ).toBe(false);
      const inherited = update("4", { boost_reasoning: null });
      expect(inherited?.thread.boost_reasoning).toBeUndefined();
      expect(update("3", { boost_reasoning: true })).toBe(inherited);

      const malformed = update("5", { boost_reasoning: "false" });
      expect(malformed?.thread.boost_reasoning).toBeUndefined();
      expect(update("4", { boost_reasoning: false })).toBe(malformed);

      const unrelated = update("6", { temperature: 0.7 });
      expect(unrelated?.thread.temperature).toBe(0.7);
      expect(unrelated?.last_applied_seq).toBe("6");
      expect(update("5", { boost_reasoning: false })).toBe(unrelated);

      const recovered = update("7", { boost_reasoning: null });
      expect(recovered?.thread.boost_reasoning).toBeUndefined();
      expect(recovered?.settings_intent).toBeUndefined();
    });

    test("a new settings stream cannot repair the replaced stream's incomplete baseline with a sparse update", () => {
      let state = chatReducer(
        initialState,
        beginChatSettingsStream({ chatId, streamId: "original" }),
      );
      state = chatReducer(
        state,
        applyChatEvent(snapshot({ boost_reasoning: true })),
      );
      state = chatReducer(state, delta("2", { boost_reasoning: "false" }));
      state = chatReducer(
        state,
        setSseStatus({ chatId, status: "connecting" }),
      );
      state = chatReducer(
        state,
        beginChatSettingsStream({ chatId, streamId: "replacement" }),
      );
      state = chatReducer(state, delta("3", { boost_reasoning: false }));

      state = chatReducer(
        state,
        applyChatEvent({ ...snapshot(), settings_revision: "replacement-r0" }),
      );
      expect(state.threads[chatId]?.thread.boost_reasoning).toBeUndefined();
    });

    test("metadata restores leave live reasoning alone; full restores can replace stale false with inheritance", () => {
      const timestamp = "2026-01-01T00:00:00Z";
      const { boost_reasoning, ...stub } = trajectoryDataToChatThread({
        id: chatId,
        title: "Archived chat",
        model: "some-model",
        mode: "agent",
        tool_use: "agent",
        created_at: timestamp,
        updated_at: timestamp,
        messages: [],
      });
      const metadata = {
        ...stub,
        title: "Archived chat",
        createdAt: timestamp,
        updatedAt: timestamp,
      };
      let state = chatReducer(initialState, restoreChat(metadata));
      expect(state.threads[chatId]?.thread.boost_reasoning).toBe(false);
      state = chatReducer(state, restoreChat({ ...metadata, boost_reasoning }));
      const restored = state.threads[chatId]!.thread;
      expect(restored.boost_reasoning).toBeUndefined();

      state = chatReducer(
        state,
        applyChatEvent(snapshot({ boost_reasoning: true })),
      );
      state = chatReducer(state, restoreChat(metadata));
      state = chatReducer(
        state,
        restoreChat({ ...metadata, boost_reasoning: false }),
      );
      expect(state.threads[chatId]?.thread.boost_reasoning).toBe(true);
    });

    test("cached reasoning does not establish a live revision", () => {
      const cached = {
        id: chatId,
        title: "Archived chat",
        model: "some-model",
        mode: "agent" as const,
        tool_use: "agent" as const,
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-02T00:00:00Z",
        messages: [],
        boost_reasoning: false,
      };
      const state = chatReducer(initialState, restoreChat(cached));

      const live = chatReducer(
        state,
        applyChatEvent({
          ...snapshot(),
          settings_revision: undefined,
        }),
      );
      expect(live.threads[chatId]?.settings_revision).toBeUndefined();
      expect(live.threads[chatId]?.thread.boost_reasoning).toBeUndefined();
      const reopened = chatReducer(live, restoreChat(cached));
      expect(reopened.threads[chatId]?.thread.boost_reasoning).toBeUndefined();
    });
  });

  describe("applyChatEvent - turn progress", () => {
    const progress: TurnProgress = { version: 1, turn_id: 1, stage: "privacy" };

    function snapshot(seq: string, turnProgress?: TurnProgress) {
      return applyChatEvent({
        chat_id: chatId,
        seq,
        type: "snapshot",
        ...(turnProgress && { turn_progress: turnProgress }),
        thread: {
          id: chatId,
          title: "Progress chat",
          model: "gpt-4",
          mode: "agent",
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
        messages: [],
      });
    }

    function update(seq: string, turnProgress: TurnProgress) {
      return applyChatEvent({
        chat_id: chatId,
        seq,
        type: "turn_progress_updated",
        turn_progress: turnProgress,
      });
    }

    test("rejects stale and duplicate deltas using the shared chat sequence", () => {
      const provider = { ...progress, stage: "provider" } as const;
      const state = chatReducer(
        initialState,
        snapshot("9007199254740992", progress),
      );
      expect(state.threads[chatId]?.turn_progress).toEqual(progress);
      expect(chatReducer(state, update("9007199254740991", provider))).toBe(
        state,
      );

      const live = chatReducer(state, update("9007199254740993", provider));
      expect(live.threads[chatId]?.turn_progress).toEqual(provider);
      expect(live.threads[chatId]?.last_applied_seq).toBe("9007199254740993");
      expect(chatReducer(live, update("9007199254740993", progress))).toBe(
        live,
      );
      expect(chatReducer(live, update("9007199254740992", progress))).toBe(
        live,
      );

      const later = chatReducer(
        live,
        applyChatEvent({
          type: "thread_updated",
          chat_id: chatId,
          seq: "9007199254740994",
          title: "New title",
        }),
      );
      expect(chatReducer(later, update("9007199254740994", progress))).toBe(
        later,
      );
    });

    test("reconnect snapshots replace reused turn progress and clear omitted progress", () => {
      const completed = { ...progress, stage: "completed" } as const;
      const preparing = { ...progress, stage: "preparing" } as const;
      let state = chatReducer(initialState, snapshot("10", completed));
      expect(state.threads[chatId]?.turn_progress).toEqual(completed);

      state = chatReducer(state, snapshot("1", preparing));
      expect(state.threads[chatId]?.turn_progress).toEqual(preparing);

      state = chatReducer(state, update("2", progress));
      expect(state.threads[chatId]?.turn_progress).toEqual(progress);

      state = chatReducer(state, snapshot("2"));
      expect(state.threads[chatId]?.turn_progress).toBeUndefined();
      expect(chatReducer(state, update("2", progress))).toBe(state);
    });
  });

  describe("legacy Code Mode metadata", () => {
    const preference = (chat: Chat, id: string) =>
      chat.threads[id]?.thread.code_mode_enabled;
    const status = (chat: Chat, id: string) => chat.threads[id]?.code_mode;

    const snapshot = (
      id: string,
    ): Extract<ChatEventEnvelope, { type: "snapshot" }> => ({
      chat_id: id,
      seq: "1",
      type: "snapshot",
      thread: {
        id,
        title: "Code mode chat",
        model: "gpt-4",
        mode: "agent",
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
      messages: [],
    });

    test("does not synthesize local values but reads authoritative snapshots", () => {
      expect(preference(initialState, chatId)).toBeUndefined();
      const id = "identified-chat";
      const newChat = chatReducer(initialState, createChatWithId({ id }));
      expect(preference(newChat, id)).toBeUndefined();
      const event = snapshot(chatId);
      let state = chatReducer(initialState, applyChatEvent(event));
      expect(preference(state, chatId)).toBeUndefined();
      for (const [index, value] of [false, true, null].entries()) {
        state = chatReducer(
          state,
          applyChatEvent({
            ...event,
            seq: String(index + 2),
            thread: { ...event.thread, code_mode_enabled: value },
          }),
        );
        expect(preference(state, chatId)).toBe(value);
      }
    });

    test("preserves omitted, explicit null, and boolean values across restore and thread updates", () => {
      const id = "old-chat";
      const record = {
        id,
        title: "Old chat",
        messages: [],
        model: "gpt-4",
        tool_use: "agent" as const,
        createdAt: "",
        updatedAt: "",
      };
      let state = chatReducer(initialState, restoreChat(record));
      expect(preference(state, id)).toBeUndefined();
      state = chatReducer(state, applyChatEvent(snapshot(id)));
      expect(preference(state, id)).toBeUndefined();
      state = chatReducer(
        state,
        restoreChat({ ...record, code_mode_enabled: true }),
      );
      state = chatReducer(state, restoreChat(record));
      expect(preference(state, id)).toBe(true);
      const update = { chat_id: id, type: "thread_updated" } as const;
      state = chatReducer(state, applyChatEvent({ ...update, seq: "2" }));
      expect(preference(state, id)).toBe(true);
      state = chatReducer(
        state,
        applyChatEvent({ ...update, seq: "3", code_mode_enabled: null }),
      );
      expect(preference(state, id)).toBeNull();
      state = chatReducer(
        state,
        applyChatEvent({ ...update, seq: "4", code_mode_enabled: true }),
      );
      expect(preference(state, id)).toBe(true);
      state = chatReducer(
        state,
        applyChatEvent({ ...update, seq: "5", code_mode_enabled: false }),
      );
      expect(preference(state, id)).toBe(false);
    });

    test("ignores non-boolean, non-null Code mode values on the SSE wire", () => {
      const event = snapshot(chatId);
      let state = chatReducer(
        initialState,
        applyChatEvent({
          ...event,
          thread: { ...event.thread, code_mode_enabled: true },
        }),
      );
      const invalidSnapshot = {
        ...event,
        seq: "2",
        thread: { ...event.thread, code_mode_enabled: 0 },
      } as unknown as ChatEventEnvelope;
      state = chatReducer(state, applyChatEvent(invalidSnapshot));
      expect(preference(state, chatId)).toBe(true);
      const invalidUpdate = {
        chat_id: chatId,
        type: "thread_updated",
        seq: "3",
        code_mode_enabled: "false",
      } as unknown as ChatEventEnvelope;
      state = chatReducer(state, applyChatEvent(invalidUpdate));
      expect(preference(state, chatId)).toBe(true);
    });

    test("loads effective status from snapshots and replaces it only on explicit runtime updates", () => {
      const event = snapshot(chatId);
      const unavailable = { active: false, reason: "Python tool missing" };
      const active = { active: true, reason: null };
      let state = chatReducer(
        initialState,
        applyChatEvent({
          ...event,
          thread: { ...event.thread, code_mode_enabled: true },
          runtime: { ...event.runtime, code_mode: unavailable },
        }),
      );
      expect(status(state, chatId)).toEqual(unavailable);
      const update = {
        chat_id: chatId,
        type: "runtime_updated",
        state: "idle",
      } as const;
      state = chatReducer(
        state,
        applyChatEvent({ ...update, seq: "2", code_mode: active }),
      );
      expect(status(state, chatId)).toEqual(active);
      state = chatReducer(state, applyChatEvent({ ...update, seq: "3" }));
      expect(status(state, chatId)).toEqual(active);
      state = chatReducer(
        state,
        applyChatEvent({ ...update, seq: "4", code_mode: null }),
      );
      expect(status(state, chatId)).toBeNull();
      expect(preference(state, chatId)).toBe(true);
    });
  });

  describe("applyChatEvent - snapshot", () => {
    test("restores app workspace from shipping nested snapshots and preserves unsupported versions", () => {
      const workspace: NonNullable<
        Chat["threads"][string]
      >["thread"]["app_workspace"] = {
        schema_version: 1,
        revision: 8,
        bindings: [
          {
            binding_id: "11111111-1111-4111-8111-111111111111",
            app_id: "22222222-2222-4222-8222-222222222222",
            params: {},
            state: {},
          },
        ],
        layout: {
          kind: "leaf",
          tabs: [
            { kind: "chat", ref: "self" },
            {
              kind: "app",
              binding_id: "11111111-1111-4111-8111-111111111111",
            },
          ],
          active: 1,
        },
      };
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
          title: "App chat",
          model: "gpt-4",
          mode: "agent",
          tool_use: "agent",
          boost_reasoning: false,
          context_tokens_cap: null,
          include_project_info: true,
          is_title_generated: false,
          app_workspace: workspace,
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
        messages: [],
      };
      let state = chatReducer(initialState, applyChatEvent(event));
      expect(state.threads[chatId]!.thread.app_workspace).toEqual(workspace);
      const future = { schema_version: 9, revision: 10, layout: "future" };
      state = chatReducer(
        state,
        applyChatEvent({
          ...event,
          seq: "2",
          app_workspace: null,
          thread: { ...event.thread, app_workspace: future },
        }),
      );
      expect(state.threads[chatId]!.thread.app_workspace).toBeNull();
      expect(state.threads[chatId]!.thread.app_workspace_raw).toEqual(future);
      const { app_workspace: _nested, ...legacyThread } = event.thread;
      state = chatReducer(
        state,
        applyChatEvent({
          ...event,
          seq: "3",
          thread: legacyThread,
          app_workspace: workspace,
        }),
      );
      expect(state.threads[chatId]!.thread.app_workspace).toEqual(workspace);
    });

    test("recovery events track server state and reject stale updates", () => {
      const recovery = {
        operation_id: "op",
        run_id: "run",
        revision: 1,
        state: "waiting" as const,
        policy: {
          mode: "transient" as const,
          max_retries: 2,
          delay_ms: 10000,
          total_timeout_ms: 600000,
        },
        policy_source: "global" as const,
        manual: false,
        retries_used: 0,
        latest_error: {
          category: "NetworkFailure",
          title: "Network",
          explanation: "Disconnected",
          suggested_action: "retry",
          is_retryable: true,
          raw_error: "offline",
        },
        attempts: [],
      };
      const updated = chatReducer(
        initialState,
        applyChatEvent({
          chat_id: chatId,
          seq: "4",
          type: "recovery_updated",
          recovery,
        }),
      );
      expect(updated.threads[chatId]?.recovery).toEqual(recovery);
      const archived = {
        message_id: "flattened-recovery-error",
        role: "error" as const,
        content: "Provider temporarily unavailable",
        recovery_record: recovery,
        _ui_only: true,
      };
      const withArchive = chatReducer(
        updated,
        applyChatEvent({
          chat_id: chatId,
          seq: "5",
          type: "message_added",
          index: 0,
          message: archived,
        }),
      );
      expect(
        withArchive.threads[chatId]?.thread.messages.at(-1)?.extra,
      ).toMatchObject({
        recovery_record: recovery,
        recovery_run_id: "run",
        recovery_operation_id: "op",
        _ui_only: true,
      });
      const stale = chatReducer(
        updated,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "recovery_updated",
          recovery: null,
        }),
      );
      expect(stale.threads[chatId]?.recovery).toEqual(recovery);
      const cleared = chatReducer(
        stale,
        applyChatEvent({
          chat_id: chatId,
          seq: "5",
          type: "recovery_updated",
          recovery: null,
        }),
      );
      expect(cleared.threads[chatId]?.recovery).toBeNull();
    });
    test("should initialize thread from snapshot event", () => {
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
          title: "Test Chat",
          model: "gpt-4",
          mode: "AGENT",
          tool_use: "agent",
          boost_reasoning: false,
          context_tokens_cap: 8192,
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
        messages: [
          { role: "user", content: "Hello" },
          { role: "assistant", content: "Hi there!" },
        ],
      };

      const result = chatReducer(initialState, applyChatEvent(event));
      const runtime = result.threads[chatId]!;

      expect(runtime).toBeDefined();
      expect(runtime.thread.title).toBe("Test Chat");
      expect(runtime.thread.model).toBe("gpt-4");
      expect(runtime.thread.messages).toHaveLength(2);
      expect(runtime.streaming).toBe(false);
      expect(runtime.waiting_for_response).toBe(false);
    });

    test("uses pending questions from a reconnect snapshot as authoritative state", () => {
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
          title: "Test Chat",
          model: "gpt-4",
          mode: "AGENT",
          tool_use: "agent",
          boost_reasoning: false,
          context_tokens_cap: 8192,
          include_project_info: true,
          is_title_generated: false,
        },
        runtime: {
          state: "waiting_user_input",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [],
        pending_questions: [
          {
            tool_call_id: "ask-1",
            asked_at_ms: 1,
            status: "pending",
            questions: [{ id: "proceed", type: "yes_no", text: "Proceed?" }],
          },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(event));
      state = chatReducer(
        state,
        applyChatEvent({
          ...event,
          seq: "2",
          pending_questions: [
            {
              ...event.pending_questions![0],
              status: "answered",
              answers: [{ id: "proceed", answer: true }],
            },
          ],
        }),
      );

      expect(state.threads[chatId]!.thread.pending_questions).toEqual([
        expect.objectContaining({
          status: "answered",
          answers: [{ id: "proceed", answer: true }],
        }),
      ]);
    });

    test("should handle snapshot with generating state", () => {
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [],
      };

      const result = chatReducer(initialState, applyChatEvent(event));
      const runtime = result.threads[chatId]!;

      expect(runtime.streaming).toBe(true);
      expect(runtime.waiting_for_response).toBe(true);
    });

    test("should handle snapshot with paused state", () => {
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          paused: true,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [],
      };

      const result = chatReducer(initialState, applyChatEvent(event));
      const runtime = result.threads[chatId]!;

      expect(runtime.confirmation.pause).toBe(true);
    });

    test("should handle snapshot with error state", () => {
      const event: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "error", // Must be "error" state for prevent_send to be true
          paused: false,
          error: "Something went wrong",
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [],
      };

      const result = chatReducer(initialState, applyChatEvent(event));
      const runtime = result.threads[chatId]!;

      expect(runtime.error).toBe("Something went wrong");
      // Allow sending even on error for recovery
      expect(runtime.prevent_send).toBe(false);
    });
  });

  describe("applyChatEvent - stream_delta", () => {
    test("should append content via delta ops", () => {
      // First set up a thread with an assistant message that has a message_id
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // Use stream_started to add assistant message with message_id
      const streamStartEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "msg-1",
      };

      state = chatReducer(state, applyChatEvent(streamStartEvent));

      // Now apply a delta
      const deltaEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "3",
        type: "stream_delta",
        message_id: "msg-1",
        ops: [{ op: "append_content", text: "Hi there!" }],
      };

      state = chatReducer(state, applyChatEvent(deltaEvent));
      const runtime = state.threads[chatId]!;
      const lastMessage =
        runtime.thread.messages[runtime.thread.messages.length - 1];

      expect(lastMessage.content).toBe("Hi there!");
    });

    test("should handle reasoning content delta", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
          title: "Test",
          model: "gpt-4",
          mode: "AGENT",
          tool_use: "agent",
          boost_reasoning: true,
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
        background_agents: [],
        messages: [{ role: "user", content: "Explain" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // Use stream_started to add assistant message
      const streamStartEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "msg-1",
      };

      state = chatReducer(state, applyChatEvent(streamStartEvent));

      const deltaEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "3",
        type: "stream_delta",
        message_id: "msg-1",
        ops: [{ op: "append_reasoning", text: "Let me think about this..." }],
      };

      state = chatReducer(state, applyChatEvent(deltaEvent));
      const runtime = state.threads[chatId]!;
      const lastMessage =
        runtime.thread.messages[runtime.thread.messages.length - 1];

      expect(lastMessage).toHaveProperty(
        "reasoning_content",
        "Let me think about this...",
      );
    });
  });

  describe("applyChatEvent - message_added", () => {
    test("should add message at index", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const addEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "message_added",
        message: { role: "assistant", content: "Hi!" },
        index: 1,
      };

      state = chatReducer(state, applyChatEvent(addEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(2);
      expect(runtime.thread.messages[1].content).toBe("Hi!");
    });

    test("should replace existing message with same message_id (deduplication)", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // First, stream_started adds a placeholder with message_id
      const streamStartEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "stream_started",
        message_id: "msg-123",
      };
      state = chatReducer(state, applyChatEvent(streamStartEvent));

      // Add some streaming content
      const deltaEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "3",
        type: "stream_delta",
        message_id: "msg-123",
        ops: [{ op: "append_content", text: "Streaming content..." }],
      };
      state = chatReducer(state, applyChatEvent(deltaEvent));

      // Now message_added comes with the same message_id - should REPLACE, not duplicate
      const addEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "4",
        type: "message_added",
        message: {
          role: "assistant",
          content: "Final complete content",
          message_id: "msg-123",
        },
        index: 1,
      };

      state = chatReducer(state, applyChatEvent(addEvent));
      const runtime = state.threads[chatId]!;

      // Should still have only 2 messages (user + assistant), not 3
      expect(runtime.thread.messages).toHaveLength(2);
      // Content should be the final version, not streaming version
      expect(runtime.thread.messages[1].content).toBe("Final complete content");
    });

    test("should preserve server fields and update seq when replacing assistant message", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "stream_started",
          message_id: "msg-assistant-1",
        }),
      );

      const deltaOps: DeltaOp[] = [
        {
          op: "set_tool_calls",
          tool_calls: [
            { id: "call-1", function: { name: "web", arguments: "{}" } },
          ],
        },
        {
          op: "add_server_content_block",
          block: { type: "text", text: "server block" },
        },
        {
          op: "merge_extra",
          extra: { provider_request_id: "req-42" },
        },
        {
          op: "append_reasoning",
          text: "stream reasoning",
        },
      ];

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "stream_delta",
          message_id: "msg-assistant-1",
          ops: deltaOps,
        }),
      );

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "4",
          type: "message_added",
          message: {
            role: "assistant",
            content: "Final",
            message_id: "msg-assistant-1",
          },
          index: 1,
        }),
      );

      const runtime = state.threads[chatId]!;
      const assistant = runtime.thread.messages[1];
      if (assistant.role !== "assistant") {
        throw new Error("Expected assistant message");
      }
      expect(assistant.tool_calls).toHaveLength(1);
      expect(assistant.server_content_blocks).toHaveLength(1);
      expect(assistant.extra).toEqual({ provider_request_id: "req-42" });
      expect(assistant.reasoning_content).toBe("stream reasoning");
      expect(runtime.last_applied_seq).toBe("4");

      const replayed = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "4",
          type: "message_added",
          message: {
            role: "assistant",
            content: "Should be ignored",
            message_id: "msg-assistant-1",
          },
          index: 1,
        }),
      );

      const replayedAssistant = replayed.threads[chatId]!.thread.messages[1];
      expect(replayedAssistant.content).toBe("Final");
    });

    test("should clamp negative message_added index to start", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "Existing-1", message_id: "m1" },
          { role: "assistant", content: "Existing-2", message_id: "m2" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "message_added",
          message: {
            role: "user",
            content: "Inserted at start",
            message_id: "m-new",
          },
          index: -5,
        }),
      );

      const runtime = state.threads[chatId]!;
      expect(runtime.thread.messages[0].content).toBe("Inserted at start");
      expect(runtime.thread.messages).toHaveLength(3);
    });
  });

  describe("applyChatEvent - pause_required", () => {
    test("should set pause state and reasons", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const pauseEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "pause_required",
        reasons: [
          {
            type: "confirmation",
            tool_name: "shell",
            command: "shell rm -rf /",
            rule: "dangerous_command",
            tool_call_id: "call_123",
            integr_config_path: null,
          },
        ],
      };

      state = chatReducer(state, applyChatEvent(pauseEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.confirmation.pause).toBe(true);
      expect(runtime.confirmation.pause_reasons).toHaveLength(1);
      expect(runtime.confirmation.pause_reasons[0].tool_call_id).toBe(
        "call_123",
      );
      // Note: streaming state is controlled by sidebar SSE session_state updates
    });
  });

  describe("applyChatEvent - message_updated", () => {
    test("should update message content by message_id", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "Original", message_id: "msg-user-1" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const updateEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "message_updated",
        message_id: "msg-user-1",
        message: {
          role: "user",
          content: "Updated content",
          message_id: "msg-user-1",
        },
      };

      state = chatReducer(state, applyChatEvent(updateEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(1);
      expect(runtime.thread.messages[0].content).toBe("Updated content");
    });

    test("should not affect other messages when updating", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "First", message_id: "msg-1" },
          { role: "assistant", content: "Response", message_id: "msg-2" },
          { role: "user", content: "Second", message_id: "msg-3" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const updateEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "message_updated",
        message_id: "msg-2",
        message: {
          role: "assistant",
          content: "Updated response",
          message_id: "msg-2",
        },
      };

      state = chatReducer(state, applyChatEvent(updateEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(3);
      expect(runtime.thread.messages[0].content).toBe("First");
      expect(runtime.thread.messages[1].content).toBe("Updated response");
      expect(runtime.thread.messages[2].content).toBe("Second");
    });
  });

  describe("applyChatEvent - message_removed", () => {
    test("should remove message by message_id", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "Hello", message_id: "msg-1" },
          { role: "assistant", content: "Hi", message_id: "msg-2" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const removeEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "message_removed",
        message_id: "msg-2",
      };

      state = chatReducer(state, applyChatEvent(removeEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(1);
      expect(runtime.thread.messages[0].content).toBe("Hello");
    });

    test("should handle removing non-existent message gracefully", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello", message_id: "msg-1" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const removeEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "message_removed",
        message_id: "non-existent-id",
      };

      state = chatReducer(state, applyChatEvent(removeEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(1);
    });
  });

  describe("applyChatEvent - messages_truncated", () => {
    test("should truncate messages from index", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "First", message_id: "msg-1" },
          { role: "assistant", content: "Response 1", message_id: "msg-2" },
          { role: "user", content: "Second", message_id: "msg-3" },
          { role: "assistant", content: "Response 2", message_id: "msg-4" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const truncateEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "messages_truncated",
        from_index: 2,
      };

      state = chatReducer(state, applyChatEvent(truncateEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(2);
      expect(runtime.thread.messages[0].content).toBe("First");
      expect(runtime.thread.messages[1].content).toBe("Response 1");
    });

    test("should handle truncate from index 0", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "Hello", message_id: "msg-1" },
          { role: "assistant", content: "Hi", message_id: "msg-2" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const truncateEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "messages_truncated",
        from_index: 0,
      };

      state = chatReducer(state, applyChatEvent(truncateEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.messages).toHaveLength(0);
    });

    test("should clamp negative truncate index to 0", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "A", message_id: "m1" },
          { role: "assistant", content: "B", message_id: "m2" },
        ],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "messages_truncated",
          from_index: -1,
        }),
      );

      const runtime = state.threads[chatId]!;
      expect(runtime.thread.messages).toHaveLength(0);
    });
  });

  describe("applyChatEvent - thread_updated", () => {
    test("should update thread params", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
          title: "Test",
          model: "gpt-3.5",
          mode: "NO_TOOLS",
          tool_use: "quick",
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
        messages: [],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const updateEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "2",
        type: "thread_updated",
        model: "gpt-4",
        mode: "agent",
        boost_reasoning: true,
      };

      state = chatReducer(state, applyChatEvent(updateEvent));
      const runtime = state.threads[chatId]!;

      expect(runtime.thread.model).toBe("gpt-4");
      expect(runtime.thread.mode).toBe("agent");
      expect(runtime.thread.boost_reasoning).toBe(true);
    });
  });

  describe("Event sequence handling", () => {
    test("should ignore events for unknown chat_id", () => {
      const event: ChatEventEnvelope = {
        chat_id: "unknown-chat-id",
        seq: "1",
        type: "stream_started",
        message_id: "msg-1",
      };

      const result = chatReducer(initialState, applyChatEvent(event));

      expect(result.threads["unknown-chat-id"]).toBeUndefined();
    });

    test("should process events in sequence", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hi" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      const events: ChatEventEnvelope[] = [
        {
          chat_id: chatId,
          seq: "2",
          type: "stream_started",
          message_id: "msg-1",
        },
        {
          chat_id: chatId,
          seq: "3",
          type: "stream_delta",
          message_id: "msg-1",
          ops: [{ op: "append_content", text: "Hello!" }],
        },
        {
          chat_id: chatId,
          seq: "4",
          type: "stream_finished",
          message_id: "msg-1",
          finish_reason: "stop",
        },
      ];

      for (const event of events) {
        state = chatReducer(state, applyChatEvent(event));
      }

      const runtime = state.threads[chatId]!;
      expect(runtime.streaming).toBe(false);
      expect(runtime.waiting_for_response).toBe(false);
      expect(runtime.thread.messages).toHaveLength(2);
      expect(runtime.thread.messages[1].content).toBe("Hello!");
    });
  });

  describe("applyChatEvent - ack and ide_tool_required seq guards", () => {
    test("ack should advance last_applied_seq", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "5",
          type: "ack",
          client_request_id: "req-1",
          accepted: true,
          result: null,
        }),
      );

      const runtime = state.threads[chatId]!;
      expect(runtime.last_applied_seq).toBe("5");
    });

    test("ack should reject replayed seq", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // Advance to seq 5 via ack
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "5",
          type: "ack",
          client_request_id: "req-1",
          accepted: true,
          result: null,
        }),
      );

      // Replay old ack at seq 3 - should be ignored
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "ack",
          client_request_id: "req-2",
          accepted: true,
          result: null,
        }),
      );

      expect(state.threads[chatId]!.last_applied_seq).toBe("5");
    });

    test("ack then old message_added should be rejected", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello", message_id: "m1" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // ack advances watermark to seq 5
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "5",
          type: "ack",
          client_request_id: "req-1",
          accepted: true,
          result: null,
        }),
      );

      // Old message_added at seq 4 should be rejected
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "4",
          type: "message_added",
          message: {
            role: "assistant",
            content: "Should be rejected",
            message_id: "m-stale",
          },
          index: 1,
        }),
      );

      expect(state.threads[chatId]!.thread.messages).toHaveLength(1);
    });

    test("ide_tool_required should advance last_applied_seq with guard", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      // Advance to seq 7
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "7",
          type: "ide_tool_required",
          tool_call_id: "tc-1",
          tool_name: "shell",
          args: "{}",
        }),
      );
      expect(state.threads[chatId]!.last_applied_seq).toBe("7");

      // Replay old seq 3 should be ignored
      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "ide_tool_required",
          tool_call_id: "tc-2",
          tool_name: "shell",
          args: "{}",
        }),
      );
      expect(state.threads[chatId]!.last_applied_seq).toBe("7");
    });
  });

  describe("message_index_by_id - prototype pollution protection", () => {
    test("should safely handle __proto__ as message_id", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          queued_items: [],
        },
        background_agents: [],
        messages: [
          { role: "user", content: "Test", message_id: "__proto__" },
          { role: "assistant", content: "Reply", message_id: "constructor" },
        ],
      };

      const state = chatReducer(initialState, applyChatEvent(snapshotEvent));
      const runtime = state.threads[chatId]!;

      // Messages should be stored correctly
      expect(runtime.thread.messages).toHaveLength(2);
      expect(runtime.thread.messages[0].content).toBe("Test");
      expect(runtime.thread.messages[1].content).toBe("Reply");

      // Index should work without polluting Object prototype
      expect(runtime.message_index_by_id).toBeDefined();
      const emptyObj = {};
      // Verify Object.prototype was not polluted
      expect(Object.getPrototypeOf(emptyObj)).toBe(Object.prototype);
      expect(emptyObj.constructor).toBe(Object);

      // Can update message with __proto__ id without crash
      const updateState = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "message_updated",
          message_id: "__proto__",
          message: {
            role: "user",
            content: "Updated",
            message_id: "__proto__",
          },
        }),
      );
      expect(updateState.threads[chatId]!.thread.messages[0].content).toBe(
        "Updated",
      );
    });
  });

  describe("isStreaming flag transitions", () => {
    test("stream_finished should clear streaming flag", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));
      expect(state.threads[chatId]!.streaming).toBe(true);

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "stream_started",
          message_id: "msg-1",
        }),
      );
      expect(state.threads[chatId]!.streaming).toBe(true);

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "stream_delta",
          message_id: "msg-1",
          ops: [{ op: "append_content", text: "content" }],
        }),
      );
      expect(state.threads[chatId]!.streaming).toBe(true);

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "4",
          type: "stream_finished",
          message_id: "msg-1",
          finish_reason: "stop",
        }),
      );
      expect(state.threads[chatId]!.streaming).toBe(false);
      expect(state.threads[chatId]!.waiting_for_response).toBe(false);
    });

    test("stream_finished with tool_calls should keep waiting_for_response", () => {
      const snapshotEvent: ChatEventEnvelope = {
        chat_id: chatId,
        seq: "1",
        type: "snapshot",
        thread: {
          id: chatId,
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
          state: "generating",
          paused: false,
          error: null,
          queue_size: 0,
          pause_reasons: [],
          queued_items: [],
        },
        background_agents: [],
        messages: [{ role: "user", content: "Hello" }],
      };

      let state = chatReducer(initialState, applyChatEvent(snapshotEvent));

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "2",
          type: "stream_started",
          message_id: "msg-1",
        }),
      );

      state = chatReducer(
        state,
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "stream_finished",
          message_id: "msg-1",
          finish_reason: "tool_calls",
        }),
      );

      const runtime = state.threads[chatId]!;
      expect(runtime.streaming).toBe(false);
      // tool_calls finish reason means tools are about to execute
      expect(runtime.session_state).toBe("executing_tools");
    });
  });
});

describe("Model Priority Order", () => {
  test("newChatAction should use empty string when no localStorage or previous model", () => {
    const emptyState = chatReducer(undefined, { type: "@@INIT" });
    const newState = chatReducer(emptyState, newChatAction(undefined));
    const chatId = newState.current_thread_id;

    expect(newState.threads[chatId]!.thread.model).toBe("");
  });

  test("newChatAction respects payload title", () => {
    const emptyState = chatReducer(undefined, { type: "@@INIT" });
    const newState = chatReducer(
      emptyState,
      newChatAction({ title: "Custom Title" }),
    );
    const chatId = newState.current_thread_id;

    expect(newState.threads[chatId]!.thread.title).toBe("Custom Title");
  });
});
