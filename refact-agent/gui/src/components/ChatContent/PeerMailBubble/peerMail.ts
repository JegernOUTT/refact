import type { EventMessage } from "../../../services/refact/types";
import { isRecord } from "../../../utils/isRecord";
import { eventPayloadRecord } from "../EventRow/eventPayload";

/** The only source the engine stamps on mail between chats. */
export const PEER_MAIL_SOURCE = "chat.mail";

export type PeerMail = {
  fromChat: string;
  fromAlias: string | null;
  kind: string;
  requestId: string | null;
  status: string | null;
  work: string | null;
};

const KIND_LABEL: Partial<Record<string, string>> = {
  note: "Note",
  request: "Request",
  assignment: "Assignment",
  reply: "Reply",
  withdrawn: "Withdrawn",
};

export function peerMailKindLabel(kind: string): string {
  return KIND_LABEL[kind] ?? kind;
}

/**
 * Mail from another chat, read only from the engine's trusted mail source: a payload that merely
 * looks like mail never renders as one.
 */
export function peerMailOf(event: EventMessage): PeerMail | null {
  if (event.source !== PEER_MAIL_SOURCE) return null;
  const mail = eventPayloadRecord(event)?.mail;
  if (!isRecord(mail)) return null;
  const text = (key: string): string | null => {
    const value = mail[key];
    return typeof value === "string" && value.trim().length > 0
      ? value.trim()
      : null;
  };
  const fromChat = text("from_chat");
  if (fromChat === null) return null;
  return {
    fromChat,
    fromAlias: text("from_alias"),
    kind: text("kind") ?? "note",
    requestId: text("request_id"),
    status: text("status"),
    work: text("work"),
  };
}

/** The mail text without the bracketed sender line the engine adds for models. */
export function peerMailBody(content: string): string {
  return content.replace(/^\[[^\]\n]*\]\s*/, "");
}
