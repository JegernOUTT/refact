import { parseRefactLink } from "../../../contexts/internalLinkUtils";
import type {
  AttentionDelivery,
  AttentionEntry,
} from "../../../services/refact/attentionTypes";
import type { PendingQuestionSet } from "../../../services/refact/types";

/**
 * Attributes the chat transcript puts on the root of a native pending question
 * card: the chat id, the set's tool call id and its `asked_at_ms`. A route is
 * revealed only through all three, never by matching text.
 */
export const PENDING_QUESTION_CHAT = "data-pending-question-chat-id";
export const PENDING_QUESTION_ANCHOR = "data-pending-question-tool-call-id";
export const PENDING_QUESTION_ASKED_AT = "data-pending-question-asked-at";

export type PromptRoute = {
  delivery: AttentionDelivery;
  /** Why this prompt cannot be opened from here; undefined when it can. */
  disabledReason?: string;
};

export type EntryRouting = {
  routes: PromptRoute[];
  /** Why no prompt can be opened at all; undefined when some route exists. */
  unavailable?: string;
};

/** True when the chat id survives the same link parser navigation uses. */
export function isLinkableChat(chatId: string): boolean {
  const link = parseRefactLink(`refact://chat/${chatId}`);
  return link?.type === "chat" && link.id === chatId;
}

/** What a loaded chat reports about a delivered prompt. */
export type PromptState = "pending" | "settled" | "not_loaded";

export function promptStateInChat(
  sets: readonly PendingQuestionSet[] | undefined,
  delivery: AttentionDelivery,
): PromptState {
  const set = sets?.find(
    (candidate) =>
      candidate.tool_call_id === delivery.tool_call_id &&
      candidate.asked_at_ms === delivery.asked_at_ms,
  );
  if (!set) return "not_loaded";
  return set.status === "pending" ? "pending" : "settled";
}

/**
 * The prompts an operator may open for one queue entry. Only routes the engine
 * reported are offered: no chat is ever guessed from a waiter name or from the
 * question text, and a settled question offers nothing.
 */
export function resolvePromptRoutes(
  entry: AttentionEntry,
  {
    canOpenChat,
    promptState,
  }: {
    canOpenChat: boolean;
    promptState: (delivery: AttentionDelivery) => PromptState;
  },
): EntryRouting {
  if (entry.state !== "waiting")
    return {
      routes: [],
      unavailable: "This question is settled; there is no prompt to open.",
    };
  if (!canOpenChat)
    return {
      routes: [],
      unavailable: "Chats cannot be opened from this view.",
    };
  if (entry.deliveries === undefined)
    return {
      routes: [],
      unavailable:
        "This engine does not report which chat holds this question, so it cannot be opened from here.",
    };
  if (entry.deliveries.length === 0)
    return {
      routes: [],
      unavailable:
        "No chat prompt holds this question, so there is nothing to open. It is answered where it was asked.",
    };
  return {
    routes: entry.deliveries.map((delivery) => {
      if (!isLinkableChat(delivery.chat_id))
        return {
          delivery,
          disabledReason: "This chat id cannot be opened as a link.",
        };
      if (promptState(delivery) === "settled")
        return {
          delivery,
          disabledReason:
            "Already settled in that chat. The queue updates once the engine confirms it.",
        };
      return { delivery };
    }),
  };
}

/**
 * The card for exactly this delivery: same chat, same tool call, same ask.
 * All three must match, so a split view holding several chats never reveals
 * another chat's card, and an older ask of the same tool call is never taken
 * for the live one.
 */
function findPrompt(delivery: AttentionDelivery): HTMLElement | undefined {
  return Array.from(
    document.querySelectorAll<HTMLElement>(`[${PENDING_QUESTION_ANCHOR}]`),
  ).find(
    (element) =>
      element.getAttribute(PENDING_QUESTION_CHAT) === delivery.chat_id &&
      element.getAttribute(PENDING_QUESTION_ANCHOR) === delivery.tool_call_id &&
      element.getAttribute(PENDING_QUESTION_ASKED_AT) ===
        String(delivery.asked_at_ms) &&
      !element.closest("[inert]"),
  );
}

const FOCUSABLE =
  "input:not([disabled]), textarea:not([disabled]), select:not([disabled]), button:not([disabled]), [tabindex]:not([tabindex='-1'])";

/** Scroll the matching pending question card into view and focus its first control. */
export function revealPendingPrompt(delivery: AttentionDelivery): boolean {
  const prompt = findPrompt(delivery);
  if (!prompt) return false;
  const reduced =
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (typeof prompt.scrollIntoView === "function")
    prompt.scrollIntoView({
      block: "center",
      behavior: reduced ? "instant" : "smooth",
    });
  const control = prompt.matches(FOCUSABLE)
    ? prompt
    : prompt.querySelector<HTMLElement>(FOCUSABLE);
  control?.focus({ preventScroll: true });
  return true;
}

export const PROMPT_REVEAL_ATTEMPTS = 60;
export const PROMPT_REVEAL_INTERVAL_MS = 150;

let activeReveal: { cancel: () => void } | null = null;

/**
 * Keep looking for the prompt while the chat opens. Lives outside any
 * component because opening a chat may close the dock that asked for it. A
 * newer request cancels an older one. Resolves true once the card was shown,
 * false when it never appeared or was superseded.
 */
export function followPromptRoute(
  delivery: AttentionDelivery,
  {
    attempts = PROMPT_REVEAL_ATTEMPTS,
    intervalMs = PROMPT_REVEAL_INTERVAL_MS,
  }: { attempts?: number; intervalMs?: number } = {},
): Promise<boolean> {
  activeReveal?.cancel();
  return new Promise((resolve) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let left = attempts;
    let done = false;
    const handle = {
      cancel: () => finish(false),
    };
    function finish(found: boolean) {
      if (done) return;
      done = true;
      if (timer !== undefined) clearTimeout(timer);
      if (activeReveal === handle) activeReveal = null;
      resolve(found);
    }
    function attempt() {
      if (done) return;
      if (revealPendingPrompt(delivery)) {
        finish(true);
        return;
      }
      if (left <= 0) {
        finish(false);
        return;
      }
      left -= 1;
      timer = setTimeout(attempt, intervalMs);
    }
    activeReveal = handle;
    attempt();
  });
}

/** Stop looking for a prompt; for tests and identity changes. */
export function cancelPromptReveal() {
  activeReveal?.cancel();
}
