import { MessageSquare } from "lucide-react";
import { agentParty, type AgentRoute } from "./agentRoute";
import {
  outcomeLabel,
  receiptLabel,
  type BoardReceipt,
} from "../../Tools/AgenticTool/messageReceipt";
import type { AgentDialogCardProps, AgentDialogNoteProps } from "./AgentDialog";
import type {
  AgentDialogBubbleProps,
  AgentDialogDirection,
  AgentDialogMeta,
} from "./AgentDialogBubble";

export function routedDialog(
  route: AgentRoute,
  direction: AgentDialogDirection,
  label: string,
  body: string,
  via: string,
  status: string | null = route.status ?? null,
  details: AgentDialogMeta[] = [],
) {
  const meta = [{ label: "Via", value: via }, ...details];
  if (route.question_id)
    meta.push({ label: "Question", value: route.question_id });
  return {
    variant: "bubble" as const,
    ariaLabel: `${label} from ${route.from.alias} to ${route.to.alias}`,
    direction,
    sender: agentParty(route.from),
    recipient: agentParty(route.to),
    label,
    body,
    status,
    meta,
  };
}

const LABEL_CHARS = 240;

export function deliveryDialog(
  receipt: BoardReceipt,
  offset: number,
  limit: number,
): AgentDialogCardProps | AgentDialogNoteProps {
  if (receipt.kind === "agent_message") {
    return {
      variant: "note",
      icon: MessageSquare,
      text: receiptLabel(receipt),
      via: receipt.kind,
    };
  }
  const cards =
    receipt.kind === "agent_steer"
      ? [receipt.card]
      : receipt.cards.slice(offset, offset + limit);
  return {
    variant: "card",
    heading:
      receipt.kind === "agent_steer" ? "Steering" : receiptLabel(receipt),
    via: receipt.kind,
    rows: cards.map((card) => ({
      id: card.card_id,
      name: card.title
        ? `${card.card_id} · ${card.title.slice(0, LABEL_CHARS)}`
        : card.card_id,
      secondary: [
        card.route?.kind === receipt.kind
          ? `${card.route.from.alias} → ${card.route.to.alias}`
          : null,
        card.reason?.slice(0, LABEL_CHARS),
      ]
        .filter(Boolean)
        .join(" · "),
      avatar:
        card.route?.kind === receipt.kind
          ? { seed: card.route.to.alias }
          : false,
      status: outcomeLabel(card),
      statusTone: card.reached ? "muted" : "warning",
    })),
  };
}

export type SubagentLaunchReceipt = {
  preview: boolean;
  failed: boolean;
  task: unknown;
  activeChatId: string | undefined;
  agentId: string | null;
  kind: string | null;
  status: string | null;
  parentChatId: string | null;
  childChatId: string | null;
  route?: AgentRoute | null;
};

function present(value: string | null | undefined): value is string {
  return typeof value === "string" && value.trim() !== "";
}

export function subagentAssignmentDialog(
  receipt: SubagentLaunchReceipt,
): AgentDialogBubbleProps | null {
  const { task, agentId, parentChatId, childChatId, activeChatId } = receipt;
  if (receipt.kind !== "subagent" || receipt.status !== "queued") return null;
  if (receipt.preview || receipt.failed) return null;
  if (typeof task !== "string" || task.trim() === "") return null;
  if (!present(agentId) || !present(parentChatId) || !present(childChatId)) {
    return null;
  }
  if (childChatId === parentChatId) return null;
  if (present(activeChatId) && activeChatId !== parentChatId) return null;
  const route = receipt.route;
  if (
    route?.kind === "subagent_brief" &&
    route.from.chat_id === parentChatId &&
    route.to.chat_id === childChatId &&
    (!route.to.agent_id || route.to.agent_id === agentId)
  ) {
    return routedDialog(
      route,
      "outgoing",
      "Assignment",
      task,
      "subagent",
      receipt.status,
    );
  }
  return {
    ariaLabel: `Assignment from chat ${parentChatId} to chat ${childChatId}`,
    direction: "outgoing",
    sender: { id: parentChatId, name: null, kind: "agent" },
    recipient: { id: childChatId, name: null, kind: "agent" },
    label: "Assignment",
    body: task,
  };
}
