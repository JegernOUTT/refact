import {
  receiptRoute,
  type AgentRoute,
} from "../../ChatContent/AgentDialog/agentRoute";

const OUTCOMES = [
  "queued",
  "delivered",
  "duplicate",
  "no_live_session",
  "skipped",
  "excluded",
  "failed",
] as const;
const STEER_OUTCOMES = [
  ...OUTCOMES,
  "expired",
  "superseded",
  "sealed",
  "queued_interrupted",
  "unknown",
] as const;
type Outcome = (typeof STEER_OUTCOMES)[number];
const MESSAGE_OUTCOMES = [
  "queued",
  "delivered",
  "consumed",
  "duplicate",
  "expired",
  "superseded",
  "sealed",
  "followup_saved",
  "failed",
] as const;

export type CardReceipt = {
  card_id: string;
  route?: AgentRoute | null;
  title?: string;
  outcome: Outcome;
  reached: boolean;
  reason?: string | null;
};

export type BoardReceipt =
  | { kind: "agent_steer"; card: CardReceipt; prior_state?: string | null }
  | {
      kind: "task_broadcast";
      notified: number;
      total: number;
      cards: CardReceipt[];
    }
  | {
      kind: "agent_message";
      delivery_id: string;
      outcome: (typeof MESSAGE_OUTCOMES)[number];
      ttl_secs: number | null;
    };

function messageOutcomeLabel(
  outcome: Extract<BoardReceipt, { kind: "agent_message" }>["outcome"],
  ttl_secs: number | null,
): string {
  const ttl =
    ttl_secs === null ? "" : ` (expires after ${ttl_secs}s unless landed)`;
  switch (outcome) {
    case "queued":
      return `Message queued${ttl}`;
    case "delivered":
      return "Message landed at the recipient's boundary";
    case "consumed":
      return "Message consumed by the recipient";
    case "duplicate":
      return "Not queued: duplicate of an already-sent message";
    case "expired":
      return "Message expired before any boundary opened";
    case "superseded":
      return "Message superseded by a newer message with the same key";
    case "sealed":
      return "Not queued: the chat is sealed";
    case "followup_saved":
      return "Saved as a follow-up, not delivered";
    case "failed":
      return "Not queued: delivery failed before consumption";
  }
}

export function outcomeLabel(receipt: CardReceipt): string {
  switch (receipt.outcome) {
    case "queued":
      return "Queued for the agent";
    case "delivered":
      return "Delivered to the agent";
    case "duplicate":
      return "Not delivered: duplicate of an earlier message";
    case "expired":
      return "Not delivered: expired";
    case "superseded":
      return "Not delivered: superseded";
    case "sealed":
      return "Not delivered: chat sealed";
    case "queued_interrupted":
      return "Queued while interrupted, not delivered";
    case "unknown":
      return "Delivery unknown";
    case "no_live_session":
      return "Not delivered: no live agent session";
    case "excluded":
      return "Skipped: excluded by request";
    case "skipped":
      return "Not delivered: skipped";
    case "failed":
      return "Not delivered: failed";
  }
}

function cardReceipt(
  value: unknown,
  outcomes: readonly Outcome[],
): CardReceipt | null {
  if (typeof value !== "object" || value === null) return null;
  const row = value as Record<string, unknown>;
  const outcome = outcomes.find((candidate) => candidate === row.outcome);
  if (
    typeof row.card_id !== "string" ||
    row.card_id.trim() === "" ||
    outcome === undefined ||
    typeof row.reached !== "boolean" ||
    (row.title !== undefined && typeof row.title !== "string") ||
    (row.reason !== undefined &&
      row.reason !== null &&
      typeof row.reason !== "string")
  )
    return null;
  const consistent =
    row.reached === (outcome === "queued" || outcome === "delivered");
  if (!consistent) return null;
  return {
    card_id: row.card_id,
    route: receiptRoute(row),
    title: typeof row.title === "string" ? row.title : undefined,
    outcome,
    reached: row.reached,
    reason: typeof row.reason === "string" ? row.reason : null,
  };
}

