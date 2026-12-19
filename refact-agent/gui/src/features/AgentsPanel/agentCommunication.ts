import { agentEventDialog } from "../../components/ChatContent/AgentDialog/agentEventDialog";
import {
  acceptedDelivery,
  agentToolExtra,
  nonBlank,
  receiptRoute,
} from "../../components/ChatContent/AgentDialog/agentRoute";
import type { AgentDialogProps } from "../../components/ChatContent/AgentDialog";
import { subagentAssignmentDialog } from "../../components/ChatContent/AgentDialog/normalizeAgentDialog";
import { pythonAgentDialogs } from "../../components/ChatContent/AgentDialog/pythonAgentDialog";
import { eventPayloadRecord } from "../../components/ChatContent/EventRow/eventPayload";
import { parseAgenticArgs } from "../../components/Tools/AgenticTool/agenticToolModel";
import {
  recordedToolDialog,
  routedMessageDialog,
} from "../../components/Tools/AgenticTool/agentToolDialog";
import {
  isDeliveryTool,
  recordedDelivery,
} from "../../components/Tools/AgenticTool/messageReceipt";
import {
  eventContentAttachments,
  eventContentText,
  isAssistantMessage,
  isEventMessage,
  isToolMessage,
  normalizeEventMessageMetadata,
  normalizePythonRunExtra,
  type BackgroundAgentSummary,
  type ChatMessage,
  type EventMessage,
  type PythonCallRecord,
  type ToolCall,
  type ToolMessage,
} from "../../services/refact/types";
import { isRecord } from "../../utils/isRecord";
import { normalizeToolName } from "../../utils/toolNameAliases";
import { displayAgentTitle } from "./agentActivity";

/**
 * Agent exchanges recorded in the current chat's own transcript, normalized
 * through the same AgentDialog rules the transcript uses. Only explicit
 * message bodies are kept: never assistant text, reasoning or raw tool
 * arguments, and only exchanges between this chat and an agent of its
 * current roster.
 */
export type CommunicationDirection = "incoming" | "outgoing";

export type CommunicationParty = {
  /** Recorded chat or agent id. */
  id: string;
  name: string;
  self: boolean;
  /** Roster agent behind this party; null for this chat. */
  agentId: string | null;
  childChatId: string | null;
};

/** Recorded receipt outcomes. Sending alone is never reported as delivery. */
export type CommunicationDeliveryState = "queued" | "delivered" | "consumed";

export type CommunicationReference = {
  id: string;
  label: string;
  preview: string;
};

export type AgentCommunicationEntry = {
  id: string;
  direction: CommunicationDirection;
  label: string;
  from: CommunicationParty;
  to: CommunicationParty;
  /** The roster agent on the other side of this exchange. */
  agent: CommunicationParty;
  body: string;
  preview: string;
  questionId: string | null;
  /** Set only when the question this answers is recorded here too. */
  replyTo: CommunicationReference | null;
  /** Recorded later replies to this question. */
  replies: number;
  delivery: CommunicationDeliveryState | null;
  /** Kinds of recorded non-text parts, one per attachment. */
  attachments: readonly string[];
  /** Engine-recorded time, when one exists. */
  at: number | null;
};

export const COMMUNICATION_PREVIEW_CHARS = 200;

const MANAGED_TOOLS = new Set([
  "agent_lifecycle",
  "agent_approval",
  "spawn_agent",
  "agent_ask_planner",
  "planner_reply",
  "agent_finish",
]);

const SECONDS_TO_MS_THRESHOLD = 10_000_000_000;
/** The largest instant a JavaScript Date can represent. */
const MAX_DATE_MS = 8_640_000_000_000_000;

type Bubble = Extract<AgentDialogProps, { variant: "bubble" }>;

type Candidate = {
  key: string;
  dialog: Bubble;
  at: number | null;
  receipt: unknown;
  attachments: readonly string[];
};

/** A representable, positive instant; anything else is not a recorded time. */
export function validRecordedTime(value: number | null): number | null {
  return value !== null &&
    Number.isFinite(value) &&
    value > 0 &&
    value <= MAX_DATE_MS &&
    !Number.isNaN(new Date(value).getTime())
    ? value
    : null;
}

function recordedMs(value: unknown, milliseconds: boolean): number | null {
  if (typeof value === "number" && Number.isFinite(value) && value > 0)
    return validRecordedTime(
      milliseconds || value > SECONDS_TO_MS_THRESHOLD ? value : value * 1000,
    );
  if (typeof value === "string" && value.trim())
    return validRecordedTime(Date.parse(value));
  return null;
}

function eventRecordedAt(event: EventMessage): number | null {
  const payload = eventPayloadRecord(event);
  const candidates: [unknown, boolean][] = [
    [payload?.created_at_ms, true],
    [payload?.at_ms, true],
    [payload?.timestamp, false],
    [payload?.created_at, false],
    [payload?.ts, false],
    [event.extra?.created_at_ms, true],
    [event.extra?.timestamp, false],
    [event.extra?.created_at, false],
  ];
  for (const [value, milliseconds] of candidates) {
    const at = recordedMs(value, milliseconds);
    if (at !== null) return at;
  }
  return null;
}

