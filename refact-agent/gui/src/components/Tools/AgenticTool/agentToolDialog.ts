import {
  Eye,
  Lock,
  RefreshCw,
  Shield,
  Users,
  X,
  Hourglass,
} from "lucide-react";
import { agentDialogRoster } from "./agentDialogRoster";
import { parseApprovalReceipt } from "./approvalReceipt";
import { parseResumeReceipt } from "./resumeReceipt";
import { recognizedReceipt } from "./compactCollaboration";
import { isRecord } from "../../../utils/isRecord";
import { humanizeIdentifier } from "../../../utils/displayNames";
import {
  acceptedDelivery,
  nonBlank,
  receiptRoute,
} from "../../ChatContent/AgentDialog/agentRoute";
import { routedDialog } from "../../ChatContent/AgentDialog/normalizeAgentDialog";
import type { AgentDialogProps } from "../../ChatContent/AgentDialog";
import {
  asRecord,
  detailValue,
  parseJson,
  str,
  type RecordValue,
} from "./agenticRowShared";
import { receiptLabel, type BoardReceipt } from "./messageReceipt";

function endpointBubble(
  from: string,
  to: string | undefined,
  label: string,
  body: string,
  via: string,
  status?: string,
): AgentDialogProps {
  return {
    variant: "bubble",
    direction: via === "agent_result" ? "incoming" : "outgoing",
    label,
    body,
    status,
    ariaLabel: `${label} from ${from}${to ? ` to ${to}` : ""}`,
    sender: { id: from, name: null, kind: "agent" },
    recipient: to ? { id: to, name: null, kind: "agent" } : undefined,
    meta: [{ label: "Via", value: via }],
  };
}

export function recordedToolDialog(
  name: string,
  args: RecordValue,
  content: string | null,
  extra: RecordValue | undefined,
  chatId = "This chat",
): AgentDialogProps | null {
  const card = agentDialogRoster(name, args, content, extra);
  if (card) return card;
  const task = taskDialog(name, args, extra?.delivery_receipt, content);
  if (task) return task;
  if (!content) return null;
  const id = str(args, "agent_id");
  if (
    id &&
    name === "agent_result" &&
    content.startsWith("# Agent Result: ") &&
    detailValue(content, "Agent ID") === id
  ) {
    const start = content.indexOf("\n\n");
    if (start === -1 || !content.slice(start).trim()) return null;
    return endpointBubble(
      id,
      chatId,
      "Result",
      content.slice(start).trim(),
      name,
      detailValue(content, "Status") ?? undefined,
    );
  }
  if (id && name === "agent_lifecycle") {
    const row = parseResumeReceipt(content, true);
    if (!row || id !== row.agent_id || args.action !== row.action) return null;
    if (
      row.action === "continue" &&
      row.accepted &&
      row.status === "queued" &&
      nonBlank(args.instruction) &&
      chatId
    ) {
      return endpointBubble(
        chatId,
        id,
        "Continue",
        args.instruction,
        name,
        row.status,
      );
    }
    if (row.action === "inspect")
      return {
        variant: "note",
        icon: Eye,
        via: row.action,
        text: `Inspected ${id} (revision ${row.change_seq})`,
      };
    if (row.action === "close" && row.status === "closed")
      return {
        variant: "note",
        icon: Lock,
        via: row.action,
        text: row.accepted ? `Closed ${id}` : `${id} was already closed`,
      };
    if (row.action === "recover" && row.accepted && row.status === "queued")
      return {
        variant: "note",
        icon: RefreshCw,
        via: row.action,
        text: `Recovery queued for ${id}`,
      };
  }
  if (
    name === "agent_approval" &&
    chatId &&
    (args.action === "approve" || args.action === "reject")
  ) {
    const decision = parseApprovalReceipt(content)?.[0];
    if (
      !decision?.agent_id ||
      decision.request_id !== args.request_id ||
      !decision.decision ||
      !["approved", "approve", "rejected", "reject"].includes(decision.decision)
    )
      return null;
    const label = decision.decision.startsWith("approv")
      ? "Approved"
      : "Rejected";
    return endpointBubble(
      chatId,
      decision.agent_id,
      label,
      `${label} request ${decision.request_id}`,
      name,
    );
  }
  const prefix = "✓ Cancel requested for: ";
  if (
    name === "agent_cancel" &&
    id &&
    content.startsWith(prefix) &&
    content.slice(prefix.length, -1).split(", ").includes(id)
  ) {
    return { variant: "note", icon: X, via: name, text: content };
  }
  if (name === "agent_peer_grant" && nonBlank(args.recipient_root)) {
    const grant =
      /^Directional peer (Metadata|Control|Mail) authority granted for ([1-9]\d*)s\.$/u.exec(
        content,
      );
    if (grant && args.authority === grant[1].toLowerCase() && !args.revoke)
      return {
        variant: "note",
        icon: Shield,
        via: name,
        text: `${args.recipient_root} · ${content}`,
      };
    if (args.revoke === true && content === "Peer grant revoked.")
      return {
        variant: "note",
        icon: Shield,
        via: name,
        text: `${args.recipient_root} · ${content}`,
      };
  }
  if (name === "team_seat" || name === "team_role_grant") {
    const recognized = recognizedReceipt(name, args, null, extra ?? null);
    const data = asRecord(extra?.[name]);
    if (!recognized || !data || !nonBlank(data.team) || !nonBlank(data.role))
      return null;
    return {
      variant: "note",
      icon: name === "team_seat" ? Users : Shield,
      via: name,
      text: `${data.team} · ${data.role} · ${recognized.headline}`,
    };
  }
  if (
    name === "wait" &&
    isRecord(args.target) &&
    args.target.kind === "agents" &&
    Array.isArray(args.target.agent_ids) &&
    args.target.agent_ids.length &&
    args.target.agent_ids.every(nonBlank)
  ) {
    const wait = asRecord(parseJson(content));
    if (
      wait?.target === "agents" &&
      nonBlank(wait.evidence) &&
      nonBlank(wait.outcome)
    )
      return {
        variant: "note",
        icon: Hourglass,
        via: name,
        text: `Wait for ${args.target.agent_ids.join(
          ", ",
        )} · ${humanizeIdentifier(wait.outcome)}`,
      };
  }
  return null;
}