export function boardReceipt(
  name: string | undefined,
  extra: Readonly<Record<string, unknown>> | undefined,
): BoardReceipt | null {
  if (
    !extra ||
    (extra.delivery_receipt !== undefined &&
      extra.delivery_receipts !== undefined)
  )
    return null;
  if (name === "agent_steer") {
    const raw = extra.delivery_receipt;
    if (typeof raw !== "object" || raw === null) return null;
    const row = raw as Record<string, unknown>;
    const card = cardReceipt(row, STEER_OUTCOMES);
    if (
      row.kind !== "agent_steer" ||
      card === null ||
      (row.prior_state != null && typeof row.prior_state !== "string")
    )
      return null;
    return {
      kind: "agent_steer",
      card,
      prior_state: typeof row.prior_state === "string" ? row.prior_state : null,
    };
  }
  if (name === "agent_message") {
    const raw = extra.delivery_receipt;
    if (typeof raw !== "object" || raw === null) return null;
    const row = raw as Record<string, unknown>;
    const outcome = MESSAGE_OUTCOMES.find(
      (candidate) => row.outcome === candidate,
    );
    const saved = outcome === "followup_saved";
    const accepted =
      saved ||
      outcome === "queued" ||
      outcome === "delivered" ||
      outcome === "consumed";
    if (
      row.kind !== "agent_message" ||
      typeof row.delivery_id !== "string" ||
      row.delivery_id.trim() === "" ||
      (saved && (row.followup_stored !== true || row.accepted !== true)) ||
      (!saved &&
        row.followup_stored !== undefined &&
        row.followup_stored !== false) ||
      (row.accepted !== undefined && row.accepted !== accepted) ||
      outcome === undefined ||
      !(
        row.ttl_secs === null ||
        row.ttl_secs === undefined ||
        (typeof row.ttl_secs === "number" &&
          Number.isSafeInteger(row.ttl_secs) &&
          row.ttl_secs >= 1)
      )
    )
      return null;
    return {
      kind: "agent_message",
      delivery_id: row.delivery_id,
      outcome,
      ttl_secs: typeof row.ttl_secs === "number" ? row.ttl_secs : null,
    };
  }
  if (name === "task_broadcast") {
    const raw = extra.delivery_receipts;
    if (typeof raw !== "object" || raw === null) return null;
    const row = raw as Record<string, unknown>;
    if (
      row.kind !== "task_broadcast" ||
      !Array.isArray(row.cards) ||
      typeof row.notified !== "number" ||
      typeof row.total !== "number" ||
      !Number.isSafeInteger(row.notified) ||
      !Number.isSafeInteger(row.total) ||
      row.notified < 0 ||
      row.total < row.notified
    )
      return null;
    if (row.cards.length !== row.total) return null;
    const cards: CardReceipt[] = [];
    const ids = new Set<string>();
    for (const value of row.cards) {
      const card = cardReceipt(value, OUTCOMES);
      if (!card || ids.has(card.card_id)) return null;
      ids.add(card.card_id);
      cards.push(card);
    }
    const reached = cards.filter((card) => card.reached).length;
    if (reached !== row.notified) return null;
    return {
      kind: "task_broadcast",
      notified: row.notified,
      total: row.total,
      cards,
    };
  }
  return null;
}

export function text(
  args: Readonly<Record<string, unknown>>,
  key: string,
): string | null {
  const value = args[key];
  return typeof value === "string" && value.trim() !== "" ? value.trim() : null;
}

export function isDeliveryTool(name: string): boolean {
  return (
    name === "agent_message" ||
    name === "agent_steer" ||
    name === "task_broadcast"
  );
}

export function deliveryBody(
  name: string,
  args: Readonly<Record<string, unknown>>,
): string | null {
  if (name === "agent_message") return text(args, "to") && text(args, "text");
  if (name === "agent_steer")
    return text(args, "card_id") && text(args, "message");
  return name === "task_broadcast" ? text(args, "message") : null;
}

export function recordedDelivery(
  name: string,
  args: Readonly<Record<string, unknown>>,
  extra: Readonly<Record<string, unknown>> | undefined,
) {
  const receipt = boardReceipt(name, extra);
  if (!receipt) return null;
  if (
    receipt.kind === "agent_steer" &&
    receipt.card.card_id !== text(args, "card_id")
  )
    return null;
  const body = deliveryBody(name, args);
  return body === null ? null : { receipt, body };
}

export function receiptLabel(board: BoardReceipt): string {
  switch (board.kind) {
    case "agent_steer":
      return outcomeLabel(board.card);
    case "task_broadcast":
      return `${board.notified} of ${board.total} board agents reached`;
    case "agent_message":
      return messageOutcomeLabel(board.outcome, board.ttl_secs);
  }
}

export function receiptState(
  name: string | undefined,
  args: Readonly<Record<string, unknown>>,
  content: string | null,
  board: BoardReceipt | null,
): { label: string; question: string | null } {
  const unknown = { label: "Outcome unconfirmed", question: null };
  if (board) return { label: receiptLabel(board), question: null };
  if (name === "progress_report") {
    const status = text(args, "status_line");
    return status !== null && content === `Progress updated: ${status}`
      ? { label: "Progress recorded", question: null }
      : unknown;
  }
  if (name !== "agent_message") return unknown;
  const recipient = text(args, "to");
  if (recipient === null || text(args, "text") === null) return unknown;
  if (recipient === "parent") {
    if (content === "Note sent to parent.")
      return { label: "Note accepted", question: null };
    const question = /^Question ([A-Za-z0-9_-]{1,240}) sent to parent\.$/u.exec(
      content ?? "",
    );
    return args.expects_reply === true && question
      ? { label: "Question recorded", question: question[1] }
      : unknown;
  }
  if (content === `Message queued for ${recipient}.`)
    return { label: "Message queued", question: null };
  return text(args, "reply_to") !== null &&
    content === `Answer recorded for finished agent ${recipient}.`
    ? { label: "Answer recorded", question: null }
    : unknown;
}
