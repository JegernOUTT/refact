import { GitBranch, X } from "lucide-react";
import type {
  PythonCallRecord,
  PythonRunExtra,
  ToolResult,
} from "../../../services/refact/types";
import { humanizeIdentifier } from "../../../utils/displayNames";
import { isRecord } from "../../../utils/isRecord";
import { parseAgenticArgs } from "../../Tools/AgenticTool/agenticToolModel";
import {
  recordedToolDialog,
  routedMessageDialog,
} from "../../Tools/AgenticTool/agentToolDialog";
import {
  isDeliveryTool,
  recordedDelivery,
  type BoardReceipt,
} from "../../Tools/AgenticTool/messageReceipt";
import { peerMailBody, peerMailKindLabel } from "../PeerMailBubble/peerMail";
import type { AgentDialogProps } from "./AgentDialog";
import {
  acceptedDelivery,
  agentToolExtra,
  nonBlank,
  receiptRoute,
} from "./agentRoute";
import { routedDialog, subagentAssignmentDialog } from "./normalizeAgentDialog";

type AgentPreview =
  | AgentDialogProps
  | { variant: "delivery"; receipt: BoardReceipt; body: string };

function correlated(receipt: unknown, record: PythonCallRecord) {
  return (
    isRecord(receipt) &&
    receipt.call_id === record.call_id &&
    receipt.seq === record.seq
  );
}

export function validNativeReceipt(record: PythonCallRecord) {
  const native = record.native;
  if (
    !native ||
    record.call_id !== native.tool_call_id ||
    record.tool !== native.name
  )
    return false;
  const receipt = native.extra?.delivery_receipt;
  if (record.tool === "agent_message" && receipt === undefined) return false;
  const receipts = native.extra?.delivery_receipts;
  if (receipt !== undefined)
    return receipts === undefined && correlated(receipt, record);
  return (
    receipts === undefined ||
    (isRecord(receipts) &&
      Array.isArray(receipts.cards) &&
      receipts.cards.every((card: unknown) => correlated(card, record)))
  );
}

function outgoingMail(
  record: PythonCallRecord,
  receipt: unknown,
): AgentDialogProps | null {
  const route = receiptRoute(receipt);
  if (
    !isRecord(receipt) ||
    route?.kind !== "chat_mail" ||
    receipt.kind !== "chat_mail" ||
    !nonBlank(receipt.text) ||
    !nonBlank(receipt.delivery_id) ||
    !nonBlank(receipt.outcome)
  )
    return null;
  const kind = receipt.mail_kind;
  const sender = {
    kind: "agent" as const,
    id: route.from.chat_id,
    alias: route.from.alias,
  };
  const status = humanizeIdentifier(receipt.outcome);
  if (!acceptedDelivery(receipt)) {
    return {
      variant: "note",
      icon: X,
      via: "chat mail",
      text: `Mail not sent · ${status}`,
    };
  }
  if (
    record.tool === "engine.chats.withdraw" &&
    kind === "withdrawn" &&
    route.question_id
  ) {
    return {
      variant: "note",
      icon: X,
      via: "chats.withdraw",
      text: [
        sender,
        {
          kind: "text",
          text: ` withdrew request ${route.question_id} · ${status}`,
        },
      ],
    };
  }
  if (record.tool === "engine.chats.goal_control" && kind === "branch") {
    return {
      variant: "note",
      icon: GitBranch,
      via: "chats.branch",
      text: [
        sender,
        { kind: "text", text: " branched " },
        { kind: "agent", id: route.to.chat_id, alias: route.to.alias },
        { kind: "text", text: ` · ${peerMailBody(receipt.text)}` },
      ],
    };
  }
  if (
    (record.tool === "engine.chats.mail" &&
      (kind === "assignment" || kind === "request" || kind === "note")) ||
    (record.tool === "engine.chats.reply" && kind === "reply")
  ) {
    return routedDialog(
      route,
      "outgoing",
      peerMailKindLabel(kind),
      receipt.text,
      "chat mail",
      kind === "reply" && route.status ? `${route.status} · ${status}` : status,
    );
  }
  return null;
}

export function nativeAgentDialog(
  record: PythonCallRecord,
  chatId?: string,
): AgentPreview | null {
  const { native } = record;
  if (
    !native ||
    record.status !== "ok" ||
    native.tool_failed === true ||
    !validNativeReceipt(record)
  )
    return null;
  const { name, extra, content } = native;
  const { args, malformed } = parseAgenticArgs(native.arguments);
  if (malformed || extra?.preview === true || args.action === "preview")
    return null;
  const receipt = extra?.delivery_receipt;
  if (name === "subagent") {
    const route = receiptRoute(receipt);
    if (
      !extra ||
      !route ||
      !isRecord(receipt) ||
      receipt.kind !== name ||
      receipt.outcome !== "queued" ||
      receipt.accepted !== true ||
      route.kind !== "subagent_brief" ||
      route.from.chat_id !== extra.background_agent_parent_chat_id ||
      route.to.chat_id !== extra.child_chat_id ||
      (route.to.agent_id && route.to.agent_id !== extra.background_agent_id)
    )
      return null;
    const assignment = subagentAssignmentDialog({
      task: args.task,
      activeChatId: chatId,
      preview: receipt.preview === true,
      failed: false,
      kind: nonBlank(extra.background_agent_kind)
        ? extra.background_agent_kind
        : null,
      status: nonBlank(extra.background_agent_status)
        ? extra.background_agent_status
        : null,
      agentId: nonBlank(extra.background_agent_id)
        ? extra.background_agent_id
        : null,
      parentChatId: route.from.chat_id,
      childChatId: route.to.chat_id,
      route,
    });
    return assignment && { variant: "bubble", ...assignment };
  }
  if (isDeliveryTool(name)) {
    const delivery = recordedDelivery(name, args, extra ?? undefined);
    if (!delivery) return null;
    return (
      routedMessageDialog(args, receipt, delivery.receipt, delivery.body) ?? {
        variant: "delivery",
        ...delivery,
      }
    );
  }
  return recordedToolDialog(
    name,
    args,
    typeof content === "string" ? content : null,
    extra ?? undefined,
    chatId,
  );
}

export function pythonAgentDialogs(
  run: PythonRunExtra | undefined,
  result: Pick<ToolResult, "extra"> | undefined,
  chatId?: string,
) {
  if (!run) return [];
  const metadata = agentToolExtra(result);
  const one = metadata?.delivery_receipt;
  const many = metadata?.delivery_receipts;
  const mail: unknown[] =
    one === undefined
      ? Array.isArray(many)
        ? many
        : []
      : many === undefined
        ? [one]
        : [];
  const dialogs: { record: PythonCallRecord; dialog: AgentPreview }[] = [];
  for (const record of run.calls) {
    if (record.status !== "ok") continue;
    let dialog: AgentPreview | null;
    if (record.tool.startsWith("engine.chats.")) {
      const matches = mail.filter((row) => correlated(row, record));
      dialog = matches.length === 1 ? outgoingMail(record, matches[0]) : null;
    } else dialog = nativeAgentDialog(record, chatId);
    if (dialog?.variant === "bubble")
      dialog = { ...dialog, atMs: record.started_at_ms };
    if (dialog) dialogs.push({ record, dialog });
  }
  return dialogs.sort((left, right) => left.record.seq - right.record.seq);
}
