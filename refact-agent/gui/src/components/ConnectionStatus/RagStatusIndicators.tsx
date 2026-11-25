import React from "react";
import { RefreshCw } from "lucide-react";

import { useIndexingStatus } from "../../services/refact/ragStatus";
import type { IndexingStatus } from "../../services/refact/clientState";
import type { CodeGraphState } from "../../services/refact/types";
import { IconButton } from "../ui";
import { MiniStatusIndicator } from "./ConnectionStatusIndicator";
import styles from "./ConnectionStatus.module.css";

type IndicatorState = React.ComponentProps<
  typeof MiniStatusIndicator
>["status"];

const indicators: Record<CodeGraphState, IndicatorState> = {
  turned_off: "idle",
  indexing: "working",
  working: "success",
  error: "error",
};

function formatCodegraphTooltip({
  state,
  counts,
  queued,
}: IndexingStatus): string {
  const details = counts
    ? `${counts.files} files · ${counts.nodes} nodes`
    : "counts unavailable";
  return `CodeGraph: ${state} · ${details} · ${queued} queued`;
}

export const RagStatusIndicators: React.FC = () => {
  const feed = useIndexingStatus();
  if (feed.status === "inactive") return null;

  const status =
    feed.status === "ready"
      ? indicators[feed.data.state]
      : feed.status === "unavailable"
        ? "warning"
        : "idle";
  const tooltip =
    feed.status === "ready"
      ? formatCodegraphTooltip(feed.data)
      : feed.status === "unavailable"
        ? `CodeGraph: status unavailable${
            feed.reason ? ` · ${feed.reason}` : ""
          }`
        : "CodeGraph: connecting";

  return (
    <div className={styles.ragStatuses} aria-label="Indexing status">
      <MiniStatusIndicator
        label="CodeGraph"
        status={status}
        tooltip={tooltip}
      />
      {feed.refetch && (
        <IconButton
          aria-label="Refresh indexing status"
          title="Request fresh indexing status without starting a rebuild"
          icon={RefreshCw}
          size="sm"
          loading={feed.isFetching}
          onClick={feed.refetch}
        />
      )}
      {feed.refreshError && <span role="status">{feed.refreshError}</span>}
    </div>
  );
};
