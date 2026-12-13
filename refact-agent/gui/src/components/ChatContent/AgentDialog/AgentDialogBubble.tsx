import React from "react";
import { ArrowRight, ChevronRight } from "lucide-react";
import { Markdown } from "../../Markdown";
import { Badge, Icon, type AvatarKind } from "../../ui";
import { ConversationByline } from "../ChatAuthor";
import authorStyles from "../ChatAuthor.module.css";
import chatStyles from "../ChatContent.module.css";
import { ExpandableMessageText } from "../MessageLayout";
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
  atMs?: number;
  timestamp?: string;
  status?: string | null;
  meta?: readonly AgentDialogMeta[];
};

function displayName(party: AgentDialogParty) {
  return party.name?.trim() ? party.name : party.id;
}

export const AgentDialogBubble: React.FC<
  AgentDialogBubbleProps & { actions?: React.ReactNode }
> = ({
  ariaLabel,
  direction,
  sender,
  recipient,
  label,
  body,
  atMs,
  timestamp,
  status = null,
  meta = [],
  actions,
}) => {
  return (
    <MessageWrapper>
      <div className={chatStyles.readingWidth}>
        <div className={styles.row}>
          <article aria-label={ariaLabel} data-direction={direction}>
            <ConversationByline
              className={styles.header}
              name={displayName(sender)}
              kind={sender.kind}
              atMs={atMs}
              timestamp={timestamp}
            >
              {recipient && (
                <span className={styles.recipient}>
                  <Icon
                    icon={ArrowRight}
                    size="sm"
                    tone="muted"
                    aria-label="to"
                  />
                  <bdi>{displayName(recipient)}</bdi>
                </span>
              )}
              <Badge tone="accent" size="xs" className={styles.intent}>
                {label}
              </Badge>
            </ConversationByline>
            <div className={authorStyles.body}>
              <ExpandableMessageText text={body} className={styles.body}>
                <Markdown
                  canHaveInteractiveElements={false}
                  inert
                  linkPolicy="display"
                >
                  {body}
                </Markdown>
              </ExpandableMessageText>
              {(status !== null || meta.length > 0) && (
                <div className={styles.meta}>
                  {status !== null && (
                    <Badge tone="muted" size="xs" className={styles.status}>
                      {status}
                    </Badge>
                  )}
                  {meta.length > 0 && (
                    <details className={styles.receipt}>
                      <summary aria-label={`Receipt: ${ariaLabel}`}>
                        <Icon icon={ChevronRight} size="sm" /> Receipt
                      </summary>
                      <dl>
                        {meta.map((item) => (
                          <div key={`${item.label}:${item.value}`}>
                            <dt>{item.label}:</dt>
                            <dd title={item.label}>{item.value}</dd>
                          </div>
                        ))}
                      </dl>
                    </details>
                  )}
                </div>
              )}
            </div>
          </article>
          {actions && <div className={styles.actions}>{actions}</div>}
        </div>
      </div>
    </MessageWrapper>
  );
};
