import {
  ArrowRight,
  CornerDownRight,
  MessageSquareText,
  MessagesSquare,
  Paperclip,
} from "lucide-react";
import { useState } from "react";

import {
  Button,
  EmptyState,
  Icon,
  IconButton,
  Tooltip,
} from "../../components/ui";
import { formatRelativeTime } from "./agentActivity";
import {
  validRecordedTime,
  type AgentCommunicationEntry,
  type CommunicationDeliveryState,
  type CommunicationParty,
} from "./agentCommunication";
import styles from "./AgentsPanel.module.css";

export const COMMUNICATION_PAGE_SIZE = 20;

/** Receipt outcomes only; a send without one claims nothing. */
const DELIVERY_LABELS: Record<CommunicationDeliveryState, string> = {
  queued: "Queued · not yet delivered",
  delivered: "Delivered",
  consumed: "Consumed by the recipient",
};

export type AgentCommunicationProps = {
  entries: readonly AgentCommunicationEntry[];
  now: number;
  onReveal: (agentId: string) => void;
  onOpenChat: (childChatId: string) => void;
};

function Party({
  party,
  onReveal,
}: {
  party: CommunicationParty;
  onReveal: (agentId: string) => void;
}) {
  const agentId = party.agentId;
  if (party.self || agentId === null)
    return (
      <span className={styles.commParty} data-self={party.self || undefined}>
        {party.name}
      </span>
    );
  return (
    <button
      type="button"
      className={styles.commPartyButton}
      aria-label={`Show ${party.name} in agent tree`}
      title="Show in agent tree"
      onClick={() => onReveal(agentId)}
    >
      {party.name}
    </button>
  );
}

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

/**
 * Messages between this chat and its agents, as recorded in this chat,
 * newest first.
 */
export function AgentCommunication({
  entries,
  now,
  onReveal,
  onOpenChat,
}: AgentCommunicationProps) {
  const [limit, setLimit] = useState(COMMUNICATION_PAGE_SIZE);
  const remaining = entries.length - limit;
  return (
    <section
      aria-label="Agent messages"
      className={styles.communication}
      data-testid="agents-communication"
    >
      <h3 className={styles.commTitle}>
        <Icon icon={MessagesSquare} size="sm" />
        <span>Messages</span>
        <span className={styles.filterCount}>{entries.length}</span>
      </h3>
      {entries.length === 0 ? (
        <EmptyState
          icon={MessagesSquare}
          title="No agent messages"
          description="No messages between this chat and its agents are recorded in this chat."
          variant="compact"
        />
      ) : (
        <ol className={styles.commList}>
          {entries.slice(0, limit).map((entry) => {
            const childChatId = entry.agent.childChatId;
            const at = validRecordedTime(entry.at);
            const details = [
              entry.delivery !== null && (
                <li
                  key="delivery"
                  className={styles.commDelivery}
                  data-state={entry.delivery}
                >
                  {DELIVERY_LABELS[entry.delivery]}
                </li>
              ),
              entry.replies > 0 && (
                <li key="replies">
                  {plural(entry.replies, "reply", "replies")} recorded
                </li>
              ),
              entry.attachments.length > 0 && (
                <li
                  key="attachments"
                  className={styles.commAttachments}
                  title={entry.attachments.join(", ")}
                >
                  <Icon icon={Paperclip} size="sm" tone="muted" />
                  {plural(
                    entry.attachments.length,
                    "attachment",
                    "attachments",
                  )}
                </li>
              ),
            ].filter(Boolean);
            return (
              <li
                key={entry.id}
                className={styles.commEntry}
                data-direction={entry.direction}
              >
                <article
                  className={styles.commMain}
                  aria-label={`${entry.label} from ${entry.from.name} to ${entry.to.name}`}
                >
                  <div className={styles.commHead}>
                    <span className={styles.commLabel}>{entry.label}</span>
                    {at !== null && (
                      <time
                        className={styles.relativeTime}
                        dateTime={new Date(at).toISOString()}
                        title={new Date(at).toLocaleString()}
                      >
                        {formatRelativeTime(at, now)}
                      </time>
                    )}
                  </div>
                  <div className={styles.commParties}>
                    <Party party={entry.from} onReveal={onReveal} />
                    <Icon
                      icon={ArrowRight}
                      size="sm"
                      tone="muted"
                      aria-label="to"
                    />
                    <Party party={entry.to} onReveal={onReveal} />
                  </div>
                  {entry.replyTo && (
                    <p className={styles.commReply}>
                      <Icon icon={CornerDownRight} size="sm" tone="muted" />
                      <span className={styles.commReplyText}>
                        In reply to {entry.replyTo.label.toLowerCase()}:{" "}
                        <q>{entry.replyTo.preview}</q>
                      </span>
                    </p>
                  )}
                  <p className={styles.commPreview} title={entry.preview}>
                    {entry.preview}
                  </p>
                  {entry.body !== entry.preview && (
                    <details className={styles.commFull}>
                      <summary>Full message</summary>
                      <p className={styles.commBody}>{entry.body}</p>
                    </details>
                  )}
                  {details.length > 0 && (
                    <ul
                      className={styles.commMeta}
                      aria-label="Message details"
                    >
                      {details}
                    </ul>
                  )}
                </article>
                {childChatId && (
                  <Tooltip content="Open agent chat">
                    <IconButton
                      aria-label={`Open chat for ${entry.agent.name}`}
                      className={styles.timelineOpen}
                      icon={MessageSquareText}
                      size="sm"
                      variant="plain"
                      onClick={() => onOpenChat(childChatId)}
                    />
                  </Tooltip>
                )}
              </li>
            );
          })}
        </ol>
      )}
      {remaining > 0 && (
        <Button
          size="sm"
          variant="ghost"
          onClick={() => setLimit((value) => value + COMMUNICATION_PAGE_SIZE)}
        >
          Show {Math.min(COMMUNICATION_PAGE_SIZE, remaining)} more
        </Button>
      )}
    </section>
  );
}
