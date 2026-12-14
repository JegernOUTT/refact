import {
  OrganizationContext,
  useOrganizationData,
} from "../../hooks/useOrganization";
import { organizationItemKey } from "../../../../services/refact/organization";
import React, { useCallback, useEffect, useMemo, useState } from "react";
import classNames from "classnames";
import { Virtuoso, type ListRange } from "react-virtuoso";
import { useAppSelector } from "../../../../hooks/useAppSelector";
import { useLoadMoreHistory } from "../../../../hooks/useLoadMoreHistory";
import { useDeleteTrajectoryMutation } from "../../../../services/refact/trajectories";
import { Button } from "../../../../components/ui";
import type {
  StreamFilter,
  StreamGroup,
  StreamItem,
} from "../../streamSelectors";
import { selectStreamGroups } from "../../streamSelectors";
import { StreamRow } from "./StreamRow";
import { ThreadRail } from "./ThreadRail";
import { RowPeek } from "./RowPeek";
import styles from "./Stream.module.css";

const LIVE_LABEL = "Active now";

type FlatEntry =
  | { type: "header"; key: string; label: string }
  | { type: "row"; key: string; item: StreamItem; index: number };

function flatten(groups: StreamGroup[]): FlatEntry[] {
  const out: FlatEntry[] = [];
  for (const group of groups) {
    if (group.items.length === 0) continue;

    out.push({
      type: "header",
      key: `header:${group.label}`,
      label: group.label,
    });
    group.items.forEach((item, index) => {
      out.push({ type: "row", key: `${item.kind}:${item.id}`, item, index });
    });
  }
  return out;
}

export type StreamSectionProps = {
  filter: StreamFilter;
  onOpenChat: (id: string, workspaceId?: string) => void;
  onOpenTask: (id: string) => void;
};

