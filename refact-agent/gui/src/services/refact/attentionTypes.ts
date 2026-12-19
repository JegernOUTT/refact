export const attentionStates = [
  "waiting",
  "answered",
  "defaulted",
  "rejected",
  "cancelled",
  "withdrawn",
  "expired",
] as const;
export type AttentionState = (typeof attentionStates)[number];

export const attentionPriorities = ["low", "normal", "blocking"] as const;
export type AttentionPriority = (typeof attentionPriorities)[number];

/**
 * A live prompt the engine delivered a waiting question to: the chat and the
 * native pending question set it can be answered in. Only the operator queue
 * reports these, and only while the question is still waiting.
 */
export type AttentionDelivery = {
  chat_id: string;
  tool_call_id: string;
  question_id: string;
  asked_at_ms: number;
};

export type AttentionEntry = {
  question_id: string;
  text: string;
  kind: string;
  priority: AttentionPriority;
  state: AttentionState;
  rank: number;
  rank_reason: string;
  blocked_runs: number;
  waiters: string[];
  asked_by: string;
  merged_waiters: string[];
  presented: boolean;
  irreversible: boolean;
  default_answer?: string | null;
  default_used?: string | null;
  project: string;
  asked_at_ms: number;
  settled_at_ms?: number | null;
  /**
   * Undefined when the engine does not report routes at all; an empty list
   * when it does but no live prompt holds the question.
   */
  deliveries?: AttentionDelivery[];
};

export type AttentionQueue = {
  waiting: AttentionEntry[];
  settled: AttentionEntry[];
  outstanding: number;
  cap: number;
  batch_window_ms: number;
  default_timeout_secs: number;
  silent_defaults: number;
  generated_at_ms: number;
};

const object = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const strings = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((entry) => typeof entry === "string");
const integer = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const optionalString = (value: unknown): value is string | null | undefined =>
  value === undefined || value === null || typeof value === "string";
const nonempty = (value: unknown): value is string =>
  typeof value === "string" && value.trim().length > 0;

export function isAttentionDelivery(
  value: unknown,
): value is AttentionDelivery {
  return (
    object(value) &&
    nonempty(value.chat_id) &&
    nonempty(value.tool_call_id) &&
    nonempty(value.question_id) &&
    integer(value.asked_at_ms)
  );
}

export function isAttentionEntry(value: unknown): value is AttentionEntry {
  return (
    object(value) &&
    typeof value.question_id === "string" &&
    typeof value.text === "string" &&
    typeof value.kind === "string" &&
    attentionPriorities.some((priority) => priority === value.priority) &&
    attentionStates.some((state) => state === value.state) &&
    integer(value.rank) &&
    typeof value.rank_reason === "string" &&
    integer(value.blocked_runs) &&
    strings(value.waiters) &&
    typeof value.asked_by === "string" &&
    strings(value.merged_waiters) &&
    !value.merged_waiters.includes(value.asked_by) &&
    typeof value.presented === "boolean" &&
    typeof value.irreversible === "boolean" &&
    optionalString(value.default_answer) &&
    optionalString(value.default_used) &&
    typeof value.project === "string" &&
    integer(value.asked_at_ms) &&
    (value.settled_at_ms === undefined ||
      value.settled_at_ms === null ||
      integer(value.settled_at_ms)) &&
    (value.deliveries === undefined ||
      value.deliveries === null ||
      (Array.isArray(value.deliveries) &&
        value.deliveries.every(isAttentionDelivery)))
  );
}

export function parseAttentionQueue(value: unknown): AttentionQueue | null {
  if (
    !object(value) ||
    !Array.isArray(value.waiting) ||
    !value.waiting.every(isAttentionEntry) ||
    !Array.isArray(value.settled) ||
    !value.settled.every(isAttentionEntry) ||
    !integer(value.outstanding) ||
    !integer(value.cap) ||
    !integer(value.batch_window_ms) ||
    !integer(value.default_timeout_secs) ||
    !integer(value.silent_defaults) ||
    !integer(value.generated_at_ms)
  )
    return null;
  // A question reported as defaulted without naming the default it applied
  // would be exactly the silent default this surface exists to prevent.
  if (
    value.settled.some(
      (entry) =>
        entry.state === "defaulted" && typeof entry.default_used !== "string",
    )
  )
    return null;
  const normalize = (entry: AttentionEntry): AttentionEntry => ({
    ...entry,
    default_answer: entry.default_answer ?? undefined,
    default_used: entry.default_used ?? undefined,
    settled_at_ms: entry.settled_at_ms ?? undefined,
    deliveries: entry.deliveries ?? undefined,
  });
  // A settled question has no prompt left to open: whatever route a snapshot
  // names for it is dropped rather than offered.
  const settle = (entry: AttentionEntry): AttentionEntry => {
    const normalized = normalize(entry);
    return normalized.deliveries === undefined
      ? normalized
      : { ...normalized, deliveries: [] };
  };
  return {
    ...(value as AttentionQueue),
    waiting: value.waiting.map(normalize),
    settled: value.settled.map(settle),
  };
}

/** Waiting questions in the engine's rank order, ties kept stable. */
export function rankedWaiting(queue: AttentionQueue): AttentionEntry[] {
  return queue.waiting
    .map((entry, index) => ({ entry, index }))
    .sort(
      (left, right) =>
        left.entry.rank - right.entry.rank || left.index - right.index,
    )
    .map(({ entry }) => entry);
}

/** Approvals and permission escalations: decisions, not plain questions. */
export function isApprovalKind(kind: string): boolean {
  return kind === "plan_approval" || kind === "permission_escalation";
}

/**
 * When a waiting question will settle into its default if nobody answers.
 * Only a question carrying a default ever times out into one.
 */
export function defaultDeadlineMs(
  entry: AttentionEntry,
  queue: Pick<AttentionQueue, "default_timeout_secs">,
): number | undefined {
  if (entry.default_answer === undefined || entry.default_answer === null)
    return undefined;
  return entry.asked_at_ms + queue.default_timeout_secs * 1_000;
}

/** Settled questions nobody consented to: a default was applied instead. */
export function silentDefaults(queue: AttentionQueue): AttentionEntry[] {
  return queue.settled.filter((entry) => entry.state === "defaulted");
}

export function isSaturated(queue: AttentionQueue): boolean {
  return queue.outstanding >= queue.cap;
}
