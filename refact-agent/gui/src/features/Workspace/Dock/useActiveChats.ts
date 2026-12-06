import { useEffect, useMemo, useState } from "react";

import { useAppSelector } from "../../../hooks/useAppSelector";
import { hasUsableEngineEndpoint } from "../../../services/refact/apiUrl";
import { useBusProjection } from "../../../services/refact/eventBus/store";
import type {
  ChatActivity,
  ChatActivityResponse,
} from "../../../services/refact/trajectories";
import {
  selectBackendStatus,
  selectEngineNetworkAvailable,
} from "../../Connection/connectionSlice";
import {
  ACTIVE_CHAT_ATTENTION_MAX_AGE_MS,
  buildActiveChatEntries,
  type ActiveChatEntry,
} from "./activeChatsModel";

const MAX_TIMEOUT_MS = 2_147_483_647;
const activityInterest = { topic: "chat.activity" };

export type ActiveChatsStaleReason = "offline" | "refresh_failed" | null;

export type ActiveChatsState = {
  entries: ActiveChatEntry[];
  isLoading: boolean;
  isError: boolean;
  isStale: boolean;
  staleReason: ActiveChatsStaleReason;
  isOfflineWithoutData: boolean;
  isFetching: boolean;
  paused: boolean;
  refetch: () => void;
};

function isActivity(value: unknown): value is ChatActivity {
  if (!value || typeof value !== "object") return false;
  const row = value as Record<string, unknown>;
  return (
    typeof row.id === "string" &&
    typeof row.title === "string" &&
    Number.isSafeInteger(row.updated_at_ms) &&
    (row.session_state === null || typeof row.session_state === "string") &&
    (row.recovery_state === null || typeof row.recovery_state === "string") &&
    typeof row.schedule_count === "number" &&
    Number.isSafeInteger(row.schedule_count) &&
    row.schedule_count >= 0 &&
    typeof row.paused_schedule_count === "number" &&
    Number.isSafeInteger(row.paused_schedule_count) &&
    row.paused_schedule_count >= 0 &&
    row.paused_schedule_count <= row.schedule_count
  );
}

export function useActiveChats(enabled = true): ActiveChatsState {
  const engineNetworkAvailable = useAppSelector(selectEngineNetworkAvailable);
  const backendStatus = useAppSelector(selectBackendStatus);
  const endpointAvailable = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const projection = useBusProjection<ChatActivityResponse>(
    enabled ? activityInterest : undefined,
  );
  const chats = useMemo(() => {
    const rows = projection.data?.chats;
    return Array.isArray(rows) && rows.every(isActivity) ? rows : undefined;
  }, [projection.data]);
  const [clock, setClock] = useState(Date.now);
  const entries = useMemo(
    () => buildActiveChatEntries(chats ?? [], Math.max(clock, Date.now())),
    [chats, clock],
  );
  const nextExpiry = entries.reduce(
    (next, entry) =>
      entry.reasons.includes("needs_attention")
        ? Math.min(
            next,
            entry.updatedAtMs + ACTIVE_CHAT_ATTENTION_MAX_AGE_MS + 1,
          )
        : next,
    Infinity,
  );
  useEffect(() => {
    if (!Number.isFinite(nextExpiry)) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = () => {
      clearTimeout(timer);
      if (document.hidden) return;
      const now = Date.now();
      setClock(now);
      if (now < nextExpiry) {
        timer = setTimeout(refresh, Math.min(nextExpiry - now, MAX_TIMEOUT_MS));
      }
    };
    refresh();
    document.addEventListener("visibilitychange", refresh);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [nextExpiry]);
  const paused = !engineNetworkAvailable || backendStatus === "offline";
  const hasData = chats !== undefined;
  const isOfflineWithoutData = !hasData && paused;
  const isError =
    enabled &&
    (projection.isError ||
      !endpointAvailable ||
      (projection.data !== undefined && !hasData));
  const staleReason: ActiveChatsStaleReason = !hasData
    ? null
    : paused
      ? "offline"
      : isError
        ? "refresh_failed"
        : null;
  const isFetching = enabled && !paused && !isError && projection.isFetching;
  return {
    entries,
    isLoading: !hasData && isFetching,
    isError,
    isStale: staleReason !== null,
    staleReason,
    isOfflineWithoutData,
    isFetching,
    paused,
    refetch: projection.refetch,
  };
}
