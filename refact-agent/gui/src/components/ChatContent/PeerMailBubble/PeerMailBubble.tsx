import React from "react";
import { Bot } from "lucide-react";
import { Box, Container, Flex } from "@radix-ui/themes";
import {
  eventContentText,
  type EventMessage,
} from "../../../services/refact/types";
import { Markdown } from "../../Markdown";
import { Badge, Icon } from "../../ui";
import { MessageWrapper } from "../MessageFooter";
import { peerMailBody, peerMailKindLabel, type PeerMail } from "./peerMail";
import styles from "./PeerMailBubble.module.css";

export type PeerMailBubbleProps = {
  event: EventMessage;
  mail: PeerMail;
};

export const PeerMailBubble: React.FC<PeerMailBubbleProps> = ({
  event,
  mail,
}) => {
  const sender = mail.fromAlias ?? mail.fromChat;
  const kind = peerMailKindLabel(mail.kind);
  return (
    <MessageWrapper>
      <Container pt="1">
        <Flex justify="start">
          <Box
            className={styles.bubble}
            role="article"
            aria-label={`${kind} from chat ${sender}`}
          >
            <Flex className={styles.header} align="center" gap="2">
              <Icon icon={Bot} size="sm" tone="accent" />
              <span className={styles.sender}>{sender}</span>
              <Badge tone="accent" size="xs">
                {kind}
              </Badge>
              {mail.status !== null && (
                <Badge tone="muted" size="xs">
                  {mail.status}
                </Badge>
              )}
            </Flex>
            <div className={styles.body}>
              <Markdown canHaveInteractiveElements={false}>
                {peerMailBody(eventContentText(event.content))}
              </Markdown>
            </div>
            <Flex className={styles.meta} gap="2" wrap="wrap">
              <span title="Sender chat">{mail.fromChat}</span>
              {mail.requestId !== null && (
                <span title="Request">{mail.requestId}</span>
              )}
              {mail.work !== null && <span title="Work">{mail.work}</span>}
            </Flex>
          </Box>
        </Flex>
      </Container>
    </MessageWrapper>
  );
};