export const StreamSection: React.FC<StreamSectionProps> = ({
  filter,
  onOpenChat,
  onOpenTask,
}) => {
  const [deleteTrajectory] = useDeleteTrajectoryMutation();
  const { loadMore, retry, isLoading, hasMore, cursor, error } =
    useLoadMoreHistory();
  const groups = useAppSelector((state) => selectStreamGroups(state, filter));

  const [expandedFamilies, setExpandedFamilies] = useState<Set<string>>(
    () => new Set(),
  );
  const [peekId, setPeekId] = useState<string | null>(null);

  const organization = useOrganizationData();
  const entries = useMemo(() => {
    const topicFilter =
      filter.topicId &&
      filter.topicId !== "all" &&
      organization.topics.currentData?.items.some(
        (topic) =>
          !topic.archived &&
          (topic.id === filter.topicId || filter.topicId === "unclassified"),
      );
    const tagFilters = (filter.tagIds ?? []).filter(
      (id) =>
        organization.tags.currentData?.items.some(
          (tag) => !tag.archived && tag.id === id,
        ),
    );
    return flatten(
      groups.map((group) => {
        const items = group.items.filter((item) => {
          if (
            filter.status &&
            filter.status !== "all" &&
            item.status !== filter.status
          )
            return false;
          if (!organization.assignments.currentData) return true;
          const assignment = organization.byKey.get(
            organizationItemKey(item.organizationKey ?? item),
          );
          if (!assignment) return true;
          if (
            topicFilter &&
            (filter.topicId === "unclassified"
              ? assignment.topic_id !== null
              : assignment.topic_id !== filter.topicId)
          )
            return false;
          return tagFilters.every((id) => assignment.tag_ids.includes(id));
        });
        if (filter.sort === "oldest" || filter.sort === "title")
          items.sort((a, b) =>
            filter.sort === "title"
              ? a.title.localeCompare(b.title)
              : a.updatedAtMs - b.updatedAtMs,
          );
        return { ...group, items };
      }),
    );
  }, [
    groups,
    filter,
    organization.byKey,
    organization.assignments.currentData,
    organization.topics.currentData,
    organization.tags.currentData,
  ]);
  const canLoadMoreChats = cursor !== null && hasMore && filter.kind !== "task";
  const isFiltered =
    filter.query.trim().length > 0 ||
    Boolean(filter.topicId && filter.topicId !== "all") ||
    (filter.tagIds?.length ?? 0) > 0 ||
    Boolean(filter.status && filter.status !== "all");
  const needsAllChats =
    isFiltered || filter.sort === "oldest" || filter.sort === "title";
  const [reachedEndAt, setReachedEndAt] = useState<number>();
  const shouldLoadMore =
    canLoadMoreChats &&
    (needsAllChats || entries.length === 0 || reachedEndAt === entries.length);

  const handleRangeChanged = useCallback(
    ({ endIndex }: ListRange) => {
      setReachedEndAt(
        endIndex === entries.length - 1 ? entries.length : undefined,
      );
    },
    [entries.length],
  );

  useEffect(() => {
    if (shouldLoadMore && !isLoading && !error) loadMore();
  }, [shouldLoadMore, isLoading, error, loadMore, cursor]);

  const handleToggleFamily = useCallback((id: string) => {
    setExpandedFamilies((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const handleTogglePeek = useCallback((id: string) => {
    setPeekId((prev) => (prev === id ? null : id));
  }, []);

  const handleOpen = useCallback(
    (item: StreamItem) => {
      if (item.kind === "task") onOpenTask(item.id);
      else onOpenChat(item.id);
    },
    [onOpenChat, onOpenTask],
  );

  const renderEntry = useCallback(
    (_index: number, entry: FlatEntry) => {
      if (entry.type === "header") {
        const isLive = entry.label === LIVE_LABEL;
        return (
          <div className={styles.groupHeader}>
            <span
              className={classNames(
                styles.groupLabel,
                isLive && styles.groupLabelLive,
              )}
            >
              {entry.label}
            </span>
            <span className={styles.groupRule} />
          </div>
        );
      }

      const { item, index } = entry;
      const familyOpen = expandedFamilies.has(item.id);
      const peekOpen = peekId === item.id;

      return (
        <div>
          <StreamRow
            item={item}
            index={index}
            isPeekOpen={peekOpen}
            isFamilyOpen={familyOpen}
            onOpen={handleOpen}
            onTogglePeek={handleTogglePeek}
            onToggleFamily={handleToggleFamily}
          />
          <div className={classNames(styles.xp, familyOpen && styles.open)}>
            <div className={styles.xpInner}>
              {familyOpen && (
                <ThreadRail rootId={item.id} onOpenChat={onOpenChat} />
              )}
            </div>
          </div>
          <div className={classNames(styles.xp, peekOpen && styles.open)}>
            <div className={styles.xpInner}>
              {peekOpen && (
                <RowPeek
                  item={item}
                  onOpen={() => handleOpen(item)}
                  onOpenInWorkspace={(id) => onOpenChat(item.id, id)}
                  onDelete={() => {
                    if (item.kind === "chat") {
                      void deleteTrajectory(item.id);
                    }
                    setPeekId(null);
                  }}
                />
              )}
            </div>
          </div>
        </div>
      );
    },
    [
      expandedFamilies,
      peekId,
      handleTogglePeek,
      handleToggleFamily,
      handleOpen,
      onOpenChat,
      deleteTrajectory,
    ],
  );

  return (
    <OrganizationContext.Provider value={organization}>
      <div className={styles.container} data-testid="stream-section">
        {organization.assignments.currentData?.truncated && (
          <div className={styles.scopeNote} role="status">
            Some organization assignments are not shown. Items without metadata
            remain visible and cannot be edited here.
          </div>
        )}
        {entries.length > 0 ? (
          <Virtuoso
            data={entries}
            overscan={200}
            className={styles.list}
            computeItemKey={(_index, entry) => entry.key}
            itemContent={renderEntry}
            rangeChanged={handleRangeChanged}
          />
        ) : !canLoadMoreChats ? (
          <div className={styles.empty}>
            {isFiltered || filter.kind !== "all"
              ? "No matches."
              : "Nothing here yet."}
          </div>
        ) : null}
        {canLoadMoreChats && error ? (
          <div className={styles.loadMore}>
            <Button size="sm" variant="soft" onClick={retry}>
              Retry loading older chats
            </Button>
            <span className={styles.loadMoreError} role="alert">
              {error}
            </span>
          </div>
        ) : shouldLoadMore || (canLoadMoreChats && isLoading) ? (
          <div className={styles.loadMore} role="status">
            {isFiltered ? "Searching chat history…" : "Loading older chats…"}
          </div>
        ) : null}
      </div>
    </OrganizationContext.Provider>
  );
};
