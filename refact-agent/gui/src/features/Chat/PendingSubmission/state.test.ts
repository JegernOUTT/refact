import { describe, expect, it } from "vitest";
import { setUpStore } from "../../../app/store";
import { createDefaultChatState } from "../../../utils/test-utils";
import { setCurrentProjectInfo } from "../currentProject";
import {
  applyChatEvent,
  observeSubmissionReceipt,
  createChatWithId,
  removeChatFromCache,
  requestSseRefresh,
} from "../Thread/actions";
import {
  beginPendingSubmission,
  pendingSubmissionScope,
  selectPendingSubmissionIdentity,
} from "./state";

function fixture() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].settings_last_observed_revision =
    "12345678123442348223123456789abc.0000000000000000";
  const store = setUpStore({ chat });
  const pending = beginPendingSubmission(store, chatId, {
    text: "original project prompt",
    imageCount: 0,
  });
  pending.sending();
  return { store, chatId, pending };
}

describe("pending submission authority", () => {
  it("adopts a first worker identity without retiring, and survives reconnects and feed resets", () => {
    const { store, chatId, pending } = fixture();
    const worker = "12345678-1234-4234-8234-123456789abc";
    const snapshot = (seq: string, engineInstanceId?: string) =>
      store.dispatch(
        applyChatEvent({
          type: "snapshot",
          chat_id: chatId,
          seq,
          engine_instance_id: engineInstanceId,
          thread: {
            id: chatId,
            title: "",
            model: "",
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
          messages: [],
          background_agents: [],
        }),
      );
    const scope = pendingSubmissionScope(store, chatId);
    snapshot("8", worker);
    store.dispatch(requestSseRefresh({ chatId }));
    expect(pending.isCurrentConnection()).toBe(true);
    snapshot("9", worker);
    snapshot("12");
    expect(
      selectPendingSubmissionIdentity(store.getState(), chatId),
    ).toMatchObject({
      engineInstanceId: worker,
    });
    expect(pendingSubmissionScope(store, chatId)).toBe(scope);
    expect(pending.isCurrentConnection()).toBe(true);
    pending.accepted();
    expect(scope.getSnapshot()).toEqual([
      expect.objectContaining({ id: pending.id, phase: "queued" }),
    ]);
    snapshot("0", "87654321-4321-4321-8321-cba987654321");
    expect(pending.isCurrentConnection()).toBe(false);
    pending.accepted();
    pending.release();
    const unknown = [
      {
        id: pending.id,
        phase: "unknown",
        text: "original project prompt",
        detail: expect.stringMatching(/engine restarted/i) as unknown,
      },
    ];
    expect(scope.getSnapshot()).toMatchObject(unknown);
    const currentScope = pendingSubmissionScope(store, chatId);
    expect(currentScope.getSnapshot()).toMatchObject(unknown);
    currentScope.dismiss(pending.id);
    expect(currentScope.getSnapshot()).toEqual([]);
  });

  it("does not revive a pending row when a same-endpoint project switch is reversed", () => {
    const { store, chatId, pending } = fixture();
    const original = store.getState().current_project;
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toHaveLength(1);
    store.dispatch(
      setCurrentProjectInfo({
        name: "different project",
        projectRoot: "/different",
      }),
    );
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toEqual([]);
    store.dispatch(setCurrentProjectInfo(original));
    pending.accepted();
    pending.release();
    expect(pending.isCurrentConnection()).toBe(false);
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toEqual([]);
  });

  it("fences a late successful HTTP result even after SSE removed the original pending row", () => {
    const { store, chatId, pending } = fixture();
    const incarnation = "12345678123442348223123456789abc";
    store.dispatch(
      applyChatEvent({
        type: "message_added",
        chat_id: chatId,
        seq: "1",
        index: 0,
        message: {
          role: "user",
          message_id: "saved-message",
          content: "original project prompt",
          extra: { client_message_id: pending.id },
        },
      }),
    );
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toMatchObject([
      { inTranscript: true },
    ]);
    store.dispatch(
      observeSubmissionReceipt({
        chatId,
        incarnation: "00000000000000000000000000000000",
        sequence: 5,
        receipt: {
          requestId: pending.id,
          state: "saved",
          messageId: "saved-message",
        },
      }),
    );
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toHaveLength(1);
    store.dispatch(
      observeSubmissionReceipt({
        chatId,
        incarnation,
        sequence: 1,
        receipt: {
          requestId: pending.id,
          state: "saved",
          messageId: "saved-message",
        },
      }),
    );
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toEqual([]);
    expect(pending.isCurrentConnection()).toBe(true);
    store.dispatch(removeChatFromCache({ id: chatId }));
    store.dispatch(createChatWithId({ id: chatId }));
    pending.accepted();
    pending.release();
    expect(pending.isCurrentConnection()).toBe(false);
    expect(pendingSubmissionScope(store, chatId).getSnapshot()).toEqual([]);
  });
});
