import { History, MessageSquareText } from "lucide-react";
import { useState } from "react";

import { Button, EmptyState, IconButton, Tooltip } from "../../components/ui";
import { formatRelativeTime } from "./agentActivity";
import {
  TIMELINE_FILTERS,
  countTimelineFilters,
  filterTimeline,
  isUnseenMilestone,
  type AgentMilestone,
  type TimelineFilter,
} from "./agentTimeline";
import { BasisTag } from "./AgentTreeNode";
import styles from "./AgentsPanel.module.css";

export const TIMELINE_PAGE_SIZE = 50;

const FILTER_LABELS: Record<TimelineFilter, string> = {
  all: "All",
  needs_you: "Needs you",
  results: "Results",
  problems: "Problems",
};

export type AgentTimelineProps = {
  milestones: readonly AgentMilestone[];
  filter: TimelineFilter;
  onFilterChange: (filter: TimelineFilter) => void;
  /** Last-seen cursor; newer milestones are marked new. */
  cursor: number | null;
  now: number;
  onReveal: (agentId: string) => void;
  onOpenChat: (childChatId: string) => void;
};

/** Recorded milestones of this chat's agents, newest first. */
export function AgentTimeline({
  milestones,
  filter,
  onFilterChange,
  cursor,
  now,
  onReveal,
  onOpenChat,
}: AgentTimelineProps) {
  const [limit, setLimit] = useState(TIMELINE_PAGE_SIZE);
  const counts = countTimelineFilters(milestones);
  const visible = filterTimeline(milestones, filter);
  const remaining = visible.length - limit;
  return (
    <section
      aria-label="Agent timeline"
      className={styles.timeline}
      data-testid="agents-timeline"
    >
      <div
        className={styles.timelineFilters}
        role="group"
        aria-label="Timeline filter"
      >
        {TIMELINE_FILTERS.map((value) => (
          <button
            key={value}
            type="button"
            className={styles.filterButton}
            aria-pressed={filter === value}
            onClick={() => {
              setLimit(TIMELINE_PAGE_SIZE);
              onFilterChange(value);
            }}
          >
            {FILTER_LABELS[value]}
            <span className={styles.filterCount}>{counts[value]}</span>
          </button>
        ))}
      </div>
      {visible.length === 0 ? (
        <EmptyState
          icon={History}
          title={
            filter === "all" ? "No recorded milestones" : "Nothing to show"
          }
          description={
            filter === "all"
              ? "Agents in this chat have no recorded times yet."
              : `No ${FILTER_LABELS[
                  filter
                ].toLowerCase()} milestones are recorded.`
          }
          variant="compact"
        />
      ) : (
        <ol className={styles.timelineList}>
          {visible.slice(0, limit).map((milestone) => {
            const unseen =
              cursor !== null && isUnseenMilestone(milestone, cursor);
            const childChatId = milestone.childChatId;
            return (
              <li
                key={milestone.id}
                className={styles.timelineEntry}
                data-tone={milestone.tone}
                data-unseen={unseen || undefined}
              >
                <button
                  type="button"
                  className={styles.timelineMain}
                  title="Show in agent tree"
                  onClick={() => onReveal(milestone.agentId)}
                >
                  <span className={styles.timelineHead}>
                    <span
                      className={styles.timelineLabel}
                      data-tone={milestone.tone}
                    >
                      {milestone.label}
                    </span>
                    {unseen && <span className={styles.newMarker}>New</span>}
                    <time
                      className={styles.relativeTime}
                      dateTime={new Date(milestone.at).toISOString()}
                      title={new Date(milestone.at).toLocaleString()}
                    >
                      {formatRelativeTime(milestone.at, now)}
                    </time>
                  </span>
                  <span className={styles.timelineAgent}>
                    {milestone.agentTitle}
                  </span>
                  {milestone.detail && (
                    <span
                      className={styles.timelineDetail}
                      title={milestone.detail}
                    >
                      {milestone.detail}
                    </span>
                  )}
                  {milestone.claim && (
                    <span className={styles.timelineClaim}>
                      <BasisTag basis="reported" />
                      <span
                        className={styles.timelineClaimText}
                        title={milestone.claim}
                      >
                        {milestone.claim}
                      </span>
                    </span>
                  )}
                </button>
                {childChatId && (
                  <Tooltip content="Open agent chat">
                    <IconButton
                      aria-label={`Open chat for ${milestone.agentTitle}`}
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
          onClick={() => setLimit((value) => value + TIMELINE_PAGE_SIZE)}
        >
          Show {Math.min(TIMELINE_PAGE_SIZE, remaining)} more
        </Button>
      )}
    </section>
  );
}