function callRecordedAt(call: ToolCall): number | null {
  return (
    recordedMs(call.started_at_ms, true) ??
    recordedMs(call.completed_at_ms, true)
  );
}

function isBubble(dialog: AgentDialogProps | null): dialog is Bubble {
  return dialog?.variant === "bubble";
}

const eventCache = new WeakMap<
  ChatMessage,
  { chatId: string; candidates: Candidate[] }
>();

function eventCandidates(message: ChatMessage): Candidate[] {
  if (!isEventMessage(message)) return [];
  const event = normalizeEventMessageMetadata(message);
  const attachments = eventContentAttachments(event.content).map(
    (part) => part.m_type,
  );
  // The transcript renders attachment notices as plain events; the panel
  // lists the recorded text and counts the attachments next to it.
  const dialog = agentEventDialog(
    attachments.length > 0
      ? { ...event, content: eventContentText(event.content) }
      : event,
  );
  if (!isBubble(dialog)) return [];
  return [
    {
      key: "event",
      dialog,
      at: eventRecordedAt(event),
      receipt: null,
      attachments,
    },
  ];
}

function correlatedReceipt(
  record: PythonCallRecord,
  extra: Record<string, unknown> | undefined,
): unknown {
  const native = record.native?.extra?.delivery_receipt;
  if (native !== undefined) return native;
  const one = extra?.delivery_receipt;
  const many = extra?.delivery_receipts;
  const rows: unknown[] =
    one !== undefined ? [one] : Array.isArray(many) ? many : [];
  return rows.find(
    (row) =>
      isRecord(row) && row.call_id === record.call_id && row.seq === record.seq,
  );
}

function resultString(result: ToolMessage, key: string): string | null {
  const top: unknown = (result as unknown as Record<string, unknown>)[key];
  if (nonBlank(top)) return top;
  const nested = result.extra?.[key];
  return nonBlank(nested) ? nested : null;
}

function toolCandidates(
  call: ToolCall,
  result: ToolMessage,
  chatId: string,
  key: string,
): Candidate[] {
  const name = normalizeToolName(call.function.name);
  if (!name || result.tool_failed === true) return [];
  const { args, malformed } = parseAgenticArgs(call.function.arguments);
  if (malformed || args.action === "preview") return [];
  const extra = agentToolExtra(result);
  const receipt = extra?.delivery_receipt;
  const at = callRecordedAt(call);
  const single = (dialog: AgentDialogProps | null): Candidate[] =>
    isBubble(dialog) ? [{ key, dialog, at, receipt, attachments: [] }] : [];

  if (name === "python") {
    return pythonAgentDialogs(
      normalizePythonRunExtra(result.extra?.python),
      result,
      chatId,
    ).flatMap(({ record, dialog }) =>
      dialog.variant === "bubble"
        ? [
            {
              key: `${key}:${record.seq}`,
              dialog,
              at: recordedMs(record.started_at_ms, true) ?? at,
              receipt: correlatedReceipt(record, extra),
              attachments: [],
            },
          ]
        : [],
    );
  }
  if (isDeliveryTool(name)) {
    const delivery = recordedDelivery(name, args, extra);
    return single(
      delivery &&
        routedMessageDialog(args, receipt, delivery.receipt, delivery.body),
    );
  }
  if (name === "subagent") {
    const top: unknown = (result as unknown as Record<string, unknown>).preview;
    const preview =
      top === true ||
      result.extra?.preview === true ||
      (isRecord(receipt) && receipt.preview === true);
    const assignment = subagentAssignmentDialog({
      preview,
      failed: false,
      task: args.task,
      activeChatId: chatId,
      agentId: resultString(result, "background_agent_id"),
      kind: resultString(result, "background_agent_kind"),
      status: resultString(result, "background_agent_status"),
      parentChatId: resultString(result, "background_agent_parent_chat_id"),
      childChatId: resultString(result, "child_chat_id"),
      route: receiptRoute(receipt),
    });
    return single(assignment && { variant: "bubble", ...assignment });
  }
  if (!MANAGED_TOOLS.has(name)) return [];
  return single(
    recordedToolDialog(
      name,
      args,
      typeof result.content === "string" ? result.content : null,
      extra,
      chatId,
    ),
  );
}

const toolCache = new WeakMap<
  ToolMessage,
  { chatId: string; call: ToolCall; candidates: Candidate[] }
>();

function cachedToolCandidates(
  call: ToolCall,
  result: ToolMessage,
  chatId: string,
  key: string,
): Candidate[] {
  const cached = toolCache.get(result);
  if (cached?.call === call && cached.chatId === chatId)
    return cached.candidates;
  const candidates = toolCandidates(call, result, chatId, key);
  toolCache.set(result, { chatId, call, candidates });
  return candidates;
}

