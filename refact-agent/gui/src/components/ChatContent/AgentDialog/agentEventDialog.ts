import { GitBranch, Users, X } from "lucide-react";
import {
  eventContentAttachments,
  eventContentText,
  type AssistantMessage,
  type EventMessage,
  type UserMessage,
} from "../../../services/refact/types";
import { isRecord } from "../../../utils/isRecord";
import { eventPayloadRecord, payloadString } from "../EventRow/eventPayload";
import { eventTimestamp } from "../EventRow/eventTimestamp";
import {
  peerMailBody,
  peerMailKindLabel,
  peerMailOf,
} from "../PeerMailBubble/peerMail";
import type { AgentDialogProps } from "./AgentDialog";
import type { AgentDialogMeta } from "./AgentDialogBubble";
import {
  agentToolExtra,
  incomingRoute,
  nonBlank,
  receiptRoute,
  type AgentRoute,
} from "./agentRoute";
import { routedDialog } from "./normalizeAgentDialog";

const CHILD_HEADER =
  /^\[subagent (question|note)\] agent ([^\s:]+)(?: \(([^,\n]+), chat_id ([^)\n]+)\))?(?: asks)?:\s*/u;
const PARENT_HEADER =
  /^\[message from (parent|peer)(?: ([^\]\n]+) · chat_id ([^\]\n]+))?\]\s*/u;
