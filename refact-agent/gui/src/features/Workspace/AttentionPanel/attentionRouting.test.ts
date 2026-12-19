import { afterEach, describe, expect, it, vi } from "vitest";
import {
  PENDING_QUESTION_ANCHOR,
  PENDING_QUESTION_ASKED_AT,
  PENDING_QUESTION_CHAT,
  cancelPromptReveal,
  followPromptRoute,
  isLinkableChat,
  promptStateInChat,
  resolvePromptRoutes,
  revealPendingPrompt,
} from "./attentionRouting";
import type {
  AttentionDelivery,
  AttentionEntry,
} from "../../../services/refact/attentionTypes";
import { parseAttentionQueue } from "../../../services/refact/attentionTypes";
import type { PendingQuestionSet } from "../../../services/refact/types";

const delivery: AttentionDelivery = {
  chat_id: "chat-a",
  tool_call_id: "call-1",
  question_id: "ship",
  asked_at_ms: 1_000,
};

const entry = (overrides: Partial<AttentionEntry> = {}): AttentionEntry => ({
  question_id: "q1",
  text: "Ship it?",
  kind: "user_input",
  priority: "normal",
  state: "waiting",
  rank: 1,
  rank_reason: "1 run blocked · normal priority",
  blocked_runs: 1,
  waiters: ["chat-a:call-1"],
  asked_by: "chat-a:call-1",
  merged_waiters: [],
  presented: true,
  irreversible: false,
  project: "/project",
  asked_at_ms: 1_000,
  deliveries: [delivery],
  ...overrides,
});

const set = (overrides: Partial<PendingQuestionSet>): PendingQuestionSet => ({
  tool_call_id: "call-1",
  asked_at_ms: 1_000,
  status: "pending",
  questions: [{ id: "ship", type: "yes_no", text: "Ship it?" }],
  ...overrides,
});

function card(attributes: Record<string, string>) {
  const element = document.createElement("div");
  for (const [name, value] of Object.entries(attributes))
    element.setAttribute(name, value);
  const button = document.createElement("button");
  button.textContent = "Answer";
  element.append(button);
  const scroll = vi.fn();
  element.scrollIntoView = scroll;
  document.body.append(element);
  return { element, button, scroll };
}

afterEach(() => {
  cancelPromptReveal();
  document.body.innerHTML = "";
  vi.useRealTimers();
});

describe("attention routing", () => {
  it("accepts only chat ids the internal link parser accepts", () => {
    expect(isLinkableChat("c0ffee-12_ab")).toBe(true);
    expect(isLinkableChat("../escape")).toBe(false);
    expect(isLinkableChat("a/b")).toBe(false);
    expect(isLinkableChat("")).toBe(false);
  });

  it("reads a prompt as pending only when the same ask is pending in the chat", () => {
    expect(promptStateInChat(undefined, delivery)).toBe("not_loaded");
    expect(promptStateInChat([set({})], delivery)).toBe("pending");
    expect(promptStateInChat([set({ status: "answered" })], delivery)).toBe(
      "settled",
    );
    expect(promptStateInChat([set({ status: "cancelled" })], delivery)).toBe(
      "settled",
    );
    // A re-ask of the same tool call is a different prompt.
    expect(promptStateInChat([set({ asked_at_ms: 2_000 })], delivery)).toBe(
      "not_loaded",
    );
  });

  it("offers only engine-reported routes for waiting questions", () => {
    const pending = () => "pending" as const;
    expect(
      resolvePromptRoutes(entry(), { canOpenChat: true, promptState: pending }),
    ).toEqual({ routes: [{ delivery }] });
    expect(
      resolvePromptRoutes(entry({ state: "answered" }), {
        canOpenChat: true,
        promptState: pending,
      }).routes,
    ).toEqual([]);
    expect(
      resolvePromptRoutes(entry({ deliveries: undefined }), {
        canOpenChat: true,
        promptState: pending,
      }).unavailable,
    ).toMatch(/does not report which chat/);
    expect(
      resolvePromptRoutes(entry({ deliveries: [] }), {
        canOpenChat: true,
        promptState: pending,
      }).unavailable,
    ).toMatch(/No chat prompt holds this question/);
    expect(
      resolvePromptRoutes(entry(), {
        canOpenChat: false,
        promptState: pending,
      }).unavailable,
    ).toBe("Chats cannot be opened from this view.");
    expect(
      resolvePromptRoutes(entry(), {
        canOpenChat: true,
        promptState: () => "settled",
      }).routes[0].disabledReason,
    ).toMatch(/Already settled in that chat/);
  });

  it("drops routes a snapshot names for settled questions while parsing", () => {
    const queue = parseAttentionQueue({
      waiting: [],
      settled: [
        {
          ...entry({ state: "answered", rank: 0 }),
          settled_at_ms: 2_000,
        },
      ],
      outstanding: 0,
      cap: 8,
      batch_window_ms: 1_000,
      default_timeout_secs: 60,
      silent_defaults: 0,
      generated_at_ms: 3_000,
    });
    expect(queue?.settled[0].deliveries).toEqual([]);
  });

  it("reveals only the card matching chat, tool call and ask", () => {
    const otherChat = card({
      [PENDING_QUESTION_CHAT]: "chat-b",
      [PENDING_QUESTION_ANCHOR]: "call-1",
      [PENDING_QUESTION_ASKED_AT]: "1000",
    });
    const missingChat = card({
      [PENDING_QUESTION_ANCHOR]: "call-1",
      [PENDING_QUESTION_ASKED_AT]: "1000",
    });
    expect(revealPendingPrompt(delivery)).toBe(false);
    const hidden = card({
      [PENDING_QUESTION_CHAT]: "chat-a",
      [PENDING_QUESTION_ANCHOR]: "call-1",
      [PENDING_QUESTION_ASKED_AT]: "1000",
    });
    hidden.element.setAttribute("inert", "");
    expect(revealPendingPrompt(delivery)).toBe(false);
    const live = card({
      [PENDING_QUESTION_CHAT]: "chat-a",
      [PENDING_QUESTION_ANCHOR]: "call-1",
      [PENDING_QUESTION_ASKED_AT]: "1000",
    });
    expect(revealPendingPrompt(delivery)).toBe(true);
    expect(live.scroll).toHaveBeenCalledTimes(1);
    expect(live.button).toHaveFocus();
    for (const other of [otherChat, missingChat, hidden])
      expect(other.scroll).not.toHaveBeenCalled();
  });

  it("keeps looking while the chat opens and stops when a newer request arrives", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const first = followPromptRoute(delivery, { attempts: 5, intervalMs: 10 });
    const second = followPromptRoute(
      { ...delivery, chat_id: "chat-b" },
      { attempts: 5, intervalMs: 10 },
    );
    await expect(first).resolves.toBe(false);
    card({
      [PENDING_QUESTION_CHAT]: "chat-b",
      [PENDING_QUESTION_ANCHOR]: "call-1",
      [PENDING_QUESTION_ASKED_AT]: "1000",
    });
    await vi.advanceTimersByTimeAsync(10);
    await expect(second).resolves.toBe(true);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("gives up after its attempts and leaves no timer behind", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const result = followPromptRoute(delivery, { attempts: 3, intervalMs: 10 });
    await vi.advanceTimersByTimeAsync(30);
    await expect(result).resolves.toBe(false);
    expect(vi.getTimerCount()).toBe(0);
  });
});
