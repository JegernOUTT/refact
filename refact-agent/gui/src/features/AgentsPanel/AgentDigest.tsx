import { CircleAlert } from "lucide-react";

import { Button, Icon } from "../../components/ui";
import { formatRelativeTime } from "./agentActivity";
import {
  digestCountsText,
  type AgentDigest as AgentDigestModel,
} from "./agentTimeline";
import styles from "./AgentsPanel.module.css";

export const DIGEST_PREVIEW_LIMIT = 3;
const WAITING_PREVIEW_LIMIT = 2;

export type AgentDigestProps = {
  digest: AgentDigestModel;
  now: number;
  /** False while agent data may be stale; read state must not advance then. */
  canMarkRead: boolean;
  /** Read state is saved for this account and project. */
  persistent: boolean;
  onMarkRead: () => void;
  onReveal: (agentId: string) => void;
  onOpenTimeline: () => void;
};

/** Structured "since you last marked read" summary for one chat's agents. */
export function AgentDigest({
  digest,
  now,
  canMarkRead,
  persistent,
  onMarkRead,
  onReveal,
  onOpenTimeline,
}: AgentDigestProps) {
  const counts = digestCountsText(digest.counts);
  const unseen = digest.unseen.length;
  const heading = digest.reviewed
    ? "Since you last marked read"
    : "Not marked read yet";
  const hiddenWaiting = digest.waiting.length - WAITING_PREVIEW_LIMIT;
  return (
    <section
      aria-label="Agent digest"
      className={styles.digest}
      data-testid="agents-digest"
    >
      <div className={styles.digestHeader}>
        <span className={styles.digestTitle}>
          {unseen > 0 ? heading : "Waiting for you"}
        </span>
        {unseen > 0 && (
          <Button
            className={styles.digestAction}
            disabled={!canMarkRead}
            size="sm"
            title={
              canMarkRead
                ? "Mark these agent updates as read"
                : "Reconnect to mark agent updates as read"
            }
            variant="ghost"
            onClick={onMarkRead}
          >
            Mark read
          </Button>
        )}
      </div>
      {counts.length > 0 && (
        <p className={styles.digestCounts}>{counts.join(" · ")}</p>
      )}
      {digest.waiting.length > 0 && (
        <ul className={styles.digestList} aria-label="Waiting for you">
          {digest.waiting.slice(0, WAITING_PREVIEW_LIMIT).map((item) => (
            <li key={item.agentId}>
              <button
                type="button"
                className={styles.digestItem}
                data-tone="warning"
                title="Show in agent tree"
                onClick={() => onReveal(item.agentId)}
              >
                <Icon icon={CircleAlert} size="sm" />
                <span className={styles.digestItemLabel}>{item.reason}</span>
                <span className={styles.digestItemAgent}>{item.title}</span>
              </button>
            </li>
          ))}
          {hiddenWaiting > 0 && (
            <li className={styles.digestMore}>{hiddenWaiting} more waiting</li>
          )}
        </ul>
      )}
      {unseen > 0 && (
        <ul className={styles.digestList} aria-label="New agent milestones">
          {digest.unseen.slice(0, DIGEST_PREVIEW_LIMIT).map((milestone) => (
            <li key={milestone.id}>
              <button
                type="button"
                className={styles.digestItem}
                data-tone={milestone.tone}
                title="Show in agent tree"
                onClick={() => onReveal(milestone.agentId)}
              >
                <span className={styles.digestItemLabel}>
                  {milestone.label}
                </span>
                <span className={styles.digestItemAgent}>
                  {milestone.agentTitle}
                </span>
                <time
                  className={styles.relativeTime}
                  dateTime={new Date(milestone.at).toISOString()}
                  title={new Date(milestone.at).toLocaleString()}
                >
                  {formatRelativeTime(milestone.at, now)}
                </time>
              </button>
            </li>
          ))}
        </ul>
      )}
      {(unseen > DIGEST_PREVIEW_LIMIT || (unseen > 0 && !persistent)) && (
        <div className={styles.digestFooter}>
          {unseen > DIGEST_PREVIEW_LIMIT && (
            <button
              type="button"
              className={styles.linkButton}
              onClick={onOpenTimeline}
            >
              View all {unseen} in timeline
            </button>
          )}
          {!persistent && (
            <span className={styles.digestNote}>
              Read state is kept for this session only.
            </span>
          )}
        </div>
      )}
    </section>
  );
}