function cachedEventCandidates(
  message: ChatMessage,
  chatId: string,
): Candidate[] {
  const cached = eventCache.get(message);
  if (cached?.chatId === chatId) return cached.candidates;
  const candidates = eventCandidates(message);
  eventCache.set(message, { chatId, candidates });
  return candidates;
}

function deliveryOf(
  dialog: Bubble,
  receipt: unknown,
): CommunicationDeliveryState | null {
  if (dialog.direction !== "outgoing") return null;
  if (isRecord(receipt)) {
    if (!acceptedDelivery(receipt)) return null;
    const outcome = receipt.outcome;
    return outcome === "queued" ||
      outcome === "delivered" ||
      outcome === "consumed"
      ? outcome
      : null;
  }
  // Lifecycle continues and unrouted launches record only a queued status.
  return dialog.status === "queued" ? "queued" : null;
}

export function communicationPreview(body: string): string {
  const flat = body.replace(/\s+/gu, " ").trim();
  return flat.length > COMMUNICATION_PREVIEW_CHARS
    ? `${flat.slice(0, COMMUNICATION_PREVIEW_CHARS - 1).trimEnd()}…`
    : flat;
}

type Roster = {
  byChat: Map<string, BackgroundAgentSummary>;
  byId: Map<string, BackgroundAgentSummary>;
};

function resolveParty(
  party: { id: string; name: string | null } | undefined,
  chatId: string,
  roster: Roster,
): CommunicationParty | null {
  if (!party || !nonBlank(party.id)) return null;
  if (party.id === chatId)
    return {
      id: party.id,
      name: "This chat",
      self: true,
      agentId: null,
      childChatId: null,
    };
  const agent = roster.byChat.get(party.id) ?? roster.byId.get(party.id);
  if (!agent) return null;
  return {
    id: party.id,
    name: displayAgentTitle(agent),
    self: false,
    agentId: agent.agent_id,
    childChatId: agent.child_chat_id,
  };
}

/**
 * Exchanges between `chatId` and its roster agents, newest first. Entries
 * whose other side is not a current roster agent are dropped.
 */
export function buildAgentCommunication(
  messages: readonly ChatMessage[],
  chatId: string,
  agents: readonly BackgroundAgentSummary[],
): AgentCommunicationEntry[] {
  if (agents.length === 0 || messages.length === 0) return [];
  const roster: Roster = { byChat: new Map(), byId: new Map() };
  for (const agent of agents) {
    if (agent.child_chat_id && agent.child_chat_id !== chatId)
      roster.byChat.set(agent.child_chat_id, agent);
    roster.byId.set(agent.agent_id, agent);
  }
  const results = new Map<string, ToolMessage>();
  for (const message of messages)
    if (isToolMessage(message) && !results.has(message.tool_call_id))
      results.set(message.tool_call_id, message);

  const entries: AgentCommunicationEntry[] = [];
  const self = { id: chatId, name: null };
  messages.forEach((message, index) => {
    const candidates: Candidate[] = [];
    if (isAssistantMessage(message)) {
      for (const call of message.tool_calls ?? []) {
        const result = call.id ? results.get(call.id) : undefined;
        if (call.id && result)
          candidates.push(
            ...cachedToolCandidates(call, result, chatId, call.id),
          );
      }
    } else candidates.push(...cachedEventCandidates(message, chatId));

    for (const candidate of candidates) {
      const { dialog } = candidate;
      const recipient =
        dialog.recipient ??
        (dialog.direction === "incoming" ? self : undefined);
      const from = resolveParty(dialog.sender, chatId, roster);
      const to = resolveParty(recipient, chatId, roster);
      if (!from || !to || from.self === to.self) continue;
      const body = dialog.body.trim();
      const preview = communicationPreview(body);
      if (!preview) continue;
      const question = dialog.meta?.find((item) => item.label === "Question");
      entries.push({
        id: `${index}:${candidate.key}`,
        direction: from.self ? "outgoing" : "incoming",
        label: dialog.label,
        from,
        to,
        agent: from.self ? to : from,
        body,
        preview,
        questionId:
          question && nonBlank(question.value) ? question.value : null,
        replyTo: null,
        replies: 0,
        delivery: deliveryOf(dialog, candidate.receipt),
        attachments: candidate.attachments,
        at: candidate.at,
      });
    }
  });

  const asked = new Map<string, AgentCommunicationEntry>();
  for (const entry of entries) {
    if (entry.questionId === null) continue;
    const key = JSON.stringify([entry.agent.agentId, entry.questionId]);
    if (entry.label === "Question") {
      if (!asked.has(key)) asked.set(key, entry);
      continue;
    }
    const question = asked.get(key);
    if (!question || question.direction === entry.direction) continue;
    entry.replyTo = {
      id: question.id,
      label: question.label,
      preview: question.preview,
    };
    question.replies += 1;
  }
  return entries.reverse();
}
