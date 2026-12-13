import { isRecord } from "../../../utils/isRecord";
import type { AgentDialogParty } from "./AgentDialogBubble";

export type AgentEndpoint = {
  chat_id: string;
  alias: string;
  agent_id?: string;
};

export type AgentRoute = {
  kind: string;
  from: AgentEndpoint;
  to: AgentEndpoint;
  question_id?: string;
  status?: string;
};

export function nonBlank(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function isEndpoint(value: unknown): value is AgentEndpoint {
  return (
    isRecord(value) &&
    nonBlank(value.chat_id) &&
    nonBlank(value.alias) &&
    (value.agent_id === undefined || nonBlank(value.agent_id))
  );
}

function isRoute(value: unknown): value is AgentRoute {
  return (
    isRecord(value) &&
    nonBlank(value.kind) &&
    isEndpoint(value.from) &&
    isEndpoint(value.to) &&
    value.from.chat_id !== value.to.chat_id &&
    (value.question_id === undefined || nonBlank(value.question_id)) &&
    (value.status === undefined || nonBlank(value.status))
  );
}

export function agentParty(endpoint: AgentEndpoint): AgentDialogParty {
  return { id: endpoint.chat_id, name: endpoint.alias, kind: "agent" };
}

export function incomingRoute(message: {
  extra?: Record<string, unknown>;
}): AgentRoute | null {
  const route = "route" in message ? message.route : message.extra?.route;
  return isRoute(route) ? route : null;
}

export function acceptedDelivery(receipt: Record<string, unknown>) {
  return (
    receipt.preview !== true &&
    receipt.accepted !== false &&
    (receipt.outcome === "queued" ||
      receipt.outcome === "delivered" ||
      receipt.outcome === "consumed")
  );
}

export function receiptRoute(receipt: unknown): AgentRoute | null {
  if (!isRecord(receipt) || !isRoute(receipt.route)) return null;
  const { route, to } = receipt;
  if (
    to !== undefined &&
    (!isEndpoint(to) ||
      to.chat_id !== route.to.chat_id ||
      to.alias !== route.to.alias ||
      to.agent_id !== route.to.agent_id)
  )
    return null;
  return route;
}

// Wire messages flatten extras; native Python results and older snapshots nest them.
export function agentToolExtra(
  result: { extra?: Record<string, unknown> } | undefined,
) {
  const flattened: unknown = result;
  if (!result || !isRecord(flattened)) return undefined;
  const wire: Record<string, unknown> = {};
  for (const key of [
    "delivery_receipt",
    "delivery_receipts",
    "agent_dialog_roster",
    "mailbox",
    "team_seat",
    "team_role_grant",
  ]) {
    if (flattened[key] !== undefined) wire[key] = flattened[key];
  }
  return Object.keys(wire).length ? { ...result.extra, ...wire } : result.extra;
}