const ANSWER_INSTRUCTION =
  / — answer with agent_message\(to="[^"]+", reply_to="([^"]+)", text=\.\.\.\)$/u;

function resultBody(content: string): string {
  const start = /\n(?:Summary|Error|Reason):\r?\n/u.exec(content);
  return (start ? content.slice(start.index + start[0].length) : content)
    .replace(/\n+\(call agent_result\(agent_id="[^"]+"[^\n]*\)$/u, "")
    .trim();
}

function mailDialog(
  event: EventMessage,
  route: AgentRoute,
  body: string,
): AgentDialogProps | null {
  const mail = peerMailOf(event);
  if (!mail || mail.fromChat !== route.from.chat_id) return null;
  const sender = {
    kind: "agent" as const,
    id: mail.fromChat,
    alias: route.from.alias,
  };
  if (mail.kind === "withdrawn" && mail.requestId) {
    return {
      variant: "note",
      icon: X,
      via: "chats.withdraw",
      text: [
        sender,
        { kind: "text", text: ` withdrew request ${mail.requestId}` },
      ],
    };
  }
  if (mail.kind === "branch") {
    return {
      variant: "note",
      icon: GitBranch,
      via: "chats.branch",
      text: [
        sender,
        { kind: "text", text: " branched " },
        { kind: "agent", id: route.to.chat_id, alias: route.to.alias },
        { kind: "text", text: ` · ${peerMailBody(body)}` },
      ],
    };
  }
  const meta: AgentDialogMeta[] = [
    { label: "Sender chat", value: mail.fromChat },
  ];
  if (mail.requestId && route.question_id !== mail.requestId)
    meta.push({ label: "Request", value: mail.requestId });
  if (mail.work) meta.push({ label: "Work", value: mail.work });
  return routedDialog(
    route,
    "incoming",
    peerMailKindLabel(mail.kind),
    peerMailBody(body),
    "chat mail",
    mail.status ?? route.status,
    meta,
  );
}

function legacyDialog(
  event: EventMessage,
  content: string,
): AgentDialogProps | null {
  const child = CHILD_HEADER.exec(content);
  const parent = PARENT_HEADER.exec(content);
  const payload = eventPayloadRecord(event);
  let label: string;
  let id: string;
  let alias: string | null = null;
  let body: string;
  let status: string | null = null;
  if (
    child &&
    ((event.source === "agents.notice" && child[1] === "question") ||
      (event.source === "agents.progress" && child[1] === "note"))
  ) {
    id = child.at(4) ?? child[2];
    alias = child.at(3) ?? null;
    label = child[1] === "question" ? "Question" : "Note";
    body = content.slice(child[0].length).replace(ANSWER_INSTRUCTION, "");
    status = ANSWER_INSTRUCTION.exec(content)?.[1] ?? null;
  } else if (parent && event.source === "agents.message") {
    const peer = parent[1] === "peer";
    id = parent.at(3) ?? (peer ? "Peer" : "Parent");
    alias = parent.at(2) ?? null;
    body = content.slice(parent[0].length);
    label = peer
      ? "Peer"
      : /^Answer to [^:\n]+:/u.test(body)
        ? "Answer"
        : "Message";
  } else if (
    event.source === "agents.spawn" &&
    content.startsWith("[background subagent finished]")
  ) {
    const agentId = payloadString(payload, "agent_id");
    if (!agentId) return null;
    id = payloadString(payload, "child_chat_id") ?? agentId;
    alias = /^small_name: (.+)$/mu.exec(content)?.[1] ?? null;
    label = "Result";
    status = payloadString(payload, "status");
    body = resultBody(content);
  } else return null;
  if (!body.trim()) return null;
  return {
    variant: "bubble",
    direction: "incoming",
    ariaLabel: `${label} from ${alias ?? id}`,
    sender: { id, name: alias, kind: "agent" },
    label,
    body,
    status,
  };
}

export function agentEventDialog(event: EventMessage): AgentDialogProps | null {
  const dialog = eventDialog(event);
  return dialog?.variant === "bubble"
    ? { ...dialog, timestamp: eventTimestamp(event)?.slice(0, 5) }
    : dialog;
}

function eventDialog(event: EventMessage): AgentDialogProps | null {
  if (
    event.subkind !== "system_notice" ||
    eventContentAttachments(event.content).length
  )
    return null;
  const route = incomingRoute(event);
  const content = eventContentText(event.content).trim();
  if (!content) return null;
  if (!route) return legacyDialog(event, content);
  const payload = eventPayloadRecord(event);
  const meta: AgentDialogMeta[] = [];
  const card = payloadString(payload, "card_id");
  if (card) meta.push({ label: "Card", value: card });
  function bubble(
    label: string,
    body: string,
    via: string,
    status?: string | null,
  ) {
    return route && body.trim()
      ? routedDialog(route, "incoming", label, body, via, status, meta)
      : null;
  }
  switch (event.source) {
    case "agents.spawn":
      if (route.kind === "subagent_brief" && !payload?.status)
        return bubble("Assignment", content, "subagent");
      if (
        route.kind === "subagent_finished" &&
        payload?.status &&
        (!payload.child_chat_id ||
          payload.child_chat_id === route.from.chat_id) &&
        (!payload.parent_chat_id || payload.parent_chat_id === route.to.chat_id)
      ) {
        return bubble(
          "Result",
          resultBody(content),
          "background result",
          payloadString(payload, "status"),
        );
      }
      break;
    case "agents.sibling":
      if (route.kind === "sibling_notice")
        return {
          variant: "note",
          icon: Users,
          text: [
            { kind: "agent", id: route.from.chat_id, alias: route.from.alias },
            { kind: "text", text: ` · ${content}` },
          ],
          via: "subagent",
        };
      break;
    case "agents.progress":
      if (route.kind === "subagent_note")
        return bubble(
          "Note",
          content.replace(CHILD_HEADER, ""),
          "agent_message",
        );
      break;
    case "agents.notice":
      if (route.kind === "subagent_question")
        return bubble(
          "Question",
          content.replace(CHILD_HEADER, "").replace(ANSWER_INSTRUCTION, ""),
          "agent_message",
        );
      break;
    case "agents.message": {
      const message = content.replace(PARENT_HEADER, "");
      if (route.kind === "agent_answer")
        return bubble(
          "Answer",
          message.replace(/^Answer to [^:\n]+:\s*/u, ""),
          "agent_message",
        );
      if (route.kind === "agent_message")
        return bubble(
          payload?.from === "peer" ? "Peer" : "Message",
          message,
          "agent_message",
        );
      break;
    }
    case "agents.approval":
      if (route.kind === "approval_request")
        return bubble("Approval", content, "agent_approval");
      break;
    case "tool.task_spawn_agent":
      if (route.kind === "task_assignment")
        return bubble("Assignment", content, "spawn_agent");
      break;
    case "chat.task_agent_monitor":
      if (
        route.kind === "planner_question" &&
        payload?.kind === "blocking_question"
      ) {
        return bubble(
          "Question",
          content.replace(/^[^\n]+\n\nQuestion:\n/u, ""),
          "agent_ask_planner",
          "Blocking",
        );
      }
      if (route.kind === "task_finished" && payload?.kind === "agents_finished")
        return bubble("Report", content, "agent_finish");
      break;
    case "chat.mail":
      if (route.kind === "chat_mail") return mailDialog(event, route, content);
      break;
    case "planner_reply":
      if (route.kind === "planner_reply")
        return bubble(
          "Answer",
          content.replace(/^\[Planner REPLY [^\]\n]+\]\s*/u, ""),
          "planner_reply",
        );
      break;
    case "tools.agent_steer":
    case "tools.task_broadcast":
      if (event.source === `tools.${route.kind}`)
        return bubble(
          route.kind === "agent_steer" ? "Steering" : "Broadcast",
          content.replace(/^\[Planner (?:FYI|STEER|URGENT)\]\s*/u, ""),
          route.kind,
        );
  }
  return null;
}

export function childResultDialog(
  message: AssistantMessage,
  chatId: string,
): AgentDialogProps | null {
  if (
    !message.content ||
    (message.tool_calls?.length ?? 0) > 0 ||
    message.finish_reason === "abort" ||
    message.extra?._ui_only === true
  )
    return null;
  const raw = agentToolExtra(message)?.delivery_receipt;
  const route = receiptRoute(raw);
  return isRecord(raw) &&
    raw.kind === "subagent_finished" &&
    raw.outcome === "recorded" &&
    raw.preview !== true &&
    raw.accepted !== false &&
    route?.kind === "subagent_finished" &&
    route.from.chat_id === chatId
    ? routedDialog(
        route,
        "outgoing",
        "Result",
        message.content,
        "background result",
      )
    : null;
}

// These board deliveries historically use role:user, unlike an ordinary event.
export function plannerDeliveryEvent(
  message: UserMessage,
): EventMessage | null {
  const delivery =
    "delivery" in message ? message.delivery : message.extra?.delivery;
  if (
    !isRecord(delivery) ||
    !nonBlank(delivery.id) ||
    !nonBlank(message.content)
  )
    return null;
  const route = incomingRoute(message);
  if (
    !route ||
    !(
      (delivery.source === "planner_reply" && route.kind === "planner_reply") ||
      (delivery.source === "tools.agent_steer" &&
        route.kind === "agent_steer") ||
      (delivery.source === "tools.task_broadcast" &&
        route.kind === "task_broadcast")
    )
  )
    return null;
  return {
    ...message,
    role: "event",
    content: message.content,
    subkind: "system_notice",
    source: delivery.source,
  };
}
