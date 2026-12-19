import {
  isApprovalKind,
  rankedWaiting,
  type AttentionEntry,
  type AttentionQueue,
} from "../../../services/refact/attentionTypes";

/**
 * What this device can do with desktop alerts. "unsupported" covers a missing
 * Notification API, an insecure page and hosts other than a browser tab.
 */
export type AlertPermission = "unsupported" | "default" | "granted" | "denied";

type NotificationScope = {
  Notification?: {
    permission?: string;
    requestPermission?: unknown;
  };
  isSecureContext?: boolean;
};

const currentScope = (): NotificationScope | undefined =>
  typeof window === "undefined"
    ? undefined
    : (window as unknown as NotificationScope);

/** Feature detection only: never prompts and never shows anything. */
export function alertPermission(
  host: string,
  scope: NotificationScope | undefined = currentScope(),
): AlertPermission {
  if (host !== "web" || !scope || scope.isSecureContext === false)
    return "unsupported";
  const api = scope.Notification;
  if (!api || typeof api.requestPermission !== "function") return "unsupported";
  const permission = api.permission;
  return permission === "granted" || permission === "denied"
    ? permission
    : "default";
}

/** A waiting decision, as this device remembers it. Re-asking makes it new. */
export const decisionKey = (entry: AttentionEntry) =>
  JSON.stringify([entry.question_id, entry.asked_at_ms]);

/** How many decisions one tab remembers before forgetting the oldest. */
export const SEEN_DECISIONS_LIMIT = 1_000;

export type Admission = {
  seen: Set<string>;
  /** Decisions nobody on this device has been shown or alerted about yet. */
  fresh: AttentionEntry[];
};

/**
 * Fold one snapshot into what this device has already accounted for.
 *
 * The first snapshot is only a baseline. After it, a waiting decision is
 * accounted for once the reader could see it (the tab was in the foreground)
 * or once it was reported as fresh. A question the engine still holds for its
 * next batch is not fresh until it is presented, so alerts never undercut
 * batching. Re-delivering decisions already accounted for (a refresh, a
 * refetch, a replayed snapshot) never makes them fresh again.
 */
export function admitSnapshot(
  seen: ReadonlySet<string> | undefined,
  queue: AttentionQueue,
  foreground: boolean,
): Admission {
  const waiting = rankedWaiting(queue);
  const next = new Set(seen);
  const fresh: AttentionEntry[] = [];
  for (const entry of waiting) {
    const key = decisionKey(entry);
    if (next.has(key)) continue;
    if (seen === undefined || foreground) next.add(key);
    else if (entry.presented) {
      next.add(key);
      fresh.push(entry);
    }
  }
  for (const key of next) {
    if (next.size <= SEEN_DECISIONS_LIMIT) break;
    next.delete(key);
  }
  return { seen: next, fresh };
}

const plural = (count: number, word: string) =>
  `${count} ${word}${count === 1 ? "" : "s"}`;

/**
 * The words of a desktop alert. They name only counts and the kind of
 * decision: never question text, agents, chats, projects or answers, because
 * an operating system notification can show on a locked or shared screen.
 */
export function alertCopy(entries: readonly AttentionEntry[]): {
  title: string;
  body: string;
} {
  const approvals = entries.filter((entry) => isApprovalKind(entry.kind));
  const count = entries.length;
  const including =
    approvals.length === 0
      ? ""
      : approvals.length === count
        ? count === 1
          ? " It is an approval."
          : " All are approvals."
        : ` ${plural(approvals.length, "approval")} included.`;
  return {
    title:
      count === 1
        ? "Refact: a new decision is waiting"
        : `Refact: ${count} new decisions are waiting`,
    body: `Open Attention to review.${including} Nothing is answered until you choose.`,
  };
}
