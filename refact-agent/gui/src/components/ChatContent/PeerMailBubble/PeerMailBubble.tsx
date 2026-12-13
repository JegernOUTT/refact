import React from "react";
import { X } from "lucide-react";
import {
  eventContentText,
  type EventMessage,
} from "../../../services/refact/types";
import { eventTimestamp } from "../EventRow/eventTimestamp";
import { AgentDialog, type AgentDialogMeta } from "../AgentDialog";
import { peerMailBody, peerMailKindLabel, type PeerMail } from "./peerMail";

export type PeerMailBubbleProps = {
  event: EventMessage;
  mail: PeerMail;
};

export const PeerMailBubble: React.FC<PeerMailBubbleProps> = ({
  event,
  mail,
}) => {
  if (mail.kind === "withdrawn" && mail.requestId !== null) {
    return (
      <AgentDialog
        variant="note"
        icon={X}
        text={[
          { kind: "agent", id: mail.fromChat, alias: mail.fromAlias },
          { kind: "text", text: ` withdrew request ${mail.requestId}` },
        ]}
        via="chats.withdraw"
      />
    );
  }
  const kind = peerMailKindLabel(mail.kind);
  const meta: AgentDialogMeta[] = [
    { label: "Sender chat", value: mail.fromChat },
  ];
  if (mail.requestId !== null) {
    meta.push({ label: "Request", value: mail.requestId });
  }
  if (mail.work !== null) meta.push({ label: "Work", value: mail.work });
  return (
    <AgentDialog
      variant="bubble"
      ariaLabel={`${kind} from chat ${mail.fromAlias ?? mail.fromChat}`}
      direction="incoming"
      sender={{ id: mail.fromChat, name: mail.fromAlias, kind: "agent" }}
      label={kind}
      body={peerMailBody(eventContentText(event.content))}
      status={mail.status}
      timestamp={eventTimestamp(event)?.slice(0, 5)}
      meta={meta}
    />
  );
};