export function routedMessageDialog(
  args: RecordValue,
  raw: unknown,
  receipt: BoardReceipt,
  body: string,
): AgentDialogProps | null {
  const route = receiptRoute(raw);
  if (
    !route ||
    !isRecord(raw) ||
    receipt.kind !== "agent_message" ||
    !acceptedDelivery(raw) ||
    args.action === "preview"
  )
    return null;
  const to = str(args, "to");
  const reply = str(args, "reply_to");
  const expectedKind =
    to === "parent"
      ? args.expects_reply === true
        ? "subagent_question"
        : "subagent_note"
      : reply
        ? "agent_answer"
        : "agent_message";
  if (
    route.kind !== expectedKind ||
    (to !== "parent" &&
      route.to.agent_id !== undefined &&
      route.to.agent_id !== to) ||
    (reply !== null && reply !== route.question_id) ||
    (raw.question_id != null && raw.question_id !== route.question_id)
  )
    return null;
  const label =
    expectedKind === "agent_answer"
      ? "Answer"
      : expectedKind === "subagent_question"
        ? "Question"
        : expectedKind === "subagent_note"
          ? "Note"
          : "Message";
  return routedDialog(
    route,
    "outgoing",
    label,
    body,
    "agent_message",
    receiptLabel(receipt),
  );
}

export function taskDialog(
  name: string,
  args: RecordValue,
  raw: unknown,
  content: string | null,
): AgentDialogProps | null {
  const route = receiptRoute(raw);
  if (
    !route ||
    !isRecord(raw) ||
    raw.kind !== name ||
    !nonBlank(raw.outcome) ||
    args.action === "preview"
  )
    return null;
  const recordedQuestion =
    name === "agent_ask_planner" &&
    raw.recorded === true &&
    raw.outcome === "recorded" &&
    raw.preview !== true;
  if (!recordedQuestion && !acceptedDelivery(raw)) return null;
  const status = humanizeIdentifier(raw.outcome);
  const card = str(args, "card_id");
  const meta = card ? [{ label: "Card", value: card }] : [];
  if (
    name === "spawn_agent" &&
    route.kind === "task_assignment" &&
    card &&
    raw.card_id === card &&
    raw.accepted === true &&
    raw.outcome === "queued"
  ) {
    const result = asRecord(parseJson(content));
    if (
      result?.card_id !== card ||
      result.agent_chat_id !== route.to.chat_id ||
      (route.to.agent_id !== undefined &&
        result.agent_id !== route.to.agent_id) ||
      !nonBlank(result.summary)
    )
      return null;
    return routedDialog(
      route,
      "outgoing",
      "Assignment",
      `Card ${card}: ${result.summary.replace(/^Agent queued: /u, "")}`,
      name,
      status,
    );
  }
  if (
    name === "agent_ask_planner" &&
    route.kind === "planner_question" &&
    route.question_id &&
    nonBlank(args.question)
  ) {
    if (args.urgency === "block")
      meta.push({ label: "Urgency", value: "Blocking" });
    return routedDialog(
      route,
      "outgoing",
      "Question",
      args.question,
      name,
      status,
      meta,
    );
  }
  if (
    name === "planner_reply" &&
    route.kind === "planner_reply" &&
    route.question_id &&
    route.question_id === args.question_id &&
    nonBlank(args.answer) &&
    raw.recorded === true
  ) {
    return routedDialog(
      route,
      "outgoing",
      "Answer",
      args.answer,
      name,
      `Recorded · ${status}`,
      meta,
    );
  }
  if (name === "agent_finish" && route.kind === "task_finished") {
    const report = nonBlank(args.report)
      ? args.report
      : str(asRecord(args.report), "summary");
    if (report)
      return routedDialog(
        route,
        "outgoing",
        "Report",
        report,
        name,
        [route.status, status].filter(Boolean).join(" · "),
      );
  }
  return null;
}
