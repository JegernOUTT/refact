import React from "react";
import { ArrowRight } from "lucide-react";
import { Container } from "@radix-ui/themes";
import { Markdown } from "../../Markdown";
import { Avatar, Badge, Icon, type AvatarKind } from "../../ui";
import { MessageWrapper } from "../MessageFooter";
import styles from "./AgentDialogBubble.module.css";

export type AgentDialogParty = {
  id: string;
  name: string | null;
  kind: AvatarKind;
};

export type AgentDialogDirection = "incoming" | "outgoing";

export type AgentDialogMeta = {
  label: string;
  value: string;
};

export type AgentDialogBubbleProps = {
  ariaLabel: string;
  direction: AgentDialogDirection;
  sender: AgentDialogParty;
  recipient?: AgentDialogParty;
  label: string;
  body: string;
  status?: string | null;
  meta?: readonly AgentDialogMeta[];
};

const Party: React.FC<{ party: AgentDialogParty }> = ({ party }) => {
  const name =
    party.name !== null && party.name.trim() !== "" ? party.name : party.id;
  return (
    <span className={styles.party}>
      <Avatar name={name} kind={party.kind} decorative />
      <span className={styles.name}>{name}</span>
    </span>
  );
};

export const AgentDialogBubble: React.FC<AgentDialogBubbleProps> = ({
  ariaLabel,
  direction,
  sender,
  recipient,
  label,
  body,
  status = null,
  meta = [],
}) => {
  return (
    <MessageWrapper>
      <Container pt="1">
        <div className={styles.row}>
          <article
            aria-label={ariaLabel}
            className={styles.bubble}
            data-direction={direction}
          >
            <div className={styles.header}>
              <Party party={sender} />
              {recipient !== undefined && (
                <>
                  <Icon
                    icon={ArrowRight}
                    size="sm"
                    tone="muted"
                    aria-label="to"
                  />
                  <Party party={recipient} />
                </>
              )}
              <Badge tone="accent" size="xs">
                {label}
              </Badge>
            </div>
            <div className={styles.body}>
              <Markdown
                canHaveInteractiveElements={false}
                inert
                linkPolicy="display"
              >
                {body}
              </Markdown>
            </div>
            {(status !== null || meta.length > 0) && (
              <div className={styles.meta}>
                {status !== null && (
                  <Badge tone="muted" size="xs">
                    {status}
                  </Badge>
                )}
                {meta.map((item) => (
                  <span key={`${item.label}:${item.value}`} title={item.label}>
                    {item.value}
                  </span>
                ))}
              </div>
            )}
          </article>
        </div>
      </Container>
    </MessageWrapper>
  );
};
