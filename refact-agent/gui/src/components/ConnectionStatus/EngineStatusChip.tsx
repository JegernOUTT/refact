import React, { useCallback, useMemo } from "react";
import classNames from "classnames";
import { Server } from "lucide-react";

import { push } from "../../features/Pages/pagesSlice";
import { selectConfig } from "../../features/Config/configSlice";
import {
  selectBackendStatus,
  selectCurrentChatSseStatus,
  selectIsFullyConnected,
} from "../../features/Connection";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useOpenUrl } from "../../hooks/useOpenUrl";
import { useIndexingStatus } from "../../services/refact/ragStatus";
import type { CodeGraphState } from "../../services/refact/types";
import { Button, Popover, StatusDot, Tooltip } from "../ui";
import type { StatusDotProps } from "../ui";
import { ConnectionStatusIndicator } from "./ConnectionStatusIndicator";
import { RagStatusIndicators } from "./RagStatusIndicators";
import { formatEngineHost, resolveBrowserEngineUrl } from "./engineUrl";
import styles from "./EngineStatusChip.module.css";

type DotStatus = NonNullable<StatusDotProps["status"]>;

function connectionDotStatus(
  isConnected: boolean,
  isReconnecting: boolean,
): DotStatus {
  if (isConnected) return "success";
  if (isReconnecting) return "warning";
  return "error";
}

function indexDotStatus(state?: CodeGraphState): DotStatus {
  if (state === "indexing") return "running";
  if (state === "working") return "success";
  if (state === "error") return "error";
  return "idle";
}

export const EngineStatusChip: React.FC<{ compact?: boolean }> = ({
  compact = false,
}) => {
  const dispatch = useAppDispatch();
  const config = useAppSelector(selectConfig);
  const openUrl = useOpenUrl();
  const isConnected = useAppSelector(selectIsFullyConnected);
  const backendStatus = useAppSelector(selectBackendStatus);
  const sseStatus = useAppSelector(selectCurrentChatSseStatus);
  const indexing = useIndexingStatus();

  const engineUrl = useMemo(() => resolveBrowserEngineUrl(config), [config]);
  const engineHost = useMemo(() => formatEngineHost(engineUrl), [engineUrl]);
  const isReconnecting =
    sseStatus === "connecting" || backendStatus === "unknown";
  const connectionStatus = connectionDotStatus(isConnected, isReconnecting);
  const indexState =
    indexing.status === "ready" ? indexing.data.state : indexing.status;
  const indexStatus =
    indexing.status === "unavailable"
      ? "warning"
      : indexDotStatus(
          indexing.status === "ready" ? indexing.data.state : undefined,
        );

  const onOpenEngineUrl = useCallback(
    (event: React.MouseEvent<HTMLAnchorElement>) => {
      event.preventDefault();
      openUrl(engineUrl);
    },
    [engineUrl, openUrl],
  );

  const onOpenRefactDaemon = useCallback(() => {
    dispatch(push({ name: "refact daemon" }));
  }, [dispatch]);

  return (
    <Popover>
      <Tooltip>
        <Tooltip.Trigger asChild>
          <Popover.Trigger asChild>
            <button
              type="button"
              aria-label="Engine status"
              className={classNames(
                styles.chip,
                compact && styles.compact,
                "rf-pressable",
              )}
            >
              <StatusDot status={connectionStatus} size="small" />
              <StatusDot
                aria-label={`Indexing: ${indexState}`}
                status={indexStatus}
                size="small"
              />
              <span data-engine-label className={styles.chipLabel}>
                {engineHost}
              </span>
            </button>
          </Popover.Trigger>
        </Tooltip.Trigger>
        <Tooltip.Content side="bottom">Engine status</Tooltip.Content>
      </Tooltip>

      <Popover.Content align="end" scrollable={false}>
        <div className={styles.panel}>
          <div className={styles.row}>
            <span className={styles.rowLabel}>Connection</span>
            <ConnectionStatusIndicator />
          </div>
          <div className={styles.row}>
            <span className={styles.rowLabel}>Indexing</span>
            <RagStatusIndicators />
          </div>
          <a
            className={styles.engineUrl}
            href={engineUrl}
            title={engineUrl}
            aria-label={`Engine URL ${engineUrl}`}
            onClick={onOpenEngineUrl}
          >
            {engineUrl}
          </a>
          <Button
            aria-label="Refact Daemon"
            leftIcon={Server}
            onClick={onOpenRefactDaemon}
            size="sm"
            variant="soft"
          >
            Open Daemon
          </Button>
        </div>
      </Popover.Content>
    </Popover>
  );
};
